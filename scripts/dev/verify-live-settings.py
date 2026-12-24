#!/usr/bin/env python3
"""Check CLI config publication with a real supervised daemon and a local provider.

Python 3.11+, Unix, zeroclaw built with agent-runtime and gateway:
    python3 scripts/dev/verify-live-settings.py target/debug/zeroclaw
    python3 scripts/dev/verify-live-settings.py /path/to/master/zeroclaw --expect-disk-only

Check publication for all four settings, history trimming on the wire and
the difference between streaming and non-streaming inference timeouts.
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

EDITS = {
    "runtime_profiles.default.max_history_messages": 1,
    "pacing.step_timeout_secs": 90,
    "cost.daily_limit_usd": 17.5,
    "cost.monthly_limit_usd": 220.5,
}
CONFIG = """schema_version = 4
[pacing]
step_timeout_secs = 60
[cost]
daily_limit_usd = 10.0
monthly_limit_usd = 200.0
[runtime_profiles.default]
max_history_messages = 10
[risk_profiles.default]
level = "supervised"
[providers.models.custom.local]
uri = "http://127.0.0.1:{port}/v1"
model = "test-chat"
native_tools = true
[providers.models.custom.plain]
uri = "http://127.0.0.1:{port}/v1"
model = "test-plain"
native_tools = true
# This compatible-provider option pins calls to the non-streaming wire.
thinking_passthrough = true
[agents.plain]
model_provider = "custom.plain"
runtime_profile = "default"
risk_profile = "default"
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
        if body["model"] == "test-plain":
            self.server.plain_stream_flags.append(bool(body.get("stream")))
            if len(self.server.plain_stream_flags) == 2:
                time.sleep(2.5)
            try:
                self.send_response(200)
                self.send_header("Content-Type", "application/json")
                self.end_headers()
                self.wfile.write(b'{"choices":[{"index":0,"message":{"role":"assistant",'
                                 b'"content":"Done."},"finish_reason":"stop"}]}')
            except (BrokenPipeError, ConnectionResetError):
                # The client may already have enforced the step timeout.
                pass
            return
        check(body.get("stream"), "expected streaming research request")
        self.server.prompts.append([m["content"] for m in body["messages"] if m["role"] == "user"])
        if len(self.server.prompts) == 4:
            time.sleep(2.5)
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.end_headers()
        self.wfile.write(b'data: {"choices":[{"index":0,"delta":{"content":"Done."}}]}\n\n')
        self.wfile.flush()
        if len(self.server.prompts) == 2 and not self.server.resume.wait(60):
            return
        self.wfile.write(b'data: {"choices":[{"index":0,"delta":{},"finish_reason":"stop"}]}\n\n')
        self.wfile.write(b'data: [DONE]\n\n')


def read_disk(path, prop):
    value = tomllib.loads(path.read_text())
    for part in prop.split("."):
        value = value[part]
    return value


def set_value(args, home, env, prop, value, *, cwd=None, running=True):
    result = subprocess.run(
        [args.binary, "config", "set", prop, str(value), "--no-interactive", "--json"],
        cwd=cwd or home, env=env, capture_output=True, text=True, timeout=10,
    )
    check(result.returncode == 0, result.stderr)
    envelope = json.loads(result.stdout)
    check(float(envelope["value"]) == value, result.stdout)
    applied = {"applied": True} if running and not args.expect_disk_only else None
    check(envelope.get("daemon") == applied, result.stdout)
    check(read_disk(home / "config.toml", prop) == value, f"disk mismatch for {prop}")


def other_installation(args, home, env):
    # A socket override can reach another daemon running the same binary. No
    # daemon serves the selected file, so the CLI saves it and contacts none.
    other = home / "other"
    other.mkdir()
    local_env = {**env, "HOME": str(other), "ZEROCLAW_CONFIG_DIR": str(other),
                 "ZEROCLAW_DATA_DIR": str(other)}
    owned = home / "config.toml"
    selected = other / "config.toml"
    selected.write_bytes(owned.read_bytes())
    before = owned.read_bytes()
    set_value(args, other, local_env, "pacing.step_timeout_secs", 45, running=False)
    check(owned.read_bytes() == before, "cross-install write")
    print("PASS: an edit for another installation stayed in its own file")


