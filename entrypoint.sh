#!/bin/bash
set +e

DB_PATH=${DB_PATH:-"/data/et.db"}
SECRETS_FILE=${SECRETS_FILE:-"/tmp/network_secrets.json"}
IP_WHITELIST_FILE=${IP_WHITELIST_FILE:-"/tmp/ip_whitelist.json"}
IP_HOSTNAME_AUTO_FILE=${IP_HOSTNAME_AUTO_FILE:-"/tmp/ip_hostname_auto.json"}
BLOCKED_PEERS_FILE=${BLOCKED_PEERS_FILE:-"/tmp/blocked_peers.json"}
CORE_CONFIG=${CORE_CONFIG:-"/etc/easytier/core.toml"}
# admin-web receives traffic reports from agents; secret defaults to the JWT secret.
export TRAFFIC_REPORT_SECRET="${TRAFFIC_REPORT_SECRET:-${ET_ADMIN_SECRET}}"

echo "Starting easytier-core..."
if [ -f "$CORE_CONFIG" ]; then
    ADMIN_API_URL="http://127.0.0.1:11211" IP_WHITELIST_FILE="$IP_WHITELIST_FILE" IP_HOSTNAME_AUTO_FILE="$IP_HOSTNAME_AUTO_FILE" BLOCKED_PEERS_FILE="$BLOCKED_PEERS_FILE" EXTRA_SECRETS_FILE="$SECRETS_FILE" easytier-core -c "$CORE_CONFIG" &
    CORE_PID=$!
else
    echo "Warning: No core config found at $CORE_CONFIG. Core not started."
fi

echo "Starting easytier-admin..."
easytier-admin --db "$DB_PATH" --web-server-port 11211 --console-log-level warn -p tcp &
ADMIN_PID=$!

if [ -f "$CORE_CONFIG" ]; then
    ADMIN_IP=$(grep -E '^[[:space:]]*ipv4[[:space:]]*=' "$CORE_CONFIG" | \
        sed -E 's/^[[:space:]]*ipv4[[:space:]]*=[[:space:]]*"([^"]+)".*/\1/' | \
        cut -d'/' -f1)
    HOSTNAME_VAL=$(hostname 2>/dev/null || echo "admin")
    if [ -n "$ADMIN_IP" ]; then
        # ip_whitelist is created by easytier-admin's migrations, which run
        # shortly after the background process above starts. On a fresh DB the
        # insert below raced the table creation, failed silently, and left the
        # admin's own IP out of the whitelist (agents got kicked after sync).
        # Wait for the table first — bounded retry, same style as the
        # accept_local loop below.
        WL_READY=0
        for i in $(seq 1 30); do
            if sqlite3 "$DB_PATH" "SELECT 1 FROM ip_whitelist LIMIT 1;" >/dev/null 2>&1; then
                WL_READY=1
                break
            fi
            sleep 1
        done
        if [ "$WL_READY" != "1" ]; then
            echo "[entrypoint] warning: ip_whitelist not created within 30s, cannot add admin self $ADMIN_IP" >&2
        else
            EXISTING=$(sqlite3 "$DB_PATH" "SELECT hostname FROM ip_whitelist WHERE ip='$ADMIN_IP' LIMIT 1;" 2>/dev/null)
            if [ -n "$EXISTING" ]; then
                echo "[entrypoint] admin IP $ADMIN_IP already in whitelist (hostname=$EXISTING), skipping insert"
            else
                echo "[entrypoint] auto-adding admin self ($ADMIN_IP) to whitelist with hostname=$HOSTNAME_VAL"
                # Retry a few times (e.g. transient "database is locked" while
                # the admin finishes its migrations), then verify the row
                # landed instead of swallowing errors like the old one-shot.
                for i in $(seq 1 5); do
                    sqlite3 "$DB_PATH" \
                        "INSERT OR IGNORE INTO ip_whitelist (ip, hostname, comment, created_by, created_at) VALUES ('$ADMIN_IP', '$HOSTNAME_VAL', 'auto', 'entrypoint', datetime('now'))" && break
                    sleep 1
                done
                ROW=$(sqlite3 "$DB_PATH" "SELECT 1 FROM ip_whitelist WHERE ip='$ADMIN_IP' LIMIT 1;" 2>/dev/null)
                if [ "$ROW" = "1" ]; then
                    echo "[entrypoint] admin self $ADMIN_IP added to whitelist"
                else
                    echo "[entrypoint] warning: failed to add admin self $ADMIN_IP to whitelist" >&2
                fi
            fi
            sqlite3 "$DB_PATH" \
                "UPDATE ip_whitelist SET hostname='$HOSTNAME_VAL' WHERE ip='$ADMIN_IP' AND hostname IS NULL" \
                2>/dev/null || true
        fi
    fi
fi

echo "Starting secret sync..."
while true; do
    sqlite3 "$DB_PATH" \
        "SELECT json_group_array(json_object('secret', secret))
         FROM network_secrets
         WHERE is_active = 1
           AND (expires_at IS NULL OR julianday(expires_at) > julianday('now'))" \
        2>/dev/null > "$SECRETS_FILE" || true

    # Process auto-hostname bindings from core
    if [ -f "$IP_HOSTNAME_AUTO_FILE" ]; then
        cat "$IP_HOSTNAME_AUTO_FILE" | python3 -c "
import json, sys
bindings = json.load(sys.stdin)
for b in bindings:
    ip = b.get('ip', '')
    hostname = b.get('hostname', '')
    if ip and hostname:
        print(f\"UPDATE ip_whitelist SET hostname='{hostname}' WHERE ip='{ip}' AND hostname IS NULL\")
" 2>/dev/null | while read sql; do
            sqlite3 "$DB_PATH" "$sql" 2>/dev/null || true
        done
        rm -f "$IP_HOSTNAME_AUTO_FILE"
    fi

    # banned rows must not reach the core's whitelist file: quota-banned IPs
    # stay parked in the DB but are excluded from enforcement until unbanned.
    # (If this runs before the web applies the `banned` column migration, the
    # SELECT fails and the previous file is kept, retried next cycle.)
    sqlite3 "$DB_PATH" \
        "SELECT json_group_array(json_object('ip', ip, 'hostname', hostname)) FROM ip_whitelist WHERE COALESCE(banned, 0) = 0" \
        2>/dev/null > "$IP_WHITELIST_FILE.tmp" && mv "$IP_WHITELIST_FILE.tmp" "$IP_WHITELIST_FILE" || true
    sleep 30
done &
SYNC_PID=$!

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

wait 2>/dev/null || true
echo "Shutting down..."
kill $CORE_PID $ADMIN_PID $SYNC_PID 2>/dev/null || true
wait 2>/dev/null || true
