#!/usr/bin/env bash
# Keeps the Pi able to reach bulbs that miss broadcasts, as happened with a bulb whose
# internet access was paused on an eero router. ARP relies on broadcasts and failed for
# minutes at a time, so if the kernel forgets a bulb's MAC address meanwhile, it cannot look it up again. The
# server saves both addresses in bulbs.json; this puts the entry back when it is missing.
# Entries are added as "stale", so the kernel still checks them and corrects a wrong one.
set -u
file=${1:?usage: smart-light-neighbors.sh path/to/bulbs.json}
while true; do
  while IFS=: read -r mac ip; do
    [[ $(ip neigh show "$ip") == *lladdr* ]] && continue
    dev=$(ip -o route get "$ip" | sed -nE 's/.* dev ([^ ]+).*/\1/p')
    mac=$(sed -E 's/(..)/\1:/g; s/:$//' <<<"$mac")
    ip neigh replace "$ip" lladdr "$mac" dev "$dev" nud stale && echo "restored $ip ($mac)"
  done < <(grep -oE '"[0-9a-f]{12}":"[0-9.]+"' "$file" 2>/dev/null | tr -d '"')
  sleep 15
done
