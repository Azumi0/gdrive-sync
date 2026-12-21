#!/usr/bin/env bash
# Headless alternative to the GUI. Usage: ./install.sh remote1 remote2
# (remote names as created in `rclone config`; each must be a Google Drive remote with a token)
set -euo pipefail
[ $# -ge 1 ] || { echo "usage: $0 REMOTE [REMOTE...]"; exit 1; }
rclone_bin="${GDRIVE_SYNC_RCLONE:-/usr/bin/rclone}"
fusermount3_bin="${GDRIVE_SYNC_FUSERMOUNT3:-/usr/bin/fusermount3}"
for bin in "$rclone_bin" "$fusermount3_bin"; do
  [ -x "$bin" ] || { echo "missing: $bin (required by rclone-gdrive@.service)"; exit 1; }
done
command -v systemctl >/dev/null || { echo "missing: systemctl"; exit 1; }
# The service runs /usr/bin/rclone, so check and use that one, not whatever is first in PATH.
rclone() { "$rclone_bin" "$@"; }
# vfs/queue (upload queue over the rc socket) needs rclone 1.68.0 or newer.
have=$(rclone version | sed -n '1s/^rclone v\([0-9.]*\).*/\1/p')
if [ -z "$have" ] || ! printf '1.68.0\n%s\n' "$have" | sort -VC; then
  echo "rclone ${have:-unknown} is too old: 1.68.0 or newer is required"
  exit 1
fi
conf=$(rclone config file | tail -1)
[[ "$conf" = /* ]] || { echo "rclone config path must be absolute: $conf"; exit 1; }
[ -f "$conf" ] || { echo "no rclone config at $conf; run 'rclone config' first"; exit 1; }
# Same rule as the GUI: the service gets the systemd user manager's environment, not this shell's, so it must
# find the same rclone.conf (let rclone itself resolve it with the manager's HOME/RCLONE_CONFIG/XDG_CONFIG_HOME).
raw_env=$(systemctl --user show-environment)
mapfile -t svc_env < <(grep -E '^(HOME|RCLONE_CONFIG|XDG_CONFIG_HOME)=' <<<"$raw_env" || true)
for kv in "${svc_env[@]}"; do
  case "$kv" in
    *"\$'"*) echo "cannot parse systemd environment entry: $kv"; exit 1 ;;
  esac
done
svc_conf=$(env -i HOME="$HOME" "${svc_env[@]}" "$rclone_bin" config file | tail -1)
if [ "$svc_conf" != "$conf" ]; then
  if [ -n "${RCLONE_CONFIG:-}" ]; then
    echo "this shell uses $conf, but the systemd services would read $svc_conf; run: systemctl --user import-environment RCLONE_CONFIG"
  else
    echo "this shell uses $conf, but the systemd services would read $svc_conf; run without overriding XDG_CONFIG_HOME"
  fi
  exit 1
fi
if grep -Eq '^[[:space:]]*RCLONE_ENCRYPT_V0:[[:space:]]*$' "$conf"; then
  echo "encrypted rclone.conf ($conf) is not supported" >&2
  exit 1
fi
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
# systemd fixed its unit search path at startup; a template installed anywhere else is never found.
unit_path=$(systemctl --user show -p UnitPath --value)
grep -qxF "$unit_dir" <<<"${unit_path// /$'\n'}" \
  || { echo "systemd does not look for units in $unit_dir (XDG_CONFIG_HOME differs from systemd's); run without it"; exit 1; }
mkdir -p "$unit_dir"
# Same rule as the GUI: install when missing; replace when written for an older version or none (old copy kept
# as .bak); a copy with the current or a newer version (from a newer build), or a symlink, is left alone.
src="$(dirname "$0")/rclone-gdrive@.service"
dest="$unit_dir/rclone-gdrive@.service"
version() { sed -n 's/^X-GdriveSync-Version=//p; T; q' "$1" | tr -d '[:space:]'; }
# older HAVE WANT: false when equal; true when HAVE is missing, not dotted numbers, or sorts before WANT.
older() { [ "$1" != "$2" ] || return 1; [[ $1 =~ ^[0-9]+(\.[0-9]+)*$ ]] || return 0; printf '%s\n%s\n' "$1" "$2" | sort -VC; }
if [ ! -e "$dest" ] && [ ! -L "$dest" ]; then
  install -m 644 "$src" "$dest"
elif [ ! -L "$dest" ] && older "$(version "$dest")" "$(version "$src")"; then
  # Never overwrite an earlier backup; write backup and staged copy first, then atomically replace $dest.
  bak="$dest.bak"; n=0
  while [ -e "$bak" ] || [ -L "$bak" ]; do n=$((n + 1)); bak="$dest.bak.$n"; done
  tmp=$(mktemp "$unit_dir/.rclone-gdrive@.service.tmp.XXXXXX")
  trap 'rm -f "$tmp"' EXIT
  cp "$src" "$tmp"
  chmod 644 "$tmp"
  cp -p "$dest" "$bak"
  mv -f "$tmp" "$dest"
  trap - EXIT
  echo "old unit kept as $bak"
fi
systemctl --user daemon-reload
for r in "$@"; do
  # The marker makes the remote visible to the GUI; config_refresh_token=false avoids an OAuth prompt.
  rclone config update "$r" gdrive_sync true config_refresh_token=false --non-interactive >/dev/null
  systemctl --user enable --now "rclone-gdrive@$r.service"
done
# status exits 3 for a unit that is not running; show it anyway instead of failing the script here.
systemctl --user --no-pager -n 0 status "rclone-gdrive@$1.service" || true
