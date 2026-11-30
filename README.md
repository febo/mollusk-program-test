# mollusk-program-test

An SBF-only, stateful adapter for the `solana-program-test` API.

Use `ProgramTest::new("my_program", id, None)` and build `my_program.so` before
running tests. Programs are searched in `SBF_OUT_DIR`, `BPF_OUT_DIR`,
`tests/fixtures`, `target/deploy`, then the current directory. Explicitly added
programs override defaults. Missing binaries fail at registration with the
searched directories.

## Supported API and execution

`ProgramTest` supports `new`, `default`, `add_program`, `add_account`,
`set_compute_max_units`, `start`, and `start_with_context`. Contexts expose
`banks_client`, `payer`, `last_blockhash`, `genesis_config`, `set_account`,
`set_sysvar`, `warp_to_slot`, `warp_to_epoch`, and `get_new_latest_blockhash`.

`BanksClient` supports legacy `Transaction` processing and simulation, account,
balance, rent, sysvar, root-slot, and blockhash queries. Errors expose `unwrap()`
and convert into `TransportError`. Simulation returns execution logs, compute
units, and the actual CPI return-data program ID and bytes. Unsigned simulation
is allowed; submitted transactions are sanitized and signature-verified.

Transactions share one compute meter and instruction context, commit atomically,
and charge fees on executed failures. Rent transitions are checked after
execution, including account resizing. Simulation never commits accounts, fees,
or signature status. Repeated signed submissions return the cached result.
Each context owns a worker thread; cloned clients share its ordered state and
remain usable from `Send` futures. Runtime panics are surfaced as a stopped-worker
error rather than hidden or retried.

This is the subset needed by the two suites, not a complete banks RPC API.
Versioned transactions, address-table resolution, durable-nonce fee payers,
commitment levels, and validator services are outside this version's contract.

## Time and stake history

Warps must advance strictly forward. They update Clock (including timestamps),
epoch, leader-schedule epoch, root slot, SlotHashes, and blockhash history.
Time advances from genesis timing (64 ticks per slot at 100 microseconds per tick
by default); manually setting Clock starts a new time anchor. There is no
background ticking or wall-clock waiting.

Every `get_latest_blockhash` produces a fresh hash without advancing the slot.
Warps also produce a new hash, and the most recent 151 hashes remain valid.
This preserves retries across large slot jumps without timing-sensitive sleeps.
`get_new_latest_blockhash` returns a hash different from its argument.

Stake history aggregates delegated accounts at crossed epoch boundaries, with
ProgramTest's one-million-SOL active bootstrap stake represented in the account
store. Explicit history entries are preserved until normal history eviction.
Stable epochs outside the 512-entry retained window can be skipped, while
scheduled activation/deactivation and ongoing transitions are processed.
Sysvar account overrides and execution's sysvar cache use the same values.

**Rewards are consumer-owned.** Warping does not calculate rewards, mint
lamports, increment vote credits, or end `EpochRewards.active`.
