//! An SBF-only, stateful adapter for the solana-program-test API.
//!
//! This crate is a drop-in replacement for `solana-program-test` that runs SBF programs in a
//! single-threaded, deterministic runtime instead of spawning a validator process using mollusk
//! as a backend.
//!
//! It is intended for running existing tests that use `solana-program-test` with minimal changes,
//! while removing the overhead of spawning a validator process.

#![allow(deprecated)]

mod rewards;
mod runtime;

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
pub use {solana_transaction_context::transaction::TransactionReturnData, tokio};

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
    /// Returns the inner [`TransactionError`].
    ///
    /// # Panics
    ///
    /// Panics if the error is not a [`BanksClientError::TransactionError`].
    #[must_use]
    pub fn unwrap(&self) -> TransactionError {
        match self {
            Self::TransactionError(e) => e.clone(),
            e => panic!("unexpected transport error: {e}"),
        }
    }
}
impl From<BanksClientError> for TransportError {
    /// Maps transaction and I/O errors to their transport equivalents; any other
    /// client error is wrapped as an I/O error.
    fn from(e: BanksClientError) -> Self {
        match e {
            BanksClientError::TransactionError(e) => Self::TransactionError(e),
            BanksClientError::Io(e) => Self::IoError(e),
            e @ BanksClientError::ClientError(_) => Self::IoError(io::Error::other(e)),
        }
    }
}
impl From<BanksClientError> for io::Error {
    /// Wraps the client error as an [`io::ErrorKind::Other`] error.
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

/// Clones share one ordered runtime; different `ProgramTest`s never share state.
#[derive(Clone)]
pub struct BanksClient {
    sender: mpsc::Sender<Command>,
}

impl BanksClient {
    /// Runs `f` on the worker thread that owns the [`Runtime`] and awaits its
    /// result without blocking the async executor.
    ///
    /// Returns a [`BanksClientError::ClientError`] if the worker has stopped.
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

    /// Runs `f` on the worker thread that owns the [`Runtime`] and blocks the
    /// current thread until it completes.
    ///
    /// Used by the synchronous [`ProgramTestContext`] methods.
    ///
    /// # Panics
    ///
    /// Panics if the worker has stopped.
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

    /// Executes `transaction` and commits its effects to the runtime state.
    ///
    /// Re-submitting a transaction with an already processed signature (while
    /// its blockhash is still recent) returns the cached result without
    /// executing it again.
    pub async fn process_transaction(
        &self,
        transaction: Transaction,
    ) -> Result<(), BanksClientError> {
        self.call(move |r| r.execute(&transaction, false).result.unwrap())
            .await?
            .map_err(Into::into)
    }

    /// Executes `transaction` without committing any state changes, returning
    /// the result together with logs, consumed compute units, loaded account
    /// data size and return data.
    ///
    /// Signatures are not verified during simulation.
    pub async fn simulate_transaction(
        &self,
        transaction: Transaction,
    ) -> Result<BanksTransactionResultWithSimulation, BanksClientError> {
        self.call(move |r| r.execute(&transaction, true)).await
    }

    /// Returns the account stored at `key`, or `None` if it does not exist or
    /// has zero lamports.
    pub async fn get_account(&self, key: Pubkey) -> Result<Option<Account>, BanksClientError> {
        self.call(move |r| r.accounts.get(&key).filter(|a| a.lamports != 0).cloned())
            .await
    }

    /// Returns the lamport balance of `key`, or `0` if the account does not exist.
    pub async fn get_balance(&self, key: Pubkey) -> Result<u64, BanksClientError> {
        Ok(self.get_account(key).await?.map_or(0, |a| a.lamports))
    }

    /// Returns the current [`Rent`] sysvar.
    pub async fn get_rent(&self) -> Result<Rent, BanksClientError> {
        self.call(|r| r.vm.sysvars().rent.clone()).await
    }

    /// Reads and deserializes the sysvar account of type `T`.
    ///
    /// Returns an error if the sysvar account is missing or its data cannot be
    /// deserialized.
    pub async fn get_sysvar<T: SysvarId + DeserializeOwned>(&self) -> Result<T, BanksClientError> {
        let account = self
            .get_account(T::id())
            .await?
            .ok_or(BanksClientError::ClientError("missing sysvar"))?;
        bincode::deserialize(&account.data).map_err(|e| io::Error::other(e).into())
    }

    /// Returns the current slot from the [`Clock`](solana_clock::Clock) sysvar.
    pub async fn get_root_slot(&self) -> Result<u64, BanksClientError> {
        self.call(|r| r.vm.sysvars().clock.slot).await
    }

    /// Produce a fresh hash deterministically instead of relying on a ticking thread.
    ///
    /// Every call registers a new recent blockhash, so transactions built with
    /// different results of this method always have distinct signatures.
    pub async fn get_latest_blockhash(&self) -> Result<Hash, BanksClientError> {
        self.call(Runtime::refresh_hash).await
    }

    /// Returns a blockhash different from `old`.
    ///
    /// If `old` is still the latest blockhash, a new one is produced; otherwise
    /// the current latest blockhash is returned.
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
    /// Creates a new test harness with the SBF program `name` deployed at `id`.
    ///
    /// See [`ProgramTest::add_program`] for how the program artifact is located.
    #[must_use]
    pub fn new(name: &str, id: Pubkey, processor: Option<()>) -> Self {
        let mut me = Self::default();
        me.add_program(name, id, processor);
        me
    }

