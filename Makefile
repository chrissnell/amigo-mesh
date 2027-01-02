# The supported way to build, check and flash. `make help` lists the targets.
#
# Homebrew's cargo ignores rustup's toolchain choice (`+name`, RUSTUP_TOOLCHAIN and
# rust-toolchain.toml), and is often first on PATH. So every command here gets the
# `bin` directory of the wanted toolchain first on its PATH.

SHELL := /bin/bash
.DEFAULT_GOAL := help
.NOTPARALLEL:

# These would silently change what is built.
unexport RUSTC RUSTC_WRAPPER RUSTC_WORKSPACE_WRAPPER RUSTFLAGS CARGO_ENCODED_RUSTFLAGS
unexport CARGO_BUILD_TARGET CARGO_BUILD_RUSTFLAGS CARGO_TARGET_DIR

# ---- Toolchains and tools ----

HOST_TOOLCHAIN ?= stable
ESP_TOOLCHAIN ?= esp-amigo
NIGHTLY_TOOLCHAIN ?= nightly
ESPFLASH ?= espflash

# The versions this repository was last checked with. The release workflow installs these.
HOST_RUST := 1.101.0
ESP_RUST := 1.100.0.0
NEXTEST_VERSION := 0.9.155
DENY_VERSION := 0.22.3
ESPFLASH_VERSION := 4.7.0
ESPUP_VERSION := 0.19.0

BARE_TARGET := riscv32imc-unknown-none-elf
ESP_TARGET := xtensa-esp32s3-none-elf

