"""Fake Telegram Bot API for end-to-end tests (no network access needed)."""
import json
import sys
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

CHAT = int(sys.argv[2]) if len(sys.argv) > 2 else 424242
LOCK = threading.Condition()
UPDATES, SENT, EDITS = [], [], []
STATE = {"update_id": 1000, "message_id": 1}
USER = {"id": CHAT, "is_bot": False, "first_name": "Matteo"}
CHAT_OBJ = {"id": CHAT, "type": "private", "first_name": "Matteo"}


def message(text, markup=None, mid=None):
    m = {"message_id": mid or STATE["message_id"], "date": int(time.time()), "chat": CHAT_OBJ,
         "from": {"id": 1, "is_bot": True, "first_name": "TheoBot", "username": "theobot"}, "text": text}
    if markup:
        m["reply_markup"] = markup
    return m


class H(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, *a):
        pass

    def send(self, obj, code=200):
        data = json.dumps(obj).encode()
        self.send_response(code)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)

    def params(self):
        n = int(self.headers.get("Content-Length") or 0)
        raw = self.rfile.read(n) if n else b"{}"
        try:
            return json.loads(raw or b"{}")
        except ValueError:
            return {}

    def do_GET(self):
        if self.path == "/control/sent":
            with LOCK:
                return self.send({"sent": SENT, "edits": EDITS})
        # Minimal Uptime Kuma status page, for /status.
        if self.path == "/api/status-page/nas":
            return self.send({"publicGroupList": [{"name": "Sistema", "monitorList": [
                {"id": 1, "name": "NAS"}, {"id": 2, "name": "Homepage"}]}]})
        if self.path == "/api/status-page/heartbeat/nas":
            return self.send({"heartbeatList": {"1": [{"status": 1}], "2": [{"status": 0}]},
                              "uptimeList": {"1_24": 0.999, "2_24": 0.5}})
        self.send({"ok": False}, 404)

    def do_POST(self):
        p = self.params()
        if self.path == "/control/text":
            with LOCK:
                STATE["update_id"] += 1
                STATE["message_id"] += 1
                UPDATES.append({"update_id": STATE["update_id"], "message": {
                    "message_id": STATE["message_id"], "date": int(time.time()), "chat": CHAT_OBJ,
                    "from": USER, "text": p["text"]}})
                LOCK.notify_all()
            return self.send({"ok": True})
        if self.path == "/control/press":
            # Press the button whose label contains p["label"] on the newest message that has it.
            with LOCK:
                for m in reversed(SENT):
                    for row in (m.get("reply_markup") or {}).get("inline_keyboard", []):
                        for b in row:
                            if p["label"] in b["text"]:
                                STATE["update_id"] += 1
                                UPDATES.append({"update_id": STATE["update_id"], "callback_query": {
                                    "id": str(STATE["update_id"]), "from": USER, "chat_instance": "1",
                                    "data": b["callback_data"],
                                    "message": message(m["text"], m.get("reply_markup"), m["message_id"])}})
                                LOCK.notify_all()
                                return self.send({"ok": True, "pressed": b["text"]})
            return self.send({"ok": False}, 404)
        method = self.path.rsplit("/", 1)[-1].lower()
        if method == "getupdates":
            offset = int(p.get("offset") or 0)
            deadline = time.time() + min(int(p.get("timeout") or 0), 2)
            with LOCK:
                while True:
                    ready = [u for u in UPDATES if u["update_id"] >= offset]
                    if ready or time.time() >= deadline:
                        return self.send({"ok": True, "result": ready})
                    LOCK.wait(0.2)
        if method == "sendmessage":
            with LOCK:
                STATE["message_id"] += 1
                m = message(p.get("text", ""), p.get("reply_markup"))
                SENT.append(m)
                LOCK.notify_all()
            return self.send({"ok": True, "result": m})
        if method == "editmessagereplymarkup":
            with LOCK:
                EDITS.append(p)
                for m in SENT:
                    if m["message_id"] == p.get("message_id"):
                        m.pop("reply_markup", None)
            return self.send({"ok": True, "result": True})
        if method in ("answercallbackquery", "setmycommands", "deletewebhook"):
            return self.send({"ok": True, "result": True})
        if method == "getchat":
            return self.send({"ok": True, "result": CHAT_OBJ})
        if method == "getme":
            return self.send({"ok": True, "result": {"id": 1, "is_bot": True, "first_name": "TheoBot", "username": "theobot"}})
        self.send({"ok": False, "error_code": 404, "description": f"unknown {method}"}, 404)


if __name__ == "__main__":
    ThreadingHTTPServer(("0.0.0.0", int(sys.argv[1]) if len(sys.argv) > 1 else 8081), H).serve_forever()
