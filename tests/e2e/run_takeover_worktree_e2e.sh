#!/usr/bin/env bash
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
cd "$ROOT_DIR"

if ! command -v docker >/dev/null 2>&1; then
    echo "docker not installed; skipping takeover/worktree E2E test" >&2
    exit 1
fi

echo "[1/5] Building binaries..."
cargo build --workspace
CLI_BIN="$ROOT_DIR/target/debug/remote-agents"
DAEMON_BIN="$ROOT_DIR/target/debug/remote-agentsd"
export REMOTE_AGENTS_DAEMON_BIN="$DAEMON_BIN"

TMP_DIR="$(mktemp -d)"
CONTAINER_ID=""
cleanup() {
    set +e
    [ -n "$CONTAINER_ID" ] && docker rm -f "$CONTAINER_ID" >/dev/null 2>&1 || true
    rm -rf "$TMP_DIR"
}
trap cleanup EXIT

docker build -q -t remote-agents-sshd-e2e -f tests/e2e/Dockerfile tests/e2e >/dev/null
ssh-keygen -q -t ed25519 -N "" -f "$TMP_DIR/id_ed25519"
CONTAINER_ID="$(docker run -d -p 127.0.0.1::2222 remote-agents-sshd-e2e)"
HOST_PORT="$(docker port "$CONTAINER_ID" 2222/tcp | head -n1 | awk -F: '{print $NF}')"

docker cp "$TMP_DIR/id_ed25519.pub" "$CONTAINER_ID:/home/agentuser/.ssh/authorized_keys"
docker exec "$CONTAINER_ID" bash -lc '
    chown agentuser:agentuser /home/agentuser/.ssh/authorized_keys &&
    chmod 600 /home/agentuser/.ssh/authorized_keys &&
    su -s /bin/bash agentuser -c "
        git -C /home/agentuser/project init -q &&
        git -C /home/agentuser/project config user.email e2e@example.test &&
        git -C /home/agentuser/project config user.name E2E &&
        echo base > /home/agentuser/project/file.txt &&
        git -C /home/agentuser/project add file.txt &&
        git -C /home/agentuser/project commit -q -m init
    "
'

cat > "$TMP_DIR/mock_acp.py" <<'PYEOF'
#!/usr/bin/env python3
import json, sys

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
                "agentInfo": {"name": "worktree-mock-acp", "version": "0.1.0"},
                "authMethods": []
            }
        })
    elif method == "session/new":
        send({"jsonrpc": "2.0", "id": msg_id, "result": {"sessionId": "wt-sess-1"}})
    elif method == "session/load":
        send({"jsonrpc": "2.0", "id": msg_id, "result": {}})
    elif method == "session/prompt":
        send({
            "jsonrpc": "2.0", "method": "session/update",
            "params": {
                "sessionId": "wt-sess-1",
                "update": {"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": "Worktree OK\n"}}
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
agent = "custom-wt"
permission_mode = "ask"
protocol_preference = "auto"

[ssh]
strict_host_key_checking = "accept-new"

[hosts.dockerbox]
destination = "agentuser@127.0.0.1"
port = $HOST_PORT
identity_file = "$TMP_DIR/id_ed25519"
default_workspace = "/home/agentuser/project"

[agents.custom-wt]
command = "/usr/local/bin/mock-acp"
args = []
EOF

echo "[2/5] Testing isolated Git worktree create/list/remove..."
WT_JSON="$("$CLI_BIN" --config "$TMP_DIR/config.toml" --json worktree create /home/agentuser/project --name iso-1 --branch feat/iso-1 --create-branch --host dockerbox)"
WT_PATH="$(printf '%s' "$WT_JSON" | python3 -c 'import sys,json; print(json.load(sys.stdin)["WorktreeReady"]["worktree_path"])')"
printf '%s' "$WT_PATH" | grep -q "worktrees"
"$CLI_BIN" --config "$TMP_DIR/config.toml" --json worktree list /home/agentuser/project --host dockerbox | grep -q "feat/iso-1"
"$CLI_BIN" --config "$TMP_DIR/config.toml" worktree remove "$WT_PATH" --host dockerbox

echo "[3/5] Running session in isolated --worktree..."
RUN_OUT="$("$CLI_BIN" --config "$TMP_DIR/config.toml" run custom-wt dockerbox /home/agentuser/project --worktree agent-wt --branch feat/agent-wt --prompt "check worktree")"
printf '%s\n' "$RUN_OUT" | grep -q "Worktree OK"

echo "[4/5] Verifying takeover + audit.jsonl permissions and entries..."
SID="$("$CLI_BIN" --config "$TMP_DIR/config.toml" --json sessions --host dockerbox --all | python3 -c 'import sys,json; print(json.load(sys.stdin)["SessionList"][0]["ra_session_id"])')"
"$CLI_BIN" --config "$TMP_DIR/config.toml" session takeover "$SID" --host dockerbox

AUDIT_CHECK="$(docker exec "$CONTAINER_ID" bash -lc 'f=$(find /home/agentuser/.local/state/remote-agents -name audit.jsonl | head -n1); stat -c "%a" "$f"; cat "$f"')"
printf '%s\n' "$AUDIT_CHECK" | head -n1 | grep -q "^600$"
printf '%s\n' "$AUDIT_CHECK" | grep -q "worktree_create"
printf '%s\n' "$AUDIT_CHECK" | grep -q "session_create"
printf '%s\n' "$AUDIT_CHECK" | grep -q "takeover"

echo "[5/5] Stopping remote daemon..."
"$CLI_BIN" --config "$TMP_DIR/config.toml" daemon stop --host dockerbox
echo "Takeover + Worktree + Audit Docker E2E passed!"
