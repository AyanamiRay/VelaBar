.PHONY: build release test clippy fmt install uninstall deb verify-xvfb clean

build:
	cargo build --workspace

release:
	cargo build --release --bin smooth-panel

test:
	cargo test --workspace

clippy:
	cargo clippy --workspace --all-targets -- -D warnings

fmt:
	cargo fmt --all

install:
	./install.sh

install-autostart:
	./install.sh --autostart

install-replace-gnome:
	./install.sh --replace-gnome

uninstall:
	-sp down || true
	-sp service uninstall || true
	rm -f "$${HOME}/.local/bin/smooth-panel" "$${HOME}/.local/bin/sp"

deb:
	bash scripts/build-deb.sh

verify-xvfb:
	bash scripts/verify-xvfb.sh

clean:
	cargo clean
	rm -rf dist
