#!/usr/bin/env bash
# What Linux can check of the Windows installer scripts, which only run on a Windows runner:
# the build script parses, packages NSIS alone, from hostname.exe stubs under both binary names,
# and the update scenario runs the installer with the in-app updater's switches.
set -euo pipefail
ROOT=$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)
BUILD=$ROOT/scripts/windows-installer-build.sh
TEST=$ROOT/scripts/windows-installer-path-test.ps1
FAILS=0
fail() { echo "FAIL: $*" >&2; FAILS=$((FAILS + 1)); }

test_build_script_parses() {
  [[ -f $BUILD ]] || { fail "no scripts/windows-installer-build.sh"; return 0; }
  [[ -x $BUILD ]] || fail "scripts/windows-installer-build.sh is not executable"
  bash -n "$BUILD" || fail "scripts/windows-installer-build.sh does not parse"
}

test_build_script_packages_nsis_only() {
  [[ -f $BUILD ]] || return 0
  grep -qE 'cargo packager --config .* --formats nsis$' "$BUILD" || fail "the build script does not package nsis alone"
  grep -qF 'System32/hostname.exe' "$BUILD" || fail "the stubs are not copies of hostname.exe"
  grep -qF 'dbento-app.exe' "$BUILD" && grep -qF 'dbento.exe' "$BUILD" || fail "the stubs lack a binary name"
}

test_path_test_exists() {
  [[ -f $TEST ]] || fail "no scripts/windows-installer-path-test.ps1"
}

# The update scenario must run the installer the way the in-app updater does, so its switches
# are read from hand_off_installer and must match the scenario's, in order. A switch named by a
# constant is looked up in the update module.
test_update_scenario_uses_the_updaters_switches() {
  local update=$ROOT/crates/dbento-core/src/update arg value want='' got
  while read -r arg; do
    value=$arg
    [[ $arg == '"'* ]] || value=$(sed -n "s/^const $arg: &str = \(\"[^\"]*\"\);\$/\1/p" "$update/mod.rs")
    [[ -n $value ]] || { fail "the switch $arg of hand_off_installer has no value in update/mod.rs"; return 0; }
    value=${value#\"}
    want+="${value%\"} "
  done < <(sed -n '/fn hand_off_installer/,/^}/{/let args = vec!\[/p}' "$update/apply.rs" \
    | { grep -oE 'OsString::from\([^)]*\)' || true; } | sed -E 's/OsString::from\((.*)\)/\1/')
  [[ -n $want ]] || { fail "no installer switches found in hand_off_installer"; return 0; }
  [[ -f $TEST ]] || return 0
  got=$(sed -n 's/^\$UpdaterArgs = @(\(.*\))$/\1/p' "$TEST" | { grep -oE "'[^']*'" || true; } | tr -d "'" | tr '\n' ' ')
  [[ $got == "$want" ]] || fail "the update scenario's switches ($got) differ from hand_off_installer's ($want)"
}

for t in $(declare -F | awk '{print $3}' | grep '^test_'); do "$t"; done
if ((FAILS > 0)); then echo "$FAILS failure(s)" >&2; exit 1; fi
echo "windows installer script tests passed"