def verify(args, server, daemon, stream, home, env):
    serial = 0

    def call(method, on_chunk=None, expect_timeout=False, **params):
        nonlocal serial
        serial += 1
        request = {"jsonrpc": "2.0", "method": method, "id": serial, "params": params}
        stream.write(json.dumps(request).encode() + b"\n")
        stream.flush()
        completed = False
        while True:
            frame = json.loads(stream.readline())
            if frame.get("id") == serial:
                if method == "session/prompt":
                    check(completed and on_chunk is None, "missing streamed turn or edit")
                if expect_timeout:
                    check("step_timeout_secs" in frame["error"]["message"], frame)
                    return
                check("error" not in frame, frame)
                return frame["result"]
            event = frame.get("params", {})
            if method != "session/prompt" or event.get("session_id") != params["session_id"]:
                continue
            if event["type"] == "agent_message_chunk" and on_chunk:
                on_chunk()
                on_chunk = None
            if event["type"] == "turn_complete":
                expected = "failed" if expect_timeout else "completed"
                check(not completed and event["outcome"] == expected, event)
                completed = True

    config = home / "config.toml"
    check(call("initialize")["server_pid"] == daemon.pid, "wrong daemon")
    session = call("session/new", agent_alias="research")["session_id"]
    initial = {prop: read_disk(config, prop) for prop in EDITS}
    for prop, old in initial.items():
        check(float(call("config/get", prop=prop)["value"]) == old != EDITS[prop], prop)

    def edit_while_streaming():
        # Reach the same installation from a different working directory
        # via a symlink. Read the saved values from the original directory.
        client = home / "client"
        client.mkdir()
        (client / "install").symlink_to(home, target_is_directory=True)
        for prop, value in EDITS.items():
            set_value(args, home, {**env, "ZEROCLAW_CONFIG_DIR": "./install"}, prop, value,
                      cwd=client)
        server.resume.set()

    call("session/prompt", session_id=session, prompt="marker-one")
    call("session/prompt", session_id=session, prompt="marker-two", on_chunk=edit_while_streaming)
    call("session/prompt", session_id=session, prompt="marker-three")
    check(daemon.poll() is None and call("status")["session_ids"] == [session], "session replaced")
    check(len(server.prompts) == 3, server.prompts)
    check("marker-one" in str(server.prompts[1]), "first turn missing before edit")
    last = str(server.prompts[2])
    check("marker-two" in last and "marker-three" in last, last)
    print(f"Third request kept first prompt: {'marker-one' in last}")
    for prop, value in EDITS.items():
        actual = float(call("config/get", prop=prop)["value"])
        print(f"{prop}: disk={read_disk(config, prop)} daemon={actual}")
        check(read_disk(config, prop) == value, prop)
        check(actual == (initial[prop] if args.expect_disk_only else value), prop)
    check(("marker-one" in last) == args.expect_disk_only, last)
    if not args.expect_disk_only:
        other_installation(args, home, env)
        prop = "pacing.step_timeout_secs"
        check(float(call("config/get", prop=prop)["value"]) == EDITS[prop], "cross-install edit applied")
    print("PASS: same daemon, session and RPC connection")

    # Change the limit only after establishing both sessions. The slow
    # requests use identical delays. Check the terminal outcome, not a
    # machine-dependent wall-clock threshold.
    plain = call("session/new", agent_alias="plain", keep_siblings=True)["session_id"]
    call("session/prompt", session_id=plain, prompt="warm up")
    set_value(args, home, env, "pacing.step_timeout_secs", 1)
    call("session/prompt", session_id=session, prompt="slow stream")
    call("session/prompt", session_id=plain, prompt="slow reply", expect_timeout=not args.expect_disk_only)
    check(len(server.prompts) == 4 and server.plain_stream_flags == [False, False], "unexpected wire calls")
    print(f"PASS: stream completed, non-streaming step timed out: {not args.expect_disk_only}")


def main():
    parser = argparse.ArgumentParser(
        description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter,
    )
    parser.add_argument("binary", type=Path)
    parser.add_argument("--expect-disk-only", action="store_true")
    args = parser.parse_args()
    args.binary = args.binary.resolve(strict=True)
    with (
        tempfile.TemporaryDirectory(dir="/tmp") as tmp,
        ThreadingHTTPServer(("127.0.0.1", 0), Provider) as server,
    ):
        server.prompts = []
        server.plain_stream_flags = []
        server.resume = threading.Event()
        threading.Thread(target=server.serve_forever, daemon=True).start()
        home = Path(tmp)
        endpoint = str(home / "rpc.sock")
        # Relative directories must be resolved in their owning process.
        env = {"PATH": "/usr/bin:/bin", "HOME": tmp, "ZEROCLAW_CONFIG_DIR": ".",
               "ZEROCLAW_DATA_DIR": tmp, "ZEROCLAW_SOCKET": endpoint}
        (home / "config.toml").write_text(CONFIG.format(port=server.server_port))
        with subprocess.Popen([args.binary, "daemon", "--host", "127.0.0.1", "--port", "0"],
                              cwd=home, env=env, stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL) as daemon:
            try:
                with socket.socket(socket.AF_UNIX) as sock:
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
                server.resume.set()
                daemon.terminate()
                try:
                    daemon.wait(timeout=5)
                except subprocess.TimeoutExpired:
                    daemon.kill()
                server.shutdown()
        set_value(args, home, env, "pacing.step_timeout_secs", 120, running=False)
        check(read_disk(home / "config.toml", "schema_version") == 4, "schema changed")
        print("PASS: offline edit after daemon shutdown, schema V4")


if __name__ == "__main__":
    main()
