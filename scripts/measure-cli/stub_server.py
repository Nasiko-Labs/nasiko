#!/usr/bin/env python3
"""A stand-in Nasiko server for measuring the CLI (oss/scripts/measure-cli.sh).

It answers exactly the requests the measured commands make, as a real server would answer them,
and records every exchange's size on the wire (request line, headers and body; status line,
headers and body) to a JSON-lines log, so the measurement counts the CLI's own traffic exactly.

Usage: stub_server.py <port-file> <log-file>
Binds 127.0.0.1 on a free port and writes the port to <port-file> once it is listening.
"""

import json
import re
import sys
import threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

LOCK = threading.Lock()


class Handler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"  # keep-alive, as a real server: the CLI reuses its connection

    def log_message(self, *_):  # the byte log below is the only log
        pass

    def _request_bytes(self, body):
        head = self.requestline + "\r\n" + str(self.headers) + "\r\n"
        return len(head.encode("latin-1")) + len(body)

    def _reply(self, status, payload, content_type="application/json", request_body=b"", events=0):
        body = payload if isinstance(payload, bytes) else json.dumps(payload).encode()
        self.send_response(status)
        self.send_header("Content-Type", content_type)
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)
        # What send_response/send_header wrote is buffered in _headers_buffer until end_headers;
        # rebuild its size the same way it was written.
        head = f"{self.protocol_version} {status} {self.responses[status][0]}\r\n"
        head += f"Server: {self.version_string()}\r\nDate: {self.date_time_string()}\r\n"
        head += f"Content-Type: {content_type}\r\nContent-Length: {len(body)}\r\n\r\n"
        record = {
            "method": self.command,
            # The device id in the sync report's path differs per run; one endpoint is one name.
            "path": re.sub(r"^(/api/me/coding-agents/sync/)[^/]+$", r"\1{device_id}", self.path.split("?")[0]),
            "events": events,
            "status": status,
            "sent": self._request_bytes(request_body),  # by the CLI
            "received": len(head.encode("latin-1")) + len(body),  # by the CLI
        }
        with LOCK, open(self.server.log_path, "a") as log:
            log.write(json.dumps(record) + "\n")

    def _body(self):
        length = int(self.headers.get("Content-Length") or 0)
        return self.rfile.read(length) if length else b""

    def do_GET(self):
        body = self._body()
        path = self.path.split("?")[0]
        if path == "/readiness":
            return self._reply(200, {"postgres": True, "redis": True, "orchestrator": True}, request_body=body)
        if path == "/metrics":
            return self._reply(
                200,
                {"agents_running": 0, "agents_total": 0, "containers_total": 0, "builds_pending": 0},
                request_body=body,
            )
        if path == "/api/agents/discovered":
            return self._reply(200, {"agents": []}, request_body=body)
        return self._reply(404, {"error": "not_found"}, request_body=body)

    def do_PUT(self):
        body = self._body()
        if self.path.startswith("/api/me/coding-agents/sync/"):
            return self._reply(200, {}, request_body=body)
        return self._reply(404, {"error": "not_found"}, request_body=body)

    def do_POST(self):
        body = self._body()
        path = self.path.split("?")[0]
        if path == "/api/telemetry/coding-agent/events/batch":
            events = json.loads(body)["events"]
            results = [{"event_id": e["event_id"], "status": "accepted"} for e in events]
            return self._reply(200, {"data": {"results": results}}, request_body=body, events=len(events))
        if path == "/api/orchestrator/a2a":
            request = json.loads(body)
            answer = {
                "jsonrpc": "2.0",
                "id": request.get("id"),
                "result": {
                    "message": {
                        "role": "ROLE_AGENT",
                        "parts": [{"text": "Here is a short answer to your question."}],
                    }
                },
            }
            event = b"data: " + json.dumps(answer).encode() + b"\n\n"
            return self._reply(200, event, content_type="text/event-stream", request_body=body)
        return self._reply(404, {"error": "not_found"}, request_body=body)


def main():
    port_file, log_path = sys.argv[1], sys.argv[2]
    server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
    server.daemon_threads = True
    server.log_path = log_path
    open(log_path, "w").close()
    with open(port_file, "w") as f:
        f.write(str(server.server_address[1]))
    server.serve_forever()


if __name__ == "__main__":
    main()
