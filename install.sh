#!/usr/bin/env bash
# Usage: ./install.sh remote1 remote2   (remote names as created in `rclone config`)
set -euo pipefail
[ $# -ge 1 ] || { echo "usage: $0 REMOTE [REMOTE...]"; exit 1; }
mkdir -p ~/.config/systemd/user
install -m 644 "$(dirname "$0")/rclone-gdrive@.service" ~/.config/systemd/user/
chmod 600 ~/.config/rclone/rclone.conf
systemctl --user daemon-reload
for r in "$@"; do
  rclone listremotes | grep -qx "$r:" || { echo "no remote '$r' in rclone config"; exit 1; }
  systemctl --user enable --now "rclone-gdrive@$r.service"
done
systemctl --user --no-pager status "rclone-gdrive@$1.service" | head -5
