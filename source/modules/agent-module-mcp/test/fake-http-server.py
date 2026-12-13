#!/usr/bin/env python3
"""极简 streamable HTTP MCP server（测试用，**不依赖任何 SDK**）。

和 `fake-server.mjs` 是同一个思路：手写 JSON-RPC，两个独立实现能对上才说明
双方都遵守同一份规范，而不是"凑巧互相喜欢"。

只实现客户端握手与工具面必需的三样东西：
  - `initialize`            → 200 + JSON（回显客户端请求的 protocolVersion）
  - `notifications/*`       → 202 空体
  - `tools/list` / `tools/call` → 200 + JSON
故意**不**发 `Mcp-Session-Id`（等价于无状态 server，规范允许）、不提供
server→client 的 GET SSE 流（GET 回 405，客户端据此不去等）。

用法：`python3 fake-http-server.py` → 在 stdout 打印 `READY <port>`（端口由
内核分配，避免测试里抢端口），然后一直服务到被 kill。
"""

import json
import sys
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

TOOLS = [
    {
        "name": "echo",
        "description": "回显给定文本（测试用）",
        "inputSchema": {
            "type": "object",
            "properties": {"text": {"type": "string"}},
            "required": ["text"],
        },
    },
    {
        "name": "fail",
        "description": "总是失败（测试用）",
        "inputSchema": {"type": "object", "properties": {}},
    },
]


class Handler(BaseHTTPRequestHandler):
    # HTTP/1.1 + 明确的 Content-Length：客户端（reqwest）会复用连接。
    protocol_version = "HTTP/1.1"

    def log_message(self, fmt, *args):  # 只往 stderr 写，不污染 READY 那一行
        sys.stderr.write("[fake-http] " + (fmt % args) + "\n")

    # ---- 收发 ----------------------------------------------------------
    def _read_json(self):
        length = int(self.headers.get("Content-Length") or 0)
        raw = self.rfile.read(length) if length else b""
        if not raw:
            return {}
        return json.loads(raw.decode("utf-8"))

    def _send_json(self, payload, status=200):
        body = json.dumps(payload, ensure_ascii=False).encode("utf-8")
        self.send_response(status)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def _send_empty(self, status=202):
        self.send_response(status)
        self.send_header("Content-Length", "0")
        self.end_headers()

    # ---- 路由 ----------------------------------------------------------
    def do_GET(self):
        # 不提供 server→client 的 SSE 流：405 让客户端立刻知道"别等推送"。
        self._send_empty(405)

    def do_DELETE(self):
        # 结束会话（本 server 无状态，回 200 即可）。
        self._send_empty(200)

    def do_POST(self):
        message = self._read_json()
        method = message.get("method")
        msg_id = message.get("id")
        params = message.get("params") or {}

        if method == "initialize":
            self._send_json(
                {
                    "jsonrpc": "2.0",
                    "id": msg_id,
                    "result": {
                        "protocolVersion": params.get("protocolVersion") or "2025-06-18",
                        "capabilities": {"tools": {}},
                        "serverInfo": {"name": "fake-http", "version": "0.0.1"},
                    },
                }
            )
            return

        if isinstance(method, str) and method.startswith("notifications/"):
            # 通知没有 id、不要回结果（回了反而可能被当成未匹配的响应）。
            self._send_empty(202)
            return

        if method == "tools/list":
            self._send_json(
                {"jsonrpc": "2.0", "id": msg_id, "result": {"tools": TOOLS}}
            )
            return

        if method == "tools/call":
            name = params.get("name")
            arguments = params.get("arguments") or {}
            if name == "echo":
                text = arguments.get("text", "")
                self._send_json(
                    {
                        "jsonrpc": "2.0",
                        "id": msg_id,
                        "result": {
                            "content": [{"type": "text", "text": f"echo: {text}"}],
                            "isError": False,
                        },
                    }
                )
            else:
                self._send_json(
                    {
                        "jsonrpc": "2.0",
                        "id": msg_id,
                        "result": {
                            "content": [
                                {"type": "text", "text": "这个工具总是失败"}
                            ],
                            "isError": True,
                        },
                    }
                )
            return

        if msg_id is None:
            self._send_empty(202)
            return
        self._send_json(
            {
                "jsonrpc": "2.0",
                "id": msg_id,
                "error": {"code": -32601, "message": f"method not found: {method}"},
            }
        )


def main():
    # 端口 0 = 由内核分配（默认，测试不用抢端口）；显式给端口是为了验"server
    # 重启后同一个地址还能连上"（同一端口重新监听）。
    port = 0
    if len(sys.argv) > 1:
        port = int(sys.argv[1])
    server = ThreadingHTTPServer(("127.0.0.1", port), Handler)
    print(f"READY {server.server_address[1]}", flush=True)
    try:
        server.serve_forever()
    except KeyboardInterrupt:
        pass


if __name__ == "__main__":
    main()
