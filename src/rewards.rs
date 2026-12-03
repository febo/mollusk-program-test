//! Epoch inflation rewards.
//!
//! Modelled on Agave's tower (pre-Alpenglow) partitioned epoch rewards
//! (`solana-runtime` 4.3.2: `bank/partitioned_epoch_rewards` and
//! `inflation_rewards/{mod,points}.rs`), restricted to what a single-node test
//! runtime needs:
//!
//! * rewards for the parent epoch are calculated in the first block of a new
//!   epoch; vote commissions are paid immediately and the `EpochRewards` sysvar
//!   becomes active;
//! * stake rewards are distributed in a single partition in the following
//!   block, after which the sysvar becomes inactive.

use {
    crate::runtime::Runtime,
    serde::Serialize,
    solana_account::Account,
    solana_clock::Epoch,
    solana_epoch_rewards::EpochRewards,
    solana_inflation::Inflation,
    solana_pubkey::Pubkey,
    solana_sdk_ids::{stake, system_program, sysvar, vote},
    solana_stake_interface::{
        stake_history::StakeHistory,
        state::{Stake, StakeStateV2},
    },
    solana_vote_interface::state::{VoteStateV4, VoteStateVersions},
    std::{cmp::Ordering, collections::BTreeMap},
};

/// Maximum number of epoch credits entries kept by the vote program.
const MAX_EPOCH_CREDITS_HISTORY: usize = 64;

/// Basis points representing a 100% commission.
const MAX_BPS: u16 = 10_000;

/// Rewards calculated at an epoch boundary and waiting to be distributed.
pub(crate) struct PendingRewards {
    distribution_starting_block_height: u64,
    payments: Vec<StakePayment>,
}

/// Reward owed to a single stake account.
struct StakePayment {
    stake_key: Pubkey,
    lamports: u64,
    credits_observed: u64,
}

/// Points earned by a stake delegation during the rewarded epoch.
struct StakePoints {
    points: u128,
    new_credits_observed: u64,
    force_credits_update: bool,
}

/// Parameters used to derive the epoch inflation budget.
#[derive(Clone)]
pub(crate) struct InflationConfig {
    pub inflation: Inflation,
    pub slots_per_year: f64,
}

impl InflationConfig {
    /// Returns the validator inflation rewards for `rewarded_epoch`, paid out
    /// in `current_epoch`, given the total `capitalization`.
    ///
    /// Mirrors `Bank::calculate_epoch_inflation_rewards`, with inflation active
    /// from genesis (all features are enabled at slot 0).
    fn epoch_rewards(
        &self,
        runtime: &Runtime,
        capitalization: u64,
        rewarded_epoch: Epoch,
        current_epoch: Epoch,
    ) -> u64 {
        if self.slots_per_year <= 0.0 {
            return 0;
        }
        let schedule = &runtime.vm.sysvars().epoch_schedule;
        let slot_in_year =
            schedule.get_first_slot_in_epoch(current_epoch) as f64 / self.slots_per_year;
        let validator_rate = self.inflation.validator(slot_in_year);
        let epoch_duration_in_years =
            schedule.get_slots_in_epoch(rewarded_epoch) as f64 / self.slots_per_year;
        (validator_rate * capitalization as f64 * epoch_duration_in_years) as u64
    }
}

