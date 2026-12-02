use {
    mollusk_program_test::{ProgramTest, ProgramTestError},
    solana_account::Account,
    solana_clock::Clock,
    solana_epoch_rewards::EpochRewards,
    solana_instruction::{AccountMeta, Instruction},
    solana_keypair::{Keypair, Signature},
    solana_signer::Signer,
    solana_stake_interface::{
        stake_flags::StakeFlags,
        stake_history::{StakeHistory, StakeHistoryEntry},
        state::{Delegation, Meta, Stake, StakeStateV2},
    },
    solana_system_interface::instruction::transfer,
    solana_transaction::Transaction,
    solana_transaction_error::TransactionError,
};

#[tokio::test]
async fn transactions_are_atomic_and_simulation_is_read_only() {
    let context = ProgramTest::default().start_with_context().await;
    let destination = Keypair::new().pubkey();
    let starting = context
        .banks_client
        .get_balance(context.payer.pubkey())
        .await
        .unwrap();
    let tx = Transaction::new_signed_with_payer(
        &[transfer(&context.payer.pubkey(), &destination, 1_000_000)],
        Some(&context.payer.pubkey()),
        &[&context.payer],
        context.last_blockhash,
    );
    let simulation = context
        .banks_client
        .simulate_transaction(tx.clone())
        .await
        .unwrap();
    assert_eq!(simulation.result, Some(Ok(())));
    assert!(simulation.simulation_details.unwrap().units_consumed > 0);
    assert_eq!(
        context.banks_client.get_account(destination).await.unwrap(),
        None
    );
    assert_eq!(
        context
            .banks_client
            .get_balance(context.payer.pubkey())
            .await
            .unwrap(),
        starting
    );
    context
        .banks_client
        .process_transaction(tx.clone())
        .await
        .unwrap();
    context.banks_client.process_transaction(tx).await.unwrap();
    assert_eq!(
        context.banks_client.get_balance(destination).await.unwrap(),
        1_000_000
    );
    assert_eq!(
        context
            .banks_client
            .get_balance(context.payer.pubkey())
            .await
            .unwrap(),
        starting - 1_005_000
    );

    let tx = Transaction::new_signed_with_payer(
        &[
            transfer(&context.payer.pubkey(), &destination, 1_000_000),
            transfer(&context.payer.pubkey(), &destination, u64::MAX),
        ],
        Some(&context.payer.pubkey()),
        &[&context.payer],
        context.last_blockhash,
    );
    let err = context
        .banks_client
        .process_transaction(tx)
        .await
        .unwrap_err()
        .unwrap();
    assert!(matches!(err, TransactionError::InstructionError(1, _)));
    assert_eq!(
        context.banks_client.get_balance(destination).await.unwrap(),
        1_000_000
    );
    assert_eq!(
        context
            .banks_client
            .get_balance(context.payer.pubkey())
            .await
            .unwrap(),
        starting - 1_010_000
    );
}

#[tokio::test]
async fn warp_updates_time_history_rewards_and_shared_clients() {
    let mut context = ProgramTest::default().start_with_context().await;
    let cloned = context.banks_client.clone();
    let original: Clock = cloned.get_sysvar().await.unwrap();
    assert!(matches!(
        context.warp_to_slot(0),
        Err(ProgramTestError::InvalidWarpSlot)
    ));
    let slot = context.genesis_config().epoch_schedule.first_normal_slot + 1;
    let rewards = EpochRewards {
        active: true,
        total_rewards: 123,
        ..EpochRewards::default()
    };
    context.set_sysvar(&rewards);
    let before: EpochRewards = cloned.get_sysvar().await.unwrap();
    assert_eq!(before, rewards);
    context.warp_to_slot(slot).unwrap();
    let clock: Clock = cloned.get_sysvar().await.unwrap();
    assert_eq!(clock.slot, slot);
    assert_eq!(
        clock.epoch,
        context.genesis_config().epoch_schedule.get_epoch(slot)
    );
    assert!(clock.unix_timestamp > original.unix_timestamp);
    assert_eq!(cloned.get_root_slot().await.unwrap(), slot);
    assert_ne!(
        cloned.get_latest_blockhash().await.unwrap(),
        context.last_blockhash
    );
    // Crossing the epoch boundary recalculated the rewards, and warping past
    // the first slot of the epoch distributed them.
    let after: EpochRewards = cloned.get_sysvar().await.unwrap();
    assert!(!after.active);
    assert_ne!(after.total_rewards, 123);
    context.set_sysvar(&Clock {
        unix_timestamp: 42,
        ..clock
    });
    context.warp_to_slot(slot + 1000).unwrap();
    let clock: Clock = cloned.get_sysvar().await.unwrap();
    assert!(clock.unix_timestamp > 42);
    assert!(clock.unix_timestamp < 1042);
    assert!(matches!(
        context.warp_to_slot(slot),
        Err(ProgramTestError::InvalidWarpSlot)
    ));
}

