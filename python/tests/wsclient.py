"""Minimal WebSocket + HTTP client (standard library only) for V-max Server tests."""
import base64
import http.client
import json
import os
import socket
import struct


class Http:
    """Cookie-keeping HTTP client for one server."""

    def __init__(self, host, port):
        self.host, self.port, self.cookie = host, port, None

    def req(self, method, path, body=None, headers=None, raw=False):
        c = http.client.HTTPConnection(self.host, self.port, timeout=30)
        h = {"x-vmax": "1"}
        if body is not None:
            h["content-type"] = "application/json"
        if self.cookie:
            h["cookie"] = self.cookie
        h.update(headers or {})
        c.request(method, path, body=json.dumps(body) if body is not None else None, headers=h)
        r = c.getresponse()
        data = r.read()
        sc = r.getheader("set-cookie")
        if sc and sc.startswith("vmax_sid="):
            self.cookie = sc.split(";")[0]
        hdrs = {k.lower(): v for k, v in r.getheaders()}
        c.close()
        if raw:
            return r.status, hdrs, data
        try:
            return r.status, json.loads(data or b"{}")
        except ValueError:
            return r.status, {"_text": data.decode(errors="replace")}


class WS:
    def __init__(self, host, port, path="/ws", cookie=None, origin=None):
        self.s = socket.create_connection((host, port), timeout=30)
        key = base64.b64encode(os.urandom(16)).decode()
        lines = [f"GET {path} HTTP/1.1", f"Host: {host}:{port}", "Upgrade: websocket", "Connection: Upgrade",
                 f"Sec-WebSocket-Key: {key}", "Sec-WebSocket-Version: 13"]
        if cookie:
            lines.append(f"Cookie: {cookie}")
        if origin:
            lines.append(f"Origin: {origin}")
        self.s.sendall(("\r\n".join(lines) + "\r\n\r\n").encode())
        head = b""
        while b"\r\n\r\n" not in head:
            ch = self.s.recv(1)
            if not ch:
                break
            head += ch
        self.status = int(head.split(b" ")[1]) if head else 0
        self.buf = b""
        self.next_id = 1

    def send(self, obj):
        data = json.dumps(obj).encode()
        mask = os.urandom(4)
        n = len(data)
        hdr = bytes([0x81])
        if n < 126:
            hdr += bytes([0x80 | n])
        elif n < 65536:
            hdr += bytes([0x80 | 126]) + struct.pack(">H", n)
        else:
            hdr += bytes([0x80 | 127]) + struct.pack(">Q", n)
        self.s.sendall(hdr + mask + bytes(b ^ mask[i % 4] for i, b in enumerate(data)))

    def _read(self, n):
        while len(self.buf) < n:
            ch = self.s.recv(65536)
            if not ch:
                raise ConnectionError("closed")
            self.buf += ch
        out, self.buf = self.buf[:n], self.buf[n:]
        return out

    def recv(self, timeout=30):
        self.s.settimeout(timeout)
        while True:
            b0, b1 = self._read(2)
            n = b1 & 0x7F
            if n == 126:
                n = struct.unpack(">H", self._read(2))[0]
            elif n == 127:
                n = struct.unpack(">Q", self._read(8))[0]
            payload = self._read(n)
            op = b0 & 0x0F
            if op == 8:
                raise ConnectionError("closed by server")
            if op == 1:
                return json.loads(payload)

    def call(self, method, params=None, timeout=60, on_note=None):
        i = self.next_id
        self.next_id += 1
        self.send({"jsonrpc": "2.0", "id": i, "method": method, "params": params or {}})
        while True:
            m = self.recv(timeout)
            if m.get("id") == i:
                return m
            if on_note:
                on_note(m)

    def until(self, pred, timeout=60):
        """Read notifications until pred(msg) is true; returns (msg, all seen)."""
        seen = []
        while True:
            m = self.recv(timeout)
            seen.append(m)
            if pred(m):
                return m, seen

    def close(self):
        try:
            self.s.close()
        except OSError:
            pass