/// Adds `credits` to the current epoch of the vote account at `vote_key`,
/// storing the account back as a `VoteStateV4`.
///
/// Mirrors `ProgramTestContext::increment_vote_account_credits` from
/// `solana-program-test`.
///
/// # Panics
///
/// Panics if the vote account does not exist or cannot be deserialized.
pub(crate) fn increment_vote_account_credits(
    runtime: &mut Runtime,
    vote_key: &Pubkey,
    credits: u64,
) {
    let mut account = runtime
        .accounts
        .get(vote_key)
        .cloned()
        .unwrap_or_else(|| panic!("vote account {vote_key} not found"));
    let mut state = VoteStateV4::deserialize(&account.data, vote_key)
        .unwrap_or_else(|e| panic!("invalid vote account {vote_key}: {e}"));
    if credits > 0 {
        let epoch = runtime.vm.sysvars().clock.epoch;
        let epoch_credits = &mut state.epoch_credits;
        match epoch_credits.last().copied() {
            // never seen a credit
            None => epoch_credits.push((epoch, 0, 0)),
            Some((last_epoch, credits, prev_credits)) if last_epoch != epoch => {
                if credits != prev_credits {
                    // credits were earned in the previous epoch
                    epoch_credits.push((epoch, credits, credits));
                } else {
                    // just move the current epoch
                    epoch_credits.last_mut().unwrap().0 = epoch;
                }
                if epoch_credits.len() > MAX_EPOCH_CREDITS_HISTORY {
                    epoch_credits.remove(0);
                }
            }
            Some(_) => {}
        }
        let last = epoch_credits.last_mut().unwrap();
        last.1 = last.1.saturating_add(credits);
    }
    write_state(&mut account, &VoteStateVersions::new_v4(state));
    runtime.set_account(*vote_key, account);
}

/// Calculates the rewards for `rewarded_epoch` in the block at `block_height`.
///
/// Vote commissions are paid immediately, the `EpochRewards` sysvar is
/// activated and the stake rewards are returned so they can be distributed in
/// the next block.
pub(crate) fn begin_epoch_rewards(
    runtime: &mut Runtime,
    config: &InflationConfig,
    rewarded_epoch: Epoch,
    block_height: u64,
) -> PendingRewards {
    let current_epoch = runtime.vm.sysvars().clock.epoch;
    let capitalization = runtime
        .accounts
        .values()
        .fold(0u64, |total, a| total.saturating_add(a.lamports));
    let budget = config.epoch_rewards(runtime, capitalization, rewarded_epoch, current_epoch);
    let history: StakeHistory = runtime
        .accounts
        .get(&sysvar::stake_history::id())
        .and_then(|a| bincode::deserialize(&a.data).ok())
        .unwrap_or_default();

    // Collect every delegation to a valid vote account. Sorting keeps the
    // results independent of the account map iteration order.
    let mut stake_keys: Vec<_> = runtime
        .accounts
        .iter()
        .filter(|(_, a)| a.owner == stake::id() && a.lamports > 0)
        .map(|(key, _)| *key)
        .collect();
    stake_keys.sort_unstable();
    let mut candidates = Vec::new();
    let mut total_points = 0u128;
    for key in stake_keys {
        let Ok(StakeStateV2::Stake(_, stake, _)) =
            bincode::deserialize(&runtime.accounts[&key].data)
        else {
            continue;
        };
        let voter = stake.delegation.voter_pubkey;
        let Some(vote_account) = runtime
            .accounts
            .get(&voter)
            .filter(|a| a.owner == vote::id() && a.lamports > 0)
        else {
            continue;
        };
        let Ok(vote_state) = VoteStateV4::deserialize(&vote_account.data, &voter) else {
            continue;
        };
        let points = calculate_stake_points_and_credits(&stake, &vote_state, &history);
        total_points = total_points.saturating_add(points.points);
        candidates.push((key, stake, vote_state, points));
    }

    let mut payments = Vec::new();
    let mut commissions: BTreeMap<Pubkey, (u64, bool)> = BTreeMap::new();
    for (stake_key, stake, vote_state, points) in candidates {
        let StakePoints {
            points,
            new_credits_observed,
            mut force_credits_update,
        } = points;
        // Drive credits_observed forward when rewards are disabled or this is
        // the stake's activation epoch.
        if budget == 0 || stake.delegation.activation_epoch == rewarded_epoch {
            force_credits_update = true;
        }
        if force_credits_update {
            payments.push(StakePayment {
                stake_key,
                lamports: 0,
                credits_observed: new_credits_observed,
            });
            continue;
        }
        if points == 0 || total_points == 0 {
            continue;
        }
        let rewards = u64::try_from(
            points
                .checked_mul(u128::from(budget))
                .expect("rewards intermediate calculation should fit within u128")
                / total_points,
        )
        .expect("rewards should fit within u64");
        // Don't bother trying to split if fractional lamports got truncated.
        if rewards == 0 {
            continue;
        }
        let (voter_rewards, staker_rewards, is_split) =
            commission_split(vote_state.inflation_rewards_commission_bps, rewards);
        // Don't collect if a whole lamport is lost on either side; credits
        // observed are not moved forward either.
        if is_split && (voter_rewards == 0 || staker_rewards == 0) {
            continue;
        }
        payments.push(StakePayment {
            stake_key,
            lamports: staker_rewards,
            credits_observed: new_credits_observed,
        });
        let collector = vote_state.inflation_rewards_collector;
        let voter = stake.delegation.voter_pubkey;
        let entry = commissions
            .entry(collector)
            .or_insert((0, collector == voter));
        entry.0 = entry.0.saturating_add(voter_rewards);
    }

    // Pay vote commissions at calculation time.
    let mut distributed_rewards = 0u64;
    for (collector, (lamports, is_vote_account)) in commissions {
        if lamports == 0 {
            continue;
        }
        let mut account = runtime
            .accounts
            .get(&collector)
            .cloned()
            .unwrap_or_default();
        let Some(post_lamports) = account.lamports.checked_add(lamports) else {
            continue;
        };
        // External collectors must be rent-exempt system accounts; anything
        // else is burned.
        if !is_vote_account
            && (account.owner != system_program::id()
                || !runtime
                    .vm
                    .sysvars()
                    .rent
                    .is_exempt(post_lamports, account.data.len()))
        {
            continue;
        }
        account.lamports = post_lamports;
        runtime.set_account(collector, account);
        distributed_rewards = distributed_rewards.saturating_add(lamports);
    }

    let distribution_starting_block_height = block_height.saturating_add(1);
    let parent_blockhash = runtime.latest_hash();
    store_sysvar(
        runtime,
        &EpochRewards {
            distribution_starting_block_height,
            num_partitions: 1,
            parent_blockhash,
            total_points,
            total_rewards: budget,
            distributed_rewards,
            active: true,
        },
    );
    PendingRewards {
        distribution_starting_block_height,
        payments,
    }
}

