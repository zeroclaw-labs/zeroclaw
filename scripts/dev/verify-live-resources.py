#!/usr/bin/env python3
"""Check gateway handover, knowledge tools and SQLite admission with a real CLI.

Requires Unix, Python 3.11+ and the combined #13258 build with agent-runtime,
gateway, channel-filesystem and channel-telegram. Uses synthetic data, a
temporary home and a loopback provider. No API keys or accounts are needed.

    python3 scripts/dev/verify-live-resources.py target/debug/zeroclaw
    python3 scripts/dev/verify-live-resources.py target/debug/zeroclaw --pinned
"""
import argparse
import hashlib
from http.client import HTTPConnection
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
from pathlib import Path
import socket
import subprocess
import tempfile
import threading
import time
import tomllib

CONFIG = """schema_version = 4
[gateway]
host = "127.0.0.1"
port = {listen}
[tools]
optional = ["knowledge"]
[knowledge]
enabled = false
db_path = "{home}/graph.db"
[memory]
backend = "sqlite"
embedding_provider = "none"
[runtime_profiles.default]
max_history_messages = 10
[risk_profiles.default]
level = "supervised"
[providers.models.custom.local]
uri = "http://127.0.0.1:{port}/v1"
model = "test-chat"
native_tools = true
[agents.research]
model_provider = "custom.local"
runtime_profile = "default"
risk_profile = "default"
"""


def check(ok, detail):
    if not ok:
        raise AssertionError(detail)


class Provider(BaseHTTPRequestHandler):
    def log_message(self, *args):
        pass

    def do_GET(self):
        self.send_response(200)
        self.end_headers()
        self.wfile.write(b'{"object":"list","data":[]}')

    def do_POST(self):
        body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        check(body["model"] == "test-chat" and body["stream"], "unexpected model request")
        self.server.tool_lists.append([t["function"]["name"] for t in body.get("tools", [])])
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.end_headers()
        self.wfile.write(b'data: {"choices":[{"index":0,"delta":{"content":"Done."}}]}\n\n')
        self.wfile.write(b'data: {"choices":[{"index":0,"delta":{},"finish_reason":"stop"}]}\n\n')
        self.wfile.write(b'data: [DONE]\n\n')


def reserve_port():
    listener = socket.socket()
    listener.bind(("127.0.0.1", 0))
    listener.listen(1)
    return listener


def healthy(port):
    conn = HTTPConnection("127.0.0.1", port, timeout=1)
    try:
        conn.request("GET", "/health")
        response = conn.getresponse()
        response.read()
        return response.status == 200
    except OSError:
        return False
    finally:
        conn.close()


def wait_until(ready, message):
    deadline = time.monotonic() + 15
    while not ready():
        check(time.monotonic() < deadline, message)
        time.sleep(0.05)


