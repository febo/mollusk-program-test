//! Epoch inflation reward calculation and distribution on warps.

use {
    mollusk_program_test::{ProgramTest, ProgramTestContext},
    solana_account::Account,
    solana_clock::Clock,
    solana_epoch_rewards::EpochRewards,
    solana_pubkey::Pubkey,
    solana_stake_interface::{
        stake_flags::StakeFlags,
        state::{Delegation, Meta, Stake, StakeStateV2},
    },
    solana_vote_interface::state::{VoteInit, VoteStateV3, VoteStateV4, VoteStateVersions},
};

const STAKE: u64 = 1_000_000_000;
const STAKE_LAMPORTS: u64 = 1_002_282_880;
const VOTE_LAMPORTS: u64 = 100_000_000;

struct Fixture {
    context: ProgramTestContext,
    stake: Pubkey,
    vote: Pubkey,
}

/// A fully active stake delegated to a vote account with a 25% commission.
async fn fixture() -> Fixture {
    let vote = Pubkey::new_unique();
    let stake = Pubkey::new_unique();
    let vote_state = VoteStateVersions::new_v3(VoteStateV3::new(
        &VoteInit {
            node_pubkey: Pubkey::new_unique(),
            authorized_voter: Pubkey::new_unique(),
            authorized_withdrawer: Pubkey::new_unique(),
            commission: 25,
        },
        &Clock::default(),
    ));
    let mut data = bincode::serialize(&vote_state).unwrap();
    data.resize(VoteStateV3::size_of(), 0);
    let mut test = ProgramTest::default();
    test.add_account(
        vote,
        Account {
            lamports: VOTE_LAMPORTS,
            data,
            owner: solana_sdk_ids::vote::id(),
            ..Account::default()
        },
    );
    let stake_state = StakeStateV2::Stake(
        Meta::default(),
        Stake {
            delegation: Delegation {
                voter_pubkey: vote,
                stake: STAKE,
                activation_epoch: u64::MAX,
                deactivation_epoch: u64::MAX,
                ..Delegation::default()
            },
            credits_observed: 0,
        },
        StakeFlags::default(),
    );
    test.add_account(
        stake,
        Account {
            lamports: STAKE_LAMPORTS,
            data: bincode::serialize(&stake_state).unwrap(),
            owner: solana_sdk_ids::stake::id(),
            ..Account::default()
        },
    );
    Fixture {
        context: test.start_with_context().await,
        stake,
        vote,
    }
}

async fn stake_state(context: &ProgramTestContext, key: Pubkey) -> (u64, Stake) {
    let account = context
        .banks_client
        .get_account(key)
        .await
        .unwrap()
        .unwrap();
    let state: StakeStateV2 = bincode::deserialize(&account.data).unwrap();
    (account.lamports, state.stake().unwrap())
}

async fn balance(context: &ProgramTestContext, key: Pubkey) -> u64 {
    context.banks_client.get_balance(key).await.unwrap()
}

async fn epoch_rewards(context: &ProgramTestContext) -> EpochRewards {
    context.banks_client.get_sysvar().await.unwrap()
}

#[tokio::test]
async fn increment_vote_account_credits_matches_vote_program() {
    let Fixture {
        mut context, vote, ..
    } = fixture().await;
    context.increment_vote_account_credits(&vote, 0);
    context.increment_vote_account_credits(&vote, 100);
    context.increment_vote_account_credits(&vote, 20);
    context.warp_to_epoch(1).unwrap();
    // Credits were earned in epoch 0, so epoch 1 gets a new entry.
    context.increment_vote_account_credits(&vote, 5);
    context.warp_to_epoch(3).unwrap();
    // No credits were earned in epoch 2, but epoch 1 had credits.
    context.increment_vote_account_credits(&vote, 1);

    let account = context
        .banks_client
        .get_account(vote)
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(
        bincode::deserialize::<VoteStateVersions>(&account.data).unwrap(),
        VoteStateVersions::V4(_)
    ));
    let state = VoteStateV4::deserialize(&account.data, &vote).unwrap();
    assert_eq!(
        state.epoch_credits,
        vec![(0, 120, 0), (1, 125, 120), (3, 126, 125)]
    );
}

