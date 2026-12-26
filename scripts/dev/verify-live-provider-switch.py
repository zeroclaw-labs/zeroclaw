#!/usr/bin/env python3
"""Exercise a supervised agent edit through a real daemon, CLI and Unix RPC.

Requires Python 3.11+ and a binary built with agent-runtime. From the repo root:

    python3 scripts/dev/verify-live-provider-switch.py target/debug/zeroclaw
    python3 scripts/dev/verify-live-provider-switch.py /path/to/0.9.1/zeroclaw --expect-busy

Both modes use disposable state and local OpenAI-compatible endpoints.
Add --same-endpoint to distinguish profiles by model at one URL, or
--reader /path/to/0.9.1/zeroclaw to verify V4 compatibility after shutdown.
"""

import argparse
import json
import socket
import subprocess
import tempfile
import threading
import time
import tomllib
from contextlib import contextmanager
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

PROP = "agents.research.model_provider"
MARKER = "approved.txt"
FIRST = "Research started on the original provider. "
LAST = "Research finished on the original provider."


def check(condition, message):
    if not condition:
        raise AssertionError(message)


def base_path(alias, same_endpoint):
    return "/v1" if same_endpoint else f"/{alias}/v1"


def configuration(port, same_endpoint):
    text = """schema_version = 4

[risk_profiles.default]
level = "supervised"
allowed_tools = ["file_write"]
always_ask = ["file_write"]

[agents.research]
model_provider = "custom.old"
risk_profile = "default"

[agents.support]
model_provider = "custom.support"
risk_profile = "default"
"""
    for alias in ("old", "new", "support"):
        text += f"""
[providers.models.custom.{alias}]
uri = "http://127.0.0.1:{port}{base_path(alias, same_endpoint)}"
model = "{alias}-model"
native_tools = true
"""
    return text


class Provider(BaseHTTPRequestHandler):
    def log_message(self, *args):
        pass

    def do_GET(self):
        # The compatible provider may warm up with GET /models.
        self.send_response(200)
        self.end_headers()
        self.wfile.write(b'{"object":"list","data":[]}')

    def chunk(self, delta, finish=None):
        choice = {"index": 0, "delta": delta, "finish_reason": finish}
        self.wfile.write(b"data: " + json.dumps({"choices": [choice]}).encode() + b"\n\n")
        self.wfile.flush()

    def do_POST(self):
        body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        self.server.requests.append((self.path, body))
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.end_headers()
        message = body["messages"][-1]
        finish = "stop"
        if body["model"] == "old-model":
            self.chunk({"content": FIRST})
            if not self.server.release.wait(60):
                return
            self.chunk({"content": LAST})
        elif body["model"] == "new-model":
            self.chunk({"content": "New provider."})
        elif message["role"] == "tool":
            self.chunk({"content": "Tool finished."})
        elif "approval" in str(message["content"]):
            args = json.dumps({"path": MARKER, "content": "approved once"})
            tool = {"name": "file_write", "arguments": args}
            call = {"index": 0, "id": "write-1", "type": "function", "function": tool}
            self.chunk({"tool_calls": [call]})
            finish = "tool_calls"
        else:
            self.chunk({"content": "Support ready."})
        self.chunk({}, finish)
        self.wfile.write(b"data: [DONE]\n\n")


class Rpc:
    """Keep one connection open across the edit. Prompts reply after the turn."""

    def __init__(self, stream):
        self.stream = stream
        self.next_id = 0
        self.events = []
        self.replies = {}

    def send(self, method, **params):
        self.next_id += 1
        frame = {"jsonrpc": "2.0", "id": self.next_id, "method": method, "params": params}
        self.stream.write(json.dumps(frame).encode() + b"\n")
        self.stream.flush()
        return self.next_id

    def read(self):
        line = self.stream.readline()
        check(line, "Daemon closed the RPC connection")
        frame = json.loads(line)
        if "error" in frame:
            raise RuntimeError(frame["error"])
        if "id" in frame:
            self.replies[frame["id"]] = frame["result"]
        elif frame["method"] == "session/update":
            self.events.append(frame["params"])

    def reply(self, req):
        while req not in self.replies:
            self.read()
        return self.replies.pop(req)

    def call(self, method, **params):
        return self.reply(self.send(method, **params))

    def begin(self, session, prompt, wait_for):
        start = len(self.events)
        req = self.send("session/prompt", session_id=session, prompt=prompt)
        while req not in self.replies:
            offset = len(self.events)
            self.read()
            for event in self.events[offset:]:
                if event["session_id"] == session and event["type"] == wait_for:
                    return req, event
        raise AssertionError(f"Missing {wait_for} for {prompt}: {self.events[start:]}")

    def finish(self, session, req, expected, count=1):
        self.reply(req)
        done = [e for e in self.events if e["session_id"] == session and e["type"] == "turn_complete"]
        check(len(done) == count, done)
        check(done[-1]["outcome"] == "completed" and done[-1]["content"] == expected, done)


