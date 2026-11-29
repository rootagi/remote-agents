#!/usr/bin/env bash
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
cd "$ROOT_DIR"

if ! command -v docker >/dev/null 2>&1; then
    echo "docker not installed; skipping Phase 2 E2E test" >&2
    exit 1
fi

echo "[1/6] Building remote-agents and remote-agentsd..."
cargo build -p ra-cli -p ra-daemon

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

echo "[2/6] Starting OpenSSH container for Phase 2 E2E (checkpoints, acp bridge, headless exec)..."
docker build -q -t remote-agents-sshd-e2e -f tests/e2e/Dockerfile tests/e2e >/dev/null
ssh-keygen -q -t ed25519 -N "" -f "$TMP_DIR/id_ed25519"
CONTAINER_ID="$(docker run -d -p 127.0.0.1::2222 remote-agents-sshd-e2e)"
HOST_PORT="$(docker port "$CONTAINER_ID" 2222/tcp | head -n1 | awk -F: '{print $NF}')"

docker cp "$TMP_DIR/id_ed25519.pub" "$CONTAINER_ID:/home/agentuser/.ssh/authorized_keys"
docker exec "$CONTAINER_ID" bash -lc '
    chown agentuser:agentuser /home/agentuser/.ssh/authorized_keys &&
    chmod 600 /home/agentuser/.ssh/authorized_keys &&
    su -s /bin/bash agentuser -c "
        cd /home/agentuser/project &&
        git init -q &&
        git config user.name Tester &&
        git config user.email tester@example.com &&
        printf \"v1-clean\\n\" > app.txt &&
        git add app.txt &&
        git commit -q -m init
    "
'

cat > "$TMP_DIR/mock_phase2_acp.py" <<'PYEOF'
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
    m = msg.get("method")
    rid = msg.get("id")
    if m == "initialize":
        send({
            "jsonrpc": "2.0", "id": rid,
            "result": {
                "protocolVersion": 1,
                "agentCapabilities": {"loadSession": False, "promptCapabilities": {}},
                "agentInfo": {"name": "phase2-mock-acp", "version": "0.1.0"},
                "authMethods": []
            }
        })
    elif m == "session/new":
        send({"jsonrpc": "2.0", "id": rid, "result": {"sessionId": "p2-sess-1"}})
    elif m == "session/prompt":
        prompt = msg.get("params", {}).get("prompt", [{}])[0].get("text", "")
        if "make-good" in prompt:
            with open("app.txt", "w", encoding="utf-8") as f:
                f.write("v2-good\n")
            reply = "Wrote v2-good\n"
        elif "make-broken" in prompt:
            with open("app.txt", "w", encoding="utf-8") as f:
                f.write("v3-broken\n")
            with open("temp_junk.txt", "w", encoding="utf-8") as f:
                f.write("junk\n")
            reply = "Wrote v3-broken\n"
        else:
            reply = f"ACP_IDE_REPLY:{prompt}\n"
        send({
            "jsonrpc": "2.0", "method": "session/update",
            "params": {
                "sessionId": "p2-sess-1",
                "update": {"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": reply}}
            }
        })
        send({"jsonrpc": "2.0", "id": rid, "result": {"stopReason": "end_turn"}})
PYEOF
docker cp "$TMP_DIR/mock_phase2_acp.py" "$CONTAINER_ID:/usr/local/bin/mock-phase2-acp"
docker exec "$CONTAINER_ID" chmod 755 /usr/local/bin/mock-phase2-acp

export HOME="$TMP_DIR/home"
export XDG_CONFIG_HOME="$TMP_DIR/home/.config"
export XDG_STATE_HOME="$TMP_DIR/home/.local/state"
export XDG_DATA_HOME="$TMP_DIR/home/.local/share"
mkdir -p "$HOME/.ssh"

cat > "$TMP_DIR/config.toml" <<EOF
version = 1

[defaults]
agent = "p2-mock"
permission_mode = "accept_edits"
protocol_preference = "v1"

[ssh]
strict_host_key_checking = "accept-new"

[hosts.p2box]
destination = "agentuser@127.0.0.1"
port = $HOST_PORT
identity_file = "$TMP_DIR/id_ed25519"
default_workspace = "/home/agentuser/project"

[agents.p2-mock]
command = "/usr/local/bin/mock-phase2-acp"
args = []
EOF

echo "[3/6] Verifying headless \`remote-agents exec\` with passing --verify & --json..."
EXEC_OK_OUT="$("$CLI_BIN" --config "$TMP_DIR/config.toml" --json exec p2-mock p2box /home/agentuser/project \
    --prompt "make-good" \
    --verify "grep -q v2-good app.txt")"
printf '%s\n' "$EXEC_OK_OUT" | tail -n 1 | python3 -c '
import json, sys
s = json.loads(sys.stdin.read())
assert s["type"] == "exec_summary", s
assert s["exit_code"] == 0, s
assert s["verify_exit_code"] == 0, s
assert s["undone_on_fail"] is False, s
'

