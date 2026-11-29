#!/usr/bin/env bash
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
cd "$ROOT_DIR"

if ! command -v docker >/dev/null 2>&1; then
    echo "docker not installed; skipping Bastion E2E test" >&2
    exit 1
fi

echo "[1/6] Building workspace binaries..."
cargo build --workspace
CLI_BIN="$ROOT_DIR/target/debug/remote-agents"
DAEMON_BIN="$ROOT_DIR/target/debug/remote-agentsd"
export REMOTE_AGENTS_DAEMON_BIN="$DAEMON_BIN"

TMP_DIR="$(mktemp -d)"
NET_NAME="ra-e2e-net-$$"
BASTION_CID=""
TARGET_CID=""

cleanup() {
    set +e
    [ -n "$TARGET_CID" ] && docker rm -f "$TARGET_CID" >/dev/null 2>&1 || true
    [ -n "$BASTION_CID" ] && docker rm -f "$BASTION_CID" >/dev/null 2>&1 || true
    docker network rm "$NET_NAME" >/dev/null 2>&1 || true
    rm -rf "$TMP_DIR"
}
trap cleanup EXIT

echo "[2/6] Building bastion and target OpenSSH images..."
docker build -q -t remote-agents-bastion-e2e -f tests/e2e/Dockerfile.bastion tests/e2e >/dev/null
docker build -q -t remote-agents-sshd-e2e -f tests/e2e/Dockerfile tests/e2e >/dev/null
docker network create "$NET_NAME" >/dev/null

ssh-keygen -q -t ed25519 -N "" -f "$TMP_DIR/id_ed25519"

BASTION_CID="$(docker run -d --network "$NET_NAME" --name "bastion-$$" -p 127.0.0.1::2222 remote-agents-bastion-e2e)"
TARGET_CID="$(docker run -d --network "$NET_NAME" --name "target-$$" remote-agents-sshd-e2e)"
BASTION_PORT="$(docker port "$BASTION_CID" 2222/tcp | head -n1 | awk -F: '{print $NF}')"

docker cp "$TMP_DIR/id_ed25519.pub" "$BASTION_CID:/home/jumpuser/.ssh/authorized_keys"
docker exec "$BASTION_CID" bash -lc 'chown jumpuser:jumpuser /home/jumpuser/.ssh/authorized_keys && chmod 600 /home/jumpuser/.ssh/authorized_keys'

docker cp "$TMP_DIR/id_ed25519.pub" "$TARGET_CID:/home/agentuser/.ssh/authorized_keys"
docker exec "$TARGET_CID" bash -lc '
    chown agentuser:agentuser /home/agentuser/.ssh/authorized_keys &&
    chmod 600 /home/agentuser/.ssh/authorized_keys &&
    su -s /bin/bash agentuser -c "
        git -C /home/agentuser/project init -q &&
        git -C /home/agentuser/project config user.email e2e@example.test &&
        git -C /home/agentuser/project config user.name E2E &&
        echo hello > /home/agentuser/project/README.md &&
        git -C /home/agentuser/project add README.md &&
        git -C /home/agentuser/project commit -q -m init
    "
'

cat > "$TMP_DIR/mock_slow_acp.py" <<'PYEOF'
#!/usr/bin/env python3
import json, sys, time

def send(obj):
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()

for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    msg = json.loads(line)
    method = msg.get("method")
    msg_id = msg.get("id")
    if method == "initialize":
        send({
            "jsonrpc": "2.0", "id": msg_id,
            "result": {
                "protocolVersion": 1,
                "agentCapabilities": {"loadSession": True, "promptCapabilities": {}},
                "agentInfo": {"name": "bastion-mock-acp", "version": "0.1.0"},
                "authMethods": []
            }
        })
    elif method == "session/new":
        send({"jsonrpc": "2.0", "id": msg_id, "result": {"sessionId": "bastion-sess-1"}})
    elif method == "session/load":
        send({"jsonrpc": "2.0", "id": msg_id, "result": {}})
    elif method == "session/prompt":
        for i in range(1, 5):
            send({
                "jsonrpc": "2.0", "method": "session/update",
                "params": {
                    "sessionId": "bastion-sess-1",
                    "update": {"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": f"Chunk-{i}\n"}}
                }
            })
            time.sleep(0.35)
        send({"jsonrpc": "2.0", "id": msg_id, "result": {"stopReason": "end_turn"}})
