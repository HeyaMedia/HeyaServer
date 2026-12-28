"""A small client for the live connection of an app."""

import base64
import json
import os
import socket
import struct
import urllib.parse

URL = os.environ["JELLYFIN_URL"]


class Live:
    """A small client for the connection, because Python has none."""

    def __init__(self, path):
        place = urllib.parse.urlparse(URL)
        self.line = socket.create_connection((place.hostname, place.port), 10)
        self.line.sendall((f"GET {path} HTTP/1.1\r\nHost: {place.netloc}\r\nConnection: Upgrade\r\n"
                           "Upgrade: websocket\r\nSec-WebSocket-Version: 13\r\nSec-WebSocket-Key: "
                           + base64.b64encode(os.urandom(16)).decode() + "\r\n\r\n").encode())
        head = b""
        while b"\r\n\r\n" not in head:
            head += self.line.recv(1) or b"\r\n\r\n"
        self.status = int(head.split()[1])

    def exactly(self, size):
        data = b""
        while len(data) < size:
            part = self.line.recv(size - len(data))
            if not part:
                raise ConnectionError
            data += part
        return data

    def read(self, seconds):
        """The next message, "closed", or None when nothing comes. The one about new titles, which comes
        at any time, is left out unless this check waits for it."""
        found = self.any(seconds)
        if isinstance(found, dict) and found["MessageType"] == "LibraryChanged" and not os.environ.get("HEYA_TEST_SLOW"):
            return self.read(seconds)
        return found

    def any(self, seconds):
        self.line.settimeout(seconds)
        try:
            kind, size = self.exactly(2)
            if size == 126:
                size = struct.unpack(">H", self.exactly(2))[0]
            elif size == 127:
                size = struct.unpack(">Q", self.exactly(8))[0]
            data = self.exactly(size)
        except TimeoutError:
            return None
        except ConnectionError:
            return "closed"
        return json.loads(data) if kind & 15 == 1 else "closed" if kind & 15 == 8 else self.any(seconds)

    def say(self, message):
        data = json.dumps(message).encode()
        self.line.sendall(bytes([129, 128 | len(data)]) + bytes(4) + data)
