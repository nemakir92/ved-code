"""End-to-end tests of V-max Server's cloud features (v0.12): single sign-on, terminal login
(`vmax login --server`), Git through the server, the internet allowlist and stopping the machine.
A fake OpenID provider (fake_oidc.py, needs `cryptography`) and a fake model API stand in.
"""
import base64
import http.client
import json
import os
import re
import shutil
import socket
import subprocess
import sys
import tempfile
import time
import unittest
import urllib.parse

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)
from wsclient import Http, WS  # noqa: E402
from test_server import BIN, SANDBOX, free_port  # noqa: E402

try:
    import cryptography  # noqa: F401
    HAVE_CRYPTO = True
except ImportError:
    HAVE_CRYPTO = False

ORG_KEY = "sk-ant-org-key-cloud-0000"
PASSWORD = "a long enough password"
GIT_TOKEN = "glpat-good-token-123"


def raw(port, method, path, headers=None, body=None):
    c = http.client.HTTPConnection("127.0.0.1", port, timeout=30)
    c.request(method, path, body=body, headers=headers or {})
    r = c.getresponse()
    data = r.read()
    hdrs = r.getheaders()
    c.close()
    return r.status, hdrs, data


def cookies(hdrs):
    return {v.split("=", 1)[0]: v.split(";")[0].split("=", 1)[1] for k, v in hdrs if k.lower() == "set-cookie"}


