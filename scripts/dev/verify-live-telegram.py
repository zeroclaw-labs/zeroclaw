#!/usr/bin/env python3
"""Check Telegram bot credential rotation on a running listener with a local mock.

Requires Unix, Python 3.11+ and the combined #13258 build with agent-runtime,
gateway, channel-filesystem and channel-telegram. Uses only synthetic data
in a temporary home. The Bot API and provider both use numeric loopback.

    python3 scripts/dev/verify-live-telegram.py target/debug/zeroclaw
"""
import argparse
import hashlib
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
from pathlib import Path
import socket
import subprocess
import tempfile
import threading
import time
import tomllib

# These values are deliberately synthetic. Never substitute a real credential.
DUMMY = {name: "41:synthetic_" + name for name in ("original", "refused", "updated")}
CONFIG = """schema_version = 4
[channels.telegram.fixture]
enabled = true
bot_token = "{dummy}"
api_base_url = "http://127.0.0.1:{port}"
[runtime_profiles.default]
max_history_messages = 10
[risk_profiles.default]
level = "supervised"
[providers.models.custom.fixture]
uri = "http://127.0.0.1:{port}/v1"
model = "test-chat"
[agents.reader]
channels = ["telegram.fixture"]
model_provider = "custom.fixture"
runtime_profile = "default"
risk_profile = "default"
"""


def check(cond, message):
    if not cond:
        raise AssertionError(message)


class BotAPI(BaseHTTPRequestHandler):
    def log_message(self, *args):
        pass

    def respond(self, result):
        data = json.dumps({"ok": True, "result": result}).encode("ascii")
        try:
            self.send_response(200)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(data)))
            self.end_headers()
            self.wfile.write(data)
        except (BrokenPipeError, ConnectionResetError):
            pass

    def poll(self, name, offset):
        # Unknown updates exercise acknowledgement without dispatching a message.
        self.server.polls.append((name, offset))
        if (name, offset) == ("original", 0):
            self.respond([{"update_id": 77, "unrecognized": True}])
        elif (name, offset) == ("original", 78):
            if self.server.release.wait(30):
                self.respond([{"update_id": 78, "unrecognized": True}])
        elif (name, offset) == ("updated", 79):
            self.respond([{"update_id": 79, "unrecognized": True}])
        elif (name, offset) in (("original", 79), ("updated", 80)):
            # Hold both polls until teardown. Rotation must interrupt the old
            # request while preserving the next update ID.
            self.server.stop.wait(40)
        else:
            self.server.unexpected.set()
            self.server.stop.wait(40)

    def serve(self):
        body = json.loads(self.rfile.read(int(self.headers.get("Content-Length", "0"))) or b"{}")
        prefix, _, method = self.path.partition("?")[0].rpartition("/")
        if self.command == "GET" and self.path == "/v1/models":
            self.send_response(200)
            self.send_header("Content-Type", "application/json")
            self.end_headers()
            self.wfile.write(b'{"object":"list","data":[]}')
            return
        name = next((k for k, v in DUMMY.items() if prefix == "/bot" + v), None)
        if not name:
            self.server.unexpected.set()
            self.send_error(404)
            return
        if method == "getMe":
            self.server.probes.append(name)
            self.respond({"is_bot": True, "id": 42 if name == "refused" else 41,
                          "first_name": "Fixture", "username": "fixture_bot"})
        elif method == "getUpdates":
            self.poll(name, body["offset"])
        elif method in ("setMyCommands", "deleteMyCommands", "deleteWebhook"):
            self.respond(True)
        else:
            self.server.unexpected.set()
            self.send_error(404)

    do_GET = do_POST = serve


