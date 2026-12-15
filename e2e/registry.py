"""Minimal in-memory OCI distribution registry (push + pull) for offline tests."""
import hashlib
import re
import sys
import threading
import uuid
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from urllib.parse import urlparse, parse_qs

BLOBS, MANIFESTS, UPLOADS = {}, {}, {}
LOCK = threading.Lock()
RE_MAN = re.compile(r"^/v2/(.+)/manifests/([^/]+)$")
RE_BLOB = re.compile(r"^/v2/(.+)/blobs/(sha256:[0-9a-f]{64})$")
RE_UP = re.compile(r"^/v2/(.+)/blobs/uploads/([^/]*)$")


class H(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def handle_one_request(self):
        # Docker may try HTTPS first. Its fallback to plain HTTP needs the reply
        # to a TLS ClientHello to start with "HTTP/" (as Go servers answer);
        # Python would wait for a newline and then answer without a status line.
        if self.rfile.peek(1)[:1] == b"\x16":
            self.wfile.write(b"HTTP/1.0 400 Bad Request\r\n\r\nClient sent an HTTP request to an HTTPS server.\n")
            self.close_connection = True
            return
        super().handle_one_request()

    def log_message(self, *a):
        pass

    def body(self):
        n = int(self.headers.get("Content-Length") or 0)
        if n:
            return self.rfile.read(n)
        if self.headers.get("Transfer-Encoding", "").lower() == "chunked":
            out = b""
            while True:
                size = int(self.rfile.readline().strip(), 16)
                if size == 0:
                    self.rfile.readline()
                    return out
                out += self.rfile.read(size)
                self.rfile.readline()
        return b""

    def reply(self, code, data=b"", headers=None, head=False):
        self.send_response(code)
        for k, v in (headers or {}).items():
            self.send_header(k, v)
        self.send_header("Content-Length", str(len(data)))
        self.send_header("Docker-Distribution-API-Version", "registry/2.0")
        self.end_headers()
        if data and not head:
            self.wfile.write(data)

    def manifest(self, head):
        m = RE_MAN.match(urlparse(self.path).path)
        if not m:
            return self.reply(404)
        name, ref = m.groups()
        with LOCK:
            key = MANIFESTS.get((name, ref)) if not ref.startswith("sha256:") else ref
            item = MANIFESTS.get(("digest", key)) if key else None
        if not item:
            return self.reply(404, b'{"errors":[{"code":"MANIFEST_UNKNOWN"}]}', {"Content-Type": "application/json"}, head)
        data, ctype = item
        self.reply(200, data, {"Content-Type": ctype, "Docker-Content-Digest": key}, head)

    def do_GET(self):
        p = urlparse(self.path).path
        if p == "/v2/":
            return self.reply(200, b"{}", {"Content-Type": "application/json"})
        if RE_MAN.match(p):
            return self.manifest(False)
        m = RE_BLOB.match(p)
        if m:
            data = BLOBS.get(m.group(2))
            return self.reply(200, data, {"Docker-Content-Digest": m.group(2)}) if data is not None else self.reply(404)
        self.reply(404)

    def do_HEAD(self):
        p = urlparse(self.path).path
        if RE_MAN.match(p):
            return self.manifest(True)
        m = RE_BLOB.match(p)
        if m:
            data = BLOBS.get(m.group(2))
            if data is None:
                return self.reply(404, head=True)
            self.send_response(200)
            self.send_header("Content-Length", str(len(data)))
            self.send_header("Docker-Content-Digest", m.group(2))
            self.end_headers()
            return
        self.reply(404, head=True)

    def do_POST(self):
        p = urlparse(self.path).path
        m = RE_UP.match(p)
        self.body()
        if not m:
            return self.reply(404)
        uid = uuid.uuid4().hex
        UPLOADS[uid] = b""
        self.reply(202, headers={"Location": f"/v2/{m.group(1)}/blobs/uploads/{uid}", "Docker-Upload-UUID": uid, "Range": "0-0"})

    def do_PATCH(self):
        m = RE_UP.match(urlparse(self.path).path)
        data = self.body()
        if not m or m.group(2) not in UPLOADS:
            return self.reply(404)
        UPLOADS[m.group(2)] += data
        n = len(UPLOADS[m.group(2)])
        self.reply(202, headers={"Location": f"/v2/{m.group(1)}/blobs/uploads/{m.group(2)}", "Range": f"0-{max(n - 1, 0)}", "Docker-Upload-UUID": m.group(2)})

    def do_PUT(self):
        u = urlparse(self.path)
        data = self.body()
        m = RE_UP.match(u.path)
        if m:
            uid = m.group(2)
            blob = UPLOADS.pop(uid, b"") + data
            digest = parse_qs(u.query)["digest"][0]
            if "sha256:" + hashlib.sha256(blob).hexdigest() != digest:
                return self.reply(400)
            BLOBS[digest] = blob
            return self.reply(201, headers={"Location": f"/v2/{m.group(1)}/blobs/{digest}", "Docker-Content-Digest": digest})
        m = RE_MAN.match(u.path)
        if m:
            name, ref = m.groups()
            digest = "sha256:" + hashlib.sha256(data).hexdigest()
            with LOCK:
                MANIFESTS[("digest", digest)] = (data, self.headers.get("Content-Type", "application/vnd.oci.image.manifest.v1+json"))
                if not ref.startswith("sha256:"):
                    MANIFESTS[(name, ref)] = digest
            return self.reply(201, headers={"Location": f"/v2/{name}/manifests/{digest}", "Docker-Content-Digest": digest})
        self.reply(404)


if __name__ == "__main__":
    ThreadingHTTPServer(("127.0.0.1", int(sys.argv[1]) if len(sys.argv) > 1 else 5000), H).serve_forever()
