use {
    crate::{
        rewards::{self, InflationConfig, PendingRewards},
        BanksTransactionResultWithSimulation, ProgramTest, ProgramTestError,
        TransactionSimulationDetails,
    },
    mollusk_svm::Mollusk,
    solana_account::Account,
    solana_clock::Clock,
    solana_compute_budget::compute_budget::ComputeBudget,
    solana_genesis_config::GenesisConfig,
    solana_hash::Hash,
    solana_instruction::{AccountMeta, Instruction},
    solana_loader_v3_interface::state::UpgradeableLoaderState,
    solana_pubkey::Pubkey,
    solana_sanitize::Sanitize,
    solana_sdk_ids::{bpf_loader_upgradeable, compute_budget, sysvar},
    solana_signature::Signature,
    solana_signer::Signer,
    solana_stake_history,
    solana_stake_interface::{
        stake_flags::StakeFlags,
        stake_history::{StakeHistory, StakeHistoryEntry},
        state::{Delegation, Meta, Stake, StakeStateV2},
    },
    solana_svm_log_collector::LogCollector,
    solana_sysvar_id::SysvarId,
    solana_transaction::Transaction,
    solana_transaction_error::TransactionError,
    std::collections::{HashMap, VecDeque},
};

const SET_COMPUTE_UNIT_LIMIT_IX: u8 = 2;

pub(crate) struct Runtime {
    pub vm: Mollusk,
    pub accounts: HashMap<Pubkey, Account>,
    hashes: VecDeque<Hash>,
    statuses: HashMap<Signature, (Hash, Result<(), TransactionError>)>,
    slot_nanos: u128,
    time_anchor: (u64, i64),
    compute_max_units: Option<u64>,
    /// Number of blocks produced so far; each warp produces one or two blocks.
    block_height: u64,
    inflation: InflationConfig,
    pending_rewards: Option<PendingRewards>,
}
impl Runtime {
    /// Builds the runtime state from a [`ProgramTest`] configuration.
    ///
    /// Initializes the sysvars from `genesis`, loads the SPL and core BPF
    /// programs, deploys the test programs under the upgradeable loader, adds a
    /// fully active bootstrap stake account, funds `payer` and finally applies
    /// the test's accounts on top.
    pub fn new(test: ProgramTest, payer: Pubkey, genesis: GenesisConfig) -> Self {
        let inflation = InflationConfig {
            inflation: genesis.inflation,
            slots_per_year: genesis.slots_per_year(),
        };
        let mut vm = Mollusk::default();
        // Return transaction rent errors below instead of panicking in Mollusk.
        vm.config.rent_exempt_checks = false;
        vm.sysvars_mut().epoch_schedule = genesis.epoch_schedule;
        vm.sysvars_mut().clock = Clock {
            unix_timestamp: genesis.creation_time,
            epoch_start_timestamp: genesis.creation_time,
            ..Clock::default()
        };
        vm.sysvars_mut().rent = genesis.rent;
        // Initialize with a default stake history (empty)
        {
            let default_history: Vec<u8> = bincode::serialize(&StakeHistory::default()).unwrap();
            let parsed: solana_stake_history::StakeHistory = bincode::deserialize(&default_history).unwrap();
            vm.sysvars_mut().stake_history = parsed;
        }
        let mut accounts: HashMap<Pubkey, Account> =
            solana_program_binaries::spl_programs(&vm.sysvars().rent)
                .into_iter()
                .chain(solana_program_binaries::core_bpf_programs(
                    &vm.sysvars().rent,
                    |_| true,
                ))
                .map(|(key, a)| (key, a.into()))
                .collect();
        for (key, a) in &accounts {
            if !a.executable {
                continue;
            }
            let elf = if a.owner == bpf_loader_upgradeable::id() {
                let UpgradeableLoaderState::Program {
                    programdata_address,
                } = bincode::deserialize(&a.data).expect("program state")
                else {
                    continue;
                };
                &accounts[&programdata_address].data
                    [UpgradeableLoaderState::size_of_programdata_metadata()..]
            } else {
                &a.data
            };
            vm.add_program_with_loader_and_elf(key, &a.owner, elf);
        }
        for (id, elf) in test.programs {
            vm.add_program_with_loader_and_elf(&id, &bpf_loader_upgradeable::id(), &elf);
            accounts.extend(
                solana_program_binaries::bpf_loader_upgradeable_program_accounts(
                    &id,
                    &elf,
                    &payer,
                    &vm.sysvars().rent,
                ),
            );
        }
        // ProgramTest genesis includes one million SOL of fully active bootstrap
        // stake. It supplies the cluster capacity needed for warmup/cooldown.
        let bootstrap = StakeStateV2::Stake(
            Meta::default(),
            Stake {
                delegation: Delegation {
                    stake: 1_000_000_000_000_000,
                    activation_epoch: u64::MAX,
                    deactivation_epoch: u64::MAX,
                    ..Delegation::default()
                },
                credits_observed: 0,
            },
            StakeFlags::default(),
        );
        accounts.insert(
            solana_keypair::Keypair::new().pubkey(),
            Account {
                lamports: 1_000_000_000_000_000,
                data: bincode::serialize(&bootstrap).unwrap(),
                owner: solana_sdk_ids::stake::id(),
                ..Account::default()
            },
        );
        accounts.insert(
            payer,
            Account {
                lamports: 1_000_000_000_000_000,
                ..Account::default()
            },
        );
        let mut me = Self {
            vm,
            accounts,
            hashes: VecDeque::new(),
            statuses: HashMap::new(),
            slot_nanos: genesis
                .poh_config
                .target_tick_duration
                .as_nanos()
                .saturating_mul(u128::from(genesis.ticks_per_slot)),
            time_anchor: (0, genesis.creation_time),
            compute_max_units: test.compute_max_units,
            block_height: 0,
            inflation,
            pending_rewards: None,
        };
        me.sync_sysvars();
        for (key, account) in test.accounts {
            me.set_account(key, account);
        }
        me.refresh_hash();
        me
    }

