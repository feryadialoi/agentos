.PHONY: install serve stop restart lint test

# Checks while working: only what changed is compiled again, and every test
# runs in its own process, so slow ones do not wait for each other. One crate:
# `make test P=agentos-server`. Test names: `make test P=agentos-server T=outbox`.
FAST = env -u AGENTOS_DATABASE_URL CARGO_INCREMENTAL=1 \
	CARGO_PROFILE_DEV_DEBUG=0 CARGO_PROFILE_TEST_DEBUG=0 \
	CARGO_PROFILE_DEV_STRIP=none CARGO_PROFILE_DEV_BUILD_OVERRIDE_STRIP=none
SCOPE = $(if $(P),-p $(P),--workspace)

lint:               ## format check and clippy
	cargo fmt --all --check
	$(FAST) cargo clippy $(SCOPE) --all-targets -- -D warnings

test:               ## tests, needs cargo-nextest; CI runs the full `cargo test`
	$(FAST) cargo nextest run $(SCOPE) $(T)

install:            ## release build into ~/.cargo/bin, then drop the build dir
	cargo install --path crates/agentos-cli --locked --force
	cargo clean

serve:              ## run the installed binary with the repo config
	agentos serve --config ./agentos.jsonc

stop:               ## stop a running `agentos serve`
	pkill -f 'agentos serve' || true

restart: stop install serve
