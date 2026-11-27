#!/usr/bin/env bash
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
cd "$ROOT_DIR"

if ! command -v docker >/dev/null 2>&1; then
    echo "docker not installed; skipping Docker sshd E2E test" >&2
    exit 1
fi

echo "[1/5] Building remote-agents and remote-agentsd..."
cargo build --workspace

CLI_BIN="$ROOT_DIR/target/debug/remote-agents"
DAEMON_BIN="$ROOT_DIR/target/debug/remote-agentsd"
export REMOTE_AGENTS_DAEMON_BIN="$DAEMON_BIN"

TMP_DIR="$(mktemp -d)"
CONTAINER_ID=""
cleanup() {
    set +e
    if [ -n "$CONTAINER_ID" ]; then
        docker rm -f "$CONTAINER_ID" >/dev/null 2>&1 || true
    fi
    rm -rf "$TMP_DIR"
}
trap cleanup EXIT

echo "[2/5] Building Docker sshd image..."
docker build -q -t remote-agents-sshd-e2e -f tests/e2e/Dockerfile tests/e2e >/dev/null

ssh-keygen -q -t ed25519 -N "" -f "$TMP_DIR/id_ed25519"
CONTAINER_ID="$(docker run -d -p 127.0.0.1::2222 remote-agents-sshd-e2e)"
HOST_PORT="$(docker port "$CONTAINER_ID" 2222/tcp | head -n1 | awk -F: '{print $NF}')"

echo "[3/5] Installing SSH key and mock ACP agent into container port $HOST_PORT..."
docker cp "$TMP_DIR/id_ed25519.pub" "$CONTAINER_ID:/home/agentuser/.ssh/authorized_keys"
docker exec "$CONTAINER_ID" bash -lc '
    chown agentuser:agentuser /home/agentuser/.ssh/authorized_keys &&
    chmod 600 /home/agentuser/.ssh/authorized_keys &&
    git -C /home/agentuser/project init -q
'

cat > "$TMP_DIR/mock_acp.py" <<'PYEOF'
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
                "agentInfo": {"name": "docker-mock-acp", "version": "0.1.0"},
                "authMethods": []
            }
        })
    elif method == "session/new":
        send({"jsonrpc": "2.0", "id": msg_id, "result": {"sessionId": "docker-sess-1"}})
    elif method == "session/load":
        send({"jsonrpc": "2.0", "id": msg_id, "result": {}})
    elif method == "session/prompt":
        time.sleep(0.3)
        send({
            "jsonrpc": "2.0", "method": "session/update",
            "params": {
                "sessionId": "docker-sess-1",
                "update": {"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": "Docker ACP OK\n"}}
            }
        })
        send({"jsonrpc": "2.0", "id": msg_id, "result": {"stopReason": "end_turn"}})
PYEOF
docker cp "$TMP_DIR/mock_acp.py" "$CONTAINER_ID:/usr/local/bin/mock-acp"
docker exec "$CONTAINER_ID" chmod 755 /usr/local/bin/mock-acp

export HOME="$TMP_DIR/home"
export XDG_CONFIG_HOME="$TMP_DIR/home/.config"
export XDG_STATE_HOME="$TMP_DIR/home/.local/state"
export XDG_DATA_HOME="$TMP_DIR/home/.local/share"
mkdir -p "$HOME/.ssh"
cat > "$TMP_DIR/config.toml" <<EOF
version = 1

[defaults]
agent = "custom-docker"
permission_mode = "ask"
protocol_preference = "auto"

[ssh]
strict_host_key_checking = "accept-new"

[hosts.dockerbox]
destination = "agentuser@127.0.0.1"
port = $HOST_PORT
identity_file = "$TMP_DIR/id_ed25519"
default_workspace = "/home/agentuser/project"

[agents.custom-docker]
command = "/usr/local/bin/mock-acp"
args = []
EOF

echo "[4/5] Running doctor, bootstrap, and ACP prompt over real OpenSSH (AllowTcpForwarding no)..."
"$CLI_BIN" --config "$TMP_DIR/config.toml" doctor --host dockerbox
RUN_OUT="$("$CLI_BIN" --config "$TMP_DIR/config.toml" run custom-docker dockerbox /home/agentuser/project --prompt "ping docker")"
printf '%s\n' "$RUN_OUT"
printf '%s\n' "$RUN_OUT" | grep -q "Docker ACP OK"

echo "[5/5] Verifying remote session listing and daemon stop..."
"$CLI_BIN" --config "$TMP_DIR/config.toml" sessions --host dockerbox --all
"$CLI_BIN" --config "$TMP_DIR/config.toml" daemon stop --host dockerbox
echo "Docker sshd E2E passed!"
