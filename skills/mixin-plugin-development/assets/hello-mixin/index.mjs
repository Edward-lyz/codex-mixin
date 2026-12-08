import { createInterface } from 'node:readline';

const lines = createInterface({ input: process.stdin, crlfDelay: Infinity });
for await (const line of lines) {
  const { id, method, params } = JSON.parse(line);
  const message = params.settings.greeting;
  const response = { jsonrpc: '2.0', id };
  if (method === 'ui.render' && params.payload.slot === 'plugin_detail') {
    response.result = {
      plugin_id: 'hello-mixin',
      title: 'Hello Mixin',
      blocks: [{ type: 'notice', title: '问候语', message, tone: 'success' }],
    };
  } else if (method === 'action.run' && params.payload.action_id === 'hello') {
    response.result = { plugin_id: 'hello-mixin', action_id: 'hello', ok: true, message };
  } else {
    response.error = { code: -32601, message: 'Method not found' };
  }
  process.stdout.write(`${JSON.stringify(response)}\n`);
}
