import { createInterface } from 'node:readline';

const tool = {
  name: 'echo',
  description: 'Echo a string for the integration test',
  inputSchema: { type: 'object', properties: { text: { type: 'string' } }, required: ['text'] },
};

for await (const line of createInterface({ input: process.stdin })) {
  const { id, method, params } = JSON.parse(line);
  if (id === undefined) continue;
  if (method === 'tools/call' && params?.arguments?.text === 'slow') {
    await new Promise(resolve => setTimeout(resolve, 5000));
  }
  const responses = {
    initialize: {
      protocolVersion: '2025-11-25',
      serverInfo: { name: 'legacy-fixture', version: '1.0.0' },
      capabilities: { tools: {} },
    },
    'tools/list': { tools: process.env.MCPHUB_RELOAD_ID ? [tool, { ...tool, name: 'fresh' }] : [tool] },
    'tools/call': {
      content: [{ type: 'text', text: params?.arguments?.text ?? '' }],
      structuredContent: { echo: params?.arguments?.text },
    },
    ping: {},
  };
  const reply = Object.hasOwn(responses, method)
    ? { result: responses[method] }
    : { error: { code: -32601, message: 'Method not found' } };
  process.stdout.write(JSON.stringify({ jsonrpc: '2.0', id, ...reply }) + '\n');
}
