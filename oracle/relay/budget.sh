#!/usr/bin/env bash
# Invoked by a root-owned timer. No server process has CAP_NET_ADMIN.
set -euo pipefail
umask 022

# Only the relay UID is ever subject to a drop verdict. Count all public NIC
# traffic before the UID match so the other applications keep their reserve.
iface=${RELAY_INTERFACE:-enp0s6}
[[ "$iface" =~ ^[[:alnum:]_.-]+$ ]]
uid=$(id -u mixin-relay)
(( uid > 0 ))
state=${STATE_DIRECTORY:?}
run=${RUNTIME_DIRECTORY:?}
now=$(date +%s)
day=$((now / 86400))
previous=0
base=0
if [[ -s "$state/day" ]]; then
    read -r previous base < "$state/day"
    [[ "$previous" =~ ^[0-9]+$ && "$base" =~ ^-?[0-9]+$ ]]
fi
(( day >= previous ))
tx=$(cat "/sys/class/net/$iface/statistics/tx_bytes")

if (( previous < day )); then
    # First install is mid-day. Charge the existing services a full 60 GB
    # reserve up front. On later UTC rollovers charge the gap since midnight
    # at the instance's 4 Gbit/s ceiling, including a possible timer delay.
    if (( previous == 0 )); then
        seed=60000000000
    else
        seed=$(( (now % 86400 + 1) * 500000000 ))
        if (( seed > tx )); then seed=$tx; fi
    fi
    # A missed rollover must not issue a fresh allowance beyond the host cap.
    if (( seed > 280000000000 )); then seed=280000000000; fi
    base=$((tx - seed))
    # Mark the day before loading rules. If interrupted the guard will fail
    # closed instead of replenishing a live day's allowance.
    printf '%s %s\n' "$day" "$base" > "$state/day.new"
    mv "$state/day.new" "$state/day"
    nft -f - <<EOF
destroy table inet mixin_relay
table inet mixin_relay {
    quota host_$day { over 280000000000 bytes used $seed bytes }
    quota relay_$day { over 240000000000 bytes }
    chain output {
        type filter hook output priority 10; policy accept;
        oifname "$iface" quota name "host_$day" meta skuid $uid drop
        oifname "$iface" meta skuid $uid quota name "relay_$day" drop
    }
}
EOF
fi

# A missing table (for example after a reboot) cannot silently reset the day.
# The service rejects upgrades after 30 s without a fresh successful reading.
rules=$(nft -j list table inet mixin_relay)
read -r host relay < <(jq -er --arg h "host_$day" --arg r "relay_$day" '
    [.nftables[].quota | select(.) | {key:.name, value:.used}] | from_entries |
    select(.[$h] != null and .[$r] != null) | [.[$h], .[$r]] | @tsv' <<<"$rules")
(( tx >= base ))
if (( tx - base > host )); then host=$((tx - base)); fi
status=open
# 10 GB allows 20 s at 4 Gbit/s to shed connections before the kernel limit.
if (( relay >= 230000000000 || host >= 270000000000 )); then status=spent; fi
printf '%s %s %s %s\n' "$now" "$status" "$host" "$relay" > "$run/status.new"
mv "$run/status.new" "$run/status"