#[tokio::test]
async fn fresh_blockhash_allows_retry_and_contexts_are_isolated() {
    let mut context = ProgramTest::default().start_with_context().await;
    let other = ProgramTest::default().start_with_context().await;
    assert!(other
        .banks_client
        .get_account(context.payer.pubkey())
        .await
        .unwrap()
        .is_none());
    let destination = Keypair::new().pubkey();
    let instructions = [transfer(&context.payer.pubkey(), &destination, 1_000_000)];
    let tx = Transaction::new_signed_with_payer(
        &instructions,
        Some(&context.payer.pubkey()),
        &[&context.payer],
        context.last_blockhash,
    );
    context.banks_client.process_transaction(tx).await.unwrap();
    let old = context.last_blockhash;
    let new = context.get_new_latest_blockhash().await.unwrap();
    assert_ne!(old, new);
    let mut tx = Transaction::new_signed_with_payer(
        &instructions,
        Some(&context.payer.pubkey()),
        &[&context.payer],
        new,
    );
    tx.signatures[0] = Signature::default();
    assert_eq!(
        context
            .banks_client
            .process_transaction(tx)
            .await
            .unwrap_err()
            .unwrap(),
        TransactionError::SignatureFailure
    );
    let tx = Transaction::new_signed_with_payer(
        &instructions,
        Some(&context.payer.pubkey()),
        &[&context.payer],
        new,
    );
    context.banks_client.process_transaction(tx).await.unwrap();
    assert_eq!(
        context.banks_client.get_balance(destination).await.unwrap(),
        2_000_000
    );
}

#[tokio::test]
async fn sbf_defaults_and_return_data_are_real() {
    let mut context = ProgramTest::default().start_with_context().await;
    // Stake's GetMinimumDelegation is executed by the bundled SBF stake program.
    let ix = solana_stake_interface::instruction::get_minimum_delegation();
    let tx = Transaction::new_signed_with_payer(
        &[ix],
        Some(&context.payer.pubkey()),
        &[&context.payer],
        context.last_blockhash,
    );
    let output = context.banks_client.simulate_transaction(tx).await.unwrap();
    assert_eq!(output.result, Some(Ok(())));
    let details = output.simulation_details.unwrap();
    let data = details.return_data.unwrap();
    assert_eq!(data.program_id, solana_sdk_ids::stake::id());
    assert!(u64::from_le_bytes(data.data.try_into().unwrap()) > 0);
    assert!(!details.logs.is_empty());
    // System is a CPI account here, rather than a top-level program ID.
    let ix = Instruction {
        program_id: solana_sdk_ids::stake::id(),
        accounts: vec![AccountMeta::new_readonly(
            solana_sdk_ids::system_program::id(),
            false,
        )],
        data: vec![],
    };
    let tx = Transaction::new_signed_with_payer(
        &[ix],
        Some(&context.payer.pubkey()),
        &[&context.payer],
        context.last_blockhash,
    );
    assert!(context.banks_client.process_transaction(tx).await.is_err());
    context.warp_to_slot(1).unwrap(); // Failed execution must not kill the worker.
}

