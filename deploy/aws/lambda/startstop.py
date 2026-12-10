"""V-max start page (AWS Lambda function URL).

GET  ?key=…               status page with Start / Stop buttons
POST key=…&action=start   start the server, then show progress until V-max answers
POST key=…&action=stop    stop it

The key is a long random secret from `terraform output start_page`. Everything else is refused.
"""
import base64
import hmac
import html
import json
import os
import urllib.parse
import urllib.request

import boto3

EC2 = boto3.client("ec2")
ID = os.environ["INSTANCE_ID"]
KEY = os.environ["START_KEY"]
VMAX = os.environ["VMAX_URL"]

STYLE = """body{font-family:system-ui,-apple-system,Segoe UI,sans-serif;background:#f6f6f8;color:#1d1d22;display:flex;min-height:100vh;
align-items:center;justify-content:center;margin:0}main{background:#fff;border:1px solid #dcdce3;border-radius:12px;padding:28px;max-width:420px;width:100%}
h1{font-size:20px;margin:0 0 6px}p{color:#6b6b76}button{background:#6d5ae6;color:#fff;border:0;border-radius:6px;padding:9px 16px;font:inherit;cursor:pointer}
button.ghost{background:#fff;color:#1d1d22;border:1px solid #dcdce3}a{color:#6d5ae6}.s{font-weight:600;color:#1d1d22}
@media(prefers-color-scheme:dark){body{background:#17171c;color:#e8e8ee}main{background:#1f1f26;border-color:#34343e}.s{color:#e8e8ee}button.ghost{background:#1f1f26;color:#e8e8ee;border-color:#34343e}}"""


def page(body, refresh=False, code=200):
    meta = '<meta http-equiv="refresh" content="6">' if refresh else ""
    doc = (f'<!DOCTYPE html><html lang="en"><head><meta charset="utf-8"><meta name="viewport" content="width=device-width,initial-scale=1">'
           f'{meta}<meta name="referrer" content="no-referrer"><title>V-max server</title><style>{STYLE}</style></head><body><main>{body}</main></body></html>')
    return {"statusCode": code, "headers": {"content-type": "text/html; charset=utf-8", "cache-control": "no-store",
            "x-frame-options": "DENY", "content-security-policy": "default-src 'none'; style-src 'unsafe-inline'; form-action 'self'"},
            "body": doc}


def state():
    r = EC2.describe_instances(InstanceIds=[ID])
    return r["Reservations"][0]["Instances"][0]["State"]["Name"]


def vmax_ready():
    try:
        with urllib.request.urlopen(VMAX + "/healthz", timeout=4) as r:
            return r.status == 200 and b'"ok":true' in r.read()
    except Exception:
        return False


def handler(event, _ctx):
    method = event.get("requestContext", {}).get("http", {}).get("method", "GET")
    params = dict(event.get("queryStringParameters") or {})
    if method == "POST":
        raw = event.get("body") or ""
        if event.get("isBase64Encoded"):
            raw = base64.b64decode(raw).decode()
        params.update(dict(urllib.parse.parse_qsl(raw)))
    key = params.get("key", "")
    if not hmac.compare_digest(key.encode(), KEY.encode()):
        return page("<h1>Not found</h1>", code=404)
    k = html.escape(key, quote=True)
    if method == "POST":
        action = params.get("action")
        if action == "start":
            EC2.start_instances(InstanceIds=[ID])
        elif action == "stop":
            EC2.stop_instances(InstanceIds=[ID])
        # Back to the status page (POST → GET, so a reload doesn't repeat the action).
        return {"statusCode": 303, "headers": {"location": "?key=" + urllib.parse.quote(key), "cache-control": "no-store"}, "body": ""}
    s = state()
    ready = s == "running" and vmax_ready()
    start = f'<form method="post"><input type="hidden" name="key" value="{k}"><input type="hidden" name="action" value="start"><button>Start the server</button></form>'
    stop = f'<form method="post"><input type="hidden" name="key" value="{k}"><input type="hidden" name="action" value="stop"><button class="ghost">Stop the server</button></form>'
    if ready:
        body = f'<h1>V-max is running</h1><p>Open <a href="{html.escape(VMAX)}">{html.escape(VMAX)}</a> and share it with your team.</p>{stop}'
        return page(body)
    if s == "running":
        return page("<h1>Starting…</h1><p>The machine is up; V-max is getting ready. This page refreshes by itself.</p>", refresh=True)
    if s == "pending":
        return page("<h1>Starting…</h1><p>The machine is booting (about 1–2 minutes). This page refreshes by itself.</p>", refresh=True)
    if s in ("stopping", "shutting-down"):
        return page("<h1>Stopping…</h1><p>The server is shutting down. This page refreshes by itself.</p>", refresh=True)
    return page(f'<h1>V-max is stopped</h1><p>You pay only for its disk while it is stopped. State: <span class="s">{html.escape(s)}</span></p>{start}')
