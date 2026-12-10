"""A tiny OpenID Connect provider for V-max Server tests (needs the `cryptography` package).

It signs ID tokens with a fresh RSA key and checks PKCE and client authentication. The next
sign-in's identity is set with POST /_next {"email", "hd", "sub", "email_verified", "nonce_override"}.
It also answers a fake Git host (/api/v4/user, info/refs) and records Authorization headers.
"""
import base64
import hashlib
import json
import sys
import time
import urllib.parse
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

from cryptography.hazmat.primitives import hashes, serialization
from cryptography.hazmat.primitives.asymmetric import padding, rsa

PORT = int(sys.argv[1])
ISSUER = f"http://127.0.0.1:{PORT}"
CLIENT_ID, CLIENT_SECRET = "vmax-test", "s3cret-value"
KEY = rsa.generate_private_key(public_exponent=65537, key_size=2048)
NEXT = {"email": "ana@acme.com", "hd": "acme.com", "sub": "sub-ana", "email_verified": True}
CODES = {}
SEEN = []


def b64u(b):
    return base64.urlsafe_b64encode(b).rstrip(b"=").decode()


def jwt(claims):
    head = b64u(json.dumps({"alg": "RS256", "kid": "k1", "typ": "JWT"}).encode())
    body = b64u(json.dumps(claims).encode())
    sig = KEY.sign(f"{head}.{body}".encode(), padding.PKCS1v15(), hashes.SHA256())
    return f"{head}.{body}.{b64u(sig)}"


def jwks():
    n = KEY.public_key().public_numbers()
    to = lambda i: b64u(i.to_bytes((i.bit_length() + 7) // 8, "big"))
    return {"keys": [{"kty": "RSA", "kid": "k1", "use": "sig", "alg": "RS256", "n": to(n.n), "e": to(n.e)}]}


class H(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, *a):
        pass

    def send(self, code, body, ctype="application/json", headers=None):
        data = body if isinstance(body, bytes) else json.dumps(body).encode()
        self.send_response(code)
        self.send_header("content-type", ctype)
        self.send_header("content-length", str(len(data)))
        for k, v in (headers or {}).items():
            self.send_header(k, v)
        self.end_headers()
        self.wfile.write(data)

    def do_GET(self):
        u = urllib.parse.urlparse(self.path)
        q = dict(urllib.parse.parse_qsl(u.query))
        SEEN.append({"path": u.path, "auth": self.headers.get("authorization"), "token": self.headers.get("private-token")})
        if u.path == "/.well-known/openid-configuration":
            return self.send(200, {"issuer": ISSUER, "authorization_endpoint": ISSUER + "/authorize",
                                   "token_endpoint": ISSUER + "/token", "jwks_uri": ISSUER + "/jwks"})
        if u.path == "/jwks":
            return self.send(200, jwks())
        if u.path == "/authorize":
            assert q["client_id"] == CLIENT_ID and q["code_challenge_method"] == "S256"
            code = b64u(hashlib.sha256(str(time.time()).encode()).digest())[:20]
            CODES[code] = {"challenge": q["code_challenge"], "nonce": q["nonce"], "redirect": q["redirect_uri"], **NEXT}
            loc = q["redirect_uri"] + "?" + urllib.parse.urlencode({"code": code, "state": q["state"]})
            return self.send(302, b"", "text/plain", {"location": loc})
        if u.path == "/_seen":
            return self.send(200, SEEN)
        # Fake Git host
        if u.path == "/api/v4/user":
            ok = self.headers.get("private-token") == "glpat-good-token-123"
            return self.send(200 if ok else 401, {"username": "ana-gl"} if ok else {"message": "401"})
        if u.path.endswith("/info/refs"):
            if self.headers.get("authorization") != "Basic " + base64.b64encode(b"oauth2:glpat-good-token-123").decode():
                return self.send(401, b"auth", "text/plain", {"www-authenticate": 'Basic realm="x"'})
            svc = q.get("service", "")
            body = f"# service={svc}\n".encode()
            return self.send(200, body, f"application/x-{svc}-advertisement")
        return self.send(404, {"error": "not found"})

    def do_POST(self):
        n = int(self.headers.get("content-length") or 0)
        raw = self.rfile.read(n)
        u = urllib.parse.urlparse(self.path)
        SEEN.append({"path": u.path, "auth": self.headers.get("authorization")})
        if u.path == "/_next":
            NEXT.clear()
            NEXT.update(json.loads(raw))
            return self.send(200, {"ok": True})
        if u.path == "/token":
            if self.headers.get("authorization") != "Basic " + base64.b64encode(f"{CLIENT_ID}:{CLIENT_SECRET}".encode()).decode():
                return self.send(401, {"error": "invalid_client"})
            f = dict(urllib.parse.parse_qsl(raw.decode()))
            c = CODES.pop(f.get("code"), None)
            if not c or b64u(hashlib.sha256(f["code_verifier"].encode()).digest()) != c["challenge"] or f["redirect_uri"] != c["redirect"]:
                return self.send(400, {"error": "invalid_grant"})
            now = int(time.time())
            claims = {"iss": ISSUER, "aud": CLIENT_ID, "sub": c["sub"], "iat": now, "exp": now + 300,
                      "nonce": c.get("nonce_override", c["nonce"]), "email": c["email"], "email_verified": c["email_verified"],
                      "name": "Ana Test"}
            if c.get("hd"):
                claims["custom:hd"] = c["hd"]
            return self.send(200, {"id_token": jwt(claims), "access_token": "x", "token_type": "Bearer"})
        if u.path.endswith("/git-receive-pack") or u.path.endswith("/git-upload-pack"):
            return self.send(200, b"ok", "application/x-git-result")
        return self.send(404, {"error": "not found"})


if __name__ == "__main__":
    srv = ThreadingHTTPServer(("127.0.0.1", PORT), H)
    print("ready", flush=True)
    srv.serve_forever()
