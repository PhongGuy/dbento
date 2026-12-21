# One command surface for contributors and CI: bare `make` installs Dbento, `make demo` opens
# it on a prefilled demo workspace, and `make check` is the full merge gate.
CARGO ?= cargo
# Build jobs for install and demo, low enough to leave room for other work on the machine.
JOBS ?= 4
# Install root (binaries in PREFIX/bin), taken only from `make PREFIX=...`, never from the environment.
PREFIX :=
# Extra cargo flags for the lint and test targets; CI passes `LOCKED=--locked` so a stale
# Cargo.lock fails the gate, while a local `make check` may still refresh the lock.
LOCKED :=

.DEFAULT_GOAL := install
.PHONY: install uninstall demo advisories licenses check fmt fmt-check lint test pilot-check pilot-timing timing-guard icons-check windows-check xwin-check xwin-build notices-check script-test workspace-deps host-features each-feature package clean workflows-lint screenshots

install:
	CARGO="$(CARGO)" JOBS="$(JOBS)" DBENTO_PREFIX="$(PREFIX)" scripts/install.sh install

uninstall:
	CARGO="$(CARGO)" DBENTO_PREFIX="$(PREFIX)" scripts/install.sh uninstall

demo:
	CARGO="$(CARGO)" CARGO_BUILD_JOBS="$(JOBS)" scripts/demo.sh

check: advisories licenses fmt-check lint test workspace-deps host-features

# RustSec advisories and yanked crates in both lockfiles, policy in deny.toml. It fetches the
# advisory database each run, so it needs the network and fails loudly when the fetch fails.
advisories:
	$(CARGO) deny check advisories
	$(CARGO) deny $(PILOT) check advisories

# Crate licences in both lockfiles against the policy in deny.toml. The check itself runs offline
# on the fetched crates, so only the fetch touches the network.
licenses:
	$(CARGO) fetch $(LOCKED)
	$(CARGO) fetch $(LOCKED) $(PILOT)
	$(CARGO) deny --offline $(LOCKED) --all-features check licenses
	$(CARGO) deny --offline $(LOCKED) --all-features $(PILOT) check licenses

fmt:
	$(CARGO) fmt

fmt-check:
	$(CARGO) fmt --check

lint:
	$(CARGO) clippy $(LOCKED) --all-targets --all-features -- -Dwarnings

# The URL variables the shared servers set, plus SQL Server's stock-certificate flag; the testkit
# pass unsets them all to use its own containers.
TEST_URLS := DBENTO_PG_URL DBENTO_MYSQL_URL DBENTO_MARIADB_URL DBENTO_MONGO_URL DBENTO_REDIS_URL DBENTO_DYNAMO_URL DBENTO_SURREAL_URL DBENTO_MSSQL_URL DBENTO_MSSQL_STOCK_CERT

# The workspace runs on one shared server per engine, owned by this recipe's shell and removed on
# any exit; the testkit then runs alone on per-test containers so their start paths stay tested.
test:
	@owner=$$$$; \
	down() { $(CARGO) xtask test-servers down --owner "$$owner"; }; \
	trap down EXIT; trap 'exit 130' INT; trap 'exit 143' TERM; \
	exports=$$($(CARGO) xtask test-servers up --owner "$$owner") || exit; \
	eval "$$exports"; \
	env -u WAYLAND_DISPLAY -u DISPLAY $(CARGO) test $(LOCKED) --workspace; status=$$?; \
	down || { [ "$$status" -ne 0 ] || status=1; }; \
	env -u WAYLAND_DISPLAY -u DISPLAY $(addprefix -u ,$(TEST_URLS)) $(CARGO) test $(LOCKED) -p dbento-testkit --all-features; kit=$$?; \
	[ "$$status" -ne 0 ] || status=$$kit; \
	exit "$$status"

# Each engine feature alone (the powerset rebuilds DuckDB per combination), warnings fatal so
# code one feature needs stays gated on it; clippy then covers the tests at no features.
# Hack takes no $(LOCKED): dropping dev-dependencies rewrites the lock, and hack restores it.
FEATURE_CRATES := -p dbento-core -p dbento-cli -p dbento-mcp
each-feature:
	RUSTFLAGS=-Dwarnings $(CARGO) hack check --each-feature --no-dev-deps $(FEATURE_CRATES)
	$(CARGO) clippy $(LOCKED) --no-default-features --all-targets $(FEATURE_CRATES) -- -Dwarnings

# The pilot package sits outside the workspace, with its own lock, so the gate never builds it.
PILOT := --manifest-path tools/dbento-pilot/Cargo.toml
# Extra libtest skips; CI passes the session-mode scenarios, which need KDE's KWin and bwrap.
PILOT_SKIP :=
pilot-check:
	$(CARGO) fmt --check $(PILOT)
	$(CARGO) clippy $(LOCKED) $(PILOT) --all-targets --all-features -- -Dwarnings
	$(CARGO) build $(LOCKED) -p dbento-app --bin dbento-app --profile timing
	env -u WAYLAND_DISPLAY -u DISPLAY $(CARGO) test $(LOCKED) $(PILOT) -- --skip wheel_scroll_headless --skip wheel_scroll_session $(PILOT_SKIP)

