#!/usr/bin/env bash
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
cd "$ROOT_DIR"

if ! command -v docker >/dev/null 2>&1; then
    echo "docker not installed; skipping airgapped Phase 1 E2E test" >&2
    exit 1
fi

echo "[1/6] Building remote-agents and remote-agentsd..."
cargo build -p ra-cli -p ra-daemon

CLI_BIN="$ROOT_DIR/target/debug/remote-agents"
DAEMON_BIN="$ROOT_DIR/target/debug/remote-agentsd"
export REMOTE_AGENTS_DAEMON_BIN="$DAEMON_BIN"

TMP_DIR="$(mktemp -d)"
NET_NAME="ra-airgap-net-$$"
CONTAINER_ID=""
FWD_PID=""
cleanup() {
    set +e
    if [ -n "$FWD_PID" ]; then
        kill "$FWD_PID" >/dev/null 2>&1 || true
        wait "$FWD_PID" >/dev/null 2>&1 || true
    fi
    if [ -n "$CONTAINER_ID" ]; then
        docker rm -f "$CONTAINER_ID" >/dev/null 2>&1 || true
    fi
    docker network rm "$NET_NAME" >/dev/null 2>&1 || true
    rm -rf "$TMP_DIR"
}
trap cleanup EXIT

echo "[2/6] Building minimal OpenSSH image (AllowTcpForwarding no, no Node.js, no agent CLIs)..."
docker build -q -t remote-agents-sshd-e2e -f tests/e2e/Dockerfile tests/e2e >/dev/null

echo "[3/6] Starting outbound-internet-blocked (--internal) container..."
docker network create --internal "$NET_NAME" >/dev/null
ssh-keygen -q -t ed25519 -N "" -f "$TMP_DIR/id_ed25519"
CONTAINER_ID="$(docker run -d --network "$NET_NAME" remote-agents-sshd-e2e)"
CONTAINER_IP="$(docker inspect -f '{{range .NetworkSettings.Networks}}{{.IPAddress}}{{end}}' "$CONTAINER_ID")"
if [ -z "$CONTAINER_IP" ]; then
    echo "ERROR: failed to determine airgapped container IP" >&2
    exit 1
fi

docker cp "$TMP_DIR/id_ed25519.pub" "$CONTAINER_ID:/home/agentuser/.ssh/authorized_keys"
docker exec "$CONTAINER_ID" bash -lc '
    chown agentuser:agentuser /home/agentuser/.ssh/authorized_keys &&
    chmod 600 /home/agentuser/.ssh/authorized_keys &&
    su -s /bin/bash agentuser -c "git -C /home/agentuser/project init -q"
'

# Confirm container truly has no Node.js and no agent CLI installed.
docker exec "$CONTAINER_ID" bash -lc '
    if command -v node >/dev/null 2>&1; then echo "unexpected node in container" >&2; exit 1; fi
    if command -v claude >/dev/null 2>&1 || command -v codex >/dev/null 2>&1; then echo "unexpected agent in container" >&2; exit 1; fi
'

# Wait for sshd to accept TCP connections on the internal bridge IP.
for _ in $(seq 1 30); do
    if python3 -c "import socket, sys; s = socket.create_connection((sys.argv[1], 2222), 0.5); s.close()" "$CONTAINER_IP" 2>/dev/null; then
        break
    fi
    sleep 0.2
done

# Create a LOCAL-ONLY ACP v1 mock agent (NEVER copied into the container!)
cat > "$TMP_DIR/local_teleport_acp.py" <<'PYEOF'
#!/usr/bin/env python3
import json, sys

next_req_id = 100

def send(obj):
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()

def call_client(method, params):
    global next_req_id
    next_req_id += 1
    cid = next_req_id
    send({"jsonrpc": "2.0", "id": cid, "method": method, "params": params})
    while True:
        line = sys.stdin.readline()
        if not line:
            raise RuntimeError("EOF waiting for client response")
        msg = json.loads(line)
        if msg.get("id") == cid:
            if "error" in msg:
                raise RuntimeError(f"client error: {msg['error']}")
            return msg.get("result", {})

