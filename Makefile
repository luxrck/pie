BINDIR ?= $(HOME)/.cargo/bin
PIE_TARGET := $(or $(CARGO_TARGET_DIR),target)

.PHONY: build install

build:
	cargo build --locked --release -p pie -p pie-app -p pie-cu -p pie-dive --all-features --target-dir "$(PIE_TARGET)"

install: build
	mkdir -p "$(BINDIR)"
	install -m 755 "$(PIE_TARGET)/release/pie" "$(PIE_TARGET)/release/pie-app" "$(PIE_TARGET)/release/pie-cu" "$(PIE_TARGET)/release/pie-dive" "$(BINDIR)/"