impl PendingRewards {
    /// Returns `true` if the rewards are due to be distributed in the block at
    /// `block_height`.
    pub(crate) fn is_due(&self, block_height: u64) -> bool {
        block_height >= self.distribution_starting_block_height
    }

    /// Credits the stake rewards and deactivates the `EpochRewards` sysvar.
    ///
    /// Accounts that are no longer delegated stake accounts are skipped.
    pub(crate) fn distribute(self, runtime: &mut Runtime) {
        let mut distributed = 0u64;
        for payment in self.payments {
            let Some(mut account) = runtime.accounts.get(&payment.stake_key).cloned() else {
                continue;
            };
            let Ok(StakeStateV2::Stake(meta, mut stake, flags)) =
                bincode::deserialize::<StakeStateV2>(&account.data)
            else {
                continue;
            };
            let Some(lamports) = account.lamports.checked_add(payment.lamports) else {
                continue;
            };
            stake.delegation.stake = stake.delegation.stake.saturating_add(payment.lamports);
            stake.credits_observed = payment.credits_observed;
            account.lamports = lamports;
            write_state(&mut account, &StakeStateV2::Stake(meta, stake, flags));
            runtime.set_account(payment.stake_key, account);
            distributed = distributed.saturating_add(payment.lamports);
        }
        let mut sysvar = runtime.vm.sysvars().epoch_rewards.clone();
        sysvar.distributed_rewards = sysvar.distributed_rewards.saturating_add(distributed);
        sysvar.active = false;
        store_sysvar(runtime, &sysvar);
    }
}

