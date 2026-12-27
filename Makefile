BINDIR ?= $(HOME)/.cargo/bin
PIE_TARGET := $(or $(CARGO_TARGET_DIR),target)
DESKTOP_TARGET := $(or $(CARGO_TARGET_DIR),desktop/target)

.PHONY: build install

build:
	cargo build --locked --release --all-features --target-dir "$(PIE_TARGET)"
	cargo build --locked --release --manifest-path desktop/Cargo.toml --target-dir "$(DESKTOP_TARGET)"

install: build
	mkdir -p "$(BINDIR)"
	install -m 755 "$(PIE_TARGET)/release/pie" "$(DESKTOP_TARGET)/release/pie-desktop" "$(BINDIR)/"
