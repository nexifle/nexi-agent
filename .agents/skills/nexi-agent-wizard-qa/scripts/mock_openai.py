#!/usr/bin/env python3
"""OpenAI-compatible mock for nexi-agent wizard QA.

Binds 127.0.0.1 only. Serves the three endpoints the wizard and the chat path
need, and records every request (method, path, headers, raw body) so the wire
contract can be asserted from a file:

    GET  /v1/models            -> OpenAI-style model list with context_length
    POST /v1/chat/completions  -> chat.completion with usage
    POST /v1/responses         -> Responses-shaped output

usage: mock_openai.py --log-dir DIR [--port N] [--models FILE] [--models-status CODE]

  --log-dir        directory for port, requests.log and bodies.jsonl (created if needed)
  --port           0 picks a free port; the real one is written to DIR/port
  --models         JSON file holding a list of model objects for GET /models
  --models-status  HTTP status for GET /models (default 200); use 500 to exercise
                   the model-management failure page

Prints `PORT=<n>` on stdout once it is listening. Authorization headers are
masked in the logs: the token is never written to disk.
"""

import argparse
import json
import os
import sys
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

DEFAULT_MODELS = [
    {"id": "mock-model-1", "object": "model", "context_length": 8192},
    {"id": "mock-model-2", "object": "model", "context_length": 4096},
]

STATE = {"log_dir": ".", "models": DEFAULT_MODELS, "models_status": 200}


def log_request(handler, body: bytes) -> None:
    log_dir = STATE["log_dir"]
    auth = handler.headers.get("Authorization")
    # Keep the scheme so "a bearer token was sent" stays assertable, drop the
    # token itself: the log is quoted into QA artifacts.
    if not auth:
        masked = "None"
    elif auth.lower().startswith("bearer "):
        masked = "Bearer <REDACTED>"
    else:
        masked = "<REDACTED>"
    with open(os.path.join(log_dir, "requests.log"), "a", encoding="utf-8") as handle:
        handle.write("=== REQUEST ===\n")
        handle.write(f"{handler.command} {handler.path}\n")
        for name, value in handler.headers.items():
            if name.lower() == "authorization":
                value = masked
            handle.write(f"{name.lower()}: {value}\n")
        if body:
            handle.write(f"BODY {body.decode('utf-8', 'replace')}\n")
    if body:
        with open(os.path.join(log_dir, "bodies.jsonl"), "ab") as handle:
            handle.write(body + b"\n")


class Handler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, *_args):  # quiet: the file log is the record
        pass

    def _send(self, payload, code=200):
        body = json.dumps(payload).encode()
        self.send_response(code)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def do_GET(self):
        log_request(self, b"")
        path = self.path.split("?", 1)[0].rstrip("/")
        if path.endswith("/models"):
            status = STATE["models_status"]
            if status != 200:
                return self._send(
                    {"error": {"message": f"mock models failure {status}"}}, status
                )
            return self._send({"object": "list", "data": STATE["models"]})
        return self._send({"error": {"message": "not found"}}, 404)

    def do_POST(self):
        size = int(self.headers.get("Content-Length") or 0)
        raw = self.rfile.read(size) if size else b""
        log_request(self, raw)
        path = self.path.split("?", 1)[0].rstrip("/")
        if path.endswith("/chat/completions"):
            return self._send(
                {
                    "id": "chatcmpl-mock",
                    "object": "chat.completion",
                    "model": "mock-model-1",
                    "choices": [
                        {
                            "index": 0,
                            "message": {"role": "assistant", "content": "MOCK_REPLY_OK"},
                            "finish_reason": "stop",
                        }
                    ],
                    "usage": {
                        "prompt_tokens": 5,
                        "completion_tokens": 3,
                        "total_tokens": 8,
                    },
                }
            )
        if path.endswith("/responses"):
            return self._send(
                {
                    "id": "resp-mock",
                    "object": "response",
                    "model": "mock-model-1",
                    "output": [
                        {
                            "type": "message",
                            "role": "assistant",
                            "content": [{"type": "output_text", "text": "MOCK_REPLY_OK"}],
                        }
                    ],
                    "usage": {"input_tokens": 5, "output_tokens": 3, "total_tokens": 8},
                }
            )
        return self._send({"error": {"message": "not found"}}, 404)


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("--log-dir", required=True)
    parser.add_argument("--port", type=int, default=0)
    parser.add_argument("--models")
    parser.add_argument("--models-status", type=int, default=200)
    args = parser.parse_args()

    os.makedirs(args.log_dir, exist_ok=True)
    STATE["log_dir"] = args.log_dir
    STATE["models_status"] = args.models_status
    if args.models:
        with open(args.models, encoding="utf-8") as handle:
            STATE["models"] = json.load(handle)

    server = ThreadingHTTPServer(("127.0.0.1", args.port), Handler)
    port = server.server_address[1]
    with open(os.path.join(args.log_dir, "port"), "w", encoding="utf-8") as handle:
        handle.write(f"{port}\n")
    print(f"PORT={port}", flush=True)
    try:
        server.serve_forever()
    except KeyboardInterrupt:
        pass
    finally:
        server.server_close()
    return 0


if __name__ == "__main__":
    sys.exit(main())