/// Returns the points earned by `stake` and the new credits observed.
///
/// Mirrors `calculate_stake_points_and_credits` for tower epochs.
#[allow(deprecated)]
fn calculate_stake_points_and_credits(
    stake: &Stake,
    vote_state: &VoteStateV4,
    history: &StakeHistory,
) -> StakePoints {
    let credits_in_stake = stake.credits_observed;
    let credits_in_vote = vote_state.credits();
    match credits_in_vote.cmp(&credits_in_stake) {
        // The vote account was rewound: reset credits observed.
        Ordering::Less => {
            return StakePoints {
                points: 0,
                new_credits_observed: credits_in_vote,
                force_credits_update: true,
            }
        }
        // No new credits since last observed (delinquent).
        Ordering::Equal => {
            return StakePoints {
                points: 0,
                new_credits_observed: credits_in_stake,
                force_credits_update: false,
            }
        }
        Ordering::Greater => {}
    }
    let mut points = 0u128;
    let mut new_credits_observed = credits_in_stake;
    for &(epoch, final_epoch_credits, initial_epoch_credits) in &vote_state.epoch_credits {
        let earned_credits = if credits_in_stake < initial_epoch_credits {
            // the staker observed the entire epoch
            final_epoch_credits.saturating_sub(initial_epoch_credits)
        } else if credits_in_stake < final_epoch_credits {
            // the staker registered sometime during the epoch, partial credit
            final_epoch_credits.saturating_sub(new_credits_observed)
        } else {
            // the staker has already observed or been redeemed this epoch
            0
        };
        new_credits_observed = new_credits_observed.max(final_epoch_credits);
        let stake_amount = stake.delegation.stake(epoch, history, Some(0));
        points = points.saturating_add(u128::from(stake_amount) * u128::from(earned_credits));
    }
    StakePoints {
        points,
        new_credits_observed,
        force_credits_update: false,
    }
}

/// Returns the commission split as `(voter, staker, was_split)`.
///
/// Mirrors the tower `commission_split`, intentionally discarding fractional
/// lamports on both sides.
fn commission_split(commission_bps: u16, on: u64) -> (u64, u64, bool) {
    match commission_bps.min(MAX_BPS) {
        0 => (0, on, false),
        MAX_BPS => (on, 0, false),
        split => {
            let on = u128::from(on);
            let mine = on * u128::from(split) / u128::from(MAX_BPS);
            let theirs = on * u128::from(MAX_BPS - split) / u128::from(MAX_BPS);
            (mine as u64, theirs as u64, true)
        }
    }
}

/// Serializes `state` into the existing account data.
///
/// # Panics
///
/// Panics if the serialized state does not fit in the account data.
fn write_state<T: Serialize>(account: &mut Account, state: &T) {
    bincode::serialize_into(&mut account.data[..], state)
        .expect("account data too small for state");
}

/// Stores `sysvar` in its account, keeping the runtime sysvar cache in sync.
pub(crate) fn store_sysvar<T: solana_sysvar_id::SysvarId + Serialize>(
    runtime: &mut Runtime,
    sysvar: &T,
) {
    store_sysvar_data(
        runtime,
        T::id(),
        bincode::serialize(sysvar).expect("serialize sysvar"),
    );
}

/// Stores the serialized sysvar `data` at `key`, making the account
/// rent-exempt and keeping the runtime sysvar cache in sync.
pub(crate) fn store_sysvar_data(runtime: &mut Runtime, key: Pubkey, data: Vec<u8>) {
    let mut account = runtime.accounts.get(&key).cloned().unwrap_or_default();
    account.data = data;
    account.owner = solana_sdk_ids::sysvar::id();
    account.lamports = runtime.vm.sysvars().rent.minimum_balance(account.data.len());
    runtime.set_account(key, account);
}
