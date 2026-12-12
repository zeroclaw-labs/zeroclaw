#!/usr/bin/env python3
"""Exercise an agent model edit through the CLI and local daemon on Unix.

Python 3.11+, Unix, and a binary with agent-runtime and gateway. Example:
    python3 scripts/dev/test_live_model_switch.py target/debug/zeroclaw --expect live

Use --expect timeout for v0.9.0 (the CLI times out before a late commit)
or --expect busy for the V4 build that rejects a busy edit with -32002.
All three runs start from one synthetic V4 fixture and two loopback providers.
"""

import argparse
import asyncio
import json
import os
import tempfile
import tomllib
from contextlib import suppress
from pathlib import Path


SELECTION = ["agents", "research", "model_provider"]
SENTINEL = "Approved test read"
V4_BUSY_TIMEOUT = 3


class Provider:
    """A Responses endpoint that can hold Research's stream open across a write."""

    def __init__(self):
        self.requests = []
        self.streaming = asyncio.Event()
        self.release = asyncio.Event()

    async def respond(self, reader, writer):
        try:
            headers = await reader.readuntil(b"\r\n\r\n")
            length = next(
                int(line.split(b":")[1])
                for line in headers.splitlines()
                if line.lower().startswith(b"content-length:")
            )
            request = json.loads(await reader.readexactly(length))
            model = request["model"]
            self.requests.append(model)
            writer.write(
                b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n"
                b"Connection: close\r\n\r\n"
            )

            def send(event):
                writer.write(f"data: {json.dumps(event)}\n\n".encode())

            if model == "support" and self.requests.count("support") == 1:
                call = {
                    "type": "function_call",
                    "call_id": "call_1",
                    "name": "file_read",
                    "arguments": json.dumps({"path": "sentinel.txt"}),
                }
                send({"type": "response.completed", "response": {"output": [call]}})
            else:
                text = f"Answered by {model}."
                send({"type": "response.output_text.delta", "delta": text})
                await writer.drain()
                if model == "old" and not self.streaming.is_set():
                    self.streaming.set()
                    await self.release.wait()
                send(
                    {
                        "type": "response.completed",
                        "response": {"output": [], "output_text": text},
                    }
                )
            await writer.drain()
        finally:
            writer.close()
            await writer.wait_closed()


class Session:
    def __init__(self, reader, writer):
        self.reader = reader
        self.writer = writer
        self.sequence = 0
        self.events = []

    async def receive(self):
        line = await self.reader.readline()
        if not line:
            raise RuntimeError("daemon closed the RPC connection")
        frame = json.loads(line)
        if "error" in frame:
            raise RuntimeError(frame["error"])
        if frame.get("method") == "session/update":
            self.events.append(frame["params"])
        return frame

    async def send(self, method, **params):
        self.sequence += 1
        frame = {"jsonrpc": "2.0", "method": method, "params": params, "id": self.sequence}
        self.writer.write(json.dumps(frame).encode() + b"\n")
        await self.writer.drain()

    async def rpc(self, method, **params):
        await self.send(method, **params)
        while True:
            reply = await self.receive()
            if reply.get("id") == self.sequence:
                return reply["result"]

    async def start(self, agent):
        await self.rpc("initialize", protocol_version=1)
        result = await self.rpc("session/new", agent_alias=agent, keep_siblings=True)
        assert result["agent_alias"] == agent
        self.session_id = result["session_id"]
        self.workspace = Path(result["workspace_dir"])

    async def prompt(self, prompt):
        # Approval requests must be serviced before the prompt RPC can finish.
        await self.send("session/prompt", session_id=self.session_id, prompt=prompt)

    async def event(self, kind):
        while True:
            for index, event in enumerate(self.events):
                if event.get("session_id") != self.session_id:
                    continue
                if event["type"] in (kind, "turn_complete"):
                    self.events.pop(index)
                    if event["type"] != kind:
                        raise RuntimeError(f"expected {kind}, turn ended: {event.get('outcome')}")
                    return event
            await self.receive()

    async def completed(self, model):
        result = await self.event("turn_complete")
        assert result["outcome"] == "completed", result["outcome"]
        assert result["content"].count(f"Answered by {model}.") == 1, result["content"]

    async def status(self):
        return (await self.rpc("config/status"))["application"]

    async def approve_and_verify_read(self, approval):
        await self.rpc(
            "session/approve",
            session_id=self.session_id,
            request_id=approval["request_id"],
            decision="allow_once",
        )
        await self.completed("support")
        calls = [event for event in self.events if event["type"] == "tool_call"]
        outputs = [event for event in self.events if event["type"] == "tool_result"]
        assert len(calls) == len(outputs) == 1, "expected one approved tool execution"
        assert calls[0]["name"] == outputs[0]["name"] == "file_read"
        assert calls[0]["tool_call_id"] == outputs[0]["tool_call_id"]
        assert SENTINEL in outputs[0]["raw_output"], "file_read did not return the sentinel"


