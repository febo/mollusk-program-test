//! A stateful ProgramTest-shaped harness. All supplied programs execute as SBF.
//! Epoch rewards are deliberately owned by consumer fixtures, not this crate.
#![allow(deprecated)]

mod runtime;

pub use solana_transaction_context::transaction::TransactionReturnData;
pub use tokio;
use {
    runtime::Runtime,
    serde::{de::DeserializeOwned, Serialize},
    solana_account::{Account, AccountSharedData},
    solana_genesis_config::GenesisConfig,
    solana_hash::Hash,
    solana_keypair::Keypair,
    solana_pubkey::Pubkey,
    solana_rent::Rent,
    solana_signer::Signer,
    solana_sysvar_id::SysvarId,
    solana_transaction::Transaction,
    solana_transaction_error::{TransactionError, TransportError},
    std::{io, path::PathBuf, sync::mpsc},
    thiserror::Error,
};

#[derive(Debug, Error)]
pub enum BanksClientError {
    #[error("client error: {0}")]
    ClientError(&'static str),
    #[error(transparent)]
    Io(#[from] io::Error),
    #[error("transport transaction error: {0}")]
    TransactionError(#[from] TransactionError),
}
impl BanksClientError {
    pub fn unwrap(&self) -> TransactionError {
        match self {
            Self::TransactionError(e) => e.clone(),
            e => panic!("unexpected transport error: {e}"),
        }
    }
}
impl From<BanksClientError> for TransportError {
    fn from(e: BanksClientError) -> Self {
        match e {
            BanksClientError::TransactionError(e) => Self::TransactionError(e),
            BanksClientError::Io(e) => Self::IoError(e),
            e => Self::IoError(io::Error::other(e)),
        }
    }
}
impl From<BanksClientError> for io::Error {
    fn from(e: BanksClientError) -> Self {
        Self::other(e)
    }
}

#[derive(Debug, Error)]
pub enum ProgramTestError {
    #[error("warp slot must be greater than the current slot")]
    InvalidWarpSlot,
    #[error("warp time overflow")]
    WarpOverflow,
}

#[derive(Clone, Debug)]
pub struct TransactionSimulationDetails {
    pub logs: Vec<String>,
    pub units_consumed: u64,
    pub loaded_accounts_data_size: u32,
    pub return_data: Option<TransactionReturnData>,
}
#[derive(Clone, Debug)]
pub struct BanksTransactionResultWithSimulation {
    pub result: Option<Result<(), TransactionError>>,
    pub simulation_details: Option<TransactionSimulationDetails>,
}

type Command = Box<dyn FnOnce(&mut Runtime) + Send>;

/// Clones share one ordered runtime; different ProgramTests never share state.
#[derive(Clone)]
pub struct BanksClient {
    sender: mpsc::Sender<Command>,
}
impl BanksClient {
    async fn call<T: Send + 'static>(
        &self,
        f: impl FnOnce(&mut Runtime) -> T + Send + 'static,
    ) -> Result<T, BanksClientError> {
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.sender
            .send(Box::new(move |runtime| {
                let _ = tx.send(f(runtime));
            }))
            .map_err(|_| BanksClientError::ClientError("Mollusk worker stopped"))?;
        rx.await
            .map_err(|_| BanksClientError::ClientError("Mollusk worker stopped"))
    }
    fn call_sync<T: Send + 'static>(
        &self,
        f: impl FnOnce(&mut Runtime) -> T + Send + 'static,
    ) -> T {
        let (tx, rx) = mpsc::sync_channel(1);
        self.sender
            .send(Box::new(move |runtime| {
                let _ = tx.send(f(runtime));
            }))
            .expect("Mollusk worker stopped");
        rx.recv().expect("Mollusk worker stopped")
    }
    pub async fn process_transaction(
        &self,
        transaction: Transaction,
    ) -> Result<(), BanksClientError> {
        self.call(move |r| r.execute(transaction, false).result.unwrap())
            .await?
            .map_err(Into::into)
    }
    pub async fn simulate_transaction(
        &self,
        transaction: Transaction,
    ) -> Result<BanksTransactionResultWithSimulation, BanksClientError> {
        self.call(move |r| r.execute(transaction, true)).await
    }
    pub async fn get_account(&self, key: Pubkey) -> Result<Option<Account>, BanksClientError> {
        self.call(move |r| r.accounts.get(&key).filter(|a| a.lamports != 0).cloned())
            .await
    }
    pub async fn get_balance(&self, key: Pubkey) -> Result<u64, BanksClientError> {
        Ok(self.get_account(key).await?.map_or(0, |a| a.lamports))
    }
    pub async fn get_rent(&self) -> Result<Rent, BanksClientError> {
        self.call(|r| r.vm.sysvars.rent.clone()).await
    }
    pub async fn get_sysvar<T: SysvarId + DeserializeOwned>(&self) -> Result<T, BanksClientError> {
        let account = self
            .get_account(T::id())
            .await?
            .ok_or(BanksClientError::ClientError("missing sysvar"))?;
        bincode::deserialize(&account.data).map_err(|e| io::Error::other(e).into())
    }
    pub async fn get_root_slot(&self) -> Result<u64, BanksClientError> {
        self.call(|r| r.vm.sysvars.clock.slot).await
    }
    /// Produce a fresh hash deterministically instead of relying on a ticking thread.
    pub async fn get_latest_blockhash(&self) -> Result<Hash, BanksClientError> {
        self.call(|r| r.refresh_hash()).await
    }
    pub async fn get_new_latest_blockhash(&self, old: &Hash) -> io::Result<Hash> {
        let old = *old;
        Ok(self
            .call(move |r| {
                if r.latest_hash() == old {
                    r.refresh_hash()
                } else {
                    r.latest_hash()
                }
            })
            .await?)
    }
}

#[derive(Default)]
pub struct ProgramTest {
    programs: Vec<(Pubkey, Vec<u8>)>,
    accounts: Vec<(Pubkey, Account)>,
    compute_max_units: Option<u64>,
}
impl ProgramTest {
    pub fn new(name: &str, id: Pubkey, processor: Option<()>) -> Self {
        let mut me = Self::default();
        me.add_program(name, id, processor);
        me
    }
    pub fn add_program(&mut self, name: &str, id: Pubkey, processor: Option<()>) {
        assert!(
            processor.is_none(),
            "host processors are unsupported; supply an SBF artifact"
        );
        let filename = format!("{name}.so");
        let mut paths: Vec<PathBuf> = ["SBF_OUT_DIR", "BPF_OUT_DIR"]
            .into_iter()
            .filter_map(std::env::var_os)
            .map(PathBuf::from)
            .collect();
        paths.extend([
            PathBuf::from("tests/fixtures"),
            PathBuf::from("target/deploy"),
            PathBuf::from("."),
        ]);
        let path = paths
            .iter()
            .map(|p| p.join(&filename))
            .find(|p| p.is_file())
            .unwrap_or_else(|| panic!("missing SBF artifact {filename}; searched {paths:?}"));
        self.programs
            .push((id, std::fs::read(path).expect("read SBF artifact")));
    }
    pub fn add_account(&mut self, key: Pubkey, account: Account) {
        self.accounts.push((key, account));
    }
    pub fn set_compute_max_units(&mut self, units: u64) {
        self.compute_max_units = Some(units);
    }
    pub async fn start(self) -> (BanksClient, Keypair, Hash) {
        let context = self.start_with_context().await;
        (context.banks_client, context.payer, context.last_blockhash)
    }
    pub async fn start_with_context(self) -> ProgramTestContext {
        let payer = Keypair::new();
        let payer_key = payer.pubkey();
        let mut genesis_config = GenesisConfig::default();
        genesis_config.poh_config.target_tick_duration = std::time::Duration::from_micros(100);
        let runtime_genesis = genesis_config.clone();
        let (sender, receiver) = mpsc::channel::<Command>();
        let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();
        std::thread::Builder::new()
            .name("mollusk-program-test".into())
            .spawn(move || {
                let mut runtime = Runtime::new(self, payer_key, runtime_genesis);
                let _ = ready_tx.send(runtime.latest_hash());
                for command in receiver {
                    command(&mut runtime);
                }
            })
            .expect("start Mollusk worker");
        let last_blockhash = ready_rx.await.expect("initialize Mollusk runtime");
        ProgramTestContext {
            banks_client: BanksClient { sender },
            payer,
            last_blockhash,
            genesis_config,
        }
    }
}

pub struct ProgramTestContext {
    pub banks_client: BanksClient,
    pub payer: Keypair,
    pub last_blockhash: Hash,
    genesis_config: GenesisConfig,
}
impl ProgramTestContext {
    pub fn genesis_config(&self) -> &GenesisConfig {
        &self.genesis_config
    }
    pub fn set_account(&mut self, key: &Pubkey, account: &AccountSharedData) {
        let (key, account) = (*key, Account::from(account.clone()));
        self.banks_client
            .call_sync(move |r| r.set_account(key, account));
    }
    pub fn set_sysvar<T: SysvarId + Serialize>(&self, sysvar: &T) {
        let key = T::id();
        let data = bincode::serialize(sysvar).expect("serialize sysvar");
        self.banks_client.call_sync(move |r| {
            let mut account = r.accounts.get(&key).cloned().unwrap_or_default();
            account.data = data;
            account.owner = solana_sdk_ids::sysvar::id();
            account.lamports = r.vm.sysvars.rent.minimum_balance(account.data.len());
            r.set_account(key, account);
        });
    }
    pub fn warp_to_slot(&mut self, slot: u64) -> Result<(), ProgramTestError> {
        self.last_blockhash = self.banks_client.call_sync(move |r| r.warp(slot))?;
        Ok(())
    }
    pub fn warp_to_epoch(&mut self, epoch: u64) -> Result<(), ProgramTestError> {
        self.warp_to_slot(
            self.genesis_config
                .epoch_schedule
                .get_first_slot_in_epoch(epoch),
        )
    }
    pub async fn get_new_latest_blockhash(&mut self) -> io::Result<Hash> {
        self.last_blockhash = self
            .banks_client
            .get_new_latest_blockhash(&self.last_blockhash)
            .await?;
        Ok(self.last_blockhash)
    }
}
