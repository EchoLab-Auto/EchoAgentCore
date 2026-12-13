#!/usr/bin/env node
// 一个**最小的 MCP server**，只用于本仓的端到端测试。
//
// 它故意不依赖任何 SDK：手写「换行分隔 JSON-RPC」能证明被测代码真的按规范
// 说话，而不是"两个实现凑巧互相喜欢"。三条能力：
//
// - `initialize`     → 声明 tools 能力
// - `tools/list`     → 两个工具：echo（回显文本）、fail（返回 isError）
// - `tools/call`     → 按名执行
//
// 还支持 `--crash-on-call`：收到 tools/call 就 exit(1)，用来验证"server 中途
// 死掉"这条路径（重连、错误消息）。
'use strict';

import readline from 'node:readline';

const crashOnCall = process.argv.includes('--crash-on-call');

const TOOLS = [
  {
    name: 'echo',
    description: '回显给定文本（测试用）',
    inputSchema: {
      type: 'object',
      properties: { text: { type: 'string' } },
      required: ['text'],
    },
  },
  {
    name: 'fail',
    description: '总是返回 isError: true（测试失败路径）',
    inputSchema: { type: 'object', properties: {} },
  },
];

function reply(id, result) {
  process.stdout.write(JSON.stringify({ jsonrpc: '2.0', id, result }) + '\n');
}

function fail(id, code, message) {
  process.stdout.write(
    JSON.stringify({ jsonrpc: '2.0', id, error: { code, message } }) + '\n',
  );
}

const rl = readline.createInterface({ input: process.stdin });
rl.on('line', (line) => {
  const trimmed = line.trim();
  if (!trimmed) return;
  let message;
  try {
    message = JSON.parse(trimmed);
  } catch {
    return;
  }
  const { id, method, params } = message;

  // 通知（无 id）不需要回。
  if (id === undefined) return;

  switch (method) {
    case 'initialize':
      reply(id, {
        protocolVersion: params?.protocolVersion ?? '2025-06-18',
        capabilities: { tools: {} },
        serverInfo: { name: 'fake-mcp-server', version: '0.0.1' },
      });
      return;
    case 'tools/list':
      reply(id, { tools: TOOLS });
      return;
    case 'tools/call': {
      if (crashOnCall) {
        // 模拟第三方 server 崩溃：宿主应看到"连接断开"并重连。
        process.exit(1);
      }
      const name = params?.name;
      const args = params?.arguments ?? {};
      if (name === 'echo') {
        reply(id, {
          content: [{ type: 'text', text: `echo: ${args.text ?? ''}` }],
        });
        return;
      }
      if (name === 'fail') {
        reply(id, {
          isError: true,
          content: [{ type: 'text', text: '这个工具总是失败' }],
        });
        return;
      }
      fail(id, -32602, `未知工具：${name}`);
      return;
    }
    default:
      fail(id, -32601, `方法不存在：${method}`);
  }
});
