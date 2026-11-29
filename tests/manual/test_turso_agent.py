"""Real CLI restart, isolation and refusal checks using a loopback model fixture.

Run with: uv run --no-project tests/manual/test_turso_agent.py /path/to/zeroclaw on
Repeat with a feature-off binary and `off`. No live installation is used.
"""

import json
import os
import subprocess
import sys
import tempfile
import threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

key = "orchard-marker"
note = "A kestrel nests in the blue cedar."


class Model(BaseHTTPRequestHandler):
    def log_message(self, *args):
        pass

    def send_json(self, body):
        data = json.dumps(body).encode()
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)

    def do_GET(self):
        self.send_json({"object": "list", "data": []})

    def do_POST(self):
        payload = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        assert self.path.endswith("/chat/completions"), self.path
        state = self.server.state
        tool = state["tool"]
        result = [
            m
            for m in payload["messages"]
            if m["role"] == "tool" and m.get("tool_call_id") == state["id"]
        ]
        state["posts"] += 1
        if result:
            state["observed"] = result[-1]["content"]
            assert state["expected"] in str(state["observed"]), state["observed"]
            message = {"role": "assistant", "content": "Verified tool result."}
            reason = "stop"
        else:
            advertised = [x["function"]["name"] for x in payload.get("tools", [])]
            assert tool in advertised, (tool, advertised)
            args = (
                {"key": key, "content": note, "category": "core"}
                if tool == "memory_store"
                else {"query": "kestrel", "limit": 1}
            )
            message = {
                "role": "assistant",
                "content": None,
                "tool_calls": [
                    {
                        "id": state["id"],
                        "type": "function",
                        "function": {"name": tool, "arguments": json.dumps(args)},
                    }
                ],
            }
            reason = "tool_calls"
        self.send_json(
            {
                "id": "synthetic",
                "object": "chat.completion",
                "created": 1,
                "model": "fixture",
                "choices": [{"index": 0, "message": message, "finish_reason": reason}],
                "usage": {
                    "prompt_tokens": 10,
                    "completion_tokens": 10,
                    "total_tokens": 20,
                },
            }
        )


def main():
    if len(sys.argv) != 3 or sys.argv[2] not in {"on", "off"}:
        raise SystemExit("usage: test_turso_agent.py <binary> on|off")
    binary, mode = str(Path(sys.argv[1]).resolve(strict=True)), sys.argv[2]
    with tempfile.TemporaryDirectory(prefix="zc-turso-agent-") as root:
        root = Path(root)
        host = ThreadingHTTPServer(("127.0.0.1", 0), Model)
        threading.Thread(target=host.serve_forever, daemon=True).start()
        port = host.server_port

        def run_config(backend, enabled):
            install = root / backend
            install.mkdir()
            home = install / "home"
            home.mkdir()
            env = {
                "HOME": str(home),
                "PATH": os.defpath,
                "LANG": "C.UTF-8",
                "ZEROCLAW_CONFIG_DIR": str(install),
                "NO_PROXY": "127.0.0.1",
                "RUST_LOG": "warn",
            }
            config = f'''schema_version = 4
    locale = "en"
    [memory]
    backend = "{backend}"
    auto_save = false
    embedding_provider = "none"
    search_mode = "bm25"
    [providers.models.custom.fixture]
    uri = "http://127.0.0.1:{port}/v1"
    api_key = "fixture-local-only"
    model = "fixture"
    native_tools = true
    [risk_profiles.guarded]
    '''
            for alias in ("orchard", "neighbor"):
                config += f'''\n[agents.{alias}]
    model_provider = "custom.fixture"
    risk_profile = "guarded"
    [agents.{alias}.memory]
    backend = "{backend}"
    '''
            (install / "config.toml").write_text(config)
            for i, (alias, tool, expected) in enumerate(
                [
                    ("orchard", "memory_store", "Stored memory: " + key),
                    ("neighbor", "memory_recall", "No memories found"),
                    ("orchard", "memory_recall", note),
                ]
            ):
                host.state = {
                    "tool": tool,
                    "expected": expected,
                    "observed": None,
                    "posts": 0,
                    "id": f"smoke_{backend}_{i}",
                }
                p = subprocess.run(
                    [
                        binary,
                        "--config-dir",
                        str(install),
                        "agent",
                        "-a",
                        alias,
                        "-m",
                        f"Execute fixture step {i}.",
                    ],
                    cwd=install,
                    env=env,
                    input="y\n",
                    text=True,
                    stdout=subprocess.PIPE,
                    stderr=subprocess.STDOUT,
                    timeout=80,
                )
                if not enabled:
                    print(
                        "feature-off agent:", p.returncode, p.stdout[-1800:], flush=True
                    )
                    assert (
                        p.returncode != 0
                        and "memory-turso" in p.stdout
                        and host.state["posts"] == 0
                    )
                    break
                assert p.returncode == 0 and expected in str(host.state["observed"]), (
                    p.returncode,
                    p.stdout[-3200:],
                    host.state,
                )
                print(
                    backend,
                    alias,
                    tool,
                    expected,
                    "observed in tool response",
                    flush=True,
                )
            files = [
                p.relative_to(install).as_posix()
                for p in install.rglob("*")
                if p.is_file()
            ]
            has_db = any(p.endswith("/turso-memory/memory.db") for p in files)
            has_sql = any(p.endswith("/memory/brain.db") for p in files)
            print(
                backend,
                "native store",
                has_db,
                "SQLite memory store",
                has_sql,
                flush=True,
            )
            assert has_db == (backend == "turso" and enabled)
            assert has_sql == (backend == "sqlite")

        run_config("turso", mode == "on")
        run_config("sqlite", True)
        host.shutdown()
        print("AGENT_RESTART_OK", mode)


if __name__ == "__main__":
    main()