# $(call toolchain-bin,name): stops if the toolchain is missing, so that no other
# cargo on PATH is used by mistake.
toolchain-bin = $(or $(patsubst %/cargo,%,$(shell rustup which --toolchain $(1) cargo 2>/dev/null)),$(error the Rust toolchain '$(1)' is not installed; see 'make help'))
esp-gcc-bin = $(or $(lastword $(sort $(wildcard $(1)/../xtensa-esp-elf/*/xtensa-esp-elf/bin))),$(error the Xtensa linker was not found beside $(1)))

on-host = PATH="$(call toolchain-bin,$(HOST_TOOLCHAIN)):$$PATH" RUSTUP_TOOLCHAIN=$(HOST_TOOLCHAIN)
on-nightly = PATH="$(call toolchain-bin,$(NIGHTLY_TOOLCHAIN)):$$PATH" RUSTUP_TOOLCHAIN=$(NIGHTLY_TOOLCHAIN)
on-esp = PATH="$(call toolchain-bin,$(ESP_TOOLCHAIN)):$(call esp-gcc-bin,$(call toolchain-bin,$(ESP_TOOLCHAIN))):$$PATH" RUSTUP_TOOLCHAIN=$(ESP_TOOLCHAIN)

# ---- What there is to check ----

# Crates that run on the chip: no heap, no panicking calls.
FIRMWARE_CRATES := amigo-proto amigo-core amigo-radio amigo-sx126x amigo-pages amigo-outbox
# Of those, the ones that calculate with sizes and fields from received packets.
CHECKED_CASTS := amigo-proto amigo-core

PANIC_LINTS := -D warnings -F unsafe_code \
	-D clippy::unwrap_used -D clippy::expect_used -D clippy::panic \
	-D clippy::todo -D clippy::unimplemented -D clippy::unreachable \
	-D clippy::indexing_slicing -D clippy::string_slice
CAST_LINTS := -D clippy::cast_possible_truncation -D clippy::cast_sign_loss

# Every directory with firmware is found here, so a new one needs no change to this file. Firmware
# has settings for its chip in .cargo/. The other directories in examples/ are applications
# without a board, in one workspace.
APPS := $(patsubst %/.cargo/config.toml,%,$(wildcard apps/*/.cargo/config.toml examples/*/.cargo/config.toml))
# Images that test the bootloader on a board. They are not applications, and are never released.
BENCH := bootloader/bench
WORKSPACES := . tools/bare-probe fuzz examples $(BENCH) $(APPS)
PACKAGES := $(addprefix -p ,$(FIRMWARE_CRATES))

SEEDS ?= 30
FUZZ_SECONDS ?= 60
APP ?= apps/heltec-v4
BOARD ?=

# Steps with nothing to run are listed again when `make verify` ends.
NOT_RUN := target/not-run.txt
export NOT_RUN SEEDS FUZZ_SECONDS

.PHONY: help
help:
	@echo 'make verify     every check, before merging'
	@echo 'make test       tests on this computer, without the mixed and long simulations'
	@echo 'make lint       formatting, clippy, source rules, dependency rules, licences'
	@echo 'make probe      build the libraries for a bare target with no heap'
	@echo 'make app        build the firmware in apps/ and examples/, for each board'
	@echo 'make size       size of the firmware last built'
	@echo 'make stock      build the stock MeshCore programs for this computer'
	@echo 'make golden     write testdata/golden/ again from the stock programs'
	@echo 'make mixed      simulations of our nodes with stock ones (SEEDS=$(SEEDS))'
	@echo 'make sim-long   long simulations (SEEDS=$(SEEDS))'
	@echo 'make fuzz       each fuzz target for FUZZ_SECONDS=$(FUZZ_SECONDS)'
	@echo 'make lock       update the lock files after changing a Cargo.toml'
	@echo 'make outdated   newer dependencies, toolchains and stock releases; advisories'
	@echo 'make dist       release files, in target/dist/'
	@echo 'make flash APP=$(APP) BOARD=v4-r8 PORT=/dev/...'
	@echo
	@echo 'make bootloader-check    build the bootloader twice from source and compare (needs Docker)'
	@echo 'make bootloader-tests    names of the tests of the bootloader on a board'
	@echo 'make bootloader-test TEST=... PORT=/dev/... MAC=... LOGS=...    ERASES the board; see $(BENCH)/README.md'
	@echo
	@echo 'Needs rustup, cargo-nextest $(NEXTEST_VERSION), cargo-deny $(DENY_VERSION), espflash $(ESPFLASH_VERSION), and:'
	@echo '  rustup toolchain install stable --component clippy,rustfmt --target $(BARE_TARGET)'
	@echo '  espup install --name $(ESP_TOOLCHAIN) --toolchain-version $(ESP_RUST) --targets esp32s3'
	@echo '`make fuzz` also needs a nightly toolchain and cargo-fuzz.'

# Lets the release workflow read the versions above.
print-%:
	@echo '$($*)'

# ---- verify ----

.PHONY: verify verify-start verify-end
verify: verify-start lint probe stock golden-check test mixed-once bootloader app size image verify-end

verify-start:
	@mkdir -p target && rm -f $(NOT_RUN)

verify-end:
	@echo
	@if [ -s $(NOT_RUN) ]; then echo 'Not run, because there is nothing to run yet:'; sed 's/^/  - /' $(NOT_RUN); fi
	@echo 'verify: all checks that ran have passed'

# ---- Compilers in use ----

.PHONY: host-rust esp-rust
host-rust:
	@$(on-host) tools/show-rust.sh $(HOST_TOOLCHAIN) $(HOST_RUST)

esp-rust:
	@$(on-esp) tools/show-rust.sh $(ESP_TOOLCHAIN) $(ESP_RUST)

# ---- Static checks ----

.PHONY: lint fmt fmt-check source-check lock-check deps-check deny clippy clippy-firmware
lint: source-check lock-check fmt-check clippy clippy-firmware deps-check deny

source-check:
	tools/check-source.sh $(FIRMWARE_CRATES)

lock-check:
	tools/check-locks.sh $(addsuffix /Cargo.lock,$(WORKSPACES))

fmt: host-rust
	@set -e; for w in $(WORKSPACES); do (cd $$w && $(on-host) cargo fmt --all); done

fmt-check: host-rust
	@set -e; for w in $(WORKSPACES); do echo "fmt: $$w"; (cd $$w && $(on-host) cargo fmt --all --check); done

# `esp32s3` in amigo-mesh builds only for the chip, so it is checked in `clippy-firmware`.
# crates/amigo-core/clippy.toml says where public keys may be used. Only its tests are exempt.
clippy: host-rust
	$(on-host) cargo clippy --locked $(PACKAGES) --lib --no-deps -- $(PANIC_LINTS)
	$(on-host) cargo clippy --locked $(addprefix -p ,$(CHECKED_CASTS)) --lib --no-deps -- $(PANIC_LINTS) $(CAST_LINTS)
	$(on-host) cargo clippy --locked --workspace --exclude amigo-mesh --all-targets --all-features -- -D warnings -A clippy::disallowed_methods
	$(on-host) cargo clippy --locked -p amigo-mesh --all-targets -- -D warnings
	$(on-host) cargo clippy --locked -p amigo-mesh --all-targets --features fake -- -D warnings
	cd fuzz && $(on-host) cargo clippy --locked --all-targets -- -D warnings
	cd examples && $(on-host) cargo clippy --locked --workspace --all-targets -- -D warnings
	cd examples && $(on-host) cargo clippy --locked --workspace --lib --no-deps -- $(PANIC_LINTS)

clippy-firmware: esp-rust
	$(on-esp) cargo clippy --locked --release -p amigo-mesh --lib --features esp32s3 --target $(ESP_TARGET) -Zbuild-std=core -- -D warnings
	cd examples && $(on-esp) cargo clippy --locked --release --workspace --lib --target $(ESP_TARGET) -Zbuild-std=core -- -D warnings
	$(on-esp) tools/apps.sh clippy $(APPS)
	cd $(BENCH) && $(on-esp) cargo clippy --locked --release -- -D warnings

deps-check: host-rust
	$(on-host) tools/check-deps.sh

deny: host-rust
	@set -e; for w in $(WORKSPACES); do echo "deny: $$w"; \
		$(on-host) cargo deny --locked --config $(CURDIR)/deny.toml --manifest-path $$w/Cargo.toml check bans licenses sources; done

.PHONY: probe
probe: host-rust
	cd tools/bare-probe && $(on-host) cargo build --locked --target $(BARE_TARGET)

# ---- Tests ----

# The mixed and long simulations are test programs of amigo-sim, with targets of their own.
.PHONY: test mixed mixed-once sim-long fuzz
test: host-rust stock
	$(on-host) tools/test.sh

mixed-once: host-rust stock
	$(on-host) SEEDS=1 tools/simulate.sh mixed current

mixed: host-rust stock
	$(on-host) tools/simulate.sh mixed current,previous

sim-long: host-rust stock
	$(on-host) tools/simulate.sh long current,previous

fuzz:
	@$(on-nightly) tools/show-rust.sh $(NIGHTLY_TOOLCHAIN)
	$(on-nightly) tools/fuzz.sh

# ---- Stock MeshCore programs ----

.PHONY: stock golden golden-check
stock: host-rust
	$(on-host) tools/stock.sh build

golden: stock
	$(on-host) tools/stock.sh golden

golden-check: host-rust
	$(on-host) tools/stock.sh golden-check

# ---- Firmware ----

BOOTLOADER := bootloader/esp32s3-rollback.bin
PARTITIONS := crates/amigo-mesh/partitions/16mb.csv
# Start of the name of a log of `make bootloader-test`.
LOG_PREFIX ?= bootloader
export ESPFLASH BOOTLOADER PARTITIONS

.PHONY: app size image dist flash bootloader bootloader-check bootloader-tests bootloader-test
app: esp-rust
	$(on-esp) tools/apps.sh build $(APPS)

size:
	@$(on-esp) tools/apps.sh size $(APPS)

# What would be flashed: our bootloader unchanged, and the same flash settings in the application.
image: app
	$(on-esp) tools/apps.sh image $(APPS)

dist: app
	$(on-esp) tools/apps.sh dist $(APPS)

# Checks the checked-in bootloader, and builds the images that test it.
bootloader: esp-rust
	bootloader/check.sh
	cd $(BENCH) && $(on-esp) cargo build --locked --release
	$(BENCH)/bench.py images

bootloader-check:
	bootloader/build.sh check

bootloader-tests:
	@$(BENCH)/bench.py list

flash: esp-rust
	@test -n "$(PORT)" || { echo 'flash: name the port, so that the wrong board is not overwritten: PORT=/dev/...'; exit 1; }
	$(on-esp) BOARD=$(BOARD) PORT=$(PORT) tools/apps.sh flash $(APP)

bootloader-test: bootloader
	@test -n "$(PORT)" || { echo 'bootloader-test: name the port, so that the wrong board is not erased: PORT=/dev/...'; exit 1; }
	@test -n "$(TEST)" || { echo 'bootloader-test: name the test: TEST=...; see make bootloader-tests'; exit 1; }
	@test -n "$(MAC)" || { echo 'bootloader-test: give the MAC address of the board that may be erased: MAC=...'; exit 1; }
	@test -n "$(LOGS)" || { echo 'bootloader-test: name a directory for the log: LOGS=...'; exit 1; }
	$(BENCH)/bench.py run $(TEST) --port $(PORT) --mac $(MAC) --logs $(LOGS) --prefix $(LOG_PREFIX)

# ---- Dependencies ----

.PHONY: lock outdated
# Every workspace that uses a changed crate must record the change in its own lock file.
lock: host-rust
	@set -e; for w in $(WORKSPACES); do echo "lock: $$w"; (cd $$w && $(on-host) cargo update --workspace); done
	tools/check-locks.sh $(addsuffix /Cargo.lock,$(WORKSPACES))

outdated: host-rust
	@set -e; for w in $(WORKSPACES); do echo; echo "== $$w"; \
		(cd $$w && $(on-host) cargo update --dry-run --verbose); done
	@echo; $(on-host) tools/outdated.sh $(HOST_RUST) $(ESP_RUST) $(WORKSPACES)
