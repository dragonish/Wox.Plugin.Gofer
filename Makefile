.PHONY: help init check-init setup clean lint format build test package pr-docs

DIST_DIR := dist
WASM_TARGET := wasm32-wasip1
WASM_FILE := target/$(WASM_TARGET)/release/plugin.wasm
PR_ARGS ?=

ifeq ($(OS),Windows_NT)
SHELL := powershell.exe
.SHELLFLAGS := -NoProfile -ExecutionPolicy Bypass -Command
PYTHON ?= python
else
PYTHON ?= python3
endif

help:
	@echo "Available commands:"
	@echo "  make init    - Initialize template values interactively"
	@echo "  make setup   - Add the wasm32-wasip1 Rust target"
	@echo "  make clean   - Clean build directory"
	@echo "  make lint    - Run formatter check and clippy"
	@echo "  make format  - Format Rust sources"
	@echo "  make build   - Build the WASM plugin into dist/"
	@echo "  make test    - Run tests"
	@echo "  make package - Build plugin package"
	@echo "  make pr-docs - Generate store entry and PR description in docs/"

init:
	$(PYTHON) scripts/init-wox-project.py

check-init:
	@$(PYTHON) scripts/init-wox-project.py --check-initialized

setup: check-init
	rustup target add $(WASM_TARGET)

clean:
ifeq ($(OS),Windows_NT)
	if (Test-Path '$(DIST_DIR)') { Remove-Item -Recurse -Force '$(DIST_DIR)' }
else
	rm -rf $(DIST_DIR)
endif
	cargo clean

lint: check-init
	cargo fmt --all -- --check
	cargo clippy --all-targets -- -D warnings

format: check-init
	cargo fmt --all

build: check-init lint setup
	cargo build --release --target $(WASM_TARGET)
ifeq ($(OS),Windows_NT)
	if (Test-Path '$(DIST_DIR)') { Remove-Item -Recurse -Force '$(DIST_DIR)' }
	New-Item -ItemType Directory -Force -Path '$(DIST_DIR)' | Out-Null
	Copy-Item '$(WASM_FILE)' -Destination '$(DIST_DIR)\plugin.wasm'
	Copy-Item 'plugin.json' -Destination '$(DIST_DIR)\plugin.json'
	Copy-Item 'images' -Destination '$(DIST_DIR)' -Recurse
else
	rm -rf $(DIST_DIR)
	mkdir -p $(DIST_DIR)
	cp $(WASM_FILE) $(DIST_DIR)/plugin.wasm
	cp plugin.json $(DIST_DIR)/plugin.json
	cp -r images $(DIST_DIR)/images
endif

test: check-init
	cargo test

package: check-init build
ifeq ($(OS),Windows_NT)
	if (Test-Path 'wox.plugin.{{.Name}}.zip') { Remove-Item -Force 'wox.plugin.{{.Name}}.zip' }
	if (Test-Path 'wox.plugin.{{.Name}}.wox') { Remove-Item -Force 'wox.plugin.{{.Name}}.wox' }
	Compress-Archive -Path '$(DIST_DIR)\*' -DestinationPath 'wox.plugin.{{.Name}}.zip'
	Move-Item 'wox.plugin.{{.Name}}.zip' 'wox.plugin.{{.Name}}.wox'
	if (Test-Path '$(DIST_DIR)') { Remove-Item -Recurse -Force '$(DIST_DIR)' }
else
	cd $(DIST_DIR) && zip -r "../wox.plugin.{{.Name}}.wox" .
	rm -rf $(DIST_DIR)
endif

pr-docs: check-init
	$(PYTHON) scripts/generate-store-pr.py $(PR_ARGS)
