"""A tiny stand-in for the Anthropic Messages API, for V-max Server tests.

Streams (or returns) a reply and appends each request's API key and model to LOG, so tests can
check which key the gateway sent. Behaviour depends on the last user message:
* contains "make a file" -> asks to run the Write tool (needs approval), then says "file written"
* contains "run: CMD" -> asks to run CMD with the Bash tool, then echoes the tool output back
* otherwise -> replies "Hello from the fake model"
"""
import json
import sys
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

LOG = sys.argv[2] if len(sys.argv) > 2 else None


def events(blocks, stop):
    yield "message_start", {"type": "message_start", "message": {"id": "msg_1", "type": "message", "role": "assistant", "content": [], "model": "fake", "stop_reason": None,
                                                                 "usage": {"input_tokens": 1000, "cache_read_input_tokens": 0, "output_tokens": 1}}}
    for i, b in enumerate(blocks):
        if b["type"] == "text":
            yield "content_block_start", {"type": "content_block_start", "index": i, "content_block": {"type": "text", "text": ""}}
            yield "content_block_delta", {"type": "content_block_delta", "index": i, "delta": {"type": "text_delta", "text": b["text"]}}
        else:
            yield "content_block_start", {"type": "content_block_start", "index": i, "content_block": {"type": "tool_use", "id": b["id"], "name": b["name"], "input": {}}}
            yield "content_block_delta", {"type": "content_block_delta", "index": i, "delta": {"type": "input_json_delta", "partial_json": json.dumps(b["input"])}}
        yield "content_block_stop", {"type": "content_block_stop", "index": i}
    yield "message_delta", {"type": "message_delta", "delta": {"stop_reason": stop}, "usage": {"output_tokens": 500}}
    yield "message_stop", {"type": "message_stop"}


class H(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, *a):
        pass

    def do_POST(self):
        n = int(self.headers.get("content-length") or 0)
        req = json.loads(self.rfile.read(n) or b"{}")
        if LOG:
            with open(LOG, "a") as f:
                f.write(json.dumps({"path": self.path, "key": self.headers.get("x-api-key"), "model": req.get("model")}) + "\n")
        msgs = req.get("messages", [])
        last = msgs[-1] if msgs else {}
        content = last.get("content")
        texts = [content] if isinstance(content, str) else [c.get("text", "") for c in (content or []) if c.get("type") == "text"]
        is_result = isinstance(content, list) and any(c.get("type") == "tool_result" for c in content)
        run = next((t.split("run: ", 1)[1] for t in texts if "run: " in t), None)
        if is_result:
            out = next((c.get("content") for c in content if c.get("type") == "tool_result"), "")
            if isinstance(out, list):
                out = "".join(x.get("text", "") for x in out)
            blocks, stop = [{"type": "text", "text": "file written" if "Write" in json.dumps(msgs[-2]) else "OUTPUT<<" + str(out) + ">>"}], "end_turn"
        elif run:
            blocks, stop = [{"type": "tool_use", "id": "toolu_2", "name": "Bash", "input": {"command": run}}], "tool_use"
        elif any("make a file" in t for t in texts):
            blocks, stop = [{"type": "tool_use", "id": "toolu_1", "name": "Write", "input": {"file_path": "hello.txt", "content": "hi\n"}}], "tool_use"
        else:
            blocks, stop = [{"type": "text", "text": "Hello from the fake model"}], "end_turn"
        if req.get("stream"):
            self.send_response(200)
            self.send_header("content-type", "text/event-stream")
            self.send_header("transfer-encoding", "chunked")
            self.end_headers()
            for ev, data in events(blocks, stop):
                chunk = f"event: {ev}\ndata: {json.dumps(data)}\n\n".encode()
                self.wfile.write(b"%x\r\n%s\r\n" % (len(chunk), chunk))
            self.wfile.write(b"0\r\n\r\n")
        else:
            body = json.dumps({"id": "msg_1", "type": "message", "role": "assistant", "model": "fake", "stop_reason": stop,
                               "content": [b if b["type"] == "text" else {"type": "tool_use", "id": b["id"], "name": b["name"], "input": b["input"]} for b in blocks],
                               "usage": {"input_tokens": 1000, "output_tokens": 500}}).encode()
            self.send_response(200)
            self.send_header("content-type", "application/json")
            self.send_header("content-length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)


if __name__ == "__main__":
    srv = ThreadingHTTPServer(("127.0.0.1", int(sys.argv[1])), H)
    print("ready", flush=True)
    srv.serve_forever()
