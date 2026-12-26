#!/usr/bin/env python3
"""Disposable loopback S3 fixture for the Worker and Linux daemon tests."""

import hashlib
import hmac
import secrets
import re
import signal
import sys
import threading
import time
import xml.etree.ElementTree as ET
from datetime import datetime, timezone
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from tempfile import TemporaryDirectory
from urllib.parse import parse_qsl, quote, urlsplit
from xml.sax.saxutils import escape


def mac(key, text):
    return hmac.digest(key, text.encode(), "sha256")


def verified(method, path, fields, headers, payload):
    """Verify the client length/range or Worker XML and its complete SigV4 scope."""
    params = dict(fields)
    if "X-Amz-Signature" in params:
        signature = params.pop("X-Amz-Signature")
        if params["X-Amz-Algorithm"] != "AWS4-HMAC-SHA256":
            return False
        credential = params["X-Amz-Credential"]
        names = params["X-Amz-SignedHeaders"]
        if names != {"GET": "host;range", "PUT": "content-length;host"}[method]:
            return False
        digest = "UNSIGNED-PAYLOAD"
        timestamp = params["X-Amz-Date"]
        ttl = int(params["X-Amz-Expires"])
    else:
        auth = re.fullmatch(
            r"AWS4-HMAC-SHA256 Credential=([^,]+), SignedHeaders=([^,]+), Signature=([0-9a-f]{64})",
            headers.get("Authorization", ""),
        )
        if auth is None or method == "PUT":
            return False
        credential, names, signature = auth.groups()
        if not {"host", "x-amz-content-sha256", "x-amz-date"} <= set(names.split(";")):
            return False
        digest = hashlib.sha256(payload).hexdigest()
        if digest != headers.get("x-amz-content-sha256"):
            return False
        timestamp = headers["x-amz-date"]
        ttl = 900

    instant = datetime.strptime(timestamp, "%Y%m%dT%H%M%SZ").replace(tzinfo=timezone.utc)
    if not (0 < ttl <= 900 and -60 <= time.time() - instant.timestamp() < ttl):
        return False
    scope = f"{timestamp[:8]}/auto/s3/aws4_request"
    if credential != "muselink-test/" + scope:
        return False
    query = "&".join(sorted(f"{quote(k, safe='')}={quote(v, safe='')}" for k, v in params.items()))
    lines = "".join(f"{name}:{headers.get(name, '').strip()}\n" for name in names.split(";"))
    canonical = "\n".join([method, path, query, lines, names, digest])
    to_sign = "\n".join(["AWS4-HMAC-SHA256", timestamp, scope, hashlib.sha256(canonical.encode()).hexdigest()])
    key = b"AWS4muselink-test-secret"
    for label in scope.split("/"):
        key = mac(key, label)
    return hmac.compare_digest(signature, mac(key, to_sign).hex())


