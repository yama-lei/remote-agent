#!/bin/sh
# Install `ra` and the herdr-app mods. Safe to run again.
#
#   ./install.sh                      build from this checkout (needs cargo)
#   RA_RELEASE_URL=<url> ./install.sh download <url>/ra-<os>-<arch> instead
#
# RA_BIN_DIR: where `ra` goes (default ~/.local/bin).
# HERDR_APP_HOME: herdr-app's folder (default ~/.config/herdr-app).
set -e
here=$(cd "$(dirname "$0")" && pwd)
bin=${RA_BIN_DIR:-$HOME/.local/bin}
mkdir -p "$bin"

if [ -n "$RA_RELEASE_URL" ]; then
  os=$(uname -s | tr '[:upper:]' '[:lower:]')
  arch=$(uname -m)
  case $arch in arm64) arch=aarch64 ;; amd64) arch=x86_64 ;; esac
  url="$RA_RELEASE_URL/ra-$os-$arch"
  echo "downloading $url"
  curl -fsSL "$url" -o "$bin/ra.new"
  chmod +x "$bin/ra.new"
  mv "$bin/ra.new" "$bin/ra"
elif command -v cargo >/dev/null 2>&1; then
  (cd "$here" && cargo build --release -p ra)
  # A copy, not a link: the agents' MCP settings name this path, and it must outlive `cargo clean`.
  cp "$here/target/release/ra" "$bin/ra.new"
  mv "$bin/ra.new" "$bin/ra"
else
  echo "install.sh: cargo not found. Install Rust (https://rustup.rs), or set RA_RELEASE_URL to a folder of built binaries." >&2
  exit 1
fi
echo "ra -> $bin/ra ($("$bin/ra" --version))"
case ":$PATH:" in *":$bin:"*) ;; *) echo "note: $bin is not on PATH; add it so agents and herdr-app find ra" ;; esac

if ! command -v hc >/dev/null 2>&1; then
  echo "note: hc (herdr-core) is not installed; \`ra\` offers to install it on first run, or:"
  echo "  curl -fsSL https://releases.herdr.dev/core/install.sh | sh"
fi

# The old `rc` command was a link into this checkout; the script it named is gone.
if [ -L "$bin/rc" ] && [ ! -e "$bin/rc" ]; then
  case $(readlink "$bin/rc") in "$here/rc") rm "$bin/rc"; echo "removed the dead link $bin/rc" ;; esac
fi

app=${HERDR_APP_HOME:-$HOME/.config/herdr-app}
if [ -d "$app/mods" ]; then
  for mod in remote-agent ra-new-menu; do
    mkdir -p "$app/mods/$mod"
    cp "$here/mod/$mod/main.js" "$here/mod/$mod/mod.json" "$app/mods/$mod/"
    echo "mod -> $app/mods/$mod"
    if command -v herdr-app >/dev/null 2>&1; then herdr-app check "$app/mods/$mod"; fi
  done
  # The old `rc` version: its mod is `remote-claude`. Moved out of mods/, not deleted.
  old="$app/mods/remote-claude"
  if [ -d "$old" ]; then
    aside="$app/remote-claude.old-$(date +%s)"
    mv "$old" "$aside"
    echo "old mod remote-claude -> $aside"
  fi
  keys="$app/keys.json"
  if [ -f "$keys" ] && grep -q 'mod\.open:remote-claude"' "$keys"; then
    cp "$keys" "$keys.before-ra"
    # Written back through the same file, so a symlinked keys.json stays one.
    sed 's/mod\.open:remote-claude"/mod.open:remote-agent"/g' "$keys.before-ra" >"$keys"
    echo "keys.json: remote-claude -> remote-agent (was: $keys.before-ra)"
  fi
else
  echo "herdr-app not found at $app; skipped the mods"
fi
