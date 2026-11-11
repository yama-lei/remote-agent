#!/bin/sh
# Put `rc` on PATH and install the herdr-app mod. Safe to run again.
set -e
here=$(cd "$(dirname "$0")" && pwd)
bin=${RC_BIN_DIR:-$HOME/.local/bin}
mkdir -p "$bin"
ln -sfn "$here/rc" "$bin/rc"
echo "rc -> $bin/rc"
app=${HERDR_APP_HOME:-$HOME/.config/herdr-app}
if [ -d "$app/mods" ]; then
  mkdir -p "$app/mods/remote-claude"
  cp "$here/herdr-mod/remote-claude/main.js" "$here/herdr-mod/remote-claude/mod.json" "$app/mods/remote-claude/"
  echo "mod -> $app/mods/remote-claude"
  command -v herdr-app >/dev/null && herdr-app check "$app/mods/remote-claude"
fi
