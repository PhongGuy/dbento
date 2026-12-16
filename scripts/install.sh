#!/usr/bin/env bash
# Installs or uninstalls dbento and dbento-app for this OS: `install.sh install|uninstall`.
# Binaries go to ~/.local/bin, or DBENTO_PREFIX/bin; JOBS caps the build; DBENTO_INSTALL_OS
# overrides uname for tests; DBENTO_INSTALL_SKIP_CARGO=1 skips the binaries so tests can check
# the desktop entry alone.
set -euo pipefail

if [ $# -ne 1 ] || { [ "$1" != install ] && [ "$1" != uninstall ]; }; then
    echo "usage: $0 install|uninstall" >&2
    exit 2
fi
action=$1
root=$(cd "$(dirname "$0")/.." && pwd)
cargo=${CARGO:-cargo}
packages=(dbento-cli dbento-app)
names=(dbento dbento-app)
skip_cargo=${DBENTO_INSTALL_SKIP_CARGO:-}
os=${DBENTO_INSTALL_OS:-$(uname -s)}

# Only an explicit DBENTO_PREFIX moves the install; an exported PREFIX or cargo root never does.
prefixed=
if [ -n "${DBENTO_PREFIX:-}" ]; then
    prefix=$DBENTO_PREFIX
    case $prefix in /*) ;; *) prefix=$PWD/$prefix ;; esac
    prefixed=1
    bin=$prefix/bin
else
    bin=$HOME/.local/bin
fi
case $bin in /*) ;; *) bin=$PWD/$bin ;; esac

# Where an earlier `cargo install` put its copies, in cargo's own order of precedence.
if [ -n "${CARGO_INSTALL_ROOT:-}" ]; then
    cargo_bin=$CARGO_INSTALL_ROOT/bin
else
    cargo_bin=${CARGO_HOME:-$HOME/.cargo}/bin
fi
cargo_bin_real=$(cd "$cargo_bin" 2> /dev/null && pwd -P) || cargo_bin_real=$cargo_bin

# Exec quoted per the desktop entry spec. The string escape doubles each backslash that
# quoting adds, so a backslash becomes four and " ` $ get two in front; % is doubled.
exec_path=$(printf '%s' "$bin/dbento-app" | sed -e 's/\\/\\\\\\\\/g' -e 's/["`$]/\\\\&/g' -e 's/%/%%/g')

data=${XDG_DATA_HOME:-$HOME/.local/share}
desktop=$data/applications/dbento-app.desktop
hicolor=$data/icons/hicolor
manifest=$data/dbento/make-install.manifest
# hicolor has no 1024 directory, so the largest committed export is left out.
sizes=(16 24 32 48 64 128 256 512)
# The entry and scalable icon of earlier installs, removed so only one launcher remains.
old_files=("$data/applications/dbento.desktop" "$hicolor/scalable/apps/dbento.svg")

# Cache refreshers are optional and their failure never fails the install.
refresh_caches() {
    if command -v update-desktop-database > /dev/null; then
        update-desktop-database -q "$data/applications" 2> /dev/null || true
    fi
    # Only an existing user cache is refreshed: a new one would hide icons other apps add later.
    if command -v gtk-update-icon-cache > /dev/null && [ -f "$hicolor/icon-theme.cache" ]; then
        gtk-update-icon-cache -q -t "$hicolor" 2> /dev/null || true
    fi
}

sha256() {
    if command -v sha256sum > /dev/null; then sha256sum "$1"; else shasum -a 256 "$1"; fi | cut -c1-64
}

# The manifest holds one "<sha256> <path>" line per binary this script placed.
recorded_hash() {
    [ -f "$manifest" ] || return 0
    P=$1 awk 'substr($0, 66) == ENVIRON["P"] { print substr($0, 1, 64) }' "$manifest"
}

# Rewrites the manifest without the lines for the given paths, then appends $add_lines.
# An empty result removes the file.
rewrite_manifest() {
    local tmp
    mkdir -p "$(dirname "$manifest")"
    tmp=$(mktemp "$manifest.XXXXXX")
    if [ -f "$manifest" ]; then
        DROP=$(printf '%s\n' "$@") awk '
            BEGIN { n = split(ENVIRON["DROP"], d, "\n"); for (i = 1; i <= n; i++) drop[d[i]] = 1 }
            !(substr($0, 66) in drop)' "$manifest" > "$tmp"
    fi
    if [ -n "${add_lines:-}" ]; then printf '%s' "$add_lines" >> "$tmp"; fi
    if [ -s "$tmp" ]; then mv -f "$tmp" "$manifest"; else command rm -f "$tmp" "$manifest"; fi
}

# A cargo copy moves only when cargo built it from a local checkout, which `cargo install
# --list` shows as an absolute path; a crates.io or git copy is the user's to keep.
listing=
source_of() {
    sed -n "s/^$1 v[^ ]* (\(.*\)):\$/\1/p" <<< "$listing" | sed -n 1p
}
is_listed() { grep -q "^$1 v" <<< "$listing"; }
movable() {
    [ -z "$prefixed" ] || return 1
    case $(source_of "$1") in /*) return 0 ;; *) return 1 ;; esac
}

# Whether the symlink $1 resolves to the cargo copy of binary $2, relative links included.
links_to_cargo_copy() {
    local raw dir
    raw=$(readlink "$1")
    case $raw in /*) ;; *) raw=$(dirname "$1")/$raw ;; esac
    dir=$(cd "$(dirname "$raw")" 2> /dev/null && pwd -P) || return 1
    [ "$dir/$(basename "$raw")" = "$cargo_bin_real/$2" ]
}

stage=
# The binaries folder as the user would type it, and the line that puts it on PATH. The hints
# show a literal ~ for the user to read.
show_bin=$bin
path_expr=$bin
# shellcheck disable=SC2088
case $bin in "$HOME"/*)
    show_bin="~/${bin#"$HOME"/}"
    path_expr="\$HOME/${bin#"$HOME"/}"
    ;;
esac

# shellcheck disable=SC2088
path_hint() {
    local entry file
    local IFS=:
    for entry in $PATH; do
        [ "${entry%/}" = "$bin" ] && return 0
    done
    case $(basename "${SHELL:-sh}") in
    fish)
        echo "$show_bin is not on your PATH. Add it once by running this in fish:"
        echo "    fish_add_path $show_bin"
        return 0
        ;;
    zsh)
        if [ "$os" = Darwin ]; then file=.zprofile; else file=.zshrc; fi
        if [ -n "${ZDOTDIR:-}" ]; then file=$ZDOTDIR/$file; else file="~/$file"; fi
        ;;
    bash)
        if [ "$os" = Darwin ]; then file="~/.bash_profile"; else file="~/.bashrc"; fi
        ;;
    *) file="~/.profile" ;;
    esac
    echo "$show_bin is not on your PATH. Add this line to $file:"
    echo "    export PATH=\"$path_expr:\$PATH\""
    echo "Then open a new shell, or run that line and hash -r in this one."
}

# Builds both packages into a staging folder beside the target, then renames each binary into
# place, so a failed build changes nothing and a symlink at the target is replaced, not followed.
install_binaries() {
    local i n t refused=
    listing=$("$cargo" install --list 2> /dev/null || true)
    for i in "${!names[@]}"; do
        n=${names[$i]}
        t=$bin/$n
        if [ -L "$t" ]; then
            links_to_cargo_copy "$t" "$n" && movable "${packages[$i]}" && continue
            echo "$t is a symlink to $(readlink "$t"), which make install does not overwrite." >&2
            echo "Remove it and run make install again: rm \"$t\"" >&2
            refused=1
        elif [ -e "$t" ] && [ ! -f "$t" ]; then
            echo "$t is not a regular file; remove it and run make install again: rm -r \"$t\"" >&2
            refused=1
        fi
    done
    [ -z "$refused" ] || exit 1

    mkdir -p "$bin"
    stage=$(mktemp -d "$bin/.dbento-install.XXXXXX")
    trap 'command rm -rf "$stage"' EXIT
    for p in "${packages[@]}"; do
        CARGO_BUILD_JOBS=${JOBS:-4} "$cargo" install --locked --root "$stage" --path "$root/crates/$p"
    done
    add_lines=
    for n in "${names[@]}"; do
        t=$bin/$n
        if [ -f "$t" ] && [ ! -L "$t" ] && [ "$(recorded_hash "$t")" != "$(sha256 "$t")" ]; then
            echo "Replacing $t, which make install did not place."
        fi
        mv -f "$stage/bin/$n" "$t"
        add_lines+="$(sha256 "$t") $t"$'\n'
    done
    rewrite_manifest "${names[@]/#/$bin/}"
    command rm -rf "$stage"
    trap - EXIT

    for i in "${!packages[@]}"; do
        p=${packages[$i]}
        is_listed "$p" || continue
        if movable "$p"; then
            "$cargo" uninstall "$p"
            echo "Removed the old $p copy from $cargo_bin; $bin/${names[$i]} replaces it."
        else
            echo "Kept $cargo_bin/${names[$i]} from $p, which cargo installed; the two copies will drift. Remove it with: cargo uninstall $p"
        fi
    done
}

# Removes each binary only while it matches the hash recorded at install, and a link only when
# it points at the local cargo copy that is removed with it.
uninstall_binaries() {
    local i n t want drop=()
    listing=$("$cargo" install --list 2> /dev/null || true)
    for i in "${!names[@]}"; do
        n=${names[$i]}
        t=$bin/$n
        if [ -L "$t" ]; then
            if links_to_cargo_copy "$t" "$n" && movable "${packages[$i]}"; then
                command rm -f "$t"
            else
                echo "Kept $t, a symlink to $(readlink "$t") that make install did not place."
            fi
            drop+=("$t")
        elif [ -f "$t" ]; then
            want=$(recorded_hash "$t")
            if [ -n "$want" ] && [ "$want" = "$(sha256 "$t")" ]; then
                command rm -f "$t"
                drop+=("$t")
            elif [ -n "$want" ]; then
                echo "Kept $t, which changed after make install placed it."
            else
                echo "Kept $t, which make install did not place."
            fi
        else
            drop+=("$t")
        fi
    done
    add_lines=
    rewrite_manifest ${drop[@]+"${drop[@]}"}
    for p in "${packages[@]}"; do
        is_listed "$p" || continue
        if movable "$p"; then
            "$cargo" uninstall "$p"
        else
            echo "Kept the $p copy in $cargo_bin, which cargo installed; remove it with: cargo uninstall $p"
        fi
    done
}

if [ "$action" = install ]; then
    if [ "$os" != Linux ] && [ "$os" != Darwin ]; then
        echo "Unrecognised OS $os; install with:"
        for p in "${packages[@]}"; do
            echo "  cargo install --locked --path crates/$p"
        done
        exit 0
    fi
    if [ -z "$skip_cargo" ]; then
        install_binaries
    fi
    if [ "$os" = Darwin ]; then
        echo "Installed dbento and dbento-app in $bin; the .app bundle comes with the release milestone."
    else
        mkdir -p "$(dirname "$desktop")"
        for n in "${sizes[@]}"; do
            mkdir -p "$hicolor/${n}x$n/apps"
            command cp -f "$root/assets/icon/generated/png/${n}x$n.png" "$hicolor/${n}x$n/apps/dbento-app.png"
        done
        cat > "$desktop" << EOF
[Desktop Entry]
Type=Application
Name=Dbento
Comment=Database client
Exec="$exec_path" %f
Icon=dbento-app
StartupWMClass=dbento-app
Terminal=false
Categories=Development;Database;
MimeType=application/vnd.sqlite3;application/x-sqlite3;application/sql;
EOF
        command rm -f "${old_files[@]}"
        refresh_caches
        echo "Installed dbento and dbento-app in $bin, with a desktop entry at $desktop."
    fi
    if [ -z "$skip_cargo" ]; then
        path_hint
    fi
else
    if [ -z "$skip_cargo" ]; then
        uninstall_binaries
    fi
    if [ "$os" = Linux ]; then
        command rm -f "$desktop" "${old_files[@]}"
        for n in "${sizes[@]}"; do
            command rm -f "$hicolor/${n}x$n/apps/dbento-app.png"
        done
        refresh_caches
    fi
    echo "Uninstalled dbento."
fi