async def edit_during_stream(binary, root, env, expected, sibling):
    # Start a second Support turn while both the pending approval and the
    # first Research stream are open. The provider waits for explicit release.
    edit = await asyncio.create_subprocess_exec(
        binary, "config", "set", "--no-interactive", ".".join(SELECTION), "openai.new",
        env=env, cwd=root, stdout=asyncio.subprocess.PIPE, stderr=asyncio.subprocess.PIPE,
    )
    try:
        await sibling.prompt("Check the other session.")
        await sibling.completed("support")
        stdout, stderr = await edit.communicate()
    finally:
        if edit.returncode is None:
            edit.kill()
            await edit.wait()
    detail = (stdout + stderr).decode(errors="replace")
    if expected == "busy":
        assert edit.returncode and "-32002" in detail, detail
    elif expected == "timeout":
        assert edit.returncode and "config/set response timed out" in detail, detail
    else:
        assert edit.returncode == 0, detail


def verify_application(status, before, session_id, expected_outcome="applied_live"):
    revision = status["published_revision"]
    assert revision["epoch"] == before["epoch"], "daemon generation changed"
    assert revision["sequence"] == before["sequence"] + 1, "expected one published edit"
    records = [
        record for record in status["records"]
        if record["path"] == SELECTION
        and record["target"]["kind"] == "session"
        and record["target"]["id"] == session_id
    ]
    assert len(records) == 1, "expected one session-specific model acknowledgement"
    assert records[0]["revision"] == revision, "stale model acknowledgement"
    assert records[0]["outcome"] == expected_outcome, records[0]["outcome"]


def saved_selection(config):
    return tomllib.loads(config.read_text())["agents"]["research"]["model_provider"]


async def check_switch(binary, root, env, expected, sessions, old, new):
    research, support, sibling = sessions
    for session, agent in zip(sessions, ["research", "support", "support"], strict=True):
        await session.start(agent)
    assert len({session.session_id for session in sessions}) == 3
    assert support.workspace.resolve().is_relative_to(root.resolve())
    support.workspace.mkdir(parents=True, exist_ok=True)
    (support.workspace / "sentinel.txt").write_text(SENTINEL)
    before = (await research.status())["published_revision"]
    config = root / "config.toml"
    saved = config.read_bytes()

    await support.prompt("Read sentinel.txt once.")
    approval = await support.event("approval_request")
    assert approval["tool_name"] == "file_read"
    await research.prompt("Begin the long turn.")
    await old.streaming.wait()
    started = asyncio.get_running_loop().time()
    await edit_during_stream(binary, root, env, expected, sibling)
    elapsed = asyncio.get_running_loop().time() - started
    assert old.requests == ["support", "old", "support"], old.requests
    assert not new.requests, "a request switched providers before the old turn finished"
    if expected == "live":
        verify_application(await research.status(), before, research.session_id, "pending")
        # Keep the old stream open beyond the legacy three-second lock timeout.
        await asyncio.sleep(max(0, V4_BUSY_TIMEOUT + 0.25 - elapsed))
        assert saved_selection(config) == "openai.new"
    else:
        assert config.read_bytes() == saved, "write leaked through before stream release"

    old.release.set()
    await research.completed("old")
    await support.approve_and_verify_read(approval)
    after = await research.status()
    if expected == "timeout":
        # v0.9.0 can still complete a timed-out write once the turn drains.
        async with asyncio.timeout(5):
            while not any(
                record["target"].get("id") == research.session_id
                and record["outcome"] == "applied_live"
                for record in after["records"]
            ):
                await asyncio.sleep(0.05)
                after = await research.status()
    if expected == "busy":
        assert after["published_revision"] == before, "refused edit was published"
        assert config.read_bytes() == saved, "refused edit reached disk"
    else:
        verify_application(after, before, research.session_id)
        assert saved_selection(config) == "openai.new"
    next_model = "old" if expected == "busy" else "new"
    await research.prompt("Check the selected model.")
    await research.completed(next_model)
    primary_requests = ["support", "old", "support", "support"]
    if expected == "busy":
        primary_requests.append("old")
    assert old.requests == primary_requests, old.requests
    assert new.requests == ([] if expected == "busy" else ["new"])
    for session in sessions:
        assert (await session.status())["published_revision"] == after["published_revision"]
        assert not any(event["type"] == "turn_complete" for event in session.events)
    return (
        f"PASS {expected}, CLI and sibling turn finished in {elapsed:.2f}s, "
        f"Research old -> {next_model}, Support read once, "
        f"revision {before['sequence']} -> {after['published_revision']['sequence']}, "
        "same daemon epoch, socket and three sessions"
    )