#[tokio::test]
async fn warp_to_first_epoch_slot_leaves_rewards_pending_until_next_block() {
    let Fixture {
        mut context,
        stake,
        vote,
    } = fixture().await;
    context.increment_vote_account_credits(&vote, 100);
    context.warp_to_epoch(1).unwrap();

    let rewards = epoch_rewards(&context).await;
    assert!(rewards.active);
    assert_eq!(rewards.num_partitions, 1);
    assert_eq!(rewards.total_points, u128::from(STAKE) * 100);
    assert!(rewards.total_rewards > 0);
    // Vote commissions are paid at calculation time; stake rewards are not.
    let commission = balance(&context, vote).await - VOTE_LAMPORTS;
    assert!(commission > 0);
    assert_eq!(rewards.distributed_rewards, commission);
    let (lamports, state) = stake_state(&context, stake).await;
    assert_eq!(lamports, STAKE_LAMPORTS);
    assert_eq!(state.credits_observed, 0);

    // The next block distributes the stake rewards.
    let slot = context
        .genesis_config()
        .epoch_schedule
        .get_first_slot_in_epoch(1)
        + 1;
    context.warp_to_slot(slot).unwrap();
    let rewards = epoch_rewards(&context).await;
    assert!(!rewards.active);
    let (lamports, state) = stake_state(&context, stake).await;
    let staker = lamports - STAKE_LAMPORTS;
    assert_eq!(state.delegation.stake, STAKE + staker);
    assert_eq!(state.credits_observed, 100);
    assert_eq!(rewards.distributed_rewards, commission + staker);
    // 25% commission, rounding each side down.
    let total = rewards.total_rewards;
    assert_eq!(commission, total * 25 / 100);
    assert_eq!(staker, total * 75 / 100);

    // Rewards observed once are not paid again.
    context.warp_to_epoch(2).unwrap();
    context.warp_to_epoch(3).unwrap();
    assert_eq!(stake_state(&context, stake).await.0, lamports);
    assert_eq!(balance(&context, vote).await, VOTE_LAMPORTS + commission);
}

#[tokio::test]
async fn warp_past_first_epoch_slot_distributes_rewards() {
    let Fixture {
        mut context,
        stake,
        vote,
    } = fixture().await;
    context.increment_vote_account_credits(&vote, 100);
    let slot = context.genesis_config().epoch_schedule.first_normal_slot + 1;
    context.warp_to_slot(slot).unwrap();
    let rewards = epoch_rewards(&context).await;
    assert!(!rewards.active);
    assert!(rewards.total_rewards > 0);
    let (lamports, state) = stake_state(&context, stake).await;
    assert!(lamports > STAKE_LAMPORTS);
    assert_eq!(state.credits_observed, 100);
}

#[tokio::test]
async fn force_reward_interval_end_distributes_pending_rewards() {
    let Fixture {
        mut context,
        stake,
        vote,
    } = fixture().await;
    context.increment_vote_account_credits(&vote, 100);
    context.warp_to_epoch(1).unwrap();
    assert!(epoch_rewards(&context).await.active);
    let blockhash = context.last_blockhash;
    context.warp_forward_force_reward_interval_end().unwrap();
    assert_ne!(context.last_blockhash, blockhash);
    assert!(!epoch_rewards(&context).await.active);
    let clock: Clock = context.banks_client.get_sysvar().await.unwrap();
    assert_eq!(
        clock.slot,
        context
            .genesis_config()
            .epoch_schedule
            .get_first_slot_in_epoch(1)
            + 1
    );
    assert!(stake_state(&context, stake).await.0 > STAKE_LAMPORTS);
}

#[tokio::test]
async fn stakes_without_new_credits_are_not_rewarded() {
    let Fixture {
        mut context, stake, ..
    } = fixture().await;
    context.warp_to_epoch(1).unwrap();
    let rewards = epoch_rewards(&context).await;
    assert!(rewards.active);
    assert_eq!(rewards.total_points, 0);
    context.warp_forward_force_reward_interval_end().unwrap();
    let (lamports, state) = stake_state(&context, stake).await;
    assert_eq!(lamports, STAKE_LAMPORTS);
    assert_eq!(state.credits_observed, 0);
}

#[tokio::test]
async fn rewards_skip_stake_activated_in_rewarded_epoch_but_advance_credits() {
    let Fixture {
        mut context,
        stake,
        vote,
    } = fixture().await;
    let account = context
        .banks_client
        .get_account(stake)
        .await
        .unwrap()
        .unwrap();
    let StakeStateV2::Stake(meta, mut state, flags) = bincode::deserialize(&account.data).unwrap()
    else {
        unreachable!()
    };
    state.delegation.activation_epoch = 0;
    let mut account = account;
    account.data = bincode::serialize(&StakeStateV2::Stake(meta, state, flags)).unwrap();
    context.set_account(&stake, &account.into());
    context.increment_vote_account_credits(&vote, 100);

    let slot = context
        .genesis_config()
        .epoch_schedule
        .get_first_slot_in_epoch(1)
        + 1;
    context.warp_to_slot(slot).unwrap();
    let (lamports, state) = stake_state(&context, stake).await;
    assert_eq!(lamports, STAKE_LAMPORTS);
    assert_eq!(state.credits_observed, 100);
    assert_eq!(balance(&context, vote).await, VOTE_LAMPORTS);
}