for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    msg = json.loads(line)
    method = msg.get("method")
    rid = msg.get("id")
    if method == "initialize":
        send({
            "jsonrpc": "2.0", "id": rid,
            "result": {
                "protocolVersion": 1,
                "agentCapabilities": {"loadSession": False, "promptCapabilities": {}},
                "agentInfo": {"name": "local-teleport-mock", "version": "0.1.0"},
                "authMethods": []
            }
        })
    elif method == "session/new":
        send({"jsonrpc": "2.0", "id": rid, "result": {"sessionId": "tp-airgap-1"}})
    elif method == "session/prompt":
        call_client("fs/write_text_file", {
            "sessionId": "tp-airgap-1",
            "path": "airgap_proof.txt",
            "content": "hello-from-local-teleport-agent"
        })
        read_res = call_client("fs/read_text_file", {
            "sessionId": "tp-airgap-1",
            "path": "airgap_proof.txt"
        })
        term = call_client("terminal/create", {
            "sessionId": "tp-airgap-1",
            "command": "sh",
            "args": ["-c", "printf 'REMOTE_OK:%s' \"$(cat airgap_proof.txt)\""]
        })
        tid = term["terminalId"]
        wait_res = call_client("terminal/wait_for_exit", {
            "sessionId": "tp-airgap-1",
            "terminalId": tid
        })
        out_res = call_client("terminal/output", {
            "sessionId": "tp-airgap-1",
            "terminalId": tid
        })
        call_client("terminal/release", {
            "sessionId": "tp-airgap-1",
            "terminalId": tid
        })
        summary = f"TELEPORT_OK|read={read_res['content']}|exit={wait_res.get('exitCode')}|pty={out_res['output'].strip()}\n"
        send({
            "jsonrpc": "2.0", "method": "session/update",
            "params": {
                "sessionId": "tp-airgap-1",
                "update": {"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": summary}}
            }
        })
        send({"jsonrpc": "2.0", "id": rid, "result": {"stopReason": "end_turn"}})
PYEOF
chmod 755 "$TMP_DIR/local_teleport_acp.py"

export HOME="$TMP_DIR/home"
export XDG_CONFIG_HOME="$TMP_DIR/home/.config"
export XDG_STATE_HOME="$TMP_DIR/home/.local/state"
export XDG_DATA_HOME="$TMP_DIR/home/.local/share"
mkdir -p "$HOME/.ssh"

cat > "$TMP_DIR/config.toml" <<EOF
version = 1

[defaults]
agent = "teleport-mock"
permission_mode = "ask"
protocol_preference = "v1"

[ssh]
strict_host_key_checking = "accept-new"

[hosts.airgapbox]
destination = "agentuser@$CONTAINER_IP"
port = 2222
identity_file = "$TMP_DIR/id_ed25519"
default_workspace = "/home/agentuser/project"

[agents.teleport-mock]
command = "$TMP_DIR/local_teleport_acp.py"
args = []
EOF

echo "[4/6] Running --teleport against airgapped container (zero remote agent install)..."
TP_OUT="$("$CLI_BIN" --config "$TMP_DIR/config.toml" run teleport-mock airgapbox /home/agentuser/project --teleport --prompt "prove airgapped teleport")"
printf '%s\n' "$TP_OUT"
printf '%s\n' "$TP_OUT" | grep -q "TELEPORT_OK|read=hello-from-local-teleport-agent|exit=0|pty=REMOTE_OK:hello-from-local-teleport-agent"

REMOTE_FILE="$(docker exec "$CONTAINER_ID" cat /home/agentuser/project/airgap_proof.txt)"
if [ "$REMOTE_FILE" != "hello-from-local-teleport-agent" ]; then
    echo "ERROR: expected airgap_proof.txt inside container, got: $REMOTE_FILE" >&2
    exit 1
fi

echo "[5/6] Verifying Mux v3 port tunneling (remote-agents forward) with AllowTcpForwarding no..."
docker exec -d "$CONTAINER_ID" su -s /bin/bash agentuser -c 'python3 -c "
from http.server import BaseHTTPRequestHandler, HTTPServer
class H(BaseHTTPRequestHandler):
    def do_GET(self):
        body = b\"MUX_V3_TUNNEL_OK\"
        self.send_response(200)
        self.send_header(\"Content-Length\", str(len(body)))
        self.end_headers()
        self.wfile.write(body)
    def log_message(self, *args):
        pass
HTTPServer((\"127.0.0.1\", 18765), H).serve_forever()
"'

# Wait for HTTP server inside container to listen.
for _ in $(seq 1 30); do
    if docker exec "$CONTAINER_ID" python3 -c 'import socket; s=socket.create_connection(("127.0.0.1", 18765), 0.5); s.close()' 2>/dev/null; then
        break
    fi
    sleep 0.2
done

"$CLI_BIN" --config "$TMP_DIR/config.toml" forward 18765 --local-port 18766 --host airgapbox >"$TMP_DIR/forward.log" 2>&1 &
FWD_PID=$!

TUNNEL_BODY=""
for _ in $(seq 1 40); do
    if TUNNEL_BODY="$(curl -fsS --max-time 2 http://127.0.0.1:18766/ 2>/dev/null)"; then
        break
    fi
    sleep 0.25
done

if [ "$TUNNEL_BODY" != "MUX_V3_TUNNEL_OK" ]; then
    echo "ERROR: Mux v3 port tunnel did not return expected body (got: '$TUNNEL_BODY')" >&2
    cat "$TMP_DIR/forward.log" >&2 || true
    exit 1
fi
echo "Mux v3 tunnel returned: $TUNNEL_BODY"

kill "$FWD_PID" >/dev/null 2>&1 || true
wait "$FWD_PID" >/dev/null 2>&1 || true
FWD_PID=""

echo "[6/6] Stopping daemon cleanly..."
"$CLI_BIN" --config "$TMP_DIR/config.toml" daemon stop --host airgapbox
echo "Airgapped Phase 1 E2E (--teleport + Mux v3 port tunnel) passed!"
