#!/usr/bin/env python3
"""Minimal chat-completions server for container smoke tests.

Answers `POST /v1/chat/completions` (OpenAI wire format, which the `ollama`
provider family speaks) with a fixed assistant message, and appends every
chat request body to a JSON-lines file so the caller can assert on what the
agent sent (for example, which tools it offered). Answers `GET /api/tags` so
callers can probe readiness. Standard library only.

Usage: mock_chat_server.py <port> <request-log> <reply-text>
"""

import json
import sys
import threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer


def make_handler(request_log, reply_text):
    write_lock = threading.Lock()

    class Handler(BaseHTTPRequestHandler):
        def _send_json(self, status, payload):
            body = json.dumps(payload).encode()
            self.send_response(status)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)

        def do_GET(self):
            if self.path == "/api/tags":
                self._send_json(200, {"models": []})
            else:
                self._send_json(404, {"error": "not found"})

        def do_POST(self):
            length = int(self.headers.get("Content-Length", "0"))
            raw = self.rfile.read(length)
            if self.path != "/v1/chat/completions":
                self._send_json(404, {"error": "not found"})
                return
            try:
                request = json.loads(raw)
            except ValueError:
                self._send_json(400, {"error": "invalid json"})
                return
            with write_lock, open(request_log, "a", encoding="utf-8") as log:
                log.write(json.dumps(request) + "\n")
            model = request.get("model", "")
            self._send_json(
                200,
                {
                    "id": "chatcmpl-smoke",
                    "object": "chat.completion",
                    "created": 0,
                    "model": model,
                    "choices": [
                        {
                            "index": 0,
                            "message": {"role": "assistant", "content": reply_text},
                            "finish_reason": "stop",
                        }
                    ],
                    "usage": {
                        "prompt_tokens": 10,
                        "completion_tokens": 3,
                        "total_tokens": 13,
                    },
                },
            )

        def log_message(self, *_args):
            pass

    return Handler


def main():
    if len(sys.argv) != 4:
        sys.exit(__doc__)
    port, request_log, reply_text = int(sys.argv[1]), sys.argv[2], sys.argv[3]
    # Listen on every interface: the container reaches the host through the
    # Docker bridge gateway, not through loopback.
    server = ThreadingHTTPServer(("0.0.0.0", port), make_handler(request_log, reply_text))
    server.serve_forever()


if __name__ == "__main__":
    main()