    /// Returns the most recently produced blockhash.
    pub fn latest_hash(&self) -> Hash {
        *self.hashes.back().unwrap()
    }

    /// Produces a new random blockhash and makes it the latest one.
    ///
    /// Only the 151 most recent blockhashes are kept; cached transaction
    /// statuses referencing an evicted blockhash are dropped.
    pub fn refresh_hash(&mut self) -> Hash {
        let hash = Hash::new_from_array(
            solana_keypair::Keypair::new().to_bytes()[..32]
                .try_into()
                .unwrap(),
        );
        self.hashes.push_back(hash);
        if self.hashes.len() > 151 {
            self.hashes.pop_front();
        }
        self.statuses
            .retain(|_, (hash, _)| self.hashes.contains(hash));
        hash
    }

    /// Writes the current Mollusk sysvar values into their accounts.
    fn sync_sysvars(&mut self) {
        self.accounts
            .extend(self.vm.sysvars().get_all_keyed_sysvar_accounts());
    }

    /// Stores `account` at `key`.
    ///
    /// When `key` is a sysvar address, the account data is also deserialized
    /// into the corresponding Mollusk sysvar. Setting the clock re-anchors the
    /// slot/timestamp reference used to derive timestamps when warping.
    ///
    /// # Panics
    ///
    /// Panics if `key` is a sysvar address and the data cannot be deserialized.
    pub fn set_account(&mut self, key: Pubkey, account: Account) {
        macro_rules! update {
            ($id:expr, $field:ident) => {
                if key == $id {
                    self.vm.sysvars_mut().$field =
                        bincode::deserialize(&account.data).expect("invalid sysvar account");
                }
            };
        }
        update!(sysvar::rent::id(), rent);
        update!(sysvar::clock::id(), clock);
        update!(sysvar::epoch_schedule::id(), epoch_schedule);
        update!(sysvar::epoch_rewards::id(), epoch_rewards);
        update!(sysvar::stake_history::id(), stake_history);
        update!(sysvar::slot_hashes::id(), slot_hashes);
        update!(sysvar::last_restart_slot::id(), last_restart_slot);
        update!(sysvar::recent_blockhashes::id(), recent_blockhashes);
        if key == Clock::id() {
            self.time_anchor = (
                self.vm.sysvars().clock.slot,
                self.vm.sysvars().clock.unix_timestamp,
            );
        }
        self.accounts.insert(key, account);
    }

