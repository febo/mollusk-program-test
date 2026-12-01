RUST_TOOLCHAIN_NIGHTLY = nightly-2026-07-16

nightly = +${RUST_TOOLCHAIN_NIGHTLY}

audit:
	cargo audit \
		--ignore RUSTSEC-2022-0093 \
		--ignore RUSTSEC-2024-0344 \
		--ignore RUSTSEC-2026-0387 \
		--ignore RUSTSEC-2026-0391 \
		--ignore RUSTSEC-2026-0403 \
		--ignore RUSTSEC-2026-0620 \
		$(ARGS)

build:
	cargo build $(ARGS)

cargo-nightly:
	cargo $(nightly) $(ARGS)

clippy:
	cargo $(nightly) clippy \
		--all-targets \
		--all-features \
		-- \
		--deny=warnings \
		--deny=clippy::default_trait_access \
		--deny=clippy::arithmetic_side_effects \
		--deny=clippy::manual_let_else \
		--deny=clippy::used_underscore_binding $(ARGS)

format:
	cargo $(nightly) fmt $(ARGS)

rust-toolchain-nightly:
	@echo ${RUST_TOOLCHAIN_NIGHTLY}

spellcheck:
	cargo spellcheck --code 1 $(ARGS)

test:
	cargo $(nightly) test $(ARGS)
