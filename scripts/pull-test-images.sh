#!/usr/bin/env bash
# Pre-pull the Docker Hub test images: mirror first, retagged to the docker.io name, then Hub,
# each with backoff retries; a not-found answer moves on at once. Usage: pull-test-images.sh [LIST]
set -euo pipefail

ROOT=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)
DOCKER=${DOCKER:-docker}
MIRROR=${MIRROR:-mirror.gcr.io}
PULL_ATTEMPTS=${PULL_ATTEMPTS:-4}
PULL_DELAY=${PULL_DELAY:-5}

usage() { echo "pull-test-images: $*" >&2; exit 2; }

(($# <= 1)) || usage "at most one argument, the image list"
LIST=${1:-$ROOT/crates/dbento-testkit/images.txt}
[[ -f $LIST ]] || usage "no image list at $LIST"

# Read and validate the whole list first, so a bad line exits before anything is pulled.
images=()
while IFS= read -r line || [[ -n $line ]]; do
  line=${line//$'\r'/}
  line="${line#"${line%%[![:space:]]*}"}"
  line="${line%"${line##*[![:space:]]}"}"
  [[ -z $line || $line == \#* ]] && continue
  [[ $line == docker.io/* ]] || usage "not a docker.io image: $line"
  images+=("$line")
done <"$LIST"
((${#images[@]} > 0)) || usage "no image listed in $LIST"

"$DOCKER" info || true
df -h /

# Pull one ref with retries; a not-found answer is final. Returns 0 on success.
pull() {
  local ref=$1 delay=$PULL_DELAY attempt out
  for ((attempt = 1; attempt <= PULL_ATTEMPTS; attempt++)); do
    if out=$("$DOCKER" pull "$ref" 2>&1); then
      echo "$out"
      return 0
    fi
    echo "$out" >&2
    if grep -qiE 'not found|manifest unknown' <<<"$out"; then
      return 1
    fi
    if ((attempt < PULL_ATTEMPTS)); then
      echo "pull $ref failed (attempt $attempt of $PULL_ATTEMPTS), retrying in ${delay}s" >&2
      sleep "$delay"
      delay=$((delay * 2))
    fi
  done
  return 1
}

failed=()
for image in "${images[@]}"; do
  if "$DOCKER" image inspect "$image" >/dev/null 2>&1; then
    echo "present: $image"
    continue
  fi
  mirrored=$MIRROR/${image#docker.io/}
  if pull "$mirrored"; then
    "$DOCKER" tag "$mirrored" "$image"
    "$DOCKER" rmi "$mirrored" >/dev/null
    echo "pulled: $image (from $MIRROR)"
  elif pull "$image"; then
    echo "pulled: $image (from Docker Hub)"
  else
    failed+=("$image")
  fi
done

for image in "${failed[@]}"; do
  echo "failed: $image" >&2
done
((${#failed[@]} == 0))