def application(rpc, session, outcome):
    status = rpc.call("config/status")["application"]
    targets = [
        r for r in status["records"]
        if r["path"] == PROP.split(".") and r["target"]["kind"] == "session"
    ]
    check(len(targets) == 1, status)
    record = targets[0]
    check(record["target"]["id"] == session and record["outcome"] == outcome, record)
    check(record["revision"] == status["published_revision"], status)
    return record["target"], record["revision"]


def verify_v4(home, expected):
    disk = tomllib.loads((home / "config.toml").read_text())
    check(disk["schema_version"] == 4, "The edit must leave the V4 schema in place")
    check(disk["agents"] == expected["agents"], disk["agents"])
    check(disk["providers"] == expected["providers"], "V4 profiles changed")
    backups = list(home.glob("config.toml*.backup"))
    check(not backups, f"Unexpected migration backups {backups}")


def verify(args, rpc, server, home, env, expected):
    busy = args.expect_busy
    research = rpc.call("session/new", agent_alias="research", keep_siblings=True)["session_id"]
    tool = rpc.call("session/new", agent_alias="support", keep_siblings=True)
    support = rpc.call("session/new", agent_alias="support", keep_siblings=True)["session_id"]
    waiting = tool["session_id"]
    sessions = {research, waiting, support}
    check(len(sessions) == 3 and set(rpc.call("status")["session_ids"]) == sessions, sessions)
    marker = Path(tool["workspace_dir"]) / MARKER
    check(marker.resolve().is_relative_to(home), "Expected a disposable workspace")
    turn, chunk = rpc.begin(research, "First question", "agent_message_chunk")
    check(chunk["text"] and FIRST.startswith(chunk["text"]), chunk)
    gated, request = rpc.begin(waiting, "Write a marker after approval", "approval_request")
    check(request["tool_name"] == "file_write" and not marker.exists(), request)
    states = [rpc.call("session/state", session_id=s) for s in (research, waiting)]
    check(all(s["state"] == "running" and s["turn_id"] for s in states), states)

    started = time.monotonic()
    edit = subprocess.run(
        [args.binary, "config", "set", PROP, "custom.new", "--no-interactive", "--json"],
        cwd=home, env=env, stdin=subprocess.DEVNULL, capture_output=True, text=True,
        timeout=10 if busy else 3,
    )
    elapsed = time.monotonic() - started
    if busy:
        check(edit.returncode and "-32002" in edit.stderr and research in edit.stderr, edit)
    else:
        check(edit.returncode == 0 and json.loads(edit.stdout)["value"] == "custom.new", edit)
        pending = application(rpc, research, "pending")
    verify_v4(home, expected)
    live = rpc.call("config/get", prop=PROP)
    check(live["value"] == expected["agents"]["research"]["model_provider"], live)

    sibling = rpc.send("session/prompt", session_id=support, prompt="Support check")
    rpc.finish(support, sibling, "Support ready.")
    for state in states:
        check(rpc.call("session/state", session_id=state["session_id"]) == state, state)
    check(not marker.exists(), "Tool ran without approval")
    answer = rpc.call(
        "session/approve", session_id=waiting, request_id=request["request_id"], decision="allow_once",
    )
    check(answer["acknowledged"], answer)
    rpc.finish(waiting, gated, "Tool finished.")
    events = [e for e in rpc.events if e["session_id"] == waiting]
    for kind in ("approval_request", "tool_call", "tool_result"):
        check(sum(e["type"] == kind for e in events) == 1, events)
    check(marker.is_file() and marker.read_text() == "approved once", events)
    calls = [e for e in events if e["type"] in ("tool_call", "tool_result")]
    check(all(e["name"] == "file_write" for e in calls), calls)
    check(calls[0]["tool_call_id"] == calls[1]["tool_call_id"], calls)

    if not busy:
        # Keep streaming beyond the old three-second refusal deadline. A deferred
        # refresh must not time out or acknowledge before this turn completes.
        time.sleep(max(0, started + 3.2 - time.monotonic()))
        check(application(rpc, research, "pending") == pending, "Research lost its pending edit")
    server.release.set()
    rpc.finish(research, turn, FIRST + LAST)
    if not busy:
        check(application(rpc, research, "applied_live") == pending, "Missing turn-end acknowledgement")
    followup = rpc.send("session/prompt", session_id=research, prompt="Second question")
    rpc.finish(research, followup, FIRST + LAST if busy else "New provider.", count=2)
    if not busy:
        check(application(rpc, research, "applied_live") == pending, "Target or revision changed")
    status = rpc.call("status")
    check(set(status["session_ids"]) == sessions, status["session_ids"])
    routes = [(path, b["model"], b.get("stream")) for path, b in server.requests]
    order = ["old", "support", "support", "support", "old" if busy else "new"]
    check(routes == [
        (f"{base_path(p, args.same_endpoint)}/chat/completions", f"{p}-model", True) for p in order
    ], routes)
    history = server.requests[-1][1]["messages"]
    check(
        any(m["role"] == "assistant" and FIRST + LAST in str(m["content"]) for m in history),
        "The next provider did not receive the first answer",
    )
    if busy:
        return f"edit refused (-32002) in {elapsed:.3f}s, calls {order}"
    print(edit.stdout.strip())
    return f"saved in {elapsed:.3f}s, applied after the turn, calls {order}"


