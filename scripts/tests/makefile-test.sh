#!/usr/bin/env bash
# Checks on the Makefile recipes that change with the environment, read from make -n.
set -euo pipefail
ROOT=$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)
FAILS=0
fail() { echo "FAIL: $*" >&2; FAILS=$((FAILS + 1)); }

# The recipe make would run for windows-check under the given environment assignments.
windows_check() { env -u CI "$@" make -s -n -C "$ROOT" windows-check CARGO=cargo; }

# Only a CI value that means true makes a missing cross compiler fatal.
test_windows_check_requires_the_compiler_only_when_ci_is_true() {
  local v got
  for v in true 1 yes; do
    got=$(windows_check CI=$v)
    [[ $got == "cargo xtask check-windows --require" ]] || fail "CI=$v: $got"
  done
  for v in false 0 no ""; do
    got=$(windows_check CI=$v)
    [[ $got == "cargo xtask check-windows " || $got == "cargo xtask check-windows" ]] || fail "CI=$v: $got"
  done
  got=$(windows_check)
  [[ $got == "cargo xtask check-windows " || $got == "cargo xtask check-windows" ]] || fail "CI unset: $got"
}

# The msvc cross-build recipes force the pg_query header in, and relax the pointer-type error
# clang-cl raises in its generic-msvc.h, only under the msvc target's own CFLAGS name, never
# plain CFLAGS (which would reach host build scripts too).
test_xwin_recipes_scope_the_pg_query_header_to_msvc() {
  local target got header="$ROOT/scripts/xwin/pg-query-clang-cl.h"
  [[ -f $header ]] || fail "missing $header"
  for target in xwin-check xwin-build; do
    got=$(make -s -n -C "$ROOT" "$target" CARGO=cargo 2>&1) || true
    [[ $got == *"'CFLAGS_x86_64-pc-windows-msvc=/FI$header -Wno-error=incompatible-pointer-types'"* ]] || fail "$target: $got"
    [[ $got != *" CFLAGS="* && $got != "CFLAGS="* ]] || fail "$target sets plain CFLAGS: $got"
  done
}

# cc splits CFLAGS on whitespace, so a checkout path with a space must stop the recipe loudly.
test_xwin_recipes_refuse_a_path_with_a_space() {
  local target got
  for target in xwin-check xwin-build; do
    if got=$(make -s -n -C "$ROOT" "$target" CARGO=cargo 'CURDIR=/tmp/a b' 2>&1); then
      fail "$target accepted a path with a space: $got"
    fi
    [[ $got == *"space"* ]] || fail "$target: $got"
  done
}

# The msvc cross-build compiles DuckDB, and the static-build define that clang-cl needs reaches
# only msvc C++ builds, never plain CXXFLAGS. xwin-build keeps the default features (DuckDB).
test_xwin_recipes_build_duckdb_statically_for_msvc() {
  local target got
  for target in xwin-check xwin-build; do
    got=$(make -s -n -C "$ROOT" "$target" CARGO=cargo 2>&1) || true
    [[ $got == *"'CXXFLAGS_x86_64-pc-windows-msvc=-DDUCKDB_STATIC_BUILD'"* ]] || fail "$target: $got"
    [[ $got != *" CXXFLAGS="* && $got != "CXXFLAGS="* ]] || fail "$target sets plain CXXFLAGS: $got"
  done
  got=$(make -s -n -C "$ROOT" xwin-build CARGO=cargo 2>&1) || true
  [[ $got == *"--locked --target x86_64-pc-windows-msvc -p dbento-cli -p dbento-app -p xtask"* ]] \
    || fail "xwin-build package set: $got"
  [[ $got != *"--no-default-features"* ]] || fail "xwin-build drops default features (DuckDB): $got"
}

