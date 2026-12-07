'use strict';
// Desktop Host 的最小 Mock —— 只用于 P1 验证手机桥的 HTTP 适配层。
//
// 响应体字段严格照抄 Sources/App/HTTPAPI.swift 的真实构造：
//   GET /api/status        → {status,host,defaultAgent,activeAgent,session,agents}
//   GET /api/conversations → {success,conversations:[{id,title,agentId,messageCount,updatedAtMs,isPinned,archived}]}
//   GET /api/conversations/:id → {success,conversation:{id,title,messages:[{role,text,createdAtMs}]}}
// 鉴权：Authorization: Bearer <token> + X-BrewPing-Timestamp + X-BrewPing-Nonce
//       （时间戳 ±120s，GET 不校验 nonce 唯一性 —— 与桌面端一致）
//
// 这不是 Desktop 的替代品：仅用于证明桥能正确构造请求与解析响应。
// 真实 Desktop 的验证在 P1 报告「未完成事项」里明确列出。

const http = require('node:http');

function nowSeconds() { return Math.floor(Date.now() / 1000); }

function createMockDesktop({ token = 'test-token', port = 0, latencyMs = 0, clockSkewSeconds = 0 } = {}) {
  const state = {
    calls: [],
    status: {
      status: 'online',
      host: 'mock-mac',
      defaultAgent: 'opencode',
      activeAgent: 'opencode',
      session: { id: 'sess-1', agent: 'opencode', agentName: 'OpenCode', status: 'running' },
      agents: [
        { id: 'opencode', name: 'OpenCode', status: 'ready' },
        { id: 'claude-code', name: 'Claude', status: 'idle' },
      ],
    },
    conversations: [
      { id: 'c-2', title: '修复登录超时', agentId: 'opencode', messageCount: 12, updatedAtMs: 1796385600000, isPinned: true, archived: false },
      { id: 'c-1', title: '归档的旧对话', agentId: 'codex', messageCount: 3, updatedAtMs: 1796000000000, isPinned: false, archived: true },
    ],
    messages: {
      'c-2': [
        { role: 'user', text: '看一下登录超时', createdAtMs: 1796385500000 },
        { role: 'assistant', text: '定位到 token 刷新竞态。', createdAtMs: 1796385560000 },
      ],
    },
  };

  const server = http.createServer((req, res) => {
    const started = Date.now();
    const chunks = [];
    req.on('data', (c) => chunks.push(c));
    req.on('end', () => {
      const body = Buffer.concat(chunks).toString('utf8');
      state.calls.push({ method: req.method, path: req.url, headers: req.headers, body, at: started });

      const finish = (statusCode, payload) => {
        const send = () => {
          res.writeHead(statusCode, { 'Content-Type': 'application/json' });
          res.end(JSON.stringify(payload));
        };
        if (latencyMs > 0) setTimeout(send, latencyMs); else send();
      };

      const auth = req.headers['authorization'] || '';
      const ts = Number(req.headers['x-brewping-timestamp'] || 0);
      const nonce = req.headers['x-brewping-nonce'] || '';
      if (auth !== `Bearer ${token}` || !ts || !nonce) {
        return finish(401, { success: false, error: 'unauthorized' });
      }
      if (Math.abs(ts - (nowSeconds() + clockSkewSeconds)) > 120) {
        return finish(401, { success: false, error: 'stale timestamp' });
      }

      const url = new URL(req.url, 'http://localhost');
      if (req.method === 'GET' && url.pathname === '/api/status') {
        return finish(200, state.status);
      }
      if (req.method === 'GET' && url.pathname === '/api/conversations') {
        return finish(200, { success: true, conversations: state.conversations });
      }
      if (req.method === 'GET' && url.pathname.startsWith('/api/conversations/')) {
        const id = decodeURIComponent(url.pathname.slice('/api/conversations/'.length));
        const messages = state.messages[id];
        if (!messages) return finish(404, { success: false, error: 'conversation not found' });
        const conv = state.conversations.find((c) => c.id === id) || { id, title: '' };
        return finish(200, { success: true, conversation: { id, title: conv.title, messages } });
      }
      // P1 明确禁止写入型接口：POST /api/message、/api/approvals/* 一律 403
      if (req.method === 'POST') {
        return finish(403, { success: false, error: 'mutating endpoints are disabled in P1' });
      }
      return finish(404, { success: false, error: 'not found' });
    });
  });

  return {
    state,
    listen() {
      return new Promise((resolve) => {
        server.listen(port, '127.0.0.1', () => {
          const addr = server.address();
          resolve(`http://127.0.0.1:${addr.port}`);
        });
      });
    },
    close() { return new Promise((resolve) => server.close(resolve)); },
  };
}

module.exports = { createMockDesktop };