@contextmanager
def connect(path, daemon):
    deadline = time.monotonic() + 30
    with socket.socket(socket.AF_UNIX) as sock:
        sock.settimeout(15)
        while True:
            try:
                sock.connect(str(path))
                break
            except (FileNotFoundError, ConnectionRefusedError):
                check(daemon.poll() is None, "Daemon exited during startup")
                check(time.monotonic() < deadline, "Daemon socket did not appear")
                time.sleep(0.05)
        with sock.makefile("rwb") as stream:
            rpc = Rpc(stream)
            check(rpc.call("initialize")["server_pid"] == daemon.pid, "Wrong daemon")
            yield rpc


def run(args, home, server):
    source = configuration(server.server_port, args.same_endpoint)
    expected = tomllib.loads(source)
    if not args.expect_busy:
        expected["agents"]["research"]["model_provider"] = "custom.new"
    path = home / "rpc.sock"
    env = {
        "PATH": "/usr/bin:/bin",
        "HOME": str(home),
        "ZEROCLAW_CONFIG_DIR": str(home),
        "ZEROCLAW_DATA_DIR": str(home),
        "ZEROCLAW_SOCKET": str(path),
    }
    (home / "config.toml").write_text(source)
    with subprocess.Popen(
        [args.binary, "daemon", "--host", "127.0.0.1", "--port", "0"],
        cwd=home, env=env, stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL,
    ) as daemon:
        try:
            with connect(path, daemon) as rpc:
                listener = path.stat()
                result = verify(args, rpc, server, home, env, expected)
                # A surviving connection alone cannot prove the listener still accepts clients.
                with connect(path, daemon):
                    check(path.stat().st_ino == listener.st_ino, "Daemon replaced its listener")
        finally:
            server.release.set()
            daemon.terminate()
            try:
                daemon.wait(timeout=5)
            except subprocess.TimeoutExpired:
                daemon.kill()

    verify_v4(home, expected)
    if args.reader:
        reader = args.reader.resolve(strict=True)
        for alias, agent in expected["agents"].items():
            prop = f"agents.{alias}.model_provider"
            read = subprocess.run(
                [reader, "config", "get", prop, "--json"], cwd=home, env=env,
                stdin=subprocess.DEVNULL, capture_output=True, text=True, timeout=10,
            )
            check(read.returncode == 0, read)
            check(json.loads(read.stdout)["value"] == agent["model_provider"], read)
        verify_v4(home, expected)
        result += ", V4 reader verified both agents"
    endpoints = "shared" if args.same_endpoint else "distinct"
    print(f"PASS pid={daemon.pid}, {endpoints} endpoints, {result}")


def main():
    parser = argparse.ArgumentParser(
        description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter,
    )
    parser.add_argument("binary", type=Path)
    parser.add_argument("--expect-busy", action="store_true", help="require the 0.9.1 refusal")
    parser.add_argument("--reader", type=Path, help="read saved V4 settings with another CLI")
    parser.add_argument("--same-endpoint", action="store_true", help="share one provider URI")
    args = parser.parse_args()
    args.binary = args.binary.resolve(strict=True)
    with tempfile.TemporaryDirectory(dir="/tmp") as temp:
        with ThreadingHTTPServer(("127.0.0.1", 0), Provider) as server:
            server.release = threading.Event()
            server.requests = []
            threading.Thread(target=server.serve_forever, daemon=True).start()
            try:
                run(args, Path(temp).resolve(), server)
            finally:
                server.shutdown()


if __name__ == "__main__":
    main()
