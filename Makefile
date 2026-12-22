.PHONY: fmt fmt-check clippy build build-release build-small build-linux install \
	run test perf perf-update scan-bench stall-report screenshot frame-update \
	test-install test-abi flatpak flatpak-lint check bump clean

APP_NAME := bnklaunch
APP_ID := io.github.borgenk.BnkLaunch
TARGET := x86_64-unknown-linux-gnu
VERSION := $(shell grep -m1 '^version' Cargo.toml | cut -d'"' -f2)
RELEASE_BIN := target/$(TARGET)/release/$(APP_NAME)
BIN_DIR := ~/.local/bin
TARBALL := $(APP_NAME)-v$(VERSION)-$(TARGET).tar.gz
FLATPAK_BUILDER := $(shell command -v flatpak-builder 2>/dev/null || echo "flatpak run org.flatpak.Builder")
FLATPAK_BUILDER_LINT := $(shell command -v flatpak-builder-lint 2>/dev/null \
	|| echo "flatpak run --command=flatpak-builder-lint org.flatpak.Builder")
LINT_EXCEPTIONS := --exceptions --user-exceptions .github/flatpak-lint-exceptions.json
RUNTIME_REPO := https://flathub.org/repo/flathub.flatpakrepo

# The oldest glibc the release tarball runs on, which is Debian 12's.
GLIBC_FLOOR := 2.36

# The binary has no unwinder, which the dev profile expects. Setting this in the
# profile would break the test build, which does unwind.
DEV_ENV := CARGO_PROFILE_DEV_PANIC=abort

fmt:
	cargo fmt --all

fmt-check:
	cargo fmt --all -- --check

# The test build counts code only a test uses as used, so the second pass lints
# what ships.
clippy:
	cargo clippy --all --benches --tests --examples --all-features -- -D warnings
	cargo clippy --release --all-features -- -D warnings

build:
	$(DEV_ENV) cargo build

build-release:
	cargo build --release
	@ls -lh $(RELEASE_BIN)

build-small:
	cargo build --profile release-small
	@ls -lh target/$(TARGET)/release-small/$(APP_NAME)

install: build-release
	install -Dm755 $(RELEASE_BIN) $(BIN_DIR)/$(APP_NAME)
	@echo "Installed $(APP_NAME) to $(BIN_DIR)/$(APP_NAME)"

build-linux: build-release
	sh .github/scripts/check-abi.sh $(GLIBC_FLOOR) $(RELEASE_BIN)
	rm -rf dist/stage
	mkdir -p dist/stage
	cp $(RELEASE_BIN) dist/stage/$(APP_NAME)
	tar czf dist/$(TARBALL) -C dist/stage .
	rm -rf dist/stage
	cd dist && sha256sum $(TARBALL) > $(TARBALL).sha256
	@echo "Built dist/$(TARBALL), with a .sha256"
	@echo "Publish with: gh release create v$(VERSION) dist/$(TARBALL)*"

flatpak:
	mkdir -p dist
	$(FLATPAK_BUILDER) --force-clean --repo=flatpak-repo build-dir $(APP_ID).yml
	flatpak build-bundle --runtime-repo=$(RUNTIME_REPO) flatpak-repo \
		dist/$(APP_NAME)-v$(VERSION)-x86_64.flatpak $(APP_ID)
	@echo "Built dist/$(APP_NAME)-v$(VERSION)-x86_64.flatpak"
	@echo "Install with: flatpak install --user dist/$(APP_NAME)-v$(VERSION)-x86_64.flatpak"

flatpak-lint: flatpak
	$(FLATPAK_BUILDER_LINT) $(LINT_EXCEPTIONS) manifest $(APP_ID).yml
	$(FLATPAK_BUILDER_LINT) $(LINT_EXCEPTIONS) repo flatpak-repo

bump:
	@test -n "$(V)" || (echo "Current: $(VERSION). Usage: make bump V=0.2.0" && exit 1)
	sed -i '0,/^version = ".*"/{s//version = "$(V)"/}' Cargo.toml
	sed -i 's|<releases>|<releases>\n    <release version="$(V)" date="'"$$(date -u +%F)"'"/>|' assets/$(APP_ID).metainfo.xml
	cargo update --workspace
	git add Cargo.toml Cargo.lock assets/$(APP_ID).metainfo.xml
	git commit -m "Bump version to $(V)"
	git tag "v$(V)"
	@echo "Bumped to v$(V). Push with: git push origin main --tags"

run:
	$(DEV_ENV) cargo run

test:
	cargo test

# Single-threaded, so the samples do not compete for the machine.
perf: build-release
	BNKLAUNCH_BIN=$(RELEASE_BIN) cargo test --profile perf -- --ignored --nocapture --test-threads=1 perf_gate

perf-update: build-release
	BNKLAUNCH_BIN=$(RELEASE_BIN) BNKLAUNCH_PERF_UPDATE=1 cargo test --profile perf -- --ignored --nocapture --test-threads=1 perf_gate

scan-bench:
	cargo test --profile perf -- --ignored --nocapture --test-threads=1 startup_stages

# Needs a kernel that allows io_uring.
stall-report:
	cargo test -- --ignored --nocapture --test-threads=1 stall_report

screenshot:
	cargo test -- --ignored --nocapture write_screenshot

frame-update:
	BNKLAUNCH_FRAME_UPDATE=1 cargo test -- --nocapture the_frame_matches_its_reference

test-install:
	sh .github/scripts/test-install.sh

test-abi:
	sh .github/scripts/test-abi.sh

check: fmt-check clippy test test-install test-abi

clean:
	cargo clean
