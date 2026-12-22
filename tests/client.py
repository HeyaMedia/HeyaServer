"""Client helpers for the remaining Python-based checks."""
import json
import secrets
import subprocess as sp
from urllib import error, request


def account(server, name, library):
    secret = secrets.token_urlsafe(24)
    sp.run([server.binary, "user", "add", name, "--password-stdin"], input=secret+"\n",
           text=True, env=server.env, check=True, timeout=15)
    server.cli("user", "grant", name, library)
    return dict(username=name, password=secret)


class API:
    def __init__(self, base):
        self.base = base
        self.auth = {}

    def fetch(self, path, method="GET", body=None, code=200, **headers):
        if body is not None:
            headers["Content-Type"] = "application/json"
            body = json.dumps(body).encode()
        req = request.Request(self.base+path, method=method, data=body, headers={**self.auth, **headers})
        try:
            response = request.urlopen(req, timeout=10)
        except error.HTTPError as e:
            response = e
        with response as r:
            assert r.status == code, (path.split("?")[0], r.status, code)
            assert "no-store" in r.headers["Cache-Control"]
            data = r.read()
            if "application/json" in r.headers.get("Content-Type",""):
                return json.loads(data)
            return data, r.headers

    def login(self, credentials):
        token = self.fetch("/v1/sessions", "POST", credentials)["token"]
        self.auth = {"Authorization": "Bearer " + token}
