#!/usr/bin/env python3
"""Probe CLI publication using disposable state and a loopback provider.

Usage: python3 scripts/dev/verify-live-profiles.py path/to/zeroclaw [--during-turn]
Use --during-turn with the matching RPC turn-boundary change installed.
"""
import argparse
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
[tools]
optional = []
[reliability]
provider_retries = 0
[scheduler]
max_tasks = 20
[runtime_profiles.default]
max_history_messages = 10
[risk_profiles.default]
level = "supervised"
[providers.models.custom.test]
uri = "http://127.0.0.1:{port}/one/v1"
model = "first"
temperature = 0.2
max_tokens = 120
native_tools = true
[agents.worker]
model_provider = "custom.test"
runtime_profile = "default"
risk_profile = "default"
[[plugins.entries]]
name = "fixture"
egress_hosts = []
[plugins.entries.config]
label = "before"
"""


def check(ok, message):
    if not ok:
        raise AssertionError(message)


class Provider(BaseHTTPRequestHandler):
    def log_message(self, *args):
        pass

    def do_GET(self):
        self.send_response(200)
        self.end_headers()
        self.wfile.write(b'{"object":"list","data":[]}')

    def do_POST(self):
        body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        self.server.requests.append((self.path, body["model"], body.get("temperature"),
                                     body.get("max_tokens"), self.headers.get("Authorization") == "Bearer fixture-only"))
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.end_headers()
        self.wfile.write(b'data: {"choices":[{"index":0,"delta":{"content":"Received."}}]}\n\n')
        self.wfile.flush()
        if not self.server.resume.wait(45):
            return
        self.wfile.write(b'data: {"choices":[{"index":0,"delta":{},"finish_reason":"stop"}]}\n\n')
        self.wfile.write(b'data: [DONE]\n\n')


def verify(args, home, env, process, stream, server):
    serial = 0

    def call(method, callback=None, **params):
        nonlocal serial
        serial += 1
        stream.write(json.dumps(dict(jsonrpc="2.0", id=serial, method=method, params=params)).encode() + b"\n")
        stream.flush()
        done = False
        while True:
            frame = json.loads(stream.readline())
            check("error" not in frame, "unexpected RPC failure")
            if frame.get("id") == serial:
                check(callback is None and (method != "session/prompt" or done), "incomplete turn")
                return frame["result"]
            event = frame.get("params", {})
            if method != "session/prompt" or event.get("session_id") != params["session_id"]:
                continue
            if event["type"] == "agent_message_chunk" and callback:
                callback()
                callback = None
            if event["type"] == "turn_complete":
                check(event["outcome"] == "completed" and not done, "unexpected completion")
                done = True

    def edit(prop, value, secret=False):
        result = subprocess.run([args.binary, "config", "set", prop, value, "--json", "--no-interactive"],
                                cwd=home, env=env, capture_output=True, text=True, timeout=10)
        check(result.returncode == 0, "edit refused: " + prop)
        output = json.loads(result.stdout)
        check(output["path"] == prop, "wrong property")
        if secret:
            check(output.get("populated") and "value" not in output, "unmasked output")
            check(value not in result.stdout + result.stderr, "secret shown")

    check(call("initialize")["server_pid"] == process.pid, "wrong daemon")
    session = call("session/new", agent_alias="worker", keep_siblings=True)["session_id"]
    path = home / "config.toml"
    prefix = "providers.models.custom.test."
    edits = {"temperature": "0.45", "max_tokens": "180", "model": "second",
             "uri": f"http://127.0.0.1:{server.server_port}/two/v1", "api_key": "fixture-only"}

    def update_profile():
        for key, value in edits.items():
            edit(prefix + key, value, key == "api_key")
        if args.during_turn:
            check(server.requests[0][1] == "first", "provider changed mid-turn")
        server.resume.set()

    if args.during_turn:
        server.resume.clear()
    call("session/prompt", update_profile if args.during_turn else None,
         session_id=session, prompt="first question")
    if not args.during_turn:
        update_profile()
    edit("scheduler.max_tasks", "11")
    edit("plugins.entries.fixture.config.label", "fixture-label", True)
    edit("plugins.entries.fixture.egress_hosts", '["example.invalid"]')
    check(int(call("config/get", prop="scheduler.max_tasks")["value"]) == 11, "scheduler stale")
    check("example.invalid" in call("config/get", prop="plugins.entries.fixture.egress_hosts")["value"],
          "plugin config stale")
    raw = path.read_text()
    check("fixture-label" not in raw and "fixture-only" not in raw, "fixture stored in clear")
    check(tomllib.loads(raw)["schema_version"] == 4, "schema changed")
    call("session/prompt", session_id=session, prompt="second question")
    check(server.requests == [
        ("/one/v1/chat/completions", "first", 0.2, 120, False),
        ("/two/v1/chat/completions", "second", 0.45, 180, True),
    ], server.requests)
    check(call("status")["session_ids"] == [session] and process.poll() is None, "session lost")
    print("PASS: same session, scheduler and plugin settings published, secret output masked")
    print("Provider requests:", server.requests)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    parser.add_argument("--during-turn", action="store_true")
    args = parser.parse_args()
    args.binary = args.binary.resolve(strict=True)
    with tempfile.TemporaryDirectory(dir="/tmp") as tmp, ThreadingHTTPServer(("127.0.0.1", 0), Provider) as server:
        server.requests = []
        server.resume = threading.Event()
        server.resume.set()
        threading.Thread(target=server.serve_forever, daemon=True).start()
        home = Path(tmp)
        sock_path = str(home / "rpc.sock")
        env = {"HOME": tmp, "PATH": "/usr/bin:/bin", "ZEROCLAW_CONFIG_DIR": tmp,
               "ZEROCLAW_SOCKET": sock_path}
        (home / "config.toml").write_text(CONFIG.format(port=server.server_port))
        with subprocess.Popen([args.binary, "daemon", "--host", "127.0.0.1", "--port", "0"],
                              cwd=home, env=env, stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL) as proc:
            try:
                with socket.socket(socket.AF_UNIX) as sock:
                    sock.settimeout(20)
                    deadline = time.monotonic() + 90
                    while True:
                        try:
                            sock.connect(sock_path)
                            break
                        except (FileNotFoundError, ConnectionRefusedError):
                            check(proc.poll() is None, f"daemon exited with {proc.returncode}")
                            check(time.monotonic() < deadline, "daemon did not become ready within 90 s")
                            time.sleep(0.05)
                    with sock.makefile("rwb") as stream:
                        verify(args, home, env, proc, stream, server)
            finally:
                server.resume.set()
                proc.terminate()
                try:
                    proc.wait(timeout=5)
                except subprocess.TimeoutExpired:
                    proc.kill()
                server.shutdown()


if __name__ == "__main__":
    main()
