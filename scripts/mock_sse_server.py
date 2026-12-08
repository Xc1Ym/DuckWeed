import json, time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

def sse(events):
    lines = []
    for ev in events:
        if "event" in ev:
            lines.append("event: " + ev["event"])
        data = ev["data"]
        if isinstance(data, str):
            lines.append("data: " + data)
        else:
            lines.append("data: " + json.dumps(data, ensure_ascii=False))
        lines.append("")
    return "\n".join(lines) + "\n"

CHAT = [
    {"data": {"choices": [{"delta": {"content": "Hello"}}]}},
    {"data": {"choices": [{"delta": {"content": " from OpenAI Chat!"}}]}},
    {"data": {"choices": [], "usage": {"prompt_tokens": 5, "completion_tokens": 7}}},
    {"data": "[DONE]"},
]
RESP = [
    {"event": "response.output_text.delta", "data": {"type": "response.output_text.delta", "delta": "Hello"}},
    {"event": "response.output_text.delta", "data": {"type": "response.output_text.delta", "delta": " from OpenAI Responses!"}},
    {"event": "response.completed", "data": {"type": "response.completed", "response": {"usage": {"input_tokens": 5, "output_tokens": 9}}}},
]
ANTH = [
    {"event": "message_start", "data": {"type": "message_start", "message": {"usage": {"input_tokens": 4, "output_tokens": 1}}}},
    {"event": "content_block_delta", "data": {"type": "content_block_delta", "delta": {"type": "text_delta", "text": "Hello"}}},
    {"event": "content_block_delta", "data": {"type": "content_block_delta", "delta": {"type": "text_delta", "text": " from Anthropic!"}}},
    {"event": "message_delta", "data": {"type": "message_delta", "usage": {"output_tokens": 8}}},
    {"event": "message_stop", "data": {"type": "message_stop"}},
]

class Handler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, *args):
        pass

    def do_GET(self):
        if self.path.endswith("/models"):
            body = json.dumps(
                {
                    "data": [
                        {"id": "mock-model-a"},
                        {"id": "mock-model-b"},
                        {"id": "mock-model-c"},
                    ]
                }
            ).encode("utf-8")
            self.send_response(200)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)
            return
        self.send_response(404)
        self.send_header("Content-Length", "0")
        self.end_headers()

    def do_POST(self):
        length = int(self.headers.get("Content-Length", "0"))
        raw = self.rfile.read(length)
        try:
            body = json.loads(raw)
        except Exception:
            body = None
        with open("/tmp/duckweed-mock-requests.jsonl", "a", encoding="utf-8") as f:
            f.write(json.dumps({"path": self.path, "body": body}, ensure_ascii=False) + "\n")

        if self.path.startswith("/bad"):
            self.send_response(404)
            self.send_header("Content-Length", "0")
            self.end_headers()
            return

        if self.path.endswith("/chat/completions"):
            payload = sse(CHAT)
        elif self.path.endswith("/responses"):
            payload = sse(RESP)
        elif self.path.endswith("/messages"):
            payload = sse(ANTH)
        else:
            self.send_response(404)
            self.send_header("Content-Length", "0")
            self.end_headers()
            return

        data = payload.encode("utf-8")
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.send_header("Cache-Control", "no-cache")
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        step = max(1, len(data) // 6)
        for index in range(0, len(data), step):
            self.wfile.write(data[index:index + step])
            self.wfile.flush()
            time.sleep(0.01)

ThreadingHTTPServer(("127.0.0.1", 18765), Handler).serve_forever()
