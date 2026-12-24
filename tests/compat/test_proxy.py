"""The recording proxy passes everything on and writes no secret."""

import http.client
import io
import json
import threading
import time
import unittest
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

from proxy import Proxy

TOKEN, PASSWORD, NAME = "f00dfeed0123456789", 'p"ä ss/wörd', "Someone Real"
DEVICE = "0F-DEVICE-1"
FILM = bytes(range(256)) * 40


class Server(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, *_):
        pass

    def do_POST(self):
        self.server.seen = self.rfile.read(int(self.headers["Content-Length"]))
        self.answer({"AccessToken": TOKEN, "User": {"Name": "x"}, "Echo": PASSWORD})

    def do_GET(self):
        if self.path.startswith("/Videos"):
            self.send_response(206)
            self.send_header("Content-Length", "100")
            self.send_header("Content-Range", f"bytes 5-104/{len(FILM)}")
            self.end_headers()
            self.wfile.write(FILM[5:105])
        elif self.path.startswith("/broken"):
            self.answer(None, f"not json {TOKEN}".encode())
        elif self.path.startswith("/Users/Public"):
            self.answer([{"Name": "Another Person", "HasPassword": True}])
        elif self.path.startswith("/chunks"):
            self.send_response(200)
            self.send_header("Transfer-Encoding", "chunked")
            self.end_headers()
            self.wfile.write(b"3\r\nabc\r\n2\r\nde\r\n0\r\n\r\n")
        else:
            self.answer({"TranscodingUrl": f"/videos/1/master.m3u8?ApiKey={TOKEN}&a=1",
                         "List": [{"Token": "other-secret"}]})

    def answer(self, value, raw=None):
        raw = raw or json.dumps(value).encode()
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(raw)))
        self.end_headers()
        self.wfile.write(raw)


class Recording(unittest.TestCase):
    def setUp(self):
        self.up = ThreadingHTTPServer(("127.0.0.1", 0), Server)
        self.out = io.StringIO()
        self.proxy = Proxy(("127.0.0.1", 0), self.up.server_address, self.out)
        for s in (self.up, self.proxy):
            threading.Thread(target=s.serve_forever, daemon=True).start()
            self.addCleanup(s.server_close)
            self.addCleanup(s.shutdown)
        self.client = http.client.HTTPConnection(*self.proxy.server_address)
        self.addCleanup(self.client.close)

    def ask(self, method, path, body=None, headers=None):
        self.client.request(method, path, body, headers or {})
        answer = self.client.getresponse()
        return answer, answer.read()

    def lines(self, count):
        # The proxy writes a line after its client has the answer.
        until = time.monotonic() + 5
        while self.out.getvalue().count("\n") < count and time.monotonic() < until:
            time.sleep(0.01)
        self.assertEqual(self.out.getvalue().count("\n"), count)
        return [json.loads(line) for line in self.out.getvalue().splitlines()]

    def test_no_secret_is_written(self):
        # Before the proxy knows any secret from another place.
        self.ask("GET", f"/x?api_key={TOKEN}")
        sent = json.dumps({"Username": NAME, "Pw": PASSWORD}).encode()
        _, body = self.ask("POST", "/Users/AuthenticateByName", sent, {
            "Content-Type": "application/json",
            "Authorization": f'MediaBrowser Client="Infuse", Device="Phone of X", DeviceId="{DEVICE}", Token="{TOKEN}", Version="8"'})
        self.assertEqual(json.loads(body)["AccessToken"], TOKEN)
        self.assertEqual(self.up.seen, sent)
        self.ask("GET", "/y", headers={"X-Emby-Token": TOKEN})
        self.ask("GET", "/z", headers={"Authorization": f"Bearer {TOKEN}"})
        self.ask("GET", f"/broken/{TOKEN}")
        self.ask("GET", "/Users/Public")
        self.lines(6)
        text = self.out.getvalue()
        for secret in (DEVICE, "Phone of", "Another Person", TOKEN, PASSWORD, json.dumps(PASSWORD)[1:-1], NAME, "other-secret"):
            self.assertNotIn(secret, text)
        self.assertIn('Client=\\"Infuse\\"', text)
        self.assertEqual(text.count("DeviceId=device-"), 1)

    def test_ranges_and_chunks_pass_unchanged(self):
        answer, body = self.ask("GET", "/Videos/1/stream", headers={"Range": "bytes=5-104"})
        self.assertEqual((answer.status, body), (206, FILM[5:105]))
        self.assertEqual(self.ask("GET", "/chunks")[1], b"abcde")
        first, second = self.lines(2)
        self.assertIn(["Range", "bytes=5-104"], first["headers"])
        self.assertEqual((first["status"], first["sent"], second["sent"]), (206, 100, 5))
        self.assertEqual(first["connection"], second["connection"])


if __name__ == "__main__":
    unittest.main()
