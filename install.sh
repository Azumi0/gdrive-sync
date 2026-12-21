#!/usr/bin/env bash
# Headless alternative to the GUI. Usage: ./install.sh remote1 remote2
# (remote names as created in `rclone config`; each must be a Google Drive remote with a token)
set -euo pipefail
[ $# -ge 1 ] || { echo "usage: $0 REMOTE [REMOTE...]"; exit 1; }
for bin in /usr/bin/rclone /usr/bin/fusermount3; do
  [ -x "$bin" ] || { echo "missing: $bin (required by rclone-gdrive@.service)"; exit 1; }
done
command -v systemctl >/dev/null || { echo "missing: systemctl"; exit 1; }
conf=$(rclone config file | tail -1)
[ -f "$conf" ] || { echo "no rclone config at $conf; run 'rclone config' first"; exit 1; }
# Same rule as the GUI: the name becomes a systemd instance, a directory and an argument.
remotes=$(rclone listremotes)
for r in "$@"; do
  [[ "$r" =~ ^[A-Za-z0-9][A-Za-z0-9_-]{0,31}$ ]] || { echo "bad remote name '$r' (letters, digits, _ and -, max 32)"; exit 1; }
  grep -qx "$r:" <<<"$remotes" || { echo "no remote '$r' in rclone config"; exit 1; }
  section=$(rclone config show "$r")
  grep -q '^type = drive$' <<<"$section" || { echo "'$r' is not a Google Drive remote"; exit 1; }
  grep -qE '^token = .+' <<<"$section" || { echo "'$r' has no token yet; finish 'rclone config reconnect $r:' first"; exit 1; }
done
chmod 600 "$conf"
unit_dir="${XDG_CONFIG_HOME:-$HOME/.config}/systemd/user"
mkdir -p "$unit_dir"
# Same rule as the GUI: install when missing; replace when written for another version (old copy kept as .bak);
# a copy with the current version, or a symlink, is left alone.
src="$(dirname "$0")/rclone-gdrive@.service"
dest="$unit_dir/rclone-gdrive@.service"
version() { sed -n 's/^X-GdriveSync-Version=//p; T; q' "$1"; }
if [ ! -e "$dest" ] && [ ! -L "$dest" ]; then
  install -m 644 "$src" "$dest"
elif [ ! -L "$dest" ] && [ "$(version "$dest")" != "$(version "$src")" ]; then
  mv "$dest" "$dest.bak"
  install -m 644 "$src" "$dest"
fi
systemctl --user daemon-reload
for r in "$@"; do
  # The marker makes the remote visible to the GUI.
  rclone config update "$r" gdrive_sync true --non-interactive >/dev/null
  systemctl --user enable --now "rclone-gdrive@$r.service"
done
systemctl --user --no-pager -n 0 status "rclone-gdrive@$1.service"
