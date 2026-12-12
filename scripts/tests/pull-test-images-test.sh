#!/usr/bin/env bash
# Offline checks of the test-image pre-pull: a fake docker logs every call and fails on cue.
set -euo pipefail
ROOT=$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)
SCRIPT=$ROOT/scripts/pull-test-images.sh
WORK=$(mktemp -d)
trap 'command rm -rf "$WORK"' EXIT
FAILS=0
fail() { echo "FAIL: $*" >&2; FAILS=$((FAILS + 1)); }

# The fake docker: `image inspect` succeeds for refs in $WORK/present; each `pull REF` pops the
# first "REF outcome" line from $WORK/outcomes (ok, notfound, 503, 429; no line means ok).
mkdir -p "$WORK/bin"
cat >"$WORK/bin/docker" <<'EOF'
#!/usr/bin/env bash
echo "$*" >>"$FAKE/log"
case "$1" in
  info) exit 0 ;;
  image) grep -qxF "$3" "$FAKE/present" 2>/dev/null; exit ;;
  tag | rmi) exit 0 ;;
  pull)
    line=$(grep -nm1 "^$2 " "$FAKE/outcomes" 2>/dev/null || true)
    [[ -z $line ]] && exit 0
    sed -i "${line%%:*}d" "$FAKE/outcomes"
    case "${line##* }" in
      ok) exit 0 ;;
      notfound) echo "Error response from daemon: manifest for $2 not found: manifest unknown" >&2; exit 1 ;;
      503) echo "Error response from daemon: received unexpected HTTP status: 503 Service Unavailable" >&2; exit 1 ;;
      429) echo "toomanyrequests: You have reached your pull rate limit." >&2; exit 1 ;;
    esac ;;
esac
exit 0
EOF
chmod +x "$WORK/bin/docker"

# Run the script on a fresh fake with LIST contents $1; sets $status, $out and $log.
run() {
  export FAKE=$WORK/case; command rm -rf "$FAKE"; mkdir -p "$FAKE"
  : >"$FAKE/log"; : >"$FAKE/present"; : >"$FAKE/outcomes"
  printf '%s' "${PRESENT:-}" >"$FAKE/present"
  printf '%s' "${OUTCOMES:-}" >"$FAKE/outcomes"
  printf '%s' "$1" >"$FAKE/list"
  status=0
  out=$(DOCKER="$WORK/bin/docker" PULL_DELAY=0 PULL_ATTEMPTS=3 MIRROR=mirror.test \
    bash "$SCRIPT" "$FAKE/list" 2>&1) || status=$?
  log=$(cat "$FAKE/log")
}
pulls() { grep -c "^pull $1\$" <<<"$log" || true; }

A=docker.io/library/alpine:3.24
M=mirror.test/library/alpine:3.24
B=docker.io/motoserver/moto:5.2.5
MB=mirror.test/motoserver/moto:5.2.5

test_present_image_is_skipped() {
  PRESENT=$A$'\n' run "$A"$'\n'
  [[ $status == 0 ]] || fail "present: status $status: $out"
  [[ $(pulls "$M") == 0 && $(pulls "$A") == 0 ]] || fail "present image was pulled: $log"
}

test_mirror_success_tags_and_removes_the_mirror_name() {
  run "$A"$'\n'
  [[ $status == 0 ]] || fail "mirror ok: status $status: $out"
  grep -qxF "tag $M $A" <<<"$log" || fail "no retag: $log"
  grep -qxF "rmi $M" <<<"$log" || fail "no rmi of the mirror name: $log"
  [[ $(pulls "$A") == 0 ]] || fail "hub pulled after a mirror hit: $log"
}

test_mirror_not_found_goes_to_hub_without_retry() {
  OUTCOMES="$M notfound"$'\n' run "$A"$'\n'
  [[ $status == 0 ]] || fail "notfound: status $status: $out"
  [[ $(pulls "$M") == 1 ]] || fail "mirror not-found was retried: $log"
  [[ $(pulls "$A") == 1 ]] || fail "hub not pulled once: $log"
}

test_mirror_429_is_retried_then_succeeds() {
  OUTCOMES="$M 429"$'\n'"$M ok"$'\n' run "$A"$'\n'
  [[ $status == 0 ]] || fail "429: status $status: $out"
  [[ $(pulls "$M") == 2 && $(pulls "$A") == 0 ]] || fail "429 retry: $log"
}

test_mirror_5xx_exhausts_attempts_then_hub() {
  OUTCOMES="$M 503"$'\n'"$M 503"$'\n'"$M 503"$'\n' run "$A"$'\n'
  [[ $status == 0 ]] || fail "5xx: status $status: $out"
  [[ $(pulls "$M") == 3 && $(pulls "$A") == 1 ]] || fail "5xx attempts: $log"
}

test_both_failing_exits_1_names_the_image_and_continues() {
  OUTCOMES="$M notfound"$'\n'"$A notfound"$'\n' run "$A"$'\n'"$B"$'\n'
  [[ $status == 1 ]] || fail "both fail: status $status: $out"
  grep -qxF "failed: $A" <<<"$out" || fail "failed image not named: $out"
  [[ $(pulls "$A") == 1 ]] || fail "hub not-found was retried: $log"
  [[ $(pulls "$MB") == 1 ]] || fail "the next image was not pulled: $log"
}

test_comments_blanks_and_crlf_are_ignored() {
  run "# a comment"$'\n\n'"$A"$'\r\n'"   "$'\n'
  [[ $status == 0 ]] || fail "comments: status $status: $out"
  [[ $(pulls "$M") == 1 ]] || fail "trimmed line not pulled as $M: $log"
}

test_short_name_is_a_usage_error() {
  run "alpine:3.24"$'\n'
  [[ $status == 2 ]] || fail "short name: status $status: $out"
  ! grep -q '^pull ' <<<"$log" || fail "pulled despite a bad list: $log"
}

test_empty_or_missing_list_is_a_usage_error() {
  run "# only a comment"$'\n'
  [[ $status == 2 ]] || fail "empty list: status $status"
  status=0
  DOCKER="$WORK/bin/docker" bash "$SCRIPT" "$WORK/no-such-list" >/dev/null 2>&1 || status=$?
  [[ $status == 2 ]] || fail "missing list: status $status"
}

test_default_list_is_the_testkit_file() {
  status=0
  out=$(DOCKER="$WORK/bin/docker" PULL_DELAY=0 FAKE=$WORK/case bash -c \
    'mkdir -p "$FAKE"; : >"$FAKE/log"; : >"$FAKE/outcomes"; : >"$FAKE/present"; bash "$0"' "$SCRIPT" 2>&1) || status=$?
  [[ $status == 0 ]] || fail "default list: status $status: $out"
  grep -qxF "pull mirror.gcr.io/library/postgres:17-alpine" "$WORK/case/log" || fail "default list or mirror not used"
}

for t in $(declare -F | awk '{print $3}' | grep '^test_'); do "$t"; done
if ((FAILS > 0)); then echo "$FAILS failure(s)" >&2; exit 1; fi
echo "pull-test-images tests passed"
