#!/usr/bin/env python3
"""Record what a Jellyfin client asks a server.

    proxy.py http://127.0.0.1:8096 --listen 0.0.0.0:8097 --out session.jsonl

Each line of the file is one request with its answer. Passwords, tokens, user
names, device names and client addresses never reach the file: known fields are
replaced, a device ID becomes a short hash, and every secret seen once is replaced wherever it appears again. A body that cannot
be read as JSON is recorded by its size only.
"""

import argparse
import hashlib
import http.client
import itertools
import json
import os
import re
import select
import socket
import threading
import time
import urllib.parse
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

SECRET = {
    "pw", "password", "newpw", "currentpw", "currentpassword", "passwordmd5",
    "accesstoken", "token", "secret", "code", "apikey", "api_key", "pin",
    "x-emby-token", "x-mediabrowser-token", "cookie", "set-cookie", "t", "s", "p",
}
PERSON = {"username", "user", "u", "remoteendpoint", "localaddress", "device",
          "devicename", "customdevicename", "lastusername", "servername"}
HOP = {"connection", "keep-alive", "transfer-encoding", "upgrade", "te", "trailer",
       "proxy-authorization", "proxy-connection"}
KEEP_BODY = 2_000_000


class Secrets:
    """Secrets seen so far, in the forms in which they can come back."""

    def __init__(self):
        self.forms, self.lock = set(), threading.Lock()

    def add(self, value):
        value = str(value)
        if len(value) < 4:
            return
        with self.lock:
            self.forms |= {value, urllib.parse.quote(value, safe=""),
                           urllib.parse.quote_plus(value), json.dumps(value)[1:-1]}

    def hide(self, text):
        with self.lock:
            forms = sorted(self.forms, key=len, reverse=True)
        for form in forms:
            text = text.replace(form, "<secret>")
        return text


def named(name):
    name = name.lower()
    return "<secret>" if name in SECRET else "<person>" if name in PERSON else None


class Cleaner:
    def __init__(self):
        self.secrets, self.salt = Secrets(), os.urandom(16)

    def pair(self, name, value, person=False):
        mark = named(name) or ("<person>" if person and name.lower() == "name" else None)
        if name.lower() == "deviceid" and isinstance(value, str) and value:
            self.secrets.add(value)
            return "device-" + hashlib.sha256(self.salt + value.encode()).hexdigest()[:8]
        if mark and value not in (None, "", [], {}, True, False):
            if isinstance(value, (str, int)):
                self.secrets.add(value)
            return mark
        return None

    def query(self, query):
        out = []
        for name, value in urllib.parse.parse_qsl(query, keep_blank_values=True):
            out.append([name, self.pair(name, value) or value])
        return out

    def header(self, name, value):
        low = name.lower()
        if low in ("authorization", "x-emby-authorization"):
            scheme, _, rest = value.partition(" ")

            def one(m):
                raw = m[2].strip('"')
                if mark := self.pair(m[1], raw):
                    self.secrets.add(urllib.parse.unquote(raw))
                    return f"{m[1]}={mark}"
                return m[0]

            fields = re.sub(r'(\w+)=("[^"]*"|[^,]*)', one, rest)
            # A scheme with no fields, such as Bearer, is a secret as a whole.
            if "=" not in rest or scheme.lower() not in ("mediabrowser", "emby"):
                self.secrets.add(rest)
                fields = "<secret>"
            return f"{scheme} {fields}"
        if low in ("host", "x-forwarded-for", "x-real-ip", "referer", "origin", "location"):
            return "<address>"
        return self.pair(name, value) or value

    def tree(self, value, person=False):
        if isinstance(value, dict):
            person = person or "Policy" in value or "HasPassword" in value
            return {k: self.pair(k, v, person) or self.tree(v, k == "User")
                    for k, v in value.items()}
        if isinstance(value, list):
            return [self.tree(v) for v in value]
        if isinstance(value, str) and "?" in value:
            # Addresses inside an answer carry tokens in their query.
            for name, inner in urllib.parse.parse_qsl(value.partition("?")[2]):
                self.pair(name, inner)
        return value

    def body(self, data, kind, size):
        if not size:
            return None
        if "json" in (kind or "") and data is not None:
            try:
                return {"size": size, "json": self.tree(json.loads(data))}
            except ValueError:
                pass
        return {"size": size, "kind": kind}


class Proxy(ThreadingHTTPServer):
    daemon_threads = True

    def __init__(self, listen, upstream, out):
        super().__init__(listen, Handler)
        self.upstream, self.out = upstream, out
        self.clean, self.lock = Cleaner(), threading.Lock()
        self.numbers, self.connections = itertools.count(1), itertools.count(1)
        self.start = time.monotonic()

    def record(self, entry):
        with self.lock:
            line = self.clean.secrets.hide(json.dumps(entry, ensure_ascii=False))
            self.out.write(line + "\n")
            self.out.flush()


