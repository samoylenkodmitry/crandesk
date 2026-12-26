#!/usr/bin/env bash
# Installs and starts the CranDesk BLE HID bridge (`crandesk-bt-hid`) on a Linux host with BlueZ
# so stock iPhones/iPads on the same LAN can be controlled remotely with mouse + keyboard (<10 ms).
#
# Usage:
#   sudo ./scripts/setup-ios-bt-hid-linux.sh
set -euo pipefail

REPO_DIR="$(cd "$(dirname "$0")/.." && pwd)"
BIN="${CRANDESK_BT_HID_BIN:-$(command -v crandesk-bt-hid || true)}"
if [[ -z "$BIN" ]]; then
  if [[ -x "$REPO_DIR/target/release/crandesk-bt-hid" ]]; then
    BIN="$REPO_DIR/target/release/crandesk-bt-hid"
  elif [[ -x "$HOME/.local/bin/crandesk-bt-hid" ]]; then
    BIN="$HOME/.local/bin/crandesk-bt-hid"
  else
    echo "crandesk-bt-hid binary not found; build it first with: cargo build --release -p crandesk-bt-hid" >&2
    exit 1
  fi
fi

install -Dm755 "$BIN" /usr/local/bin/crandesk-bt-hid
install -Dm755 "$REPO_DIR/scripts/crandesk-bt-hid-bluez.py" /usr/local/share/crandesk/crandesk-bt-hid-bluez.py

systemctl enable --now bluetooth.service

cat >/etc/systemd/system/crandesk-bt-hid.service <<'EOF'
[Unit]
Description=CranDesk Bluetooth LE HID Bridge for iOS Remote Control
After=network-online.target bluetooth.service
Wants=bluetooth.service

[Service]
Type=simple
ExecStart=/usr/local/bin/crandesk-bt-hid --bluez-helper /usr/local/share/crandesk/crandesk-bt-hid-bluez.py
Restart=on-failure
RestartSec=2

[Install]
WantedBy=multi-user.target
EOF

systemctl daemon-reload
systemctl enable --now crandesk-bt-hid.service
systemctl --no-pager -l status crandesk-bt-hid.service
echo ""
echo "Ready! Pair 'CranDesk HID' in iPhone Settings -> Bluetooth and turn on Accessibility -> Touch -> AssistiveTouch."
