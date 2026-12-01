#!/usr/bin/env bash
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
cd "$ROOT_DIR"

if ! command -v docker >/dev/null 2>&1; then
    echo "docker not installed; skipping Phase 3 E2E test" >&2
    exit 1
fi

echo "[1/6] Building remote-agents and remote-agentsd..."
cargo build -p ra-cli -p ra-daemon

CLI_BIN="$ROOT_DIR/target/debug/remote-agents"
DAEMON_BIN="$ROOT_DIR/target/debug/remote-agentsd"
export REMOTE_AGENTS_DAEMON_BIN="$DAEMON_BIN"

TMP_DIR="$(mktemp -d)"
CONTAINER_ID=""
GW_PID=""
HOOK_PID=""
cleanup() {
    set +e
    if [ -n "$GW_PID" ]; then
        kill "$GW_PID" >/dev/null 2>&1 || true
        wait "$GW_PID" >/dev/null 2>&1 || true
    fi
    if [ -n "$HOOK_PID" ]; then
        kill "$HOOK_PID" >/dev/null 2>&1 || true
        wait "$HOOK_PID" >/dev/null 2>&1 || true
    fi
    if [ -n "$CONTAINER_ID" ]; then
        docker rm -f "$CONTAINER_ID" >/dev/null 2>&1 || true
    fi
    rm -rf "$TMP_DIR"
}
trap cleanup EXIT

echo "[2/6] Starting OpenSSH container for Phase 3 E2E (mesh, race arena, pocket gateway)..."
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
        printf \"STATUS=BROKEN\\n\" > app.txt &&
        git add app.txt &&
        git commit -q -m init
    "
'

# Local workspace for Multi-Host Mesh test
LOCAL_WS="$TMP_DIR/local-ui"
mkdir -p "$LOCAL_WS"
printf 'UI_VER=1\n' > "$LOCAL_WS/ui.txt"

# Local-only Mesh mock ACP agent that spawns the injected `ra-mesh` MCP server and edits BOTH local & remote!
cat > "$TMP_DIR/mesh_agent.py" <<'PYEOF'
#!/usr/bin/env python3
import json, subprocess, sys

mcp_proc = None
mcp_id = 0

def send(obj):
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()

def mcp_call(method, params):
    global mcp_id
    mcp_id += 1
    cid = mcp_id
    mcp_proc.stdin.write(json.dumps({"jsonrpc": "2.0", "id": cid, "method": method, "params": params}) + "\n")
    mcp_proc.stdin.flush()
    line = mcp_proc.stdout.readline()
    return json.loads(line)["result"]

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
                "agentInfo": {"name": "mock-mesh-agent", "version": "0.1.0"},
                "authMethods": []
            }
        })
    elif m == "session/new":
        servers = msg.get("params", {}).get("mcpServers", [])
        ra_mesh = next(s for s in servers if s["name"] == "ra-mesh")
        mcp_proc = subprocess.Popen(
            [ra_mesh["command"]] + ra_mesh.get("args", []),
            stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True
        )
        mcp_call("initialize", {})
        send({"jsonrpc": "2.0", "id": rid, "result": {"sessionId": "mesh-1"}})
    elif m == "session/prompt":
        ui_txt = mcp_call("tools/call", {"name": "mesh_read_file", "arguments": {"mount": "local", "path": "ui.txt"}})["content"][0]["text"].strip()
        api_txt = mcp_call("tools/call", {"name": "mesh_read_file", "arguments": {"mount": "api", "path": "app.txt"}})["content"][0]["text"].strip()
        mcp_call("tools/call", {"name": "mesh_write_file", "arguments": {"mount": "local", "path": "synced.txt", "content": f"from-api:{api_txt}\n"}})
        mcp_call("tools/call", {"name": "mesh_write_file", "arguments": {"mount": "api", "path": "synced_from_ui.txt", "content": f"from-local:{ui_txt}\n"}})
        search_out = mcp_call("tools/call", {"name": "mesh_search", "arguments": {"query": "synced"}})["content"][0]["text"]
        exec_out = mcp_call("tools/call", {"name": "mesh_exec", "arguments": {"mount": "api", "command": "cat synced_from_ui.txt"}})["content"][0]["text"]
        summary = f"MESH_OK|ui={ui_txt}|api={api_txt}|search={search_out.replace(chr(10), ',')}|exec={exec_out.strip()}\n"
        send({
            "jsonrpc": "2.0", "method": "session/update",
            "params": {
                "sessionId": "mesh-1",
                "update": {"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": summary}}
            }
        })
        send({"jsonrpc": "2.0", "id": rid, "result": {"stopReason": "end_turn"}})
        if mcp_proc:
            mcp_proc.stdin.close()
            mcp_proc.wait(timeout=5)
