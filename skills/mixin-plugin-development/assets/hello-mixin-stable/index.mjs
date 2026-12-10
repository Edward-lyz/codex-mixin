import { createInterface } from 'node:readline';

const capabilities = new Set(['ui.view@1', 'ui.action@1']);
let accepted;

function dispatch(method, params) {
  if (method === 'plugin.handshake') {
    const { api, offered } = params;
    if (api.major !== 1 || api.minor !== 0 || !offered.includes('ui.view@1')) {
      return { error: { code: -32602, message: 'Unsupported offer' } };
    }
    accepted = new Set(offered.filter(cap => capabilities.has(cap)));
    return { result: { api, accepted: [...accepted] } };
  }

  const { input, settings } = params;
  if (method === 'ui.render' && accepted?.has('ui.view@1') && input.slot === 'plugin_detail') {
    const blocks = input.supported_blocks.includes('text')
      ? [{ type: 'text', body: settings.greeting }]
      : [];
    return { result: { title: 'Hello Mixin', blocks } };
  }
  if (method === 'action.run' && accepted?.has('ui.action@1') && input.action_id === 'hello') {
    return { result: { ok: true, message: settings.greeting } };
  }
  return { error: { code: -32601, message: 'Method not available' } };
}

for await (const line of createInterface({ input: process.stdin, crlfDelay: Infinity })) {
  const { id, method, params } = JSON.parse(line);
  process.stdout.write(JSON.stringify({ jsonrpc: '2.0', id, ...dispatch(method, params) }) + '\n');
}