# The arguments after `cargo <cmd> --locked` in the run of the named ci.yml step, one-line or
# folded (`run: >-`).
ci_run_args() {
  local name=$1 cmd=$2
  awk -v name="- name: $name" '
    index($0, name) { found = 1; next }
    found && /^ *run: >-$/ { folded = 1; next }
    found && !folded && /^ *run: / { sub(/^ *run: /, ""); text = $0; exit }
    folded && (/^ *- name:/ || /^ *#/ || /^ *$/) { exit }
    folded { sub(/^ +/, ""); text = text " " $0 }
    END { print text }
  ' "$ROOT/.github/workflows/ci.yml" |
    sed -E "s/^ *cargo $cmd --locked //"
}

# The compile-relevant arguments of a ci.yml cargo test step: the filters after `--` dropped.
ci_test_args() {
  ci_run_args "$1" test | sed -E 's/ --( .*)?$//'
}

# xwin-check compiles and lints what CI's Windows job does: the core clippy with -Dwarnings
# first, then the shipped CLI and app, then each test binary the job runs, with CI's arguments.
test_xwin_check_mirrors_the_ci_windows_job() {
  local got args step xw="cargo xwin"
  local tgt="--locked --target x86_64-pc-windows-msvc"
  local -a want=()
  args=$(ci_run_args "Core clippy" clippy)
  [[ $args == *"-- -Dwarnings" ]] || fail "ci.yml Core clippy not found or changed: $args"
  want+=("$xw clippy $tgt $args")
  args=$(ci_run_args "Build the CLI and the app" build)
  [[ $args == *"-p dbento-cli -p dbento-app"* ]] || fail "ci.yml build step not found: $args"
  want+=("$xw check $tgt $args")
  for step in "Core updater, ssh -G, parse stack, file identity and crash report tests" "CLI update tests" \
    "App update, add-to-workspace, script-save, state file and crash report tests" "Workspace text file tests"; do
    args=$(ci_test_args "$step")
    [[ $args == "-p "*"--test integration"* ]] || fail "ci.yml step '$step' not found: $args"
    want+=("$xw check $tgt $args")
  done
  got=$(make -s -n -C "$ROOT" xwin-check CARGO=cargo 2>&1) || true
  local -a lines
  mapfile -t lines <<<"$got"
  ((${#lines[@]} == ${#want[@]})) || fail "xwin-check runs ${#lines[@]} commands, want ${#want[@]}: $got"
  local i
  for i in "${!want[@]}"; do
    [[ ${lines[i]:-} == *"${want[i]}" ]] \
      || fail "xwin-check step $((i + 1)): want '${want[i]}', got '${lines[i]:-}'"
  done
  [[ $got != *RUSTFLAGS* ]] || fail "xwin-check sets RUSTFLAGS, which cargo-xwin overwrites: $got"
}

# Only the release-style cross-build uses the placeholder-shader profile; the shipping release
# profile never sees the override.
test_xwin_build_uses_its_own_profile() {
  local got
  got=$(make -s -n -C "$ROOT" xwin-build CARGO=cargo 2>&1) || true
  [[ $got == *"cargo xwin build --profile xwin-release "* ]] || fail "xwin-build: $got"
  got=$(make -s -n -C "$ROOT" xwin-check CARGO=cargo 2>&1) || true
  [[ $got == *"cargo xwin check "* && $got != *"--profile"* ]] || fail "xwin-check: $got"
  awk '/^\[profile\.release(\.|\])/,/^$/' "$ROOT/Cargo.toml" | grep -q gpui_renderer_d3d11 \
    && fail "the shipping release profile overrides gpui_renderer_d3d11"
  grep -q '^\[profile\.xwin-release\.package\.gpui_renderer_d3d11\]' "$ROOT/Cargo.toml" \
    || fail "no xwin-release override for gpui_renderer_d3d11"
}

for t in $(declare -F | awk '{print $3}' | grep '^test_'); do "$t"; done
if ((FAILS > 0)); then echo "$FAILS failure(s)" >&2; exit 1; fi
echo "makefile tests passed"