async def exercise(binary, root, expected, old, new):
    socket = root / "daemon.sock"
    env = {
        "PATH": os.environ["PATH"],
        "LANG": "en_US.UTF-8",
        "ZEROCLAW_CONFIG_DIR": str(root),
        "ZEROCLAW_DATA_DIR": str(root / "data"),
        "ZEROCLAW_SOCKET": str(socket),
    }
    daemon = await asyncio.create_subprocess_exec(
        binary, "daemon", "--host", "127.0.0.1", "--port", "0",
        env=env, cwd=root, stdout=asyncio.subprocess.DEVNULL,
    )
    sessions = []
    try:
        while True:
            if daemon.returncode is not None:
                raise RuntimeError(f"daemon exited {daemon.returncode}")
            try:
                reader, writer = await asyncio.open_unix_connection(socket)
                break
            except (FileNotFoundError, ConnectionRefusedError):
                await asyncio.sleep(0.05)
        sessions.append(Session(reader, writer))
        listener = socket.stat()
        for _ in range(2):
            sessions.append(Session(*await asyncio.open_unix_connection(socket)))
        summary = await check_switch(binary, root, env, expected, sessions, old, new)
        assert os.path.samestat(listener, socket.stat()), "daemon rebound its RPC socket"
        # Check the same listener still accepts new clients after the edit.
        probe = Session(*await asyncio.open_unix_connection(socket))
        sessions.append(probe)
        await probe.rpc("initialize", protocol_version=1)
        return summary
    finally:
        old.release.set()
        for session in sessions:
            session.writer.close()
        if daemon.returncode is None:
            daemon.terminate()
            try:
                await asyncio.wait_for(daemon.wait(), timeout=5)
            except TimeoutError:
                daemon.kill()
                await daemon.wait()
        for session in sessions:
            with suppress(ConnectionError):
                await session.writer.wait_closed()


async def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    parser.add_argument("--expect", required=True, choices=("busy", "live", "timeout"))
    args = parser.parse_args()
    if not __debug__:
        parser.error("run without -O so the regression assertions are enabled")
    old, new = Provider(), Provider()
    primary = await asyncio.start_server(old.respond, "127.0.0.1", 0)
    local = await asyncio.start_server(new.respond, "127.0.0.1", 0)
    async with primary, local, asyncio.timeout(45):
        with tempfile.TemporaryDirectory(prefix="zc-model-") as directory:
            root = Path(directory)
            fixture = Path(__file__).resolve().parents[2] / "tests/fixtures/live-model-v4.toml"
            primary_port = primary.sockets[0].getsockname()[1]
            config = fixture.read_text().replace("PRIMARY_PORT", str(primary_port))
            config = config.replace("LOCAL_PORT", str(local.sockets[0].getsockname()[1]))
            assert tomllib.loads(config)["schema_version"] == 4
            (root / "config.toml").write_text(config)
            summary = await exercise(args.binary.resolve(), root, args.expect, old, new)
    print(summary)


if __name__ == "__main__":
    asyncio.run(main())