    /// Computes the unix timestamp for `slot` by extrapolating from the time
    /// anchor using the genesis slot duration.
    ///
    /// Returns [`ProgramTestError::WarpOverflow`] on arithmetic overflow.
    fn timestamp(&self, slot: u64) -> Result<i64, ProgramTestError> {
        let delta = i128::from(slot).saturating_sub(i128::from(self.time_anchor.0));
        let nanos = delta
            .checked_mul(
                i128::try_from(self.slot_nanos).map_err(|_| ProgramTestError::WarpOverflow)?,
            )
            .ok_or(ProgramTestError::WarpOverflow)?;
        i64::try_from(
            i128::from(self.time_anchor.1).saturating_add(nanos.div_euclid(1_000_000_000)),
        )
        .map_err(|_| ProgramTestError::WarpOverflow)
    }

    /// Advances the runtime to `slot` and returns a fresh blockhash.
    ///
    /// Like `solana-program-test`, a warp produces a block at `slot - 1` (unless
    /// it is the current slot) followed by a block at `slot`. On every block,
    /// pending epoch rewards are distributed once due, and crossing an epoch
    /// boundary calculates the rewards for the parent epoch. As a result,
    /// warping to the first slot of an epoch leaves the rewards pending (the
    /// `EpochRewards` sysvar is active), while warping to any later slot of
    /// the epoch also distributes them.
    ///
    /// Returns [`ProgramTestError::InvalidWarpSlot`] if `slot` is not greater
    /// than the current slot.
    pub fn warp(&mut self, slot: u64) -> Result<Hash, ProgramTestError> {
        let current = self.vm.sysvars().clock.slot;
        if slot <= current {
            return Err(ProgramTestError::InvalidWarpSlot);
        }
        // Validate the target before mutating any state.
        self.timestamp(slot)?;
        let pre_warp_slot = slot - 1;
        if pre_warp_slot > current {
            self.new_block(pre_warp_slot)?;
        }
        self.new_block(slot)?;
        Ok(self.refresh_hash())
    }

    /// Advances one slot and completes any pending reward distribution,
    /// returning a fresh blockhash.
    pub fn force_reward_interval_end(&mut self) -> Result<Hash, ProgramTestError> {
        let slot = self
            .vm
            .sysvars()
            .clock
            .slot
            .checked_add(1)
            .ok_or(ProgramTestError::WarpOverflow)?;
        self.new_block(slot)?;
        Ok(self.refresh_hash())
    }

    /// Adds `credits` to the current epoch of the vote account at `vote`.
    pub fn increment_vote_account_credits(&mut self, vote: &Pubkey, credits: u64) {
        rewards::increment_vote_account_credits(self, vote, credits);
    }

    /// Produces a new block at `slot`.
    ///
    /// Distributes pending rewards that are due, advances the clock and stake
    /// history and, when an epoch boundary is crossed, calculates the rewards
    /// for the parent epoch.
    fn new_block(&mut self, slot: u64) -> Result<(), ProgramTestError> {
        let parent_epoch = self.vm.sysvars().clock.epoch;
        self.block_height = self.block_height.saturating_add(1);
        if self
            .pending_rewards
            .as_ref()
            .is_some_and(|p| p.is_due(self.block_height))
        {
            self.pending_rewards.take().unwrap().distribute(self);
        }
        self.advance_clock(slot)?;
        if self.vm.sysvars().clock.epoch > parent_epoch {
            let config = self.inflation.clone();
            let pending =
                rewards::begin_epoch_rewards(self, &config, parent_epoch, self.block_height);
            self.pending_rewards = Some(pending);
        }
        Ok(())
    }

