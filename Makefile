.PHONY: install serve stop restart

install:            ## release build into ~/.cargo/bin, then drop the build dir
	cargo install --path crates/agentos-cli --locked --force
	cargo clean

serve:              ## run the installed binary with the repo config
	agentos serve --config ./agentos.jsonc

stop:               ## stop a running `agentos serve`
	pkill -f 'agentos serve' || true

restart: stop install serve
