#!/usr/bin/env bash
# EdgeKVM LAN firewall rules for firewalld.
# Only the private/home zone is touched (default: --zone=home); never the public zone.
# Opens inbound TCP 24800/tcp and UDP 42421/udp, then reloads firewalld.
set -euo pipefail

if ! command -v firewall-cmd >/dev/null 2>&1; then
  echo "firewall-cmd is not installed; use scripts/firewall/linux-ufw.sh instead." >&2
  exit 1
fi

ZONE="${1:-home}"

if [ "$ZONE" = "home" ]; then
  sudo firewall-cmd --permanent --zone=home --add-port=24800/tcp
  sudo firewall-cmd --permanent --zone=home --add-port=42421/udp
else
  sudo firewall-cmd --permanent --zone="$ZONE" --add-port=24800/tcp
  sudo firewall-cmd --permanent --zone="$ZONE" --add-port=42421/udp
fi
sudo firewall-cmd --reload
sudo firewall-cmd --zone="$ZONE" --list-ports