class Store(BaseHTTPRequestHandler):
    # Never log signed URLs. Disk state is private and disappears with the fixture.
    def log_message(self, *args):
        pass

    def reply(self, status, data=b"", **headers):
        if isinstance(data, str):
            data = data.encode()
            headers["Content-Type"] = "application/xml"
        self.send_response(status)
        headers.setdefault("Content-Length", str(len(data)))
        for name, value in headers.items():
            self.send_header(name, value)
        self.end_headers()
        if self.command != "HEAD":
            self.wfile.write(data)

    def handle_request(self):
        try:
            url = urlsplit(self.path)
            if self.command == "GET" and self.path == "/health":
                return self.reply(200, b"ok")
            if not re.fullmatch(r"/muselink-files/[a-zA-Z0-9._/-]+", url.path):
                return self.reply(404)
            pairs = parse_qsl(url.query, keep_blank_values=True)
            params = dict(pairs)
            if len(params) != len(pairs):
                return self.reply(400)
            size = int(self.headers.get("Content-Length", "0"))
            if not 0 <= size <= 64 * 1024 * 1024:
                return self.reply(413)
            body = self.rfile.read(size)
            if len(body) != size or not verified(self.command, url.path, params, self.headers, body):
                return self.reply(403, "<Error><Code>SignatureDoesNotMatch</Code></Error>")
            return self.process(url.path, params, body)
        except (KeyError, ValueError, TypeError, ET.ParseError):
            self.reply(400)
        except (ConnectionError, TimeoutError):
            pass

    do_GET = do_HEAD = do_DELETE = do_PUT = do_POST = handle_request

    def process(self, key, params, data):
        obj = self.server.root / hashlib.sha256(key.encode()).hexdigest()
        if "uploads" in params and self.command == "POST":
            # Deliberately include characters requiring RFC 3986 encoding.
            upload_id = secrets.token_hex(16) + "+/="
            with self.server.lock:
                self.server.sessions[(key, upload_id)] = {}
            return self.reply(200, "<InitiateMultipartUploadResult>"
                              f"<UploadId>{upload_id}</UploadId></InitiateMultipartUploadResult>")
        if "uploadId" in params:
            with self.server.lock:
                return self.multipart(obj, (key, params["uploadId"]), params, data)
        if self.command == "DELETE":
            obj.unlink(missing_ok=True)
            return self.reply(204)
        if not obj.is_file():
            return self.reply(404)
        size = obj.stat().st_size
        if self.command == "HEAD":
            return self.reply(200, **{"Content-Length": str(size)})
        if self.command != "GET" or "X-Amz-Signature" not in params:
            return self.reply(405)
        match = re.fullmatch(r"bytes=(\d+)-(\d+)", self.headers.get("range", ""))
        if not match:
            return self.reply(416)
        start, end = map(int, match.groups())
        if not 0 <= start <= end < size:
            return self.reply(416)
        with obj.open("rb") as stream:
            stream.seek(start)
            return self.reply(206, stream.read(end - start + 1),
                              **{"Content-Range": f"bytes {start}-{end}/{size}"})

    def multipart(self, obj, session, params, data):
        parts = self.server.sessions.get(session)
        if parts is None:
            return self.reply(404, "<Error><Code>NoSuchUpload</Code></Error>")
        if self.command == "PUT":
            number = int(params["partNumber"])
            if not 1 <= number <= 10000:
                return self.reply(400)
            tag = '"' + hashlib.sha256(data).hexdigest() + '"'
            path = self.server.root / (session[1][:32] + "." + str(number))
            path.write_bytes(data)
            parts[number] = tag, path
            return self.reply(200, ETag=tag)
        if self.command == "GET":
            marker = int(params.get("part-number-marker", "0"))
            remaining = sorted(n for n in parts if n > marker)
            # Small pages exercise the same resume path on tiny test files.
            page = remaining[:2]
            more = len(page) < len(remaining)
            xml = f"<ListPartsResult><IsTruncated>{str(more).lower()}</IsTruncated>"
            if more:
                xml += f"<NextPartNumberMarker>{page[-1]}</NextPartNumberMarker>"
            for number in page:
                tag, path = parts[number]
                xml += (f"<Part><PartNumber>{number}</PartNumber><ETag>{escape(tag)}</ETag>"
                        f"<Size>{path.stat().st_size}</Size></Part>")
            return self.reply(200, xml + "</ListPartsResult>")
        if self.command == "POST":
            if self.headers.get("If-None-Match") != "*":
                return self.reply(400)
            if obj.exists():
                return self.reply(412, "<Error><Code>PreconditionFailed</Code></Error>")
            root = ET.fromstring(data)
            wanted = [(int(p.findtext("PartNumber")), p.findtext("ETag")) for p in root.findall("Part")]
            if not wanted or wanted != [(i, parts[i][0]) for i in range(1, len(parts) + 1)]:
                return self.reply(200, "<Error><Code>InvalidPart</Code></Error>")
            stage = obj.with_suffix(".pending")
            with stage.open("wb") as output:
                for number, _ in wanted:
                    output.write(parts[number][1].read_bytes())
            stage.replace(obj)
        elif self.command != "DELETE":
            return self.reply(405)
        del self.server.sessions[session]
        for _, path in parts.values():
            path.unlink()
        if self.command == "DELETE":
            return self.reply(204)
        return self.reply(200, '<CompleteMultipartUploadResult><ETag>"test-complete"</ETag>'
                          '</CompleteMultipartUploadResult>')


if __name__ == "__main__":
    def stop(*_):
        raise SystemExit(0)

    signal.signal(signal.SIGTERM, stop)
    with TemporaryDirectory(prefix="muselink-r2-") as folder:
        with ThreadingHTTPServer(("127.0.0.1", int(sys.argv[1])), Store) as server:
            server.root = Path(folder)
            server.sessions = {}
            server.lock = threading.Lock()
            server.serve_forever()
