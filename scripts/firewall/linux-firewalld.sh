#!/usr/bin/env bash
# EdgeKVM LAN firewall rules for firewalld.
# Only trusted zones are allowed (default: --zone=home); public, external, and dmz are rejected.
# Opens inbound TCP 24800/tcp and UDP 42421/udp, then reloads firewalld.
set -euo pipefail

ZONE="${1:-home}"

case "$ZONE" in
  public|external|dmz)
    echo "Refusing to modify exposed firewalld zone '$ZONE'; use a trusted zone such as 'home' (default)." >&2
    exit 1
    ;;
esac

if ! command -v firewall-cmd >/dev/null 2>&1; then
  echo "firewall-cmd is not installed; use scripts/firewall/linux-ufw.sh instead." >&2
  exit 1
fi

sudo firewall-cmd --permanent --zone="$ZONE" --add-port=24800/tcp
sudo firewall-cmd --permanent --zone="$ZONE" --add-port=42421/udp
sudo firewall-cmd --reload
sudo firewall-cmd --zone="$ZONE" --list-ports