class Handler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def setup(self):
        super().setup()
        self.number = next(self.server.connections)

    def log_message(self, *_):
        pass

    def handle_one_request(self):
        try:
            super().handle_one_request()
        except (ConnectionError, TimeoutError):
            self.close_connection = True

    def __getattr__(self, name):
        if name.startswith("do_"):
            return self.forward
        raise AttributeError(name)

    def forward(self):
        server, clean, began = self.server, self.server.clean, time.monotonic()
        length = int(self.headers.get("Content-Length") or 0)
        sent = self.rfile.read(length) if length else b""
        path, _, query = self.path.partition("?")
        entry = {
            "n": next(server.numbers), "at": round(began - server.start, 3),
            "connection": self.number, "method": self.command, "path": path,
            "query": clean.query(query),
            "headers": [[k, clean.header(k, v)] for k, v in self.headers.items()],
            "body": clean.body(sent, self.headers.get("Content-Type"), len(sent)),
        }
        if self.headers.get("Upgrade", "").lower() == "websocket":
            entry["status"] = "websocket"
            server.record(entry)
            return self.tunnel()
        host, port = server.upstream
        up = http.client.HTTPConnection(host, port, timeout=300)
        size, kept, digest, status = 0, bytearray(), hashlib.sha256(), None
        try:
            headers = {k: v for k, v in self.headers.items()
                       if k.lower() not in HOP | {"accept-encoding"}}
            up.request(self.command, self.path, sent or None, headers)
            answer = up.getresponse()
            status, kind = answer.status, answer.getheader("Content-Type")
            self.send_response_only(status, answer.reason)
            known = answer.getheader("Content-Length")
            for k, v in answer.getheaders():
                if k.lower() not in HOP:
                    self.send_header(k, v)
            empty = self.command == "HEAD" or status in (204, 304)
            chunked = known is None and not empty
            if chunked:
                self.send_header("Transfer-Encoding", "chunked")
            self.end_headers()
            entry["answer"] = [[k, clean.header(k, v)] for k, v in answer.getheaders()]
            while not empty and (part := answer.read1(262144)):
                size += len(part)
                digest.update(part)
                if len(kept) <= KEEP_BODY:
                    kept += part
                self.wfile.write(b"%x\r\n%s\r\n" % (len(part), part) if chunked else part)
            if chunked:
                self.wfile.write(b"0\r\n\r\n")
            whole = bytes(kept) if size <= KEEP_BODY else None
            entry["reply"] = clean.body(whole, kind, size)
        except (ConnectionError, TimeoutError) as e:
            # A player drops a range as soon as it seeks.
            entry["cut"] = type(e).__name__
            self.close_connection = True
        except (OSError, http.client.HTTPException) as e:
            entry["error"] = type(e).__name__
            self.close_connection = True
            if status is None:
                self.send_error(502)
        finally:
            up.close()
            entry.update(status=status, sent=size, sha256=digest.hexdigest()[:16],
                         ms=round((time.monotonic() - began) * 1000, 1))
            server.record(entry)

    do_GET = do_POST = do_PUT = do_DELETE = do_HEAD = do_OPTIONS = do_PATCH = forward

    def tunnel(self):
        self.close_connection = True
        with socket.create_connection(self.server.upstream) as up:
            head = f"{self.command} {self.path} HTTP/1.1\r\n"
            head += "".join(f"{k}: {v}\r\n" for k, v in self.headers.items())
            up.sendall(head.encode("latin-1") + b"\r\n")
            ends = {up: self.connection, self.connection: up}
            while True:
                for source in select.select(list(ends), [], [])[0]:
                    data = source.recv(65536)
                    if not data:
                        return
                    ends[source].sendall(data)


def address(text):
    host, _, port = text.rpartition(":")
    return host, int(port)


def main():
    p = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    p.add_argument("upstream")
    p.add_argument("--listen", default="127.0.0.1:8097", type=address)
    p.add_argument("--out", required=True)
    a = p.parse_args()
    url = urllib.parse.urlsplit(a.upstream)
    if url.scheme != "http" or url.path.strip("/"):
        p.error("the server must be an http address without a path")
    with open(a.out, "x", encoding="utf-8") as out:
        proxy = Proxy(a.listen, (url.hostname, url.port or 80), out)
        print("Recording on port", proxy.server_port, flush=True)
        try:
            proxy.serve_forever()
        except KeyboardInterrupt:
            pass


if __name__ == "__main__":
    main()