@unittest.skipUnless(HAVE_CRYPTO, "needs the cryptography package")
class Cloud(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.tmp = tempfile.mkdtemp()
        cls.data = os.path.join(cls.tmp, "data")
        cls.procs = []
        cls.fake_log = os.path.join(cls.tmp, "fake.log")
        fport, cls.oport = free_port(), free_port()
        for args in ([os.path.join(HERE, "fake_provider.py"), str(fport), cls.fake_log], [os.path.join(HERE, "fake_oidc.py"), str(cls.oport)]):
            p = subprocess.Popen([sys.executable, *args], stdout=subprocess.PIPE, text=True)
            p.stdout.readline()
            cls.procs.append(p)
        try:
            cls._start(fport)
        except Exception:
            cls.tearDownClass()
            raise

    @classmethod
    def _start(cls, fport):
        cls.port = free_port()
        cls.stopped = os.path.join(cls.tmp, "machine-stopped")
        out = subprocess.run([BIN, "server", "--data", cls.data, "init", "--admin", "boss", "--listen", f"127.0.0.1:{cls.port}"],
                             capture_output=True, text=True, timeout=30).stdout
        cls.admin_link = out.split("/invite/")[1].split()[0]
        p = os.path.join(cls.data, "server.json")
        with open(p) as f:
            cfg = json.load(f)
        cfg["providers"]["anthropic"]["base_url"] = f"http://127.0.0.1:{fport}"
        cfg["providers"]["anthropic"]["api_key_env"] = "VMAX_TEST_NO_SUCH_VAR"
        cfg["sandbox"]["driver"] = "bwrap" if SANDBOX else "none"
        cfg["sso"] = {"issuer": f"http://127.0.0.1:{cls.oport}", "client_id": "vmax-test", "allowed_domains": ["acme.com"],
                      "admins": ["lead@acme.com"], "require_hd": True, "password_login": "admins"}
        cfg["git_hosts"] = [{"host": "git.acme.test", "kind": "gitlab", "url": f"http://127.0.0.1:{cls.oport}"}]
        cls.eport = free_port()
        cfg["egress_port"] = cls.eport
        cfg["idle_stop"] = {"after_minutes": 30, "min_uptime_minutes": 0, "command": ["touch", cls.stopped]}
        with open(p, "w") as f:
            json.dump(cfg, f)
        subprocess.run([BIN, "server", "--data", cls.data, "set-key", "anthropic"], input=ORG_KEY + "\n", capture_output=True, text=True, timeout=30, check=True)
        env = {**os.environ, "VMAX_SSO_CLIENT_SECRET": "s3cret-value"}
        args = [BIN, "server", "--data", cls.data, "start"] + ([] if SANDBOX else ["--allow-no-sandbox"])
        if os.geteuid() == 0:
            args.append("--allow-root")
        cls.log = open(os.path.join(cls.tmp, "server.log"), "w")
        cls.srv = subprocess.Popen(args, stdout=cls.log, stderr=subprocess.STDOUT, env=env)
        for _ in range(100):
            try:
                socket.create_connection(("127.0.0.1", cls.port), timeout=0.2).close()
                break
            except OSError:
                time.sleep(0.1)
        cls.boss = Http("127.0.0.1", cls.port)
        st, r = cls.boss.req("POST", "/api/invite", {"token": cls.admin_link, "password": PASSWORD})
        assert st == 200, r

    @classmethod
    def tearDownClass(cls):
        if getattr(cls, "srv", None):
            cls.srv.terminate()
            try:
                cls.srv.wait(timeout=15)
            except subprocess.TimeoutExpired:
                cls.srv.kill()
            cls.log.close()
        for p in cls.procs:
            p.kill()
        shutil.rmtree(cls.tmp, ignore_errors=True)

    # ── helpers ──
    def next_identity(self, **kw):
        ident = {"email": "ana@acme.com", "hd": "acme.com", "sub": "sub-ana", "email_verified": True, **kw}
        raw(self.oport, "POST", "/_next", {"content-type": "application/json"}, json.dumps(ident))

    def sso(self, next_path="/app", drop_state_cookie=False):
        """Run a whole sign-in as a browser would. Returns (status, body, Http with the session)."""
        st, h, _ = raw(self.port, "GET", "/auth/sso?next=" + urllib.parse.quote(next_path))
        self.assertEqual(st, 303)
        loc = dict(h)["location"] if "location" in dict(h) else dict((k.lower(), v) for k, v in h)["location"]
        state_cookie = cookies(h)["vmax_sso"]
        u = urllib.parse.urlparse(loc)
        st, h2, _ = raw(self.oport, "GET", u.path + "?" + u.query)
        cb = dict((k.lower(), v) for k, v in h2)["location"]
        cu = urllib.parse.urlparse(cb)
        hdr = {} if drop_state_cookie else {"cookie": f"vmax_sso={state_cookie}"}
        st, h3, body = raw(self.port, "GET", cu.path + "?" + cu.query, hdr)
        c = Http("127.0.0.1", self.port)
        sid = cookies(h3).get("vmax_sid")
        if sid:
            c.cookie = "vmax_sid=" + sid
        return st, body.decode(), c

    def turn(self, w, sid, text):
        w.call("session/send", {"sessionId": sid, "text": text})
        last, seen = None, []
        while True:
            m = w.recv(90)
            seen.append(m)
            if m.get("method") == "approval/request":
                w.call("approval/respond", {"requestId": m["params"]["requestId"], "decision": "once"})
            if m.get("method") == "session/event":
                e = m["params"]["event"]
                if e["type"] == "assistant_text":
                    last = e["text"]
                if e["type"] == "agent_status" and e.get("agent") == "main" and e.get("status") == "idle":
                    return last or "", seen

    # ── tests ──
    def test_sso_signs_in_company_accounts_only(self):
        self.next_identity()
        st, body, c = self.sso("/cli?code=X")
        self.assertEqual(st, 200, body)
        self.assertIn('url=/cli?code=X', body)
        _, me = c.req("GET", "/api/me")
        self.assertEqual((me["user"]["username"], me["user"]["role"], me["has_password"]), ("ana@acme.com", "member", False))
        # Admins named in the config become admins.
        self.next_identity(email="lead@acme.com", sub="sub-lead")
        _, _, lead = self.sso()
        self.assertEqual(lead.req("GET", "/api/me")[1]["user"]["role"], "admin")
        # Refused: other domains, personal accounts, unverified email, a different person
        # with the same address, and a callback without the browser's state cookie.
        for kw, why in [({"email": "eve@evil.com"}, "not in an allowed domain"),
                        ({"hd": ""}, "company Google Workspace account"),
                        ({"email_verified": False}, "verified email"),
                        ({"sub": "someone-else"}, "different account")]:
            self.next_identity(**kw)
            st, body, c = self.sso()
            self.assertEqual(st, 403, kw)
            self.assertIn(why, body)
            self.assertIsNone(c.cookie)
        self.next_identity()
        st, body, _ = self.sso(drop_state_cookie=True)
        self.assertEqual(st, 403)
        # Members can't use passwords any more; the break-glass admin can.
        self.assertEqual(Http("127.0.0.1", self.port).req("POST", "/api/login", {"username": "boss", "password": PASSWORD})[0], 200)
        _, m = Http("127.0.0.1", self.port).req("GET", "/api/auth/methods")
        self.assertEqual((m["sso"]["label"], m["password_admins_only"]), ("Sign in with Google", True))

    def test_terminal_login_uses_the_gateway(self):
        self.next_identity(email="tim@acme.com", sub="sub-tim")
        _, _, tim = self.sso()
        home = os.path.join(self.tmp, "tim-home")
        env = {**os.environ, "VMAX_HOME": home, "VMAX_NO_KEYCHAIN": "1", "BROWSER": "true", "PATH": "/usr/bin:/bin"}
        p = subprocess.Popen([BIN, "login", "--server", f"http://127.0.0.1:{self.port}"], env=env, stderr=subprocess.PIPE, text=True)
        code = None
        for line in p.stderr:
            m = re.search(r"code=([A-Z0-9]{4}-[A-Z0-9]{4})", line)
            if m:
                code = m.group(1)
                break
        self.assertTrue(code)
        st, info = tim.req("GET", "/api/cli/info?code=" + code)
        self.assertEqual(st, 200, info)
        # Someone else can't use a code they didn't start.
        self.assertEqual(Http("127.0.0.1", self.port).req("POST", "/api/cli/approve", {"code": code, "allow": True})[0], 401)
        self.assertEqual(tim.req("POST", "/api/cli/approve", {"code": code, "allow": True})[0], 200)
        p.stderr.read()
        p.stderr.close()
        self.assertEqual(p.wait(timeout=30), 0)
        with open(os.path.join(home, "settings.json")) as f:
            s = json.load(f)
        self.assertEqual(s["providers"]["anthropic"]["credential"], "vmax-server")
        # The terminal's model calls go through the server, with the organisation's key.
        r = subprocess.run([BIN, "-p", "hello", "--model", "anthropic/claude-sonnet-5-5"], env=env, capture_output=True, text=True, timeout=120, cwd=self.tmp)
        self.assertIn("Hello from the fake model", r.stdout, r.stderr)
        with open(self.fake_log) as f:
            self.assertEqual(json.loads(f.readlines()[-1])["key"], ORG_KEY)
        self.assertGreater(tim.req("GET", "/api/me")[1]["budget"]["spent_usd"], 0)
        # /usage: the server answers with the terminal's own token, not a browser session.
        with open(os.path.join(home, "credentials.json")) as f:
            token = json.load(f)["vmax-server"]
        anon = Http("127.0.0.1", self.port)
        st, u = anon.req("GET", "/api/usage", headers={"x-api-key": token})
        self.assertEqual(st, 200, u)
        self.assertEqual(u["user"], "tim@acme.com")
        self.assertGreater(u["budget"]["spent_usd"], 0)
        self.assertGreater(sum(d["calls"] for d in u["days"]), 0)
        self.assertEqual(anon.req("GET", "/api/usage")[0], 401)
        self.assertEqual(anon.req("GET", "/api/usage", headers={"x-api-key": "vcli-nope"})[0], 401)
        # /usage team: administrators only, by token
        st, err = anon.req("GET", "/api/usage/team", headers={"x-api-key": token})
        self.assertEqual(st, 403, err)
        uid = tim.req("GET", "/api/me")[1]["user"]["id"]
        self.assertEqual(self.boss.req("PATCH", f"/api/admin/users/{uid}", {"role": "admin"})[0], 200)
        st, team = anon.req("GET", "/api/usage/team", headers={"x-api-key": token})
        self.assertEqual(st, 200, team)
        mine = [x for x in team["users"] if x["username"] == "tim@acme.com"][0]
        self.assertGreater(mine["month"]["cost_usd"], 0)
        self.assertTrue(any(m["model"].startswith("anthropic/") for m in team["models"]))
        from test_e2e import E2E
        rpc = E2E.Rpc(env, self.tmp)
        try:
            s = rpc.call("session/create", {"cwd": self.tmp, "model": "anthropic/claude-sonnet-5-5"})
            rpc.call("session/send", {"sessionId": s["sessionId"], "text": "/usage"})
            out, _ = rpc.until(lambda m: m.get("method") == "session/output" and "Usage" in m["params"]["text"])
            self.assertIn("Team server (tim@acme.com)", out["params"]["text"])
            rpc.call("session/send", {"sessionId": s["sessionId"], "text": "/usage team"})
            out, _ = rpc.until(lambda m: m.get("method") == "session/output" and "Team usage" in m["params"]["text"])
            self.assertIn("tim@acme.com", out["params"]["text"])
        finally:
            rpc.close()
        self.assertEqual(len(tim.req("GET", "/api/me/terminals")[1]["terminals"]), 1)
        # Signing out revokes the token and puts the settings back.
        subprocess.run([BIN, "logout", "--server"], env=env, capture_output=True, text=True, timeout=30, check=True)
        self.assertEqual(tim.req("GET", "/api/me/terminals")[1]["terminals"], [])
        with open(os.path.join(home, "settings.json")) as f:
            self.assertNotIn("server", json.load(f))

    def test_git_goes_through_the_server_with_the_persons_token(self):
        self.next_identity(email="gil@acme.com", sub="sub-gil")
        _, _, gil = self.sso()
        st, r = gil.req("PUT", "/api/me/git/git.acme.test", {"token": "glpat-wrong-token-000"})
        self.assertEqual(st, 400)
        st, r = gil.req("PUT", "/api/me/git/git.acme.test", {"token": GIT_TOKEN})
        self.assertEqual((st, r["hint"]), (200, "@ana-gl …-123"))
        w = WS("127.0.0.1", self.port, cookie=gil.cookie)
        w.recv()
        sid = w.call("session/create", {})["result"]["sessionId"]
        out, _ = self.turn(w, sid, "run: git ls-remote https://git.acme.test/acme/app.git 2>&1 | head -3; "
                                   "grep -c glpat /opt/vmax/gitconfig ~/.gitconfig 2>/dev/null; env | grep -ci glpat; git config user.email")
        self.assertIn("gil@acme.com", out)
        self.assertNotIn(GIT_TOKEN, out)
        _, _, seen = raw(self.oport, "GET", "/_seen")
        want = "Basic " + base64.b64encode(f"oauth2:{GIT_TOKEN}".encode()).decode()
        self.assertTrue(any(s["path"].endswith("/info/refs") and s["auth"] == want for s in json.loads(seen)))
        w.close()
        # Without a sandbox token the Git proxy refuses.
        st, _, _ = raw(self.port, "GET", "/git/git.acme.test/acme/app.git/info/refs?service=git-upload-pack")
        self.assertEqual(st, 401)

    def test_internet_allowlist(self):
        self.next_identity(email="ian@acme.com", sub="sub-ian")
        _, _, ian = self.sso()
        w = WS("127.0.0.1", self.port, cookie=ian.cookie)
        w.recv()
        sid = w.call("session/create", {})["result"]["sessionId"]
        out, _ = self.turn(w, sid, "run: curl -sS -m 10 https://blocked.example.org 2>&1 | head -2; echo; "
                                   "curl -sS -m 10 https://localhost.example.com 2>&1 | head -1; env | grep -c '^HTTPS_PROXY='")
        self.assertIn("403", out)
        w.close()
        _, lg = self.boss.req("GET", "/api/admin/log")
        self.assertTrue(any(e["action"] == "internet-blocked" and e["target"].startswith("blocked.example.org") for e in lg["log"]))
        # The proxy itself only serves sessions.
        s = socket.create_connection(("127.0.0.1", self.eport), timeout=10)
        s.sendall(b"CONNECT github.com:443 HTTP/1.1\r\nHost: github.com\r\n\r\n")
        self.assertIn(b"407", s.recv(200))
        s.close()
        # Admins edit the list; bad entries are refused.
        st, _ = self.boss.req("PUT", "/api/admin/settings", {"egress_allow": ["github.com", "bad host"]})
        self.assertEqual(st, 400)

    def test_disable_and_relink_from_the_command_line(self):
        self.next_identity(email="dee@acme.com", sub="sub-dee")
        _, _, dee = self.sso()
        self.assertEqual(dee.req("GET", "/api/me")[0], 200)
        vmax = lambda *a: subprocess.run([BIN, "server", "--data", self.data, *a], capture_output=True, text=True, timeout=30)
        # A new sign-in provider gives a new identity: refused until the binding is reset.
        self.next_identity(email="dee@acme.com", sub="sub-dee-new-provider")
        self.assertEqual(self.sso()[0], 403)
        self.assertEqual(vmax("reset-sso", "dee@acme.com").returncode, 0)
        st, _, dee2 = self.sso()
        self.assertEqual((st, dee2.req("GET", "/api/me")[0]), (200, 200))
        # Disabling signs out every browser at once.
        self.assertEqual(vmax("disable-user", "dee@acme.com").returncode, 0)
        self.assertEqual(dee2.req("GET", "/api/me")[0], 401)
        self.assertNotEqual(vmax("disable-user", "nobody@acme.com").returncode, 0)

    def test_z_admin_can_stop_the_machine(self):
        st, _ = self.boss.req("POST", "/api/admin/stop-server")
        self.assertEqual(st, 200)
        for _ in range(40):
            if os.path.exists(self.stopped):
                break
            time.sleep(0.5)
        self.assertTrue(os.path.exists(self.stopped))


if __name__ == "__main__":
    unittest.main()
