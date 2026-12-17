#!/bin/bash
set -e

: "${WHITELIST_SYNC_URL:?WHITELIST_SYNC_URL must be set}"
: "${IP_WHITELIST_FILE:=/data/ip_whitelist.json}"
: "${WHITELIST_SYNC_INTERVAL:=30}"
: "${CORE_CONFIG:=/etc/easytier/core.toml}"
: "${EXTRA_SECRETS_FILE:=/tmp/network_secrets.json}"
: "${RUST_LOG:=easytier=error}"
export RUST_LOG
export IP_WHITELIST_FILE
export WHITELIST_SYNC_INTERVAL
export EXTRA_SECRETS_FILE

# Guest-secrets sync (optional): SECRETS_SYNC_URL + AGENT_SYNC_SECRET let the
# whitelist-sync daemon pull the encrypted guest secret set from the admin and
# write EXTRA_SECRETS_FILE for the core, so agents accept guest peers.
if [ -n "${SECRETS_SYNC_URL:-}" ]; then
    export SECRETS_SYNC_URL
    if [ -z "${AGENT_SYNC_SECRET:-}" ] && [ -z "${TRAFFIC_REPORT_SECRET:-}" ]; then
        echo "[agent] WARNING: SECRETS_SYNC_URL set but no AGENT_SYNC_SECRET/TRAFFIC_REPORT_SECRET; secrets sync disabled"
    fi
fi

# 后续 sync-daemon 会用 admin 真实白名单覆盖此默认值。
DEFAULT_WHITELIST_IPS="${WHITELIST_DEFAULT_IPS:-}"

# 本机虚拟 IP：既用于推算 admin 默认 IP，也导出给 sync-daemon，让它拉访客
# 密钥时在签名体内上报身份，admin 只下发范围包含本机的密钥。允许外部显式
# 指定（AGENT_VIRTUAL_IP）覆盖自动探测。
AGENT_IP=""
if [ -f "$CORE_CONFIG" ]; then
    AGENT_IP=$(grep -E '^[[:space:]]*ipv4[[:space:]]*=' "$CORE_CONFIG" | \
        sed -E 's/^[[:space:]]*ipv4[[:space:]]*=[[:space:]]*"([^"]+)".*/\1/' | \
        cut -d'/' -f1)
fi
export AGENT_VIRTUAL_IP="${AGENT_VIRTUAL_IP:-$AGENT_IP}"
if [ -n "$AGENT_VIRTUAL_IP" ]; then
    echo "[agent] agent virtual ip: $AGENT_VIRTUAL_IP"
else
    echo "[agent] WARNING: could not determine this agent's virtual ip from $CORE_CONFIG; admin will withhold agent-scoped guest keys"
fi

if [ -z "$DEFAULT_WHITELIST_IPS" ] && [ -n "$AGENT_IP" ]; then
    DEFAULT_ADMIN_IP=$(echo "$AGENT_IP" | awk -F. '{print $1"."$2"."$3".1"}')
    DEFAULT_WHITELIST_IPS="$DEFAULT_ADMIN_IP"
    echo "[agent] auto-detected admin IP from core.toml: $DEFAULT_ADMIN_IP (agent=$AGENT_IP)"
fi

if [ ! -f "$IP_WHITELIST_FILE" ] && [ -n "$DEFAULT_WHITELIST_IPS" ]; then
    echo "[agent] initializing default whitelist (kills chicken-and-egg)"
    mkdir -p "$(dirname "$IP_WHITELIST_FILE")"
    DEFAULT_JSON=$(echo "$DEFAULT_WHITELIST_IPS" | awk '
    BEGIN { printf "[" }
    {
        n = split($0, arr, ",")
        for (i = 1; i <= n; i++) {
            gsub(/^[ \t]+|[ \t]+$/, "", arr[i])
            if (arr[i] != "") {
                if (i > 1) printf ","
                printf "{\"ip\":\"%s\",\"hostname\":null}", arr[i]
            }
        }
    }
    END { printf "]\n" }
    ')
    printf '%s' "$DEFAULT_JSON" > "$IP_WHITELIST_FILE"
    echo "[agent] default whitelist: $DEFAULT_JSON"
elif [ -f "$IP_WHITELIST_FILE" ]; then
    echo "[agent] whitelist file exists, skipping default init"
fi

echo "[agent] starting whitelist-sync-daemon..."
easytier-whitelist-sync &
SYNC_PID=$!

sleep 5

echo "[agent] starting easytier-core..."
if [ -f "$CORE_CONFIG" ]; then
    IP_WHITELIST_FILE="$IP_WHITELIST_FILE" \
    EXTRA_SECRETS_FILE="$EXTRA_SECRETS_FILE" \
    easytier-core -c "$CORE_CONFIG" &
    CORE_PID=$!
else
    echo "[agent] ERROR: core config not found at $CORE_CONFIG"
    kill $SYNC_PID
    exit 1
fi

# Set accept_local=1 on TUN devices for QUIC proxy support
(for i in $(seq 1 30); do
    FOUND=0
    for dev in /proc/sys/net/ipv4/conf/tun*; do
        [ -d "$dev" ] || continue
        dev_name=$(basename "$dev")
        if echo 1 > "$dev/accept_local" 2>/dev/null; then
            echo "[entrypoint] accept_local=1 set on $dev_name"
            FOUND=1
        fi
    done
    [ "$FOUND" = "1" ] && break
    sleep 1
done) &

trap "echo '[agent] shutting down'; kill $SYNC_PID $CORE_PID 2>/dev/null; wait" SIGTERM SIGINT
wait