PYEOF
chmod 755 "$TMP_DIR/mesh_agent.py"

# Remote mock agents for Race Arena (winner fixes app.txt, loser leaves it broken) and Gateway (requests approval!)
cat > "$TMP_DIR/race_winner.py" <<'PYEOF'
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
    m, rid = msg.get("method"), msg.get("id")
    if m == "initialize":
        send({"jsonrpc":"2.0","id":rid,"result":{"protocolVersion":1,"agentCapabilities":{"loadSession":False,"promptCapabilities":{}},"agentInfo":{"name":"race-winner","version":"0.1"},"authMethods":[]}})
    elif m == "session/new":
        send({"jsonrpc":"2.0","id":rid,"result":{"sessionId":"w-1"}})
    elif m == "session/prompt":
        with open("app.txt", "w", encoding="utf-8") as f:
            f.write("STATUS=FIXED_BY_WINNER\n")
        with open("winner_notes.txt", "w", encoding="utf-8") as f:
            f.write("created-in-worktree\n")
        send({"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"w-1","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"fixed\n"}}}})
        send({"jsonrpc":"2.0","id":rid,"result":{"stopReason":"end_turn"}})
PYEOF

cat > "$TMP_DIR/race_loser.py" <<'PYEOF'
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
    m, rid = msg.get("method"), msg.get("id")
    if m == "initialize":
        send({"jsonrpc":"2.0","id":rid,"result":{"protocolVersion":1,"agentCapabilities":{"loadSession":False,"promptCapabilities":{}},"agentInfo":{"name":"race-loser","version":"0.1"},"authMethods":[]}})
    elif m == "session/new":
        send({"jsonrpc":"2.0","id":rid,"result":{"sessionId":"l-1"}})
    elif m == "session/prompt":
        with open("app.txt", "w", encoding="utf-8") as f:
            f.write("STATUS=STILL_BROKEN\n")
        send({"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"l-1","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"attempted\n"}}}})
        send({"jsonrpc":"2.0","id":rid,"result":{"stopReason":"end_turn"}})
PYEOF