def verify(args, server, daemon, stream, home, env):
    serial = 0
    config = home / "config.toml"

    def call(method, **params):
        nonlocal serial
        serial += 1
        request = {"jsonrpc": "2.0", "method": method, "id": serial, "params": params}
        stream.write(json.dumps(request).encode() + b"\n")
        stream.flush()
        completed = False
        while True:
            frame = json.loads(stream.readline())
            if frame.get("id") == serial:
                check("error" not in frame, f"RPC failed for {method}")
                if method == "session/prompt":
                    check(completed, "missing turn_complete")
                return frame["result"]
            event = frame.get("params", {})
            if method == "session/prompt" and event.get("session_id") == params["session_id"]:
                if event["type"] == "turn_complete":
                    check(not completed and event["outcome"] == "completed", "unexpected turn outcome")
                    completed = True

    def edit(key, value, *, accepted=True):
        result = subprocess.run(
            [args.binary, "config", "set", key, str(value).lower(), "--no-interactive", "--json"],
            cwd=home, env=env, stdin=subprocess.DEVNULL, capture_output=True, text=True, timeout=15,
        )
        check((result.returncode == 0) == accepted, (key, result.returncode, result.stderr[:300]))
        if accepted:
            section, field = key.split(".")
            saved = tomllib.loads(config.read_text())
            # Saving V4 can omit fields that return to their defaults.
            default = {"knowledge.enabled": False, "memory.backend": "sqlite"}.get(key)
            check(saved.get(section, {}).get(field, default) == value, f"disk mismatch for {key}")

    def ask(question):
        count = len(server.tool_lists)
        call("session/prompt", session_id=session, prompt=question)
        check(len(server.tool_lists) == count + 1, "expected exactly one provider request")
        return server.tool_lists[-1]

    def apply_on_turn(key, value):
        edit(key, value)
        tools = ask(f"After changing {key}")
        status = call("config/status")["application"]
        receipts = [
            record for record in status["records"]
            if record["target"].get("id") == session and record["path"] == key.split(".")
        ]
        check(len(receipts) == 1 and receipts[0]["outcome"] == "applied_live"
              and receipts[0]["revision"] == status["published_revision"], (key, receipts))
        return tools

    check(call("initialize")["server_pid"] == daemon.pid, "wrong daemon")
    session = call("session/new", agent_alias="research")["session_id"]
    initial = tomllib.loads(config.read_text())["gateway"]["port"]
    wait_until(lambda: healthy(initial), "initial gateway unavailable")
    with reserve_port() as busy:
        dest = busy.getsockname()[1]
        if not args.pinned:
            before = config.read_bytes()
            revision = call("config/status")["application"]["published_revision"]
            edit("gateway.port", dest, accepted=False)
            check(config.read_bytes() == before and healthy(initial),
                  "busy port touched disk or gateway")
            check(call("config/status")["application"]["published_revision"] == revision,
                  "busy port edit published")
            print("PASS busy port refused, unchanged file, revision and gateway health")

    edit("gateway.port", dest)
    if args.pinned:
        check(healthy(initial) and not healthy(dest), "pinned listener moved")
        print("PASS the CLI saved the new port and the pinned gateway kept its original port")
    else:
        wait_until(lambda: healthy(dest) and not healthy(initial), "gateway move failed")
        edit("gateway.port", initial)
        wait_until(lambda: healthy(initial) and not healthy(dest), "gateway rollback failed")
        print("PASS gateway moved to a free loopback port and returned to its original port")

        check("knowledge" not in ask("Initial tool list"), "knowledge already visible")
        for enabled in (True, False):
            tools = apply_on_turn("knowledge.enabled", enabled)
            check(("knowledge" in tools) == enabled, ("unexpected tool schema", tools))
        print("PASS knowledge absent, present and absent on three actual provider requests")
        for backend in ("none", "sqlite"):
            apply_on_turn("memory.backend", backend)
        print("PASS SQLite pause and resume each received a live application receipt")

    check(tomllib.loads(config.read_text())["schema_version"] == 4, "schema changed")
    check(call("status")["session_ids"] == [session] and daemon.poll() is None, "session replaced")
    print("PASS same PID, session and original Unix RPC connection")


def main():
    parser = argparse.ArgumentParser(
        description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter,
    )
    parser.add_argument("binary", type=Path)
    parser.add_argument("--pinned", action="store_true", help="only check a gateway pinned by --port")
    args = parser.parse_args()
    args.binary = args.binary.resolve(strict=True)
    with args.binary.open("rb") as binary:
        print("SHA256", hashlib.file_digest(binary, "sha256").hexdigest(), flush=True)
    with (
        tempfile.TemporaryDirectory(dir="/tmp") as tmp,
        ThreadingHTTPServer(("127.0.0.1", 0), Provider) as server,
        socket.socket(socket.AF_UNIX) as sock,
    ):
        server.tool_lists = []
        home = Path(tmp)
        endpoint = str(home / "rpc.sock")
        env = {"PATH": "/usr/bin:/bin", "HOME": tmp, "ZEROCLAW_CONFIG_DIR": ".",
               "ZEROCLAW_DATA_DIR": tmp, "ZEROCLAW_SOCKET": endpoint}
        with reserve_port() as reserved:
            listen = reserved.getsockname()[1]
        path = home / "config.toml"
        path.write_text(CONFIG.format(port=server.server_port, listen=listen, home=tmp))
        path.chmod(0o600)
        command = [args.binary, "daemon"]
        if args.pinned:
            command.extend(["--port", str(listen)])
        threading.Thread(target=server.serve_forever, daemon=True).start()
        with subprocess.Popen(
            command, cwd=home, env=env, stdin=subprocess.DEVNULL,
            stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
        ) as daemon:
            try:
                sock.settimeout(20)
                deadline = time.monotonic() + 20
                while True:
                    try:
                        sock.connect(endpoint)
                        break
                    except (ConnectionRefusedError, FileNotFoundError):
                        check(time.monotonic() < deadline and daemon.poll() is None, "startup failed")
                        time.sleep(0.05)
                with sock.makefile("rwb") as stream:
                    verify(args, server, daemon, stream, home, env)
            finally:
                daemon.terminate()
                try:
                    daemon.wait(timeout=5)
                except subprocess.TimeoutExpired:
                    daemon.kill()
                server.shutdown()


if __name__ == "__main__":
    main()