    /// Updates the clock (slot, epoch and timestamps) for `slot` and appends a
    /// stake history entry for every epoch crossed, computed from the stake
    /// delegations currently stored in the accounts.
    fn advance_clock(&mut self, slot: u64) -> Result<(), ProgramTestError> {
        let old = self.vm.sysvars().clock.clone();
        let schedule = self.vm.sysvars().epoch_schedule.clone();
        let epoch = schedule.get_epoch(slot);
        let timestamp = self.timestamp(slot)?;
        let epoch_start = if epoch == old.epoch {
            old.epoch_start_timestamp
        } else {
            self.timestamp(schedule.get_first_slot_in_epoch(epoch))?
        };
        let mut history: StakeHistory =
            bincode::deserialize(&bincode::serialize(&self.vm.sysvars().stake_history).unwrap())
                .unwrap();
        let delegations: Vec<_> = self
            .accounts
            .values()
            .filter(|a| a.owner == solana_sdk_ids::stake::id())
            .filter_map(|a| {
                bincode::deserialize::<StakeStateV2>(&a.data)
                    .ok()?
                    .delegation()
            })
            .collect();
        let mut previous_epoch = old.epoch;
        while previous_epoch < epoch {
            let mut entry = StakeHistoryEntry::default();
            for delegation in &delegations {
                let status =
                    delegation.stake_activating_and_deactivating(previous_epoch, &history, Some(0));
                entry.effective = entry.effective.saturating_add(status.effective);
                entry.activating = entry.activating.saturating_add(status.activating);
                entry.deactivating = entry.deactivating.saturating_add(status.deactivating);
            }
            let stable = entry.activating == 0 && entry.deactivating == 0;
            if history.get(previous_epoch).is_none() {
                history.add(previous_epoch, entry);
            }
            previous_epoch = previous_epoch.saturating_add(1);
            // Once all delegations are stable, skip identical entries which would
            // be evicted from the 512-entry history. Never skip a scheduled change.
            if stable && previous_epoch < epoch.saturating_sub(512) {
                let next_change = delegations
                    .iter()
                    .flat_map(|d| [d.activation_epoch, d.deactivation_epoch])
                    .filter(|e| *e >= previous_epoch && *e != u64::MAX)
                    .min()
                    .unwrap_or(epoch);
                previous_epoch = next_change.min(epoch.saturating_sub(512));
            }
        }
        self.vm.sysvars_mut().stake_history =
            bincode::deserialize(&bincode::serialize(&history).unwrap()).unwrap();
        self.vm.warp_to_slot(slot);
        self.vm.sysvars_mut().clock.unix_timestamp = timestamp;
        self.vm.sysvars_mut().clock.epoch_start_timestamp = epoch_start;
        self.sync_sysvars();
        Ok(())
    }

    /// Creates a synthetic program account for a cached program not explicitly loaded.
    fn synthetic_program_account(key: Pubkey) -> (Pubkey, Account) {
        (
            key,
            Account {
                lamports: 1,
                owner: solana_sdk_ids::native_loader::id(),
                executable: true,
                ..Account::default()
            },
        )
    }

    /// Creates an early error response for transaction execution.
    fn error_result(err: TransactionError) -> BanksTransactionResultWithSimulation {
        BanksTransactionResultWithSimulation {
            result: Some(Err(err)),
            simulation_details: None,
        }
    }