#[tokio::test]
async fn stake_history_tracks_activation_and_preserves_overrides() {
    let key = Keypair::new().pubkey();
    let state = StakeStateV2::Stake(
        Meta::default(),
        Stake {
            delegation: Delegation {
                stake: 1_000_000_000,
                activation_epoch: 0,
                deactivation_epoch: u64::MAX,
                ..Delegation::default()
            },
            credits_observed: 0,
        },
        StakeFlags::default(),
    );
    let mut test = ProgramTest::default();
    test.add_account(
        key,
        Account {
            lamports: 1_002_282_880,
            data: bincode::serialize(&state).unwrap(),
            owner: solana_sdk_ids::stake::id(),
            ..Account::default()
        },
    );
    let mut context = test.start_with_context().await;
    context.warp_to_epoch(1).unwrap();
    let mut history: StakeHistory = context.banks_client.get_sysvar().await.unwrap();
    assert_eq!(history.get(0).unwrap().activating, 1_000_000_000);
    history.add(
        0,
        StakeHistoryEntry {
            effective: 777,
            activating: 0,
            deactivating: 0,
        },
    );
    context.set_sysvar(&history);
    context.warp_to_epoch(2).unwrap();
    let history: StakeHistory = context.banks_client.get_sysvar().await.unwrap();
    assert_eq!(history.get(0).unwrap().effective, 777);
    assert!(history.get(1).is_some());
}

#[tokio::test]
async fn unsigned_simulation_and_rent_failures_preserve_accounts() {
    let context = ProgramTest::default().start_with_context().await;
    let destination = Keypair::new().pubkey();
    let tx = Transaction::new_signed_with_payer(
        &[transfer(&context.payer.pubkey(), &destination, 1)],
        Some(&context.payer.pubkey()),
        &[&context.payer],
        context.last_blockhash,
    );
    let mut unsigned = tx.clone();
    unsigned.signatures.fill(Signature::default());
    let simulation = context
        .banks_client
        .simulate_transaction(unsigned)
        .await
        .unwrap();
    assert!(simulation.simulation_details.unwrap().units_consumed > 0);
    assert!(matches!(
        simulation.result,
        Some(Err(TransactionError::InsufficientFundsForRent { .. }))
    ));
    assert!(matches!(
        context
            .banks_client
            .process_transaction(tx)
            .await
            .unwrap_err()
            .unwrap(),
        TransactionError::InsufficientFundsForRent { .. }
    ));
    assert!(context
        .banks_client
        .get_account(destination)
        .await
        .unwrap()
        .is_none());
}

#[tokio::test]
async fn malformed_transactions_do_not_stop_the_worker() {
    let context = ProgramTest::default().start_with_context().await;
    let mut tx = Transaction::new_signed_with_payer(
        &[transfer(
            &context.payer.pubkey(),
            &Keypair::new().pubkey(),
            1_000_000,
        )],
        Some(&context.payer.pubkey()),
        &[&context.payer],
        context.last_blockhash,
    );
    tx.message.instructions[0].program_id_index = 255;
    assert_eq!(
        context
            .banks_client
            .process_transaction(tx)
            .await
            .unwrap_err()
            .unwrap(),
        TransactionError::SanitizeFailure
    );
    assert!(context.banks_client.get_rent().await.is_ok());
}

#[tokio::test]
async fn very_large_warps_are_bounded_and_old_hashes_expire_by_generation() {
    let mut context = ProgramTest::default().start_with_context().await;
    let original_hash = context.last_blockhash;
    let tx = Transaction::new_signed_with_payer(
        &[transfer(
            &context.payer.pubkey(),
            &Keypair::new().pubkey(),
            1_000_000,
        )],
        Some(&context.payer.pubkey()),
        &[&context.payer],
        original_hash,
    );
    context.warp_to_slot(1_000_000_000_000).unwrap();
    let history: StakeHistory = context.banks_client.get_sysvar().await.unwrap();
    assert_eq!(history.len(), 512);
    assert_eq!(
        context.banks_client.get_root_slot().await.unwrap(),
        1_000_000_000_000
    );
    // Slot jumps generate one hash, not billions of artificial blocks.
    context
        .banks_client
        .process_transaction(tx.clone())
        .await
        .unwrap();
    for _ in 0..151 {
        context.banks_client.get_latest_blockhash().await.unwrap();
    }
    assert_eq!(
        context
            .banks_client
            .process_transaction(tx)
            .await
            .unwrap_err()
            .unwrap(),
        TransactionError::BlockhashNotFound
    );
}
