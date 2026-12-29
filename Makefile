BINDIR ?= $(HOME)/.cargo/bin
PIE_TARGET := $(or $(CARGO_TARGET_DIR),target)

.PHONY: build install

build:
	cargo build --locked --release -p pie -p pie-app -p pie-cu -p pie-dive --all-features --target-dir "$(PIE_TARGET)"

install: build
ifneq ($(SKIP_PYTHON),1)
	@set -eu; \
	python="$(PYTHON)"; \
	if [ -z "$$python" ]; then \
		python=$$("$(PIE_TARGET)/release/pie-dive" --print-python); \
		if [ "$$python" = python3 ]; then \
			envdir="$${PIE_HOME:-$(HOME)/.pie}/envs/dive"; \
			if command -v uv >/dev/null; then uv venv "$$envdir"; else python3 -m venv "$$envdir"; fi; \
			python="$$envdir/bin/python"; \
		fi; \
	fi; \
	echo "Installing Pie Python bindings into $$python"; \
	export CARGO_TARGET_DIR="$(abspath $(PIE_TARGET))"; \
	if command -v uv >/dev/null; then \
		uv pip install --python "$$python" --reinstall-package pie ipython ./bindings/python; \
	else \
		"$$python" -m pip install ipython; \
		"$$python" -m pip install --force-reinstall --no-deps ./bindings/python; \
	fi; \
	"$$python" -c 'import IPython; from pie import cu'
endif
	mkdir -p "$(BINDIR)"
	install -m 755 "$(PIE_TARGET)/release/pie" "$(PIE_TARGET)/release/pie-app" "$(PIE_TARGET)/release/pie-cu" "$(PIE_TARGET)/release/pie-dive" "$(BINDIR)/"
