#!/usr/bin/env bash
# Build the Windows NSIS installer around stub binaries, so a runner can exercise the
# installer's own steps without compiling the app. Git Bash on Windows only.
# Usage: windows-installer-build.sh OUT_DIR; prints the installer's path.
set -euo pipefail

ROOT=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)
(($# == 1)) || { echo "usage: windows-installer-build.sh OUT_DIR" >&2; exit 2; }
OUT=$(cygpath -u "$1")
mkdir -p "$OUT/bin"

# Any small console program stands in for the app and the CLI: the scenarios never run them.
for name in dbento-app.exe dbento.exe; do
  cp "$(cygpath -u "$SYSTEMROOT")/System32/hostname.exe" "$OUT/bin/$name"
done
: >"$OUT/THIRD-PARTY-NOTICES.html"

cd "$ROOT"
config=$(cygpath -w "$OUT/packager-config.json")
cargo xtask packager-config --out-dir "$(cygpath -w "$OUT")" --output "$config" \
  --notices "$(cygpath -w "$OUT/THIRD-PARTY-NOTICES.html")"
# The generated config points at the release build; the stubs take its place. pwsh edits the
# JSON because jq is not promised on the runner image.
CONFIG=$config BINARIES=$(cygpath -w "$OUT/bin") pwsh -NoProfile -NonInteractive -Command '
  $ErrorActionPreference = "Stop"
  $c = Get-Content -Raw -LiteralPath $env:CONFIG | ConvertFrom-Json
  $c.binariesDir = $env:BINARIES
  [IO.File]::WriteAllText($env:CONFIG, ($c | ConvertTo-Json -Depth 50))'
cargo packager --config "$config" --formats nsis

installers=("$OUT"/*-setup.exe)
[[ ${#installers[@]} == 1 && -f ${installers[0]} ]] || { echo "windows-installer-build: no single installer in $OUT" >&2; exit 1; }
cygpath -w "${installers[0]}"