    /// Adds the SBF program `name` to be deployed at `id` under the upgradeable
    /// BPF loader.
    ///
    /// The `{name}.so` artifact is searched for, in order, in `SBF_OUT_DIR`,
    /// `BPF_OUT_DIR`, `tests/fixtures`, `target/deploy` and the current directory.
    ///
    /// # Panics
    ///
    /// Panics if `processor` is `Some` (host processors are not supported) or if
    /// the artifact cannot be found or read.
    pub fn add_program(&mut self, name: &str, id: Pubkey, processor: Option<()>) {
        assert!(
            processor.is_none(),
            "host processors are unsupported; supply an SBF artifact"
        );
        let filename = format!("{name}.so");
        let search_paths = [
            std::env::var_os("SBF_OUT_DIR").map(PathBuf::from),
            std::env::var_os("BPF_OUT_DIR").map(PathBuf::from),
            Some(PathBuf::from("tests/fixtures")),
            Some(PathBuf::from("target/deploy")),
            Some(PathBuf::from(".")),
        ];
        let searched: Vec<_> = search_paths
            .iter()
            .filter_map(|p| p.as_ref().map(|pb| pb.join(&filename)))
            .collect();
        let path = searched
            .iter()
            .find(|p| p.is_file())
            .cloned()
            .unwrap_or_else(|| {
                panic!("missing SBF artifact {filename}; searched {searched:?}");
            });
        self.programs
            .push((id, std::fs::read(path).expect("read SBF artifact")));
    }

    /// Adds an account to the initial state of the runtime.
    ///
    /// Accounts are applied after the built-in programs and sysvars, so they can
    /// be used to override them.
    pub fn add_account(&mut self, key: Pubkey, account: Account) {
        self.accounts.push((key, account));
    }

    /// Sets the default compute unit limit for transactions that do not include
    /// a `SetComputeUnitLimit` instruction. The value is capped at `1_400_000`.
    pub fn set_compute_max_units(&mut self, units: u64) {
        self.compute_max_units = Some(units);
    }

    /// Starts the runtime and returns a client, a funded payer and the latest
    /// blockhash.
    pub async fn start(self) -> (BanksClient, Keypair, Hash) {
        let context = self.start_with_context().await;
        (context.banks_client, context.payer, context.last_blockhash)
    }

    /// Starts the runtime on a dedicated worker thread and returns a
    /// [`ProgramTestContext`] for interacting with it.
    ///
    /// The returned payer is funded with one million SOL.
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
    /// Returns the genesis configuration used to initialize the runtime.
    #[must_use]
    pub fn genesis_config(&self) -> &GenesisConfig {
        &self.genesis_config
    }

    /// Stores `account` at `key`, replacing any existing account.
    ///
    /// Writing to a sysvar address also updates the sysvar used by the runtime.
    pub fn set_account(&mut self, key: &Pubkey, account: &AccountSharedData) {
        let (key, account) = (*key, Account::from(account.clone()));
        self.banks_client
            .call_sync(move |r| r.set_account(key, account));
    }

    /// Overwrites the sysvar of type `T` with `sysvar`.
    ///
    /// The sysvar account is made rent-exempt for its new size.
    pub fn set_sysvar<T: SysvarId + Serialize>(&self, sysvar: &T) {
        let data = bincode::serialize(sysvar).expect("serialize sysvar");
        self.banks_client
            .call_sync(move |r| rewards::store_sysvar_data(r, T::id(), data));
    }

    /// Manually increments vote credits for the current epoch in the vote
    /// account at `vote_account_address` to simulate validator voting activity.
    ///
    /// The account is stored back as a `VoteStateV4`.
    ///
    /// # Panics
    ///
    /// Panics if the vote account does not exist or cannot be deserialized.
    pub fn increment_vote_account_credits(
        &mut self,
        vote_account_address: &Pubkey,
        number_of_credits: u64,
    ) {
        let key = *vote_account_address;
        self.banks_client
            .call_sync(move |r| r.increment_vote_account_credits(&key, number_of_credits));
    }

    /// Advances the runtime to `slot`, updating the clock and stake history
    /// sysvars and refreshing `last_blockhash`.
    ///
    /// Crossing an epoch boundary calculates inflation rewards for the parent
    /// epoch, paying vote commissions and activating the `EpochRewards`
    /// sysvar. Stake rewards are distributed in the following block: warping
    /// to the first slot of an epoch leaves them pending, while warping to any
    /// later slot (or warping again) distributes them.
    ///
    /// Returns [`ProgramTestError::InvalidWarpSlot`] if `slot` is not greater
    /// than the current slot.
    pub fn warp_to_slot(&mut self, slot: u64) -> Result<(), ProgramTestError> {
        self.last_blockhash = self.banks_client.call_sync(move |r| r.warp(slot))?;
        Ok(())
    }

    /// Advances the runtime to the first slot of `epoch`.
    ///
    /// See [`ProgramTestContext::warp_to_slot`].
    pub fn warp_to_epoch(&mut self, epoch: u64) -> Result<(), ProgramTestError> {
        self.warp_to_slot(
            self.genesis_config
                .epoch_schedule
                .get_first_slot_in_epoch(epoch),
        )
    }

    /// Advances one slot and forces the end of any pending epoch reward
    /// distribution, refreshing `last_blockhash`.
    pub fn warp_forward_force_reward_interval_end(&mut self) -> Result<(), ProgramTestError> {
        self.last_blockhash = self
            .banks_client
            .call_sync(Runtime::force_reward_interval_end)?;
        Ok(())
    }

    /// Fetches a blockhash different from `last_blockhash`, stores it in
    /// `last_blockhash` and returns it.
    pub async fn get_new_latest_blockhash(&mut self) -> io::Result<Hash> {
        self.last_blockhash = self
            .banks_client
            .get_new_latest_blockhash(&self.last_blockhash)
            .await?;
        Ok(self.last_blockhash)
    }
}