# The two wheel recordings, which wait for a quiet machine and refuse a loaded one. A measured
# pass stamps the committed tree it ran on, which `timing-guard` asks for.
pilot-timing:
	$(CARGO) build -p dbento-app --bin dbento-app --profile timing
	tree=$$(scripts/timing-guard.sh tree) && \
	env -u WAYLAND_DISPLAY -u DISPLAY $(CARGO) test $(PILOT) --test wheel_scroll -- --exact wheel_scroll_headless wheel_scroll_session && \
	scripts/timing-guard.sh stamp "$$tree"

# Fails when a grid, scroll or render change since BASE (default origin/master) has no stamp.
timing-guard:
	scripts/timing-guard.sh

icons-check:
	$(CARGO) xtask icons --check

# CI must fail when the cross compiler is missing; a local run only skips and names it.
# A CI value that spells false counts as unset.
windows-check:
	$(CARGO) xtask check-windows $(if $(filter-out false False FALSE 0 no,$(strip $(CI))),--require)

# Local msvc cross-checks from Linux through cargo-xwin. Not in `make check`; a Windows host
# builds the shipping binaries.
XWIN_TARGET := x86_64-pc-windows-msvc
XWIN := $(CARGO) xwin
XWIN_LOCKED := --locked --target $(XWIN_TARGET)
XWIN_SHELL_FEATURES := --no-default-features --features dbento-core/keychain
XWIN_CORE := -p dbento-core --no-default-features --features keychain,update
# PostgreSQL's msvc VA_ARGS_NARGS needs cl.exe's traditional preprocessor, so clang-cl gets a
# forced-in portable definition, and pg_query's generic-msvc.h pointer mismatches stay warnings
# as under cl.exe. The hyphenated name reaches only msvc C builds.
# libduckdb-sys builds with DUCKDB_BUILD_LIBRARY, so DUCKDB_API is dllexport; the static-build
# define empties it for this static link.
XWIN_ENV = $(if $(filter-out 1,$(words $(CURDIR))),$(error xwin needs a checkout path without a space, since cc splits CFLAGS on whitespace: $(CURDIR))) \
	env 'CFLAGS_$(XWIN_TARGET)=/FI$(CURDIR)/scripts/xwin/pg-query-clang-cl.h -Wno-error=incompatible-pointer-types' \
	'CXXFLAGS_$(XWIN_TARGET)=-DDUCKDB_STATIC_BUILD'

# What CI's Windows job compiles and lints: the core clippy, the shipped CLI and app, and the
# test binaries it runs, one package per test build as CI does. Running the tests needs Windows.
xwin-check:
	$(XWIN_ENV) $(XWIN) clippy $(XWIN_LOCKED) $(XWIN_CORE) --lib --tests -- -Dwarnings
	$(XWIN_ENV) $(XWIN) check $(XWIN_LOCKED) -p dbento-cli -p dbento-app $(XWIN_SHELL_FEATURES)
	$(XWIN_ENV) $(XWIN) check $(XWIN_LOCKED) $(XWIN_CORE) --lib --test integration
	$(XWIN_ENV) $(XWIN) check $(XWIN_LOCKED) -p dbento-cli $(XWIN_SHELL_FEATURES) --test integration
	$(XWIN_ENV) $(XWIN) check $(XWIN_LOCKED) -p dbento-app $(XWIN_SHELL_FEATURES) --test integration
	$(XWIN_ENV) $(XWIN) check $(XWIN_LOCKED) -p dbento-workspace --test integration

# Release-style build with the xwin-release profile (placeholder shaders, see Cargo.toml); not for shipping.
xwin-build:
	$(XWIN_ENV) $(XWIN) build --profile xwin-release $(XWIN_LOCKED) -p dbento-cli -p dbento-app -p xtask

# cargo-about runs --offline, so fetch first: a fresh CI checkout has no crate sources yet.
notices-check:
	$(CARGO) fetch --locked
	$(CARGO) xtask notices --check

# dbento-workspace and dbento-rules must stay free of drivers, tokio and toml_edit on every target.
workspace-deps:
	CARGO="$(CARGO)" LOCKED="$(LOCKED)" scripts/workspace-deps.sh

# A narrower cargo selection must resolve the DuckDB and pg_query build scripts like the workspace
# does, or it compiles DuckDB's C++ a second time in the same target.
host-features:
	CARGO="$(CARGO)" LOCKED="$(LOCKED)" scripts/host-features.sh

# Every bash suite under scripts/tests, each in its own bash so one cannot leak state into the next.
script-test:
	@set -e; for t in scripts/tests/*-test.sh; do echo "== $$t"; bash "$$t"; done

# Linux CLI tarball, .deb and AppImage, each verified, in target/dist/linux.
package:
	CARGO="$(CARGO)" CARGO_BUILD_JOBS="$(JOBS)" scripts/package-linux.sh

# The README screenshots in assets/screenshots, shot under gpui-pilot from the demo workspace.
screenshots:
	CARGO="$(CARGO)" scripts/screenshots.sh

clean:
	$(CARGO) clean

workflows-lint:
	scripts/actionlint.sh