PYEOF
docker cp "$TMP_DIR/mock_slow_acp.py" "$TARGET_CID:/usr/local/bin/mock-acp"
docker exec "$TARGET_CID" chmod 755 /usr/local/bin/mock-acp

export HOME="$TMP_DIR/home"
export XDG_CONFIG_HOME="$TMP_DIR/home/.config"
export XDG_STATE_HOME="$TMP_DIR/home/.local/state"
export XDG_DATA_HOME="$TMP_DIR/home/.local/share"
mkdir -p "$HOME/.ssh"
chmod 700 "$HOME/.ssh"

cat > "$HOME/.ssh/config" <<EOF
Host bastion-hop
    HostName 127.0.0.1
    Port $BASTION_PORT
    User jumpuser
    IdentityFile $TMP_DIR/id_ed25519
    StrictHostKeyChecking accept-new
    UserKnownHostsFile $HOME/.ssh/known_hosts

Host target-via-bastion
    HostName target-$$
    Port 2222
    User agentuser
    IdentityFile $TMP_DIR/id_ed25519
    ProxyJump bastion-hop
    StrictHostKeyChecking accept-new
    UserKnownHostsFile $HOME/.ssh/known_hosts
EOF
chmod 600 "$HOME/.ssh/config"

cat > "$TMP_DIR/ssh-wrap.sh" <<EOF
#!/usr/bin/env bash
exec ssh -F "$HOME/.ssh/config" "\$@"
EOF
chmod 755 "$TMP_DIR/ssh-wrap.sh"

cat > "$TMP_DIR/config.toml" <<EOF
version = 1

[defaults]
agent = "custom-bastion"
permission_mode = "ask"
protocol_preference = "auto"

[ssh]
binary = "$TMP_DIR/ssh-wrap.sh"
strict_host_key_checking = "accept-new"

[agents.custom-bastion]
command = "/usr/local/bin/mock-acp"
args = []
EOF

echo "[3/6] Verifying doctor + bootstrap across ProxyJump bastion (target AllowTcpForwarding no)..."
"$CLI_BIN" --config "$TMP_DIR/config.toml" doctor --host target-via-bastion

echo "[4/6] Starting slow ACP turn and killing local ssh/CLI mid-turn (SIGKILL)..."
"$CLI_BIN" --config "$TMP_DIR/config.toml" run custom-bastion target-via-bastion /home/agentuser/project --prompt "stream chunks" > "$TMP_DIR/run.out" 2>&1 &
RUN_PID=$!
for _ in $(seq 1 60); do
    if grep -q "Chunk-1" "$TMP_DIR/run.out" 2>/dev/null; then
        break
    fi
    sleep 0.25
done
kill -9 "$RUN_PID" 2>/dev/null || true
wait "$RUN_PID" 2>/dev/null || true

# Allow remote agent to finish remaining chunks while client is offline.
sleep 2.0

echo "[5/6] Reattaching and verifying lossless seq replay..."
SID="$("$CLI_BIN" --config "$TMP_DIR/config.toml" --json sessions --host target-via-bastion --all | python3 -c 'import sys,json; data=json.load(sys.stdin); print(data["SessionList"][0]["ra_session_id"])')"
REPLAY="$("$CLI_BIN" --config "$TMP_DIR/config.toml" --json attach "$SID" --host target-via-bastion --prompt "after-reconnect")"
printf '%s\n' "$REPLAY" | grep -q "Chunk-1"
printf '%s\n' "$REPLAY" | grep -q "Chunk-4"

echo "[6/6] Simulating remote-agentsd SIGKILL and verifying Interrupted -> resume recovery..."
docker exec "$TARGET_CID" bash -lc 'pkill -9 -f "[r]emote-agentsd run" || true'
sleep 0.5
RESUMED="$("$CLI_BIN" --config "$TMP_DIR/config.toml" resume "$SID" --host target-via-bastion --prompt "resumed-after-daemon-kill")"
printf '%s\n' "$RESUMED" | grep -q "Chunk-1"
"$CLI_BIN" --config "$TMP_DIR/config.toml" daemon stop --host target-via-bastion
echo "Bastion ProxyJump & SIGKILL E2E passed!"
