#!/usr/bin/env bash
# EdgeKVM LAN firewall rules for ufw:
#   - inbound TCP 24800/tcp (encrypted peer-group control/data)
#   - inbound UDP 42421/udp (LAN discovery)
# Rules are restricted to RFC1918 LAN/private subnets by default, or to the
# explicit CIDRs passed as arguments; no public/unrestricted rule is added.
set -euo pipefail

if ! command -v ufw >/dev/null 2>&1; then
  echo "ufw is not installed; use scripts/firewall/linux-firewalld.sh instead." >&2
  exit 1
fi

SUBNETS=("$@")
if [ "${#SUBNETS[@]}" -eq 0 ]; then
  SUBNETS=("10.0.0.0/8" "172.16.0.0/12" "192.168.0.0/16")
fi

for cidr in "${SUBNETS[@]}"; do
  sudo ufw allow from "$cidr" to any port 24800 proto tcp comment 'EdgeKVM LAN TCP 24800/tcp'
  sudo ufw allow from "$cidr" to any port 42421 proto udp comment 'EdgeKVM LAN discovery UDP 42421/udp'
done

sudo ufw status numbered
