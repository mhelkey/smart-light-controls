#!/usr/bin/env bash
# Builds on the Pi and installs or updates the systemd service.
# Usage: deploy/deploy.sh user@pi   (SSH_KEY=path to use a specific key)
set -euo pipefail
host=${1:?usage: deploy/deploy.sh user@pi}
ssh=(ssh ${SSH_KEY:+-i "$SSH_KEY"} "$host")
cd "$(dirname "$0")/.."

tar cz Cargo.toml Cargo.lock src deploy |
  "${ssh[@]}" 'mkdir -p ~/smart-light-controls && tar xz -C ~/smart-light-controls'
"${ssh[@]}" 'bash -s' <<'REMOTE'
set -euo pipefail
cd ~/smart-light-controls
~/.cargo/bin/cargo build --release --locked
sudo install -m 755 target/release/smart-light-controls deploy/smart-light-neighbors.sh /usr/local/bin/
sudo install -m 644 deploy/*.service /etc/systemd/system/
sudo systemctl daemon-reload
sudo systemctl enable smart-light-controls smart-light-neighbors
sudo systemctl restart smart-light-controls smart-light-neighbors
sleep 1
systemctl --no-pager status smart-light-controls smart-light-neighbors
REMOTE