echo "[4/6] Verifying headless \`remote-agents exec\` with failing --verify + --auto-undo-on-fail (exit 2)..."
set +e
EXEC_FAIL_OUT="$("$CLI_BIN" --config "$TMP_DIR/config.toml" --json exec p2-mock p2box /home/agentuser/project \
    --prompt "make-broken" \
    --verify "grep -q v2-good app.txt" \
    --auto-undo-on-fail)"
EXEC_FAIL_CODE=$?
set -e
if [ "$EXEC_FAIL_CODE" -ne 2 ]; then
    echo "ERROR: expected exit code 2 on verify failure, got $EXEC_FAIL_CODE" >&2
    printf '%s\n' "$EXEC_FAIL_OUT" >&2
    exit 1
fi
printf '%s\n' "$EXEC_FAIL_OUT" | tail -n 1 | python3 -c '
import json, sys
s = json.loads(sys.stdin.read())
assert s["type"] == "exec_summary", s
assert s["exit_code"] == 2, s
assert s["undone_on_fail"] is True, s
'
# Confirm --auto-undo-on-fail restored app.txt to v2-good and removed temp_junk.txt!
RESTORED_APP="$(docker exec "$CONTAINER_ID" cat /home/agentuser/project/app.txt)"
if [ "$RESTORED_APP" != "v2-good" ]; then
    echo "ERROR: expected app.txt reverted to v2-good, got: $RESTORED_APP" >&2
    exit 1
fi
if docker exec "$CONTAINER_ID" test -e /home/agentuser/project/temp_junk.txt; then
    echo "ERROR: expected temp_junk.txt to be removed by checkpoint undo" >&2
    exit 1
fi

echo "[5/6] Verifying \`remote-agents acp\` local stdio IDE bridge (Zed/JetBrains/Neovim protocol)..."
python3 - "$CLI_BIN" "$TMP_DIR/config.toml" <<'PYEOF'
import json, subprocess, sys

cli_bin, cfg_path = sys.argv[1], sys.argv[2]
proc = subprocess.Popen(
    [cli_bin, "--config", cfg_path, "acp", "--host", "p2box", "--agent", "p2-mock", "--workspace", "/home/agentuser/project"],
    stdin=subprocess.PIPE,
    stdout=subprocess.PIPE,
    stderr=subprocess.PIPE,
    text=True,
)

def send(obj):
    proc.stdin.write(json.dumps(obj) + "\n")
    proc.stdin.flush()

def recv_until_id(target_id):
    updates = []
    while True:
        line = proc.stdout.readline()
        if not line:
            err = proc.stderr.read()
            raise RuntimeError(f"acp bridge closed early; stderr={err}")
        msg = json.loads(line)
        if msg.get("id") == target_id:
            return msg, updates
        updates.append(msg)

send({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"protocolVersion": 1}})
init_res, _ = recv_until_id(1)
assert init_res["result"]["protocolVersion"] == 1, init_res
assert init_res["result"]["agentInfo"]["name"] == "remote-agents-acp", init_res

send({"jsonrpc": "2.0", "id": 2, "method": "session/new", "params": {"cwd": "/home/agentuser/project", "mcpServers": []}})
new_res, _ = recv_until_id(2)
sid = new_res["result"]["sessionId"]
assert sid, new_res

send({
    "jsonrpc": "2.0", "id": 3, "method": "session/prompt",
    "params": {"sessionId": sid, "prompt": [{"type": "text", "text": "hello-from-zed"}]}
})
prompt_res, updates = recv_until_id(3)
assert prompt_res["result"]["stopReason"] == "end_turn", prompt_res
joined = "".join(
    u.get("params", {}).get("update", {}).get("content", {}).get("text", "")
    for u in updates
    if u.get("method") == "session/update"
)
assert "ACP_IDE_REPLY:hello-from-zed" in joined, f"missing reply in updates: {updates}"

send({"jsonrpc": "2.0", "id": 4, "method": "session/load", "params": {"sessionId": sid}})
load_res, replay_updates = recv_until_id(4)
assert "result" in load_res, load_res
assert len(replay_updates) >= 1, replay_updates

proc.stdin.close()
proc.wait(timeout=10)
print("ACP stdio IDE bridge round-trip passed!")
PYEOF

echo "[6/6] Verifying \`remote-agents sessions prune\` & daemon stop..."
PRUNE_OUT="$("$CLI_BIN" --config "$TMP_DIR/config.toml" --json sessions prune --host p2box --keep 0)"
printf '%s\n' "$PRUNE_OUT" | python3 -c '
import json, sys
r = json.loads(sys.stdin.read())
rep = r["PruneReport"]
assert rep["sessions_deleted"] >= 2, rep
assert rep["snapshots_deleted"] >= 2, rep
print(f"Pruned {rep[\"sessions_deleted\"]} sessions, {rep[\"snapshots_deleted\"]} snapshots")
'

"$CLI_BIN" --config "$TMP_DIR/config.toml" daemon stop --host p2box
echo "Phase 2 E2E (Checkpoints + Auto-Undo + ACP IDE Bridge + Headless Exec + Prune) passed!"