cat > "$TMP_DIR/gw_agent.py" <<'PYEOF'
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
    m, rid = msg.get("method"), msg.get("id")
    if m == "initialize":
        send({"jsonrpc":"2.0","id":rid,"result":{"protocolVersion":1,"agentCapabilities":{"loadSession":False,"promptCapabilities":{}},"agentInfo":{"name":"gw-agent","version":"0.1"},"authMethods":[]}})
    elif m == "session/new":
        send({"jsonrpc":"2.0","id":rid,"result":{"sessionId":"gw-1"}})
    elif m == "session/prompt":
        prompt = msg.get("params", {}).get("prompt", [{}])[0].get("text", "")
        if "approve-me" in prompt:
            send({
                "jsonrpc":"2.0", "id": 5001, "method": "session/request_permission",
                "params": {
                    "sessionId": "gw-1",
                    "toolCall": {"toolCallId":"tc-gw-1","title":"Run DB migration","kind":"execute","status":"pending"},
                    "options": [
                        {"optionId":"allow_once","name":"Allow Once","kind":"allow_once"},
                        {"optionId":"reject_once","name":"Deny","kind":"reject_once"}
                    ]
                }
            })
            reply = json.loads(sys.stdin.readline())
            outcome = reply.get("result", {}).get("outcome", {})
            send({"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"gw-1","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":f"GW_APPROVED:{outcome.get('outcome')}:{outcome.get('optionId')}\n"}}}})
        else:
            send({"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"gw-1","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":f"GW_ECHO:{prompt}\n"}}}})
        send({"jsonrpc":"2.0","id":rid,"result":{"stopReason":"end_turn"}})
PYEOF

docker cp "$TMP_DIR/race_winner.py" "$CONTAINER_ID:/usr/local/bin/race-winner"
docker cp "$TMP_DIR/race_loser.py" "$CONTAINER_ID:/usr/local/bin/race-loser"
docker cp "$TMP_DIR/gw_agent.py" "$CONTAINER_ID:/usr/local/bin/gw-agent"
docker exec "$CONTAINER_ID" chmod 755 /usr/local/bin/race-winner /usr/local/bin/race-loser /usr/local/bin/gw-agent

export HOME="$TMP_DIR/home"
export XDG_CONFIG_HOME="$TMP_DIR/home/.config"
export XDG_STATE_HOME="$TMP_DIR/home/.local/state"
export XDG_DATA_HOME="$TMP_DIR/home/.local/share"
mkdir -p "$HOME/.ssh"

cat > "$TMP_DIR/config.toml" <<EOF
version = 1

[defaults]
agent = "mesh-mock"
permission_mode = "ask"
protocol_preference = "v1"

[ssh]
strict_host_key_checking = "accept-new"

[hosts.p3box]
destination = "agentuser@127.0.0.1"
port = $HOST_PORT
identity_file = "$TMP_DIR/id_ed25519"
default_workspace = "/home/agentuser/project"

[agents.mesh-mock]
command = "$TMP_DIR/mesh_agent.py"
args = []

[agents.winner]
command = "/usr/local/bin/race-winner"
args = []

[agents.loser]
command = "/usr/local/bin/race-loser"
args = []

[agents.gw-mock]
command = "/usr/local/bin/gw-agent"
args = []
EOF

echo "[3/6] Verifying Multi-Host Mesh (\`remote-agents mesh --mount local:... --mount api:p3box:...\`)..."
MESH_OUT="$("$CLI_BIN" --config "$TMP_DIR/config.toml" mesh mesh-mock \
    --mount "local:$LOCAL_WS" \
    --mount "api:p3box:/home/agentuser/project" \
    --prompt "sync both hosts")"
printf '%s\n' "$MESH_OUT"
printf '%s\n' "$MESH_OUT" | grep -q "MESH_OK|ui=UI_VER=1|api=STATUS=BROKEN"
printf '%s\n' "$MESH_OUT" | grep -q "@local:synced.txt"
printf '%s\n' "$MESH_OUT" | grep -q "@api:synced_from_ui.txt"
grep -q "from-api:STATUS=BROKEN" "$LOCAL_WS/synced.txt"
docker exec "$CONTAINER_ID" grep -q "from-local:UI_VER=1" /home/agentuser/project/synced_from_ui.txt
docker exec "$CONTAINER_ID" rm -f /home/agentuser/project/synced_from_ui.txt

echo "[4/6] Verifying Parallel Worktree Race Arena (\`remote-agents race --verify --auto-apply-winner\`)..."
RACE_JSON="$("$CLI_BIN" --config "$TMP_DIR/config.toml" --json race p3box /home/agentuser/project \
    --agents loser,winner \
    --prompt "fix app.txt" \
    --verify "grep -q FIXED_BY_WINNER app.txt" \
    --auto-apply-winner)"
printf '%s\n' "$RACE_JSON" | python3 -c '
import json, sys
sb = json.loads(sys.stdin.read())
assert sb["applied_winner"] == "winner", sb
assert sb["cleaned_worktrees"] == 2, sb
assert sb["contestants"][0]["agent_id"] == "winner", sb
assert sb["contestants"][0]["verify_passed"] is True, sb
assert sb["contestants"][1]["agent_id"] == "loser", sb
assert sb["contestants"][1]["verify_passed"] is False, sb
print("Race scoreboard verified: winner applied & 2 worktrees cleaned")
'
docker exec "$CONTAINER_ID" grep -q "STATUS=FIXED_BY_WINNER" /home/agentuser/project/app.txt
docker exec "$CONTAINER_ID" grep -q "created-in-worktree" /home/agentuser/project/winner_notes.txt

echo "[5/6] Verifying Pocket Mission Control (\`remote-agents gateway\`) + 1-tap approval + ntfy push..."
# Start a persistent remote session for gateway to control (using --keep-session via exec)
EXEC_INFO="$("$CLI_BIN" --config "$TMP_DIR/config.toml" --json exec gw-mock p3box /home/agentuser/project --permission ask --prompt "warm-up" --keep-session)"
GW_SID="$(printf '%s\n' "$EXEC_INFO" | tail -n 1 | python3 -c 'import json, sys; print(json.loads(sys.stdin.read())["session_id"])')"

# Start local mock ntfy receiver
WEBHOOK_LOG="$TMP_DIR/ntfy.jsonl"
python3 - "$WEBHOOK_LOG" <<'PYEOF' > "$TMP_DIR/hook_port.txt" &
import json, sys
from http.server import BaseHTTPRequestHandler, HTTPServer
log_path = sys.argv[1]
class H(BaseHTTPRequestHandler):
    def do_POST(self):
        n = int(self.headers.get("Content-Length", "0"))
        body = self.rfile.read(n).decode("utf-8", "replace")
        with open(log_path, "a", encoding="utf-8") as f:
            f.write(json.dumps({"title": self.headers.get("Title", ""), "body": body}) + "\n")
        self.send_response(200)
        self.end_headers()
        self.wfile.write(b"ok")
    def log_message(self, *args):
        pass
srv = HTTPServer(("127.0.0.1", 0), H)
print(srv.server_address[1], flush=True)
srv.serve_forever()
PYEOF
HOOK_PID=$!
for _ in $(seq 1 30); do
    if [ -s "$TMP_DIR/hook_port.txt" ]; then break; fi
    sleep 0.1
done
HOOK_PORT="$(cat "$TMP_DIR/hook_port.txt")"

GW_TOKEN="phase3-test-bearer-token-0123456789abcdef"
GW_PORT="$(python3 -c 'import socket; s=socket.socket(); s.bind(("127.0.0.1",0)); print(s.getsockname()[1]); s.close()')"

"$CLI_BIN" --config "$TMP_DIR/config.toml" gateway \
    --host p3box \
    --bind "127.0.0.1:$GW_PORT" \
    --token "$GW_TOKEN" \
    --session "$GW_SID" \
    --ntfy-url "http://127.0.0.1:$HOOK_PORT/alerts" >"$TMP_DIR/gw.log" 2>&1 &
GW_PID=$!

for _ in $(seq 1 40); do
    if curl -s -o /dev/null "http://127.0.0.1:$GW_PORT/api/health"; then break; fi
    sleep 0.2
done

# 1. Verify unauthenticated request is rejected with 401
UNAUTH_CODE="$(curl -s -o /dev/null -w '%{http_code}' "http://127.0.0.1:$GW_PORT/api/sessions")"
if [ "$UNAUTH_CODE" != "401" ]; then
    echo "ERROR: expected 401 without Bearer token, got $UNAUTH_CODE" >&2
    exit 1
fi

# 2. Verify mobile HTML UI serves 200 OK with token
curl -fsS -H "Authorization: Bearer $GW_TOKEN" "http://127.0.0.1:$GW_PORT/" | grep -q "Pocket Mission Control"

# 3. Verify GET /api/sessions & GET /api/sessions/<sid>/diff
curl -fsS -H "Authorization: Bearer $GW_TOKEN" "http://127.0.0.1:$GW_PORT/api/sessions" | grep -q "$GW_SID"
curl -fsS -H "Authorization: Bearer $GW_TOKEN" "http://127.0.0.1:$GW_PORT/api/sessions/$GW_SID/diff" | grep -q "app.txt"

# 4. Trigger a prompt that asks for permission, verify ntfy webhook fires, approve via POST /approve!
curl -fsS -X POST \
    -H "Authorization: Bearer $GW_TOKEN" \
    -H "Content-Type: application/json" \
    -d '{"text":"approve-me","takeover":true}' \
    "http://127.0.0.1:$GW_PORT/api/sessions/$GW_SID/prompt" >/dev/null

APPROVAL_ID=""
for _ in $(seq 1 40); do
    APPROVAL_ID="$(curl -fsS -H "Authorization: Bearer $GW_TOKEN" "http://127.0.0.1:$GW_PORT/api/sessions/$GW_SID/events" | python3 -c '
import json, sys
d = json.loads(sys.stdin.read())
p = d.get("pending_approvals", [])
print(p[0]["approval_id"] if p else "")
')"
    if [ -n "$APPROVAL_ID" ]; then break; fi
    sleep 0.2
done
if [ -z "$APPROVAL_ID" ]; then
    echo "ERROR: expected pending approval in gateway API" >&2
    cat "$TMP_DIR/gw.log" >&2 || true
    exit 1
fi

curl -fsS -X POST \
    -H "Authorization: Bearer $GW_TOKEN" \
    -H "Content-Type: application/json" \
    -d "{\"approval_id\":\"$APPROVAL_ID\",\"decision\":\"selected\",\"option_id\":\"allow_once\"}" \
    "http://127.0.0.1:$GW_PORT/api/sessions/$GW_SID/approve" >/dev/null

# Wait for agent completion & verify both transcript output and outbound ntfy webhook!
FOUND_APPROVED=0
for _ in $(seq 1 40); do
    EVS="$(curl -fsS -H "Authorization: Bearer $GW_TOKEN" "http://127.0.0.1:$GW_PORT/api/sessions/$GW_SID/events")"
    if printf '%s' "$EVS" | grep -q "GW_APPROVED:selected:allow_once"; then
        FOUND_APPROVED=1
        break
    fi
    sleep 0.2
done
if [ "$FOUND_APPROVED" -ne 1 ]; then
    echo "ERROR: gateway approval did not resolve remote session turn" >&2
    exit 1
fi
grep -q "Approval Required" "$WEBHOOK_LOG"
echo "Pocket Mission Control + 1-tap approval + ntfy push webhook verified!"

kill "$GW_PID" >/dev/null 2>&1 || true
wait "$GW_PID" >/dev/null 2>&1 || true
GW_PID=""

echo "[6/6] Stopping daemon cleanly..."
"$CLI_BIN" --config "$TMP_DIR/config.toml" daemon stop --host p3box
echo "Phase 3 E2E (Multi-Host Mesh + Parallel Worktree Race Arena + Pocket Mission Control) passed!"
