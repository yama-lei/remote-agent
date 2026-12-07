#!/bin/sh
# Install `ra`, then ask about the pi extension and the herdr-app mods. Safe to run again.
#
#   ./install.sh                      build from this checkout (needs cargo)
#   RA_RELEASE_URL=<url> ./install.sh download <url>/ra-<os>-<arch> instead
#   ./install.sh host [args...]       install `ra` and immediately run `ra host [args...]`
#
# RA_BIN_DIR: where `ra` goes (default ~/.local/bin).
# HERDR_APP_HOME: herdr-app's folder (default ~/.config/herdr-app).
# PI_CODING_AGENT_DIR: pi's folder (default ~/.pi/agent).
# RA_INSTALL_PI, RA_INSTALL_MODS: yes or no, to answer without a question.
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

if [ "$1" = "host" ]; then
  shift
  exec "$bin/ra" host "$@"
fi

if ! command -v hc >/dev/null 2>&1; then
  echo "note: hc (herdr-core) is optional; use \`ra host\` / \`ra add\` without SSH, or install hc:"
  echo "  curl -fsSL https://releases.herdr.dev/core/install.sh | sh"
fi

# The old `rc` command was a link into this checkout; the script it named is gone.
if [ -L "$bin/rc" ] && [ ! -e "$bin/rc" ]; then
  case $(readlink "$bin/rc") in "$here/rc") rm "$bin/rc"; echo "removed the dead link $bin/rc" ;; esac
fi

# wanted <answer from the environment> <variable> <question>: yes, no, or ask on a terminal.
wanted() {
  case $1 in
    [Yy] | [Yy][Ee][Ss] | 1) return 0 ;;
    [Nn] | [Nn][Oo] | 0) return 1 ;;
    ?*) echo "install.sh: $2 must be yes or no, not '$1'; skipped" >&2; return 1 ;;
  esac
  if [ ! -t 0 ]; then
    echo "skipped: $3 (not a terminal; set $2=yes to install)"
    return 1
  fi
  printf '%s [Y/n] ' "$3"
  read -r reply || return 1
  case $reply in '' | [Yy] | [Yy][Ee][Ss]) return 0 ;; *) return 1 ;; esac
}

pi_home=${PI_CODING_AGENT_DIR:-$HOME/.pi/agent}
if command -v pi >/dev/null 2>&1 || [ -d "$pi_home" ]; then
  ext="$pi_home/extensions/remote-agent"
  if wanted "$RA_INSTALL_PI" RA_INSTALL_PI "Install the pi extension (/remote) into $ext?"; then
    mkdir -p "$ext"
    for file in index.ts core.ts picker.ts; do cp "$here/thirdparty_plugin/pi/remote-agent/$file" "$ext/"; done
    echo "pi extension -> $ext (restart pi, or /reload)"
  fi
else
  echo "pi not found; skipped the pi extension"
fi

app=${HERDR_APP_HOME:-$HOME/.config/herdr-app}
if [ ! -d "$app/mods" ]; then
  echo "herdr-app not found at $app; skipped the mods"
elif wanted "$RA_INSTALL_MODS" RA_INSTALL_MODS "Install the herdr-app mods (remote-agent, ra-new-menu) into $app/mods?"; then
  for mod in remote-agent ra-new-menu; do
    mkdir -p "$app/mods/$mod"
    cp "$here/thirdparty_plugin/herdr/mod/$mod/main.js" "$here/thirdparty_plugin/herdr/mod/$mod/mod.json" "$app/mods/$mod/"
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
fi