#[tokio::test]
async fn force_reward_interval_end_crossing_epoch_boundary() {
    let Fixture {
        mut context,
        stake,
        vote,
    } = fixture().await;

    // Get the last slot of epoch 0
    let first_slot_epoch_1 = context.genesis_config().epoch_schedule.get_first_slot_in_epoch(1);
    let last_slot_epoch_0 = first_slot_epoch_1 - 1;

    // Warp to the last slot of epoch 0
    context.warp_to_slot(last_slot_epoch_0).unwrap();

    // Add credits before the epoch change
    context.increment_vote_account_credits(&vote, 100);

    // Force reward interval end crosses into epoch 1
    // This advances to first_slot_epoch_1 and should:
    // 1. Calculate rewards for epoch 0 (vote commissions paid)
    // 2. Set stake rewards as pending (should be active)
    // 3. NOT distribute stake rewards yet
    context.warp_forward_force_reward_interval_end().unwrap();

    // After crossing epoch boundary, rewards should still be active
    // (pending distribution in the next block)
    let rewards = epoch_rewards(&context).await;
    println!("rewards.active: {}", rewards.active);
    println!("rewards.distributed_rewards: {}", rewards.distributed_rewards);
    
    // Check the clock
    let clock: Clock = context.banks_client.get_sysvar().await.unwrap();
    println!("clock.slot: {}", clock.slot);
    println!("clock.epoch: {}", clock.epoch);

    // The issue: if the secondary if-let distributes NEW rewards,
    // then rewards will NOT be active, and stake will have been paid
    if rewards.active {
        // Correct behavior: rewards still pending in first block of new epoch
        println!("✓ Rewards still pending");
        let (lamports, state) = stake_state(&context, stake).await;
        assert_eq!(lamports, STAKE_LAMPORTS, "Stake should not have received rewards yet");
        assert_eq!(state.credits_observed, 0, "Credits should not be observed yet");
    } else {
        // Bug: rewards were distributed immediately
        println!("✗ Rewards were distributed immediately (BUG!)");
        let (lamports, state) = stake_state(&context, stake).await;
        println!("lamports: {} (was {})", lamports, STAKE_LAMPORTS);
        println!("credits_observed: {}", state.credits_observed);
    }
}

#[tokio::test]
async fn force_reward_interval_end_in_same_epoch() {
    // This test verifies that force_reward_interval_end correctly distributes
    // existing pending rewards when staying within the same epoch
    let Fixture {
        mut context,
        stake,
        vote,
    } = fixture().await;

    context.increment_vote_account_credits(&vote, 100);
    context.warp_to_epoch(1).unwrap();

    let rewards_before = epoch_rewards(&context).await;
    assert!(rewards_before.active);

    // This should stay in epoch 1 and just distribute the pending rewards
    context.warp_forward_force_reward_interval_end().unwrap();

    let rewards_after = epoch_rewards(&context).await;
    assert!(
        !rewards_after.active,
        "Rewards should be distributed and inactive"
    );

    let (lamports, _) = stake_state(&context, stake).await;
    assert!(lamports > STAKE_LAMPORTS, "Stake should have received rewards");
}

#[tokio::test]
async fn force_reward_interval_end_crossing_should_not_distribute_new() {
    let Fixture {
        mut context,
        stake,
        vote,
    } = fixture().await;

    // Position at last slot of epoch 0
    let first_slot_epoch_1 = context.genesis_config().epoch_schedule.get_first_slot_in_epoch(1);
    let last_slot_epoch_0 = first_slot_epoch_1 - 1;
    
    context.warp_to_slot(last_slot_epoch_0).unwrap();
    context.increment_vote_account_credits(&vote, 100);

    // Now force_reward_interval_end will cross to first_slot_epoch_1
    // This should:
    // 1. Calculate rewards for epoch 0
    // 2. Leave them pending for the next block
    // NOT distribute them immediately
    context.warp_forward_force_reward_interval_end().unwrap();

    let rewards = epoch_rewards(&context).await;
    
    // If the secondary if-let is executed, rewards will NOT be active
    // This test expects rewards to remain active/pending
    assert!(
        rewards.active,
        "Rewards should not be distributed when crossing into new epoch"
    );
    
    let (lamports, _) = stake_state(&context, stake).await;
    assert_eq!(
        lamports, STAKE_LAMPORTS,
        "Stake should not have received rewards yet"
    );
}
