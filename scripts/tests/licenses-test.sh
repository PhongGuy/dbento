#!/usr/bin/env bash
# Checks that the licence gate is wired in: `make check` runs it offline on both lockfiles, the
# shared allow list stays permissive, every other licence is a commented per-crate exception,
# and deny.toml grants exactly the licences the third-party notices page accepts.
set -euo pipefail
ROOT=$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)
DENY=$ROOT/deny.toml
ABOUT=$ROOT/about.toml
FAILS=0
fail() { echo "FAIL: $*" >&2; FAILS=$((FAILS + 1)); }

# The body of one top-level array in a TOML file, without comments or blank lines.
array_body() {
  awk -v key="$2" '$0 == key " = [" { on = 1; next } on && /^\]/ { on = 0 } on && !/^[[:space:]]*(#|$)/' "$1"
}

test_check_runs_licenses() {
  local prereqs
  prereqs=$(grep -E '^check:' "$ROOT/Makefile" | sed 's/^check:[[:space:]]*//')
  [[ " $prereqs " == *" licenses "* ]] || fail "check does not run licenses: $prereqs"
  grep -qE '^\.PHONY:.* licenses( |$)' "$ROOT/Makefile" || fail "licenses is not .PHONY"
}

# Both workspaces, every feature, and offline: the licence data comes from the fetched crates.
test_licenses_covers_both_lockfiles_offline() {
  local got
  got=$(make -s -n -C "$ROOT" licenses CARGO=cargo LOCKED= 2>&1) || { fail "make -n licenses: $got"; return 0; }
  grep -qxE 'cargo deny --offline +--all-features check licenses' <<<"$got" || fail "no root licence run: $got"
  grep -qxE 'cargo deny --offline +--all-features --manifest-path tools/dbento-pilot/Cargo.toml check licenses' <<<"$got" \
    || fail "no pilot licence run: $got"
}

# Copyleft and unusual licences never go in the shared list; they are granted crate by crate.
test_allow_list_is_permissive_only() {
  grep -qxF '[licenses]' "$DENY" || { fail "deny.toml has no [licenses] section"; return 0; }
  local allow bad
  allow=$(array_body "$DENY" allow)
  [[ -n $allow ]] || fail "deny.toml has an empty licence allow list"
  bad=$(grep -vxE '    "(MIT|Apache-2\.0|BSD-2-Clause|BSD-3-Clause|ISC|Zlib|0BSD)",' <<<"$allow" || true)
  [[ -z $bad ]] || fail "allow list has a licence that needs a per-crate exception: $bad"
}

# Each exception names one crate and its licences, under a comment that names those licences.
test_every_exception_is_one_crate_with_a_reason() {
  local entries bad lic
  entries=$(array_body "$DENY" exceptions)
  [[ -n $entries ]] || { fail "deny.toml has no licence exceptions"; return 0; }
  bad=$(grep -vxE '    \{ crate = "[A-Za-z0-9_-]+", allow = \["[A-Za-z0-9.+-]+"(, "[A-Za-z0-9.+-]+")*\] \},' <<<"$entries" || true)
  [[ -z $bad ]] || fail "malformed exception entries: $bad"
  for lic in $(grep -oE 'allow = \[[^]]*\]' <<<"$entries" | grep -oE '"[^"]+"' | tr -d '"' | sort -u); do
    awk '/^exceptions = \[/ { on = 1; next } on && /^\]/ { on = 0 } on && /^[[:space:]]*#/' "$DENY" | grep -qF "$lic" \
      || fail "no comment gives a reason for $lic"
  done
}

# cargo-about renders the notices page and refuses unaccepted licences; the two lists must match.
test_deny_grants_what_the_notices_accept() {
  local granted accepted
  granted=$( (array_body "$DENY" allow; array_body "$DENY" exceptions | grep -oE 'allow = \[[^]]*\]') \
    | grep -oE '"[^"]+"' | tr -d '"' | sort -u)
  accepted=$(array_body "$ABOUT" accepted | grep -oE '"[^"]+"' | tr -d '"' | sort -u)
  [[ $granted == "$accepted" ]] || fail "deny.toml and about.toml differ: $(diff <(echo "$granted") <(echo "$accepted") | grep '^[<>]' | tr '\n' ' ')"
}

for t in $(declare -F | awk '{print $3}' | grep '^test_'); do "$t"; done
if ((FAILS > 0)); then echo "$FAILS failure(s)" >&2; exit 1; fi
echo "licenses tests passed"