    /// Executes `tx` against the current account state.
    ///
    /// Performs the checks done by the bank before execution (sanitization,
    /// signature verification, recent blockhash, duplicate signature, compute
    /// budget, fee payer and loaded account data size), runs the instructions
    /// and enforces rent-state transitions on writable accounts.
    ///
    /// When `simulate` is `false`, successful results are committed, the fee is
    /// charged even on failure and the transaction status is cached by
    /// signature. When `simulate` is `true`, signatures are not verified and no
    /// state is modified.
    pub fn execute(
        &mut self,
        tx: &Transaction,
        simulate: bool,
    ) -> BanksTransactionResultWithSimulation {
        if tx.sanitize().is_err() {
            return Self::error_result(TransactionError::SanitizeFailure);
        }
        if !simulate && tx.verify().is_err() {
            return Self::error_result(TransactionError::SignatureFailure);
        }
        if !self.hashes.contains(&tx.message.recent_blockhash) {
            return Self::error_result(TransactionError::BlockhashNotFound);
        }
        if !simulate {
            if let Some((_, result)) = self.statuses.get(&tx.signatures[0]) {
                return BanksTransactionResultWithSimulation {
                    result: Some(result.clone()),
                    simulation_details: None,
                };
            }
        }
        let message = &tx.message;
        let Some(payer) = message.account_keys.first().copied() else {
            return Self::error_result(TransactionError::AccountNotFound);
        };
        let mut instructions = Vec::new();
        for compiled in &message.instructions {
            let Some(program_id) = message.account_keys.get(compiled.program_id_index as usize)
            else {
                return Self::error_result(TransactionError::SanitizeFailure);
            };
            if self.vm.program_cache.load_program(program_id).is_none() {
                return Self::error_result(TransactionError::InvalidProgramForExecution);
            }
            let mut metas = Vec::new();
            for index in &compiled.accounts {
                let index = *index as usize;
                let Some(key) = message.account_keys.get(index) else {
                    return Self::error_result(TransactionError::SanitizeFailure);
                };
                metas.push(AccountMeta {
                    pubkey: *key,
                    is_signer: message.is_signer(index),
                    is_writable: message.is_maybe_writable_with_reserved_addresses(index, None as Option<&std::collections::BTreeSet<solana_pubkey::Pubkey>>),
                });
            }
            instructions.push(Instruction {
                program_id: *program_id,
                accounts: metas,
                data: compiled.data.clone(),
            });
        }
        let mut limits = {
            // Convert instructions to SVMInstruction temporarily for processing
            match solana_compute_budget_instruction::instructions_processor::process_compute_budget_instructions(
                message
                    .account_keys
                    .iter()
                    .zip(message.instructions.iter())
                    .map(|(program_id, ix)| {
                        (
                            program_id,
                            solana_svm_transaction::instruction::SVMInstruction {
                                program_id_index: ix.program_id_index,
                                accounts: &ix.accounts,
                                data: &ix.data,
                            },
                        )
                    }),
                &agave_feature_set::FeatureSet::all_enabled(),
            ) {
                Ok(limits) => limits,
                Err(error) => return Self::error_result(error),
            }
        };
        if !instructions.iter().any(|ix| {
            ix.program_id == compute_budget::id()
                && ix.data.first() == Some(&SET_COMPUTE_UNIT_LIMIT_IX)
        }) {
            if let Some(units) = self.compute_max_units {
                limits.compute_unit_limit = units.min(1_400_000) as u32;
            }
        }
        let mut budget = ComputeBudget::new_with_defaults(true);
        budget.compute_unit_limit = u64::from(limits.compute_unit_limit);
        budget.heap_size = limits.updated_heap_bytes;
        self.vm.set_compute_budget(budget);
        let fee = (u64::from(message.header.num_required_signatures) * 5000)
            .saturating_add(limits.get_prioritization_fee());
        let Some(payer_account) = self.accounts.get(&payer) else {
            return Self::error_result(TransactionError::AccountNotFound);
        };
        if payer_account.owner != solana_sdk_ids::system_program::id()
            || !payer_account.data.is_empty()
        {
            return Self::error_result(TransactionError::InvalidAccountForFee);
        }
        if payer_account.lamports < fee {
            return Self::error_result(TransactionError::InsufficientFundsForFee);
        }
        let mut accounts = Vec::new();
        for key in &message.account_keys {
            // Let Mollusk synthesize instruction and builtin program accounts.
            if *key == solana_sdk_ids::sysvar::instructions::id() {
                continue;
            }
            if !self.accounts.contains_key(key) && self.vm.program_cache.load_program(key).is_some()
            {
                accounts.push(Self::synthetic_program_account(*key));
                continue;
            }
            let mut account = self.accounts.get(key).cloned().unwrap_or_default();
            if *key == payer {
                account.lamports = account.lamports.saturating_sub(fee);
            }
            accounts.push((*key, account));
        }
        // Load the program-data accounts of programs referenced by this message,
        // including CPI targets, without pulling in unrelated cached programs.
        let mut loaded_data = Vec::new();
        for (_, account) in &accounts {
            if account.executable && account.owner == bpf_loader_upgradeable::id() {
                if let Ok(UpgradeableLoaderState::Program {
                    programdata_address,
                }) = bincode::deserialize(&account.data)
                {
                    if !message.account_keys.contains(&programdata_address) {
                        if let Some(data) = self.accounts.get(&programdata_address) {
                            loaded_data.push((programdata_address, data.clone()));
                        }
                    }
                }
            }
        }
        accounts.extend(loaded_data);
        let loaded_accounts_data_size = accounts.iter().fold(0u64, |size, (_, account)| {
            size.saturating_add(account.data.len() as u64)
        });
        if loaded_accounts_data_size > u64::from(limits.loaded_accounts_bytes.get()) {
            return Self::error_result(TransactionError::MaxLoadedAccountsDataSizeExceeded);
        }
        let return_data = std::rc::Rc::new(std::cell::RefCell::new(None));
        self.vm.invocation_inspect_callback = Box::new(ReturnDataCapture(return_data.clone()));
        let logger = LogCollector::new_ref();
        self.vm.logger = Some(logger.clone());
        let result =
            self.vm
                .process_transaction_instructions(&instructions, &accounts, Some(&payer));
        self.vm.logger = None;
        let mut raw_result = result.raw_result;
        if raw_result.is_ok() {
            for (index, key) in message.account_keys.iter().enumerate() {
                if !message.is_maybe_writable_with_reserved_addresses(index, None as Option<&std::collections::BTreeSet<solana_pubkey::Pubkey>>)
                    || *key == solana_sdk_ids::incinerator::id()
                {
                    continue;
                }
                let Some((_, post)) = result.resulting_accounts.iter().find(|(k, _)| k == key)
                else {
                    continue;
                };
                if post.lamports == 0
                    || self
                        .vm
                        .sysvars()
                        .rent
                        .is_exempt(post.lamports, post.data.len())
                {
                    continue;
                }
                let allowed = self.accounts.get(key).is_some_and(|pre| {
                    pre.lamports > 0
                        && !self.vm.sysvars().rent.is_exempt(pre.lamports, pre.data.len())
                        && post.data.len() == pre.data.len()
                        && post.lamports <= pre.lamports
                });
                if !allowed {
                    raw_result = Err(TransactionError::InsufficientFundsForRent {
                        account_index: index as u8,
                    });
                    break;
                }
            }
        }
        if !simulate {
            if raw_result.is_ok() {
                for (key, account) in result.resulting_accounts {
                    if account.lamports == 0 {
                        self.accounts.remove(&key);
                    } else {
                        self.accounts.insert(key, account);
                    }
                }
            } else {
                let account = self.accounts.get_mut(&payer).unwrap();
                account.lamports = account.lamports.saturating_sub(fee);
            }
            self.statuses.insert(
                tx.signatures[0],
                (message.recent_blockhash, raw_result.clone()),
            );
        }
        if std::env::var_os("MOLLUSK_TEST_LOGS").is_some() {
            for line in logger.borrow().get_recorded_content() {
                eprintln!("{line}");
            }
        }
        let captured_return_data = return_data.borrow().clone();
        let logs = logger.borrow().get_recorded_content().to_vec();
        BanksTransactionResultWithSimulation {
            result: Some(raw_result),
            simulation_details: Some(TransactionSimulationDetails {
                logs,
                units_consumed: result.compute_units_consumed,
                loaded_accounts_data_size: loaded_accounts_data_size as u32,
                return_data: captured_return_data,
            }),
        }
    }
}

struct ReturnDataCapture(std::rc::Rc<std::cell::RefCell<Option<crate::TransactionReturnData>>>);
impl mollusk_svm::InvocationInspectCallback for ReturnDataCapture {
    /// No-op; return data is only captured after an invocation.
    fn before_invocation(
        &self,
        _: &Mollusk,
        _: &Pubkey,
        _: &[u8],
        _: &[solana_transaction_context::instruction_accounts::InstructionAccount],
        _: &mut solana_program_runtime::invoke_context::InvokeContext,
        _: bool,
    ) {
    }

    /// Records the transaction's return data after each instruction, or `None`
    /// if it is empty.
    fn after_invocation(
        &self,
        _: &Mollusk,
        context: &solana_program_runtime::invoke_context::InvokeContext,
        _: bool,
    ) {
        let (program_id, data) = context.transaction_context.get_return_data();
        *self.0.borrow_mut() = if data.is_empty() {
            None
        } else {
            Some(crate::TransactionReturnData {
                program_id: *program_id,
                data: data.to_vec(),
            })
        };
    }
}