def verify(binary, api, root, env, daemon, stream):
    seq = 0

    def call(method, **params):
        nonlocal seq
        seq += 1
        wire = {"jsonrpc": "2.0", "id": seq, "method": method, "params": params}
        stream.write(json.dumps(wire).encode("utf8") + b"\n")
        stream.flush()
        while True:
            msg = json.loads(stream.readline())
            if msg.get("id") == seq:
                check("error" not in msg, "RPC failed for " + method)
                return msg["result"]

    def wait_poll(name, offset):
        until = time.monotonic() + 15
        while (name, offset) not in api.polls:
            check(daemon.poll() is None and not api.unexpected.is_set() and time.monotonic() < until,
                  ("missing expected poll", name, offset, api.polls, api.probes))
            time.sleep(0.02)

    def revision():
        return call("config/status")["application"]["published_revision"]

    def edit(name, success):
        # Positional values are safe here only because this process uses
        # synthetic, deliberately invalid credentials with a local mock.
        proc = subprocess.run(
            [binary, "config", "set", "channels.telegram.fixture.bot_token",
             DUMMY[name], "--no-interactive", "--json"],
            env=env, cwd=root, capture_output=True, text=True, stdin=subprocess.DEVNULL, timeout=15,
        )
        check(not any(v in proc.stdout + proc.stderr for v in DUMMY.values()), "unmasked CLI output")
        check((proc.returncode == 0) == success, (name, proc.returncode))
        check(name in api.probes, ("no getMe preflight", name, api.probes))

    path = root / "config.toml"
    check(call("initialize")["server_pid"] == daemon.pid, "unexpected PID")
    session = call("session/new", agent_alias="reader")["session_id"]
    wait_poll("original", 78)
    before = path.read_bytes()
    stat = path.stat()
    old = revision()
    edit("refused", False)
    check(path.read_bytes() == before and path.stat().st_ino == stat.st_ino,
          "rejected edit wrote config")
    check(revision() == old, "rejected edit published")
    api.release.set()
    wait_poll("original", 79)
    print("PASS different bot from getMe was rejected, same bytes, inode and revision."
          " Original listener continued from offset 78 to 79.", flush=True)
    edit("updated", True)
    wait_poll("updated", 80)
    check(api.polls == [("original", 0), ("original", 78), ("original", 79),
                        ("updated", 79), ("updated", 80)], ("unexpected polling sequence", api.polls))
    check(not api.unexpected.is_set(), "unexpected request")
    current = revision()
    records = call("config/status")["application"]["records"]
    receipts = [entry for entry in records
                if entry["path"] == ["channels", "telegram", "fixture", "bot_token"]]
    check(len(receipts) == 1 and receipts[0]["revision"] == current
          and receipts[0]["outcome"] == "applied_live", "missing listener acknowledgement")
    check(current["epoch"] == old["epoch"] and current["sequence"] == old["sequence"] + 1,
          "expected exactly one publication")
    saved = tomllib.loads(path.read_text())
    check(saved["schema_version"] == 4 and path.read_bytes() != before, "missing persisted change")
    check(saved["channels"]["telegram"]["fixture"]["bot_token"].startswith("enc2:"),
          "expected current encrypted storage format")
    check(not any(value in path.read_text() for value in DUMMY.values()), "cleartext in saved file")
    check(call("status")["session_ids"] == [session] and daemon.poll() is None, "session changed")
    print("PASS same bot resumed at offset 79 during an outstanding poll and advanced to 80."
          " One publication, encrypted V4 setting, unchanged PID, session and original Unix RPC stream.",
          flush=True)


def run(binary):
    with binary.open("rb") as f:
        print("SHA256", hashlib.file_digest(f, "sha256").hexdigest(), flush=True)
    with (
        tempfile.TemporaryDirectory(dir="/tmp") as home,
        ThreadingHTTPServer(("127.0.0.1", 0), BotAPI) as api,
        socket.socket(socket.AF_UNIX) as sock,
    ):
        root = Path(home)
        endpoint = str(root / "rpc.sock")
        path = root / "config.toml"
        path.write_text(CONFIG.format(dummy=DUMMY["original"], port=api.server_port))
        path.chmod(0o600)
        api.stop = threading.Event()
        api.unexpected = threading.Event()
        api.release = threading.Event()
        api.probes, api.polls = [], []
        threading.Thread(target=api.serve_forever, daemon=True).start()
        env = {"HOME": home, "PATH": "/usr/bin:/bin", "ZEROCLAW_CONFIG_DIR": home,
               "ZEROCLAW_DATA_DIR": home, "ZEROCLAW_SOCKET": endpoint}
        with subprocess.Popen(
            [binary, "daemon", "--host", "127.0.0.1", "--port", "0"],
            cwd=root, env=env, stdin=subprocess.DEVNULL,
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
                    verify(binary, api, root, env, daemon, stream)
            finally:
                daemon.terminate()
                api.release.set()
                api.stop.set()
                try:
                    daemon.wait(timeout=5)
                except subprocess.TimeoutExpired:
                    daemon.kill()
                api.shutdown()


if __name__ == "__main__":
    parser = argparse.ArgumentParser(
        description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter,
    )
    parser.add_argument("binary", type=Path)
    run(parser.parse_args().binary.resolve(strict=True))
