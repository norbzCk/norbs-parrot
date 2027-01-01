#!/usr/bin/env python3
"""Minimal Telegram Bot API + plain SMTP mock for delivery/gateway smoke tests.

Standard library only. Logs each sendMessage/SMTP DATA as JSON lines to MOCK_LOG.
One scripted Telegram update is served on the first getUpdates call.
"""
import json
import os
import re
import socketserver
import sys
import threading
import urllib.parse
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

HTTP_PORT = int(os.environ.get("MOCK_DELIVERY_HTTP_PORT", "18084"))
SMTP_PORT = int(os.environ.get("MOCK_DELIVERY_SMTP_PORT", "18225"))
LOG_PATH = os.environ.get("MOCK_LOG", "/tmp/mock_delivery.log")
TG_CHAT_ID = int(os.environ.get("MOCK_TG_CHAT_ID", "123"))
TG_TEXT = os.environ.get("MOCK_TG_TEXT", "GOLDEN")
LOG_LOCK = threading.Lock()
UPDATE_SERVED = False


def log(entry):
    with LOG_LOCK:
        with open(LOG_PATH, "a", encoding="utf-8") as f:
            f.write(json.dumps(entry) + "\n")


class HttpHandler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, *args):
        pass

    def _send(self, code, obj):
        data = json.dumps(obj).encode()
        self.send_response(code)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)

    def do_GET(self):
        global UPDATE_SERVED
        parsed = urllib.parse.urlparse(self.path)
        if re.fullmatch(r"/bot[^/]+/getUpdates", parsed.path):
            with LOG_LOCK:
                if not UPDATE_SERVED:
                    UPDATE_SERVED = True
                    result = [{"update_id": 1, "message": {"chat": {"id": TG_CHAT_ID}, "text": TG_TEXT}}]
                else:
                    result = []
            self._send(200, {"ok": True, "result": result})
        else:
            self._send(404, {"ok": False, "description": "not found"})

    def do_POST(self):
        length = int(self.headers.get("Content-Length", "0"))
        body = self.rfile.read(length).decode("utf-8", "replace")
        parsed = urllib.parse.urlparse(self.path)
        if re.fullmatch(r"/bot[^/]+/sendMessage", parsed.path):
            fields = {}
            if "application/json" in (self.headers.get("Content-Type") or ""):
                try:
                    fields = json.loads(body or "{}")
                except json.JSONDecodeError:
                    fields = {}
            else:
                form = urllib.parse.parse_qs(body)
                fields = {k: v[0] for k, v in form.items() if v}
            log({
                "kind": "telegram_send",
                "chat_id": str(fields.get("chat_id", "")),
                "text": str(fields.get("text", "")),
            })
            self._send(200, {"ok": True, "result": {"message_id": 1}})
        else:
            self._send(404, {"ok": False, "description": "not found"})


class SmtpHandler(socketserver.StreamRequestHandler):
    def handle(self):
        self.wfile.write(b"220 mock SMTP\r\n")
        self.wfile.flush()
        data_mode = False
        data_lines = []
        while True:
            raw = self.rfile.readline()
            if not raw:
                break
            if data_mode:
                if raw in (b".\r\n", b".\n"):
                    log({"kind": "smtp", "data": "".join(data_lines)})
                    self.wfile.write(b"250 OK\r\n")
                    self.wfile.flush()
                    data_mode = False
                    data_lines = []
                else:
                    data_lines.append(raw.decode("utf-8", "replace"))
                continue
            cmd = raw.decode("utf-8", "replace").strip()
            upper = cmd.upper()
            if upper.startswith(("EHLO", "HELO")):
                self.wfile.write(b"250-mock\r\n250 AUTH PLAIN\r\n")
            elif upper.startswith("AUTH"):
                self.wfile.write(b"235 OK\r\n")
            elif upper.startswith(("MAIL FROM", "RCPT TO")):
                self.wfile.write(b"250 OK\r\n")
            elif upper == "DATA":
                data_mode = True
                self.wfile.write(b"354 End data with <CR><LF>.<CR><LF>\r\n")
            elif upper == "QUIT":
                self.wfile.write(b"221 Bye\r\n")
                self.wfile.flush()
                break
            else:
                self.wfile.write(b"250 OK\r\n")
            self.wfile.flush()


class ThreadedTCPServer(socketserver.ThreadingTCPServer):
    allow_reuse_address = True
    daemon_threads = True


if __name__ == "__main__":
    http = ThreadingHTTPServer(("127.0.0.1", HTTP_PORT), HttpHandler)
    smtp = ThreadedTCPServer(("127.0.0.1", SMTP_PORT), SmtpHandler)
    threading.Thread(target=http.serve_forever, daemon=True).start()
    print(f"mock delivery ready http={HTTP_PORT} smtp={SMTP_PORT}", flush=True)
    try:
        smtp.serve_forever()
    except KeyboardInterrupt:
        pass
