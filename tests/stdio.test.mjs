import assert from 'node:assert/strict';
import { execFileSync, spawn } from 'node:child_process';
import { existsSync } from 'node:fs';
import { randomUUID, createHash } from 'node:crypto';
import { once } from 'node:events';
import { mkdir, readFile, readdir, stat, utimes, writeFile } from 'node:fs/promises';
import { createServer } from 'node:http';
import { join, resolve } from 'node:path';
import { createInterface } from 'node:readline';
import test from 'node:test';
import { setTimeout as delay } from 'node:timers/promises';
import { fileURLToPath } from 'node:url';

const binary = resolve(process.env.HUB_BINARY ?? 'target/release/mcphub-stdio.exe');
assert.ok(existsSync(binary), `Build the test executable first: ${binary}`);
const modern = '2026-07-28';
const legacy = '2025-11-25';
const info = { name: 'test-client', version: '1.0.0' };
const starterTools = [
  'get_tools',
  'call',
  'add_mcp_as_integration',
  'reload_integration',
  'remove_integration',
  'logs',
];
const testRoot = resolve(process.env.HUB_TEST_ROOT ?? '.tmp/test');
const env = { ...process.env, npm_config_cache: resolve(process.env.HUB_NPM_CACHE ?? '.tmp/npm') };

async function profile() {
  const dir = join(testRoot, randomUUID());
  await mkdir(dir, { recursive: true });
  return dir;
}

async function eventually(check, limit = 5000) {
  const end = Date.now() + limit;
  while (Date.now() < end) {
    const result = await check();
    if (result) return result;
    await delay(50);
  }
  assert.fail('Timed out waiting for fixture state');
}

function client(dir, port, overrides = {}, base = { ...env, MCPHUB_STDIO_LOG: 'summary' }, httpPort) {
  const args = ['--profile-dir', dir, '--port', String(port)];
  if (httpPort) args.push('--http-port', String(httpPort));
  const child = spawn(binary, args, { env: { ...base, TEMP: dir, TMP: dir, TMPDIR: dir, ...overrides }, windowsHide: true });
  const pending = new Map();
  let sequence = 0;
  let stderr = '';
  child.stderr.setEncoding('utf8').on('data', chunk => { stderr += chunk; });
  child.stdin.on('error', () => {});
  createInterface({ input: child.stdout }).on('line', line => {
    const response = JSON.parse(line);
    pending.get(response.id)?.(response);
  });
  const send = (method, params, id) => {
    child.stdin.write(JSON.stringify({ jsonrpc: '2.0', method, params, id }) + '\n');
  };
  let version = modern;
  const request = (method, params = {}, limit = 15000) => {
    const id = ++sequence;
    return new Promise((ok, fail) => {
      const timer = setTimeout(() => {
        pending.delete(id);
        fail(new Error(`No response to ${method}. ${stderr}`));
      }, limit);
      pending.set(id, response => {
        clearTimeout(timer);
        pending.delete(id);
        if (response.error) fail(new Error(JSON.stringify(response.error)));
        else ok(response.result);
      });
      if (version === modern) params = {
        ...params,
        _meta: {
          'io.modelcontextprotocol/protocolVersion': modern,
          'io.modelcontextprotocol/clientInfo': info,
          'io.modelcontextprotocol/clientCapabilities': {},
        },
      };
      send(method, params, id);
    });
  };
  return {
    request,
    cancelLast() { send("notifications/cancelled", {requestId:sequence}); },
    async open(protocol = modern) {
      version = protocol;
      if (protocol === modern) {
        const reply = await request('server/discover');
        assert.ok(reply.supportedVersions.includes(modern));
      } else {
        const reply = await request('initialize', { protocolVersion: legacy, capabilities: {}, clientInfo: info });
        assert.equal(reply.protocolVersion, legacy);
        send('notifications/initialized');
      }
    },
    call(name, args = {}, limit) {
      return request('tools/call', { name, arguments: args }, limit);
    },
    async close(verify = false) {
      if (child.exitCode !== null) return;
      child.stdin.end();
      const timer = setTimeout(() => child.kill(), 3000);
      try {
        const [code] = await once(child, 'exit');
        if (verify) assert.equal(code, 0, stderr);
      } finally {
        clearTimeout(timer);
      }
    },
  };
}

function listen(server) {
  return new Promise(resolve => server.listen(0, '127.0.0.1', () => resolve(server.address().port)));
}

function catalogResponse(name) {
  const tools = [name, 'other'].map(name => ({
    name, title: 'Test tool', description: 'Fixture description',
    inputSchema: { type: 'object', properties: { text: { type: 'string' } }, required: ['text'] },
    annotations: { readOnlyHint: true },
  }));
  return { resultType: 'complete', tools, ttlMs: 0, cacheScope: 'private' };
}

test('local discovery, background refresh and bounded catalog retries', async () => {
  const dir = await profile();
  let state = 'cold';
  let catalogName = 'first';
  let listRequests = 0;
  let backendCalls = 0;
  let emptyStatus;
  let startupError;
  let reloads = 0;
  let remainingEmpty = 0;
  let registration;
  let releaseList;
  const server = createServer(async (req, res) => {
    const reply = (value, status = 200) => res.writeHead(status, { 'Content-Type': 'application/json' }).end(JSON.stringify(value));
    if (req.url === '/readyz') return reply({ nodeId:'fixture', appliedVersion:0, status: state === 'cold' ? 'not_ready' : 'ready' }, state === 'cold' ? 503 : 200);
    if (req.url === '/api/servers' && req.method === 'POST') {
      const chunks = [];
      for await (const chunk of req) chunks.push(chunk);
      registration = JSON.parse(Buffer.concat(chunks).toString());
      return reply({ success: false }, 400);
    }
    if (req.url === '/api/servers') return reply({ success: true, data: [
      { name: 'catalog_only', status: 'disconnected', error: startupError },
    ] });
    if (req.url === '/api/servers/catalog_only' && req.method === 'PUT') {
      const chunks = [];
      for await (const chunk of req) chunks.push(chunk);
      const { config } = JSON.parse(Buffer.concat(chunks).toString());
      const file = join(dir, 'mcp_settings.json');
      const current = JSON.parse(await readFile(file, 'utf8'));
      assert.ok(config.env.MCPHUB_RELOAD_ID);
      assert.notEqual(config.env.MCPHUB_RELOAD_ID, current.mcpServers.catalog_only.env.MCPHUB_RELOAD_ID);
      assert.equal(config.env.KEEP_ME, 'test');
      current.mcpServers.catalog_only = config;
      await writeFile(file, JSON.stringify(current));
      reloads++;
      return reply({ success: true });
    }
    if (req.url === '/api/servers/catalog_only') return reply({
      success: true, data: { status: emptyStatus, config: { startOnDemand: true }, tools: [] },
    });
    if (req.method !== 'POST') return res.writeHead(405).end();
    const chunks = [];
    for await (const chunk of req) chunks.push(chunk);
    const { id, method, params } = JSON.parse(Buffer.concat(chunks).toString());
    if (method === 'server/discover') return reply({ jsonrpc: '2.0', id, result: {
      resultType: 'complete', supportedVersions: [modern], serverInfo: { name: 'fixture-hub', version: '1' },
      capabilities: { tools: {} }, ttlMs: 0, cacheScope: 'private',
    } });
    if (method === 'tools/list') {
      listRequests++;
      if (remainingEmpty > 0) {
        remainingEmpty--;
        return reply({ jsonrpc: '2.0', id, result: { ...catalogResponse('unused'), tools: [] } });
      }
      if (state === 'blocked') await new Promise(resolve => { releaseList = resolve; });
      return reply({ jsonrpc: '2.0', id, result: catalogResponse(catalogName) });
    }
    if (method === 'tools/call') {
      backendCalls++;
      if (params.name === 'second' && !params.arguments.text) return reply({ jsonrpc: '2.0', id, result: {
        resultType: 'complete', isError: true, content: [{type: 'text', text: 'Missing required argument: text'}],
      } });
      if (params.arguments.text === 'slow') await delay(800);
      return reply({ jsonrpc: '2.0', id, result: {
        resultType: 'complete',
        content: [{ type: 'text', text: params.arguments.text }],
        structuredContent: { echo: params.arguments.text },
      } });
    }
    res.writeHead(202).end();
  });
  const port = await listen(server);
  const c = client(dir, port, { FIXTURE_TOKEN: 'never-log-fixture' }, { SystemRoot: env.SystemRoot });
  let replacement;
  try {
    await c.open();
    const settings = join(dir, 'mcp_settings.json');
    const cfg = JSON.parse(await readFile(settings, 'utf8'));
    cfg.mcpServers.disabled = { enabled: false, description: 'Hidden fixture' };
    cfg.mcpServers.catalog_only = {command:'fixture', startOnDemand:true, env:{KEEP_ME:'test'}};
    cfg.mcpServers.echo = { description: 'Echo fixture' };
    await writeFile(settings, JSON.stringify(cfg));
    const before = Date.now();
    const discovery = await c.request('server/discover');
    const [header, ...inventory] = discovery.instructions.split('\n');
    const stamp = header.match(/^get_tools\(\{\}\) result at startup \(prefixes only, (\d{4}-\d\d-\d\dT\d\d:\d\d:\d\dZ)\)$/);
    assert.ok(stamp, header);
    assert.ok(Date.parse(stamp[1]) >= before - 1000 && Date.parse(stamp[1]) <= Date.now());
    assert.equal(inventory.join('\n'), 'Available integration prefixes (2)\n[02] `catalog_only`\n[01] `echo`');
    const { tools } = await c.request('tools/list');
    assert.deepEqual(tools.map(tool => tool.name), starterTools);
    assert.match(tools[0].description, /^Pass known prefixes directly/);
    assert.match(tools[0].description, /Skip get_tools\(\{\}\) unless/);
    assert.doesNotMatch(tools[0].description, /Echo fixture|catalog_only/);
    assert.match(tools[0].description, /response\.structuredContent\.tools/);
    const restart = tools.find(t=>t.name==='reload_integration');
    assert.equal(restart.inputSchema.properties.all.const,true);
    assert.equal(restart.inputSchema.oneOf.length,2);
    const directory = await c.call('get_tools');
    assert.equal(directory.content[0].text, 'Available integration prefixes (2)\n[02] `catalog_only`\n[01] `echo`: Echo fixture');
    const readLogs=async args=>JSON.parse((await c.call('logs', args)).content[0].text);
    const page=await readLogs({hours:24,limit:2});
    assert.equal(page.events.length,2);
    assert.ok(page.full && page.nextBefore);
    assert.doesNotMatch(JSON.stringify(page), /FIXTURE_TOKEN|never-log-fixture/);
    assert.equal(page.events[0].tool,'get_tools');
    assert.ok(page.events[0].responseBytes>0);
    assert.equal(page.events[0].id,page.events[1].id);
    assert.ok(page.folder.startsWith(dir));
    const older=await readLogs({before:page.nextBefore});
    assert.ok(older.events.some(e=>e.event==='startup'));
    assert.ok(!older.events.some(e=>e.tool==='logs'));
    const trace=await readFile(join(page.folder,page.events[0].file.replace('.jsonl','.trace.jsonl')),'utf8');
    assert.doesNotMatch(trace,/never-log-fixture/);
    assert.match(trace,/FIXTURE_TOKEN/);
    assert.equal((await c.call('logs',{limit:101})).isError,true);
    assert.deepEqual(Object.keys(tools[0].inputSchema.properties).sort(), ['prefix','tools']);
    for (const args of [
      {prefix:'echo',withArguments:true}, {tool:'echo.first'}, {prefix:[]}, {tools:[]},
      {prefix:'echo',tools:['echo.first']}, {tools:['echo.first','broken']}, {tools:'echo.first'},
      {prefix:['echo','disabled']},
    ]) {
      const invalid = await c.call('get_tools', args);
      assert.equal(invalid.isError, true, JSON.stringify(args));
    }
    assert.equal(listRequests, 0);
    state = 'ready';
    const original = await c.call('get_tools', { tools: ['echo.first', 'echo.other'] });
    assert.equal(original.isError, false, JSON.stringify(original));
    assert.equal(original.content.length, 1);
    assert.match(original.content[0].text, /^Tools \(2\): echo.first, echo.other\. Read response\.structuredContent\.tools/);
    assert.match(original.content[0].text, /inputSchema.*entry\.name/);
    assert.doesNotMatch(original.content[0].text, /"arguments"|"type"/);
    assert.deepEqual(original.structuredContent.tools, catalogResponse('first').tools.map(t => ({ ...t, name: 'echo.' + t.name })));
    assert.equal(listRequests, 1);
    assert.deepEqual(await c.call('get_tools'), directory);
    assert.equal(listRequests, 1);
    cfg.mcpServers.echo.instructions = 'Use echo once.';
    await writeFile(settings, JSON.stringify(cfg));
    const hints = await c.call('get_tools', {prefix:'echo'});
    assert.match(hints.content[0].text, /^Instructions \(echo\): Use echo once\.\nTools/);
    const guided = await c.call('get_tools', {tools:['echo.first','echo.other']});
    assert.equal(guided.content[0].text.split('Use echo once.').length,2);
    assert.deepEqual(guided.structuredContent.tools, original.structuredContent.tools);
    assert.deepEqual(await c.call('get_tools'), directory);
    // This fixture sets ttlMs to zero, so each explicit lookup refreshes once.
    assert.equal(listRequests, 3);
    if(process.platform==='win32'){
      const refused=await c.call('reload_integration',{all:true});
      assert.equal(refused.isError,true);
      assert.match(refused.content[0].text,/Nothing stopped/);
      assert.equal(hubPid(port),process.pid);
    }
    const schema = tools.find(t => t.name === 'add_mcp_as_integration').inputSchema;
    assert.equal(schema.properties.headers.additionalProperties.type, 'string');
    assert.ok(!schema.required.includes('headers'));
    const add = (headers, source = 'https://example.org/mcp') =>
      c.call('add_mcp_as_integration', {server:'example', description:'Fixture', source, headers});
    for (const invalid of [{'bad name':'value'}, {Test:'a\r\nb'}, {Host:'override'}, {X:'a', x:'b'}, {Test:23}]) {
      assert.equal((await add(invalid)).isError, true);
    }
    assert.equal((await add({X:'a'}, 'npm:example')).isError, true);
    assert.equal(registration, undefined);
    const headers = {'X-Test':'never-log-header',Authorization:'Bearer never-log-header',Cookie:'id=never-log-header'};
    assert.equal((await add(headers)).isError, true); // Fixture rejects the POST after capturing it.
    assert.deepEqual(registration.config.headers, headers);
    const recorded = await readFile(join(page.folder,page.events[0].file.replace('.jsonl','.trace.jsonl')),'utf8');
    assert.doesNotMatch(recorded, /never-log-header/);
    assert.match(recorded, /"headers":"\[redacted\]"/);
    await c.close(true);

    state = 'cold';
    replacement = client(dir, port, { MCPHUB_STDIO_REPLY_TIMEOUT_MS: '300' });
    await replacement.open(legacy);
    const summary = JSON.parse((await replacement.call('logs')).content[0].text);
    assert.ok(summary.enabled && !summary.full);
    assert.doesNotMatch((await replacement.request('tools/list')).tools[0].description, /structuredContent/);
    await replacement.request('ping');
    const fallback = await replacement.call('get_tools', { tools: ['echo.first', 'echo.other'] }, 2500);
    assert.equal(fallback.isError, false, JSON.stringify(fallback));
    assert.equal(fallback.structuredContent.catalogSource, 'last_known');
    assert.deepEqual(JSON.parse(fallback.content[0].text), fallback.structuredContent);
    assert.deepEqual(fallback.structuredContent.tools, catalogResponse('first').tools.map(t => ({ ...t, name: 'echo.' + t.name })));
    assert.deepEqual(fallback.structuredContent.instructions, {echo:'Use echo once.'});
    assert.equal(listRequests, 3);
    state = 'blocked';
    catalogName = 'second';
    await eventually(() => releaseList);
    releaseList();
    state = 'ready';
    const cacheDir = join(dir, 'catalog');
    const cachedPath = join(cacheDir, (await readdir(cacheDir)).find(file => file.endsWith('.json')));
    await eventually(async () => (await readFile(cachedPath, 'utf8')).includes('"second"'));
    const forwarded = await replacement.call('call', { tool: 'echo.second', arguments: { text: 'live' } });
    assert.equal(forwarded.isError ?? false, false, JSON.stringify(forwarded));
    assert.deepEqual(forwarded.structuredContent, { echo: 'live' });
    assert.equal(backendCalls, 1);

    // Empty catalogs need a status check. A failed lookup must not trigger tools/call.
    async function lookup(status, emptyCount = Infinity) {
      emptyStatus = status;
      remainingEmpty = emptyCount;
      listRequests = 0;
      return replacement.call('get_tools', { prefix: 'catalog_only' });
    }
    const auth = await lookup('oauth_required');
    assert.equal(auth.isError, true);
    assert.match(auth.content[0].text, /Ask the user to sign in/);
    assert.equal(listRequests, 1);

    const started = Date.now();
    const unavailable = await lookup('unknown');
    assert.equal(unavailable.isError, true);
    assert.match(unavailable.content[0].text, /retry later/);
    assert.equal(listRequests, 3);
    assert.ok(Date.now() - started >= 3900);

    const ready = await lookup('disconnected', 2);
    assert.match(ready.content[0].text, /^Tools \(2,/);
    assert.equal(listRequests, 3);

    startupError = 'private diagnostic';
    assert.equal(reloads, 0);
    const recovered = await lookup('disconnected', 1);
    assert.match(recovered.content[0].text, /^Tools \(2,/);
    assert.equal(listRequests, 2);
    assert.equal(reloads, 1);
    const failed = await lookup('disconnected');
    assert.equal(failed.isError, true);
    assert.match(failed.content[0].text, /failed to start/);
    assert.doesNotMatch(failed.content[0].text, /private diagnostic/);
    assert.equal(listRequests, 1);
    assert.equal(reloads, 1);
    remainingEmpty = 0;
    const manual = await replacement.call('reload_integration', { server: 'catalog_only' });
    assert.equal(manual.structuredContent.liveTools, 2);
    assert.equal(reloads, 2);
    startupError = undefined;

    const cachedAuth = await lookup('oauth_required');
    assert.equal(cachedAuth.isError, true);
    assert.match(cachedAuth.content[0].text, /Ask the user to sign in/);
    assert.equal(listRequests, 1);
    const empty = await lookup('connected');
    assert.match(empty.content[0].text, /^Tools \(0,/);
    assert.equal(listRequests, 1);
    assert.equal(backendCalls, 1);

    const slow = await replacement.call('call', { tool: 'echo.second', arguments: { text: 'slow' } });
    assert.equal(slow.isError, true);
    assert.match(slow.content[0].text, /timed out.*unknown/);
    assert.equal(backendCalls, 2);
    const invalid = await replacement.call('call', {tool: 'echo.second'});
    assert.equal(invalid.isError, true);
    assert.match(invalid.content[1].text, /inputSchema.*required.*text/);
    assert.equal(backendCalls, 3);
    remainingEmpty = 0;
    const brief = await replacement.call('get_tools', {prefix:'echo'});
    assert.match(brief.content[0].text, /echo.second/);
    assert.doesNotMatch(brief.content[0].text, /inputSchema/);
    listRequests = 0;
    const multi = await replacement.call('get_tools', {prefix:['echo','catalog_only']});
    assert.match(multi.content[0].text, /echo.second[\s\S]*catalog_only.second/);
    assert.doesNotMatch(multi.content[0].text, /inputSchema/);
    assert.equal(multi.structuredContent, undefined);
    assert.equal(listRequests, 2);
    listRequests = 0;
    const names = ['echo.other','catalog_only.second','echo.second'];
    const selected = await replacement.call('get_tools', {tools:names});
    assert.deepEqual(selected.structuredContent.tools.map(t=>t.name), names);
    assert.deepEqual(JSON.parse(selected.content[0].text), selected.structuredContent);
    assert.equal(listRequests, 2);
    const missing = await replacement.call('get_tools', {tools:['echo.unknown']});
    assert.equal(missing.isError, true);
    assert.match(missing.content[0].text, /echo.unknown/);
    const disabled = client(dir, port, { MCPHUB_STDIO_LOG: 'off' });
    try {
      await disabled.open();
      const status = JSON.parse((await disabled.call('logs')).content[0].text);
      assert.ok(!status.enabled && !status.full);
    } finally {
      await disabled.close(true);
    }
  } finally {
    releaseList?.();
    await replacement?.close();
    await c.close();
    server.closeAllConnections();
    await new Promise(resolve => server.close(resolve));
  }
});

async function rpc(response) {
  const body = await response.text();
  const raw = body.split('\n').find(line => line.startsWith('data: {'));
  return JSON.parse(raw ? raw.slice(6) : body);
}

function hubPid(port) {
  if (process.platform !== 'win32') throw new Error('The live fixture uses Windows process inspection');
  const output = execFileSync('netstat.exe', ['-ano', '-p', 'tcp'], { encoding: 'utf8', windowsHide: true });
  const pattern = new RegExp(`^\\s*TCP\\s+127\\.0\\.0\\.1:${port}\\s+\\S+\\s+LISTENING\\s+(\\d+)\\s*$`, 'm');
  return Number(output.match(pattern)?.[1]) || null;
}

test('one real MCPHub survives the first client and administers a legacy stdio backend', {
  skip: process.env.HUB_TEST_LIVE !== '1',
  timeout: 540000,
}, async () => {
  const dir = await profile();
  let credentialLeak = false;
  const reserved = createServer((req,res)=>{
    credentialLeak ||= !!req.headers.authorization;
    if (req.url === '/readyz') return res.end(JSON.stringify({status:'ready'}));
    res.writeHead(404).end();
  });
  const preferred = await listen(reserved);
  let port;
  const limits = { DEFAULT_REQUEST_TIMEOUT: '3000' };
  const a = client(dir, preferred, limits);
  const b = client(dir, preferred, limits);
  let pid, http;
  try {
    await Promise.all([a.open(), b.open(legacy)]);
    assert.deepEqual((await a.request('tools/list')).tools.map(tool => tool.name), starterTools);
    assert.deepEqual((await b.request('tools/list')).tools.map(tool => tool.name), starterTools);
    await writeFile(join(dir, 'sources.json'), JSON.stringify({
      fixture: { type: 'stdio', instructions: 'Use echo once.', env: { KEEP_ME: 'original' }, command: process.execPath, args: [fileURLToPath(new URL('./fixture.mjs', import.meta.url))] },
    }));
    const added = await a.call('add_mcp_as_integration', { server: 'echo', source: 'local:fixture', description: 'Legacy echo' }, 150000);
    assert.equal(added.isError, false, JSON.stringify(added));
    assert.equal(added.structuredContent.liveTools, 1);
    const single = await a.call('get_tools', { tools: ['echo.echo'] });
    assert.match(single.content[0].text, /^Instructions \(echo\): Use echo once\.\nTools \(1\): echo\.echo\./);
    assert.deepEqual(single.structuredContent.tools.map(t => t.name), ['echo.echo']);
    assert.deepEqual(single.structuredContent.tools[0].inputSchema.required, ['text']);
    port = JSON.parse(await readFile(join(dir,'hub-port.json'),'utf8'));
    assert.notEqual(port,preferred);
    assert.equal(credentialLeak,false);
    pid = await eventually(() => hubPid(port));
    const settings = JSON.parse(await readFile(join(dir, 'mcp_settings.json'), 'utf8'));
    const creds = JSON.parse(await readFile(join(dir, 'credentials.json'), 'utf8'));
    assert.equal(settings.mcpServers.echo.instructions, 'Use echo once.');
    assert.equal(settings.bearerKeys[0].tokenHash, createHash('sha256').update(creds.token).digest('hex'));
    assert.equal((await fetch(`http://127.0.0.1:${port}/api/servers`)).status, 401);
    await a.close(true);

    const catalog = await b.call('get_tools', { tools: ['echo.echo'] });
    assert.equal(catalog.isError, false, JSON.stringify(catalog));
    assert.deepEqual(JSON.parse(catalog.content[0].text), catalog.structuredContent);
    assert.deepEqual(catalog.structuredContent.instructions, {echo:'Use echo once.'});
    const name = catalog.structuredContent.tools[0].name;
    const result = await b.call('call', { tool: name, arguments: { text: 'alive' } });
    assert.equal(result.isError ?? false, false, JSON.stringify(result));
    assert.deepEqual(result.structuredContent, { echo: 'alive' });
    assert.equal(existsSync(join(dir,'runtime.json')),false);
    http = httpClient(dir,preferred);
    const owner = await http.ready();
    const bearer = JSON.parse(await readFile(join(dir, 'http-token.json'), 'utf8'));
    const httpEcho = await fetch('http://127.0.0.1:' + owner.port + '/mcp', {
      method: 'POST',
      headers: {
        authorization: 'Bearer ' + bearer, 'content-type': 'application/json',
        accept: 'application/json, text/event-stream', 'mcp-protocol-version': modern,
        'mcp-method': 'tools/call', 'mcp-name': 'call',
      },
      body: JSON.stringify({ jsonrpc: '2.0', id: 1, method: 'tools/call', params: {
        name: 'call', arguments: { tool: name, arguments: { text: 'http' } },
        _meta: { 'io.modelcontextprotocol/protocolVersion': modern,
          'io.modelcontextprotocol/clientInfo': info, 'io.modelcontextprotocol/clientCapabilities': {} },
      } }),
      signal: AbortSignal.timeout(15000),
    });
    assert.equal(httpEcho.status, 200);
    assert.deepEqual((await rpc(httpEcho)).result.structuredContent, { echo: 'http' });
    const expired = await b.call('call', { tool: name, arguments: { text: 'slow' } });
    assert.equal(expired.isError, true);
    assert.match(expired.content[0].text, /REQUEST_TIMEOUT|Request timed out/i);
    assert.equal(hubPid(port), pid);
    const startupLog = await readFile(join(dir, 'hub.log'), 'utf8');
    assert.equal([...startupLog.matchAll(/Server is running on port/g)].length, 1);

    const refreshed = await b.call('reload_integration', { server: 'echo' }, 150000);
    assert.equal(refreshed.isError, false, JSON.stringify(refreshed));
    assert.equal(refreshed.structuredContent.liveTools, 2);
    const updated = JSON.parse(await readFile(join(dir, 'mcp_settings.json'), 'utf8')).mcpServers.echo;
    assert.ok(updated.env.MCPHUB_RELOAD_ID);
    delete updated.env.MCPHUB_RELOAD_ID;
    assert.deepEqual(updated, settings.mcpServers.echo);
    const fresh = await b.call('get_tools', { tools: ['echo.fresh'] });
    assert.equal(fresh.structuredContent.tools[0].name, 'echo.fresh');
    for (const invalid of [{}, {all:false}, {all:'true'}, {server:'echo',all:true}, {all:true,extra:1}]) {
      assert.equal((await b.call('reload_integration',invalid)).isError,true);
    }
    const sentinel = join(dir,'catalog','unrelated.json');
    await writeFile(sentinel,'{}');
    for (const mode of ['mcp','cli']) {
      const old = pid;
      assert.equal(hubPid(port),old);
      const restarted = mode==='mcp'
        ? (await b.call('reload_integration',{all:true},150000)).structuredContent
        : JSON.parse(execFileSync(binary,['--profile-dir',dir,'--port',String(preferred),'--restart-hub'],{
          env:{...env,TEMP:dir,TMP:dir,TMPDIR:dir},encoding:'utf8',windowsHide:true,timeout:150000
        }));
      port = JSON.parse(await readFile(join(dir,'hub-port.json'),'utf8'));
      pid = hubPid(port);
      assert.ok(pid && pid!==old);
      assert.equal(restarted?.previousPid,old);
      assert.equal(restarted.status,'restarted');
      assert.equal(restarted.port,port);
      assert.equal(await readFile(sentinel,'utf8'),'{}');
      assert.deepEqual((await readdir(join(dir,'catalog'))).filter(n=>/^[a-f0-9]{64}\.json$/.test(n)),[]);
      assert.equal(hubPid(owner.port),owner.pid);
      assert.equal(JSON.parse(await readFile(join(dir,'http-token.json'),'utf8')),bearer);
      assert.equal(JSON.parse(await readFile(join(dir,'credentials.json'),'utf8')).token,creds.token);
      assert.equal(credentialLeak,false);
      const after = await b.call('get_tools',{tools:['echo.echo']},30000);
      assert.equal(after.structuredContent?.catalogSource,'live');
    }
    const removed = await b.call('remove_integration', { server: 'echo' });
    assert.equal(removed.structuredContent.status, 'removed', JSON.stringify(removed));
  } finally {
    await http?.close();
    await a.close();
    await b.close();
    // Let MCPHub finish its asynchronous child cleanup before taskkill walks the tree.
    await delay(1000);
    reserved.close();
    port ??= await readFile(join(dir,'hub-port.json'),'utf8').then(JSON.parse).catch(()=>null);
    const currentPid = port && port !== preferred && hubPid(port);
    if (currentPid && (!pid || currentPid === pid)) {
      const credentials = JSON.parse(await readFile(join(dir, 'credentials.json'), 'utf8'));
      const owned = await fetch(`http://127.0.0.1:${port}/api/servers`, {
        headers: { Authorization: `Bearer ${credentials.token}` }, signal: AbortSignal.timeout(2000),
      }).catch(() => null);
      if (owned?.ok) execFileSync('taskkill.exe', ['/pid', String(currentPid), '/t', '/f'], { windowsHide: true });
    }
  }
});
test('CLI inventory, execution, cache, cancellation and scoped diagnostics', async () => {
  const dir = await profile();
  const server = createServer((req, res) => res.writeHead(200, {
    'Content-Type': 'application/json',
  }).end(JSON.stringify({nodeId:'fixture',appliedVersion:0,status:'ready'})));
  const port = await listen(server);
  const c = client(dir, port);
  const file = join(dir, 'cli_settings.json');
  const js = join(dir, 'echo script.cjs');
  await writeFile(js, `
    const fs = require('node:fs');
    if(process.argv[2]==='slow'){
      const child=require('node:child_process').spawn(process.execPath,['-e','setTimeout(()=>{},30000)'],{stdio:'ignore',windowsHide:true});
      if(process.env.MARKER)fs.writeFileSync(process.env.MARKER,JSON.stringify([process.pid,child.pid]));
      setTimeout(()=>{},30000);
    }
    if(process.argv[2]==='fail') {console.error('test error');process.exitCode=2}
    console.log(JSON.stringify({pid:process.pid,cwd:process.cwd(),input:fs.readFileSync(0,'utf8'),
      args:process.argv.slice(2),test:process.env.CLI_TEST}));
  `);
  const fixture=(...args)=>({command:process.execPath,args:[js,...args]});
  const config = {
    example: { description:'Local example', commands:{
        native_cli:{description:'Run',...fixture(),native:true},
        help:{description:'Usage',...fixture('--help'),env:{CLI_TEST:'default'},cacheTtlSec:60,timeoutMs:10000},
        fail:{description:'Fail',...fixture('fail'),cacheTtlSec:60},
        slow:{description:'Timeout',...fixture('slow')},
        version:{description:'Version',command:'node',args:['--version']},
      }},
    other: {description:'Other',commands:{version:{description:'Version',command:process.execPath,args:['--version']}}},
  };
  const exec = (tool, args={}) => c.call('call', {tool,arguments:args});
  const data = result => {
    assert.equal(result.isError,false,JSON.stringify(result));
    return JSON.parse(result.content[0].text);
  };
  const echo = async (...args)=>JSON.parse(data(await exec(...args)).stdout);
  try {
    await writeFile(file, JSON.stringify(config));
    await c.open();
    assert.match((await c.call('get_tools')).content[0].text,/example.*Local example/);
    const list=await c.call('get_tools',{prefix:['example','other']});
    assert.match(list.content[0].text,/example.native_cli/);
    assert.doesNotMatch(list.content[0].text,/other.native_cli/);
    const names=['example.help','example.native_cli'];
    const defs=(await c.call('get_tools',{tools:names})).structuredContent.tools;
    assert.deepEqual(defs.map(t=>t.inputSchema.required),[[],['args']]);
    assert.deepEqual(defs.map(t=>t.inputSchema.properties.timeoutMs.default),[10000,7400000]);
    const version=data(await exec('example.version'));
    assert.match(version.stdout,/^v/);
    assert.equal(version.commandLine,undefined);
    const first=await echo('example.help');
    assert.equal(first.test,'default');
    assert.deepEqual(first.args,['--help']);
    config.example.commands.help.includeCommandLine=true;
    await writeFile(file, JSON.stringify(config));
    const cached=data(await exec('example.help',{timeoutMs:8000}));
    assert.deepEqual(JSON.parse(cached.stdout),first);
    assert.ok(cached.commandLine.endsWith("echo script.cjs' --help"));
    const changed=await echo('example.help',{env:{CLI_TEST:'changed'},stdin:'abc',cwd:dir});
    assert.equal(changed.input,'abc');
    assert.equal(changed.cwd,dir);
    assert.equal(changed.test,'changed');
    const args=['--help','a b','a&b','%PATH%','"quotes"'];
    assert.deepEqual((await echo('example.native_cli',{args})).args,args);
    await echo('example.native_cli',{args});
    assert.match(data(await exec('other.version')).stdout,/^v/);
    for(const [name,input] of [['other.native_cli',{args}],['example.help',{args}],['example.native_cli',{}],['example.help',{cwd:'.'}]]){
      assert.equal((await exec(name,input)).isError,true);
    }
    for(let i=0;i<2;i++){
      const failure=await exec('example.fail');
      assert.equal(failure.isError,true);
      assert.equal(JSON.parse(failure.content[0].text).exitCode,2);
    }
    assert.match((await exec('example.slow',{timeoutMs:250})).content[0].text,/timed out/);
    const logs=async query=>data(await c.call('logs',{limit:100,...query})).events;
    const scoped=await logs({prefix:'example'});
    assert.deepEqual(scoped.filter(e=>e.event==='cli.resolve'&&e.tool==='example.help').map(e=>e.timeoutMs).sort(),[10000,10000,8000]);
    assert.equal(scoped.filter(e=>e.event==='cache.hit').length,1);
    assert.equal(scoped.filter(e=>e.tool==='example.fail'&&e.event==='cli.start').length,2);
    assert.ok(!scoped.some(e=>e.tool?.startsWith('other.')));
    const [slow]=scoped.filter(e=>e.event==='cli.start'&&e.tool==='example.slow');
    assert.throws(()=>process.kill(slow.childPid,0),{code:'ESRCH'});
    const native=await logs({tool:'example.native_cli'});
    assert.deepEqual(await logs({tool:'example.native_cli'}),native);
    assert.equal(native.filter(e=>e.event==='cli.start').length,2);
    assert.ok(native.some(e=>e.event==='response' && e.tools?.includes('example.native_cli')));
    assert.deepEqual(await logs({prefix:'exam'}),[]);
    assert.equal((await logs({prefix:'other',limit:1}))[0].tool,'other.native_cli');
    const marker=join(dir,'started.json');
    const pending=exec('example.slow',{env:{MARKER:marker}}).catch(()=>{});
    await eventually(()=>existsSync(marker));
    const tree=JSON.parse(await readFile(marker,'utf8'));
    c.cancelLast();
    await eventually(()=>tree.every(pid=>{
      try{process.kill(pid,0);return false}catch(e){return e.code==='ESRCH'}
    }));
    await pending;
    const nested=join(data(await c.call('logs')).folder,'history');
    await mkdir(nested);
    await writeFile(join(nested,'123_20260101010101.jsonl'),JSON.stringify({time:new Date().toISOString(),tool:'archived.tool'})+'\n');
    assert.equal((await logs({prefix:'archived'})).length,1);
    config.example.commands.help.cacheTtlSec=1;
    await writeFile(file,JSON.stringify(config));
    await delay(1050);
    assert.notEqual((await echo('example.help')).pid,first.pid);
    config.example.commands.help.args=[js,'--version'];
    await writeFile(file, JSON.stringify(config));
    assert.deepEqual((await echo('example.help')).args,['--version']);
    config.example.commands.native_cli={description:'Run primary',...fixture('primary'),native:true,includeCommandLine:true};
    config.example.commands.probe={description:'Run probe',...fixture('probe'),native:true};
    await writeFile(file,JSON.stringify(config));
    const both=['example.native_cli','example.probe'];
    const preview=data(await exec(both[0],{args:["a b","it's",""],env:{CLI_TEST:"private"},stdin:"private"}));
    assert.ok(preview.commandLine.endsWith("echo script.cjs' primary 'a b' 'it''s' ''"));
    assert.ok(!preview.commandLine.includes("private"));
    const entries=(await c.call('get_tools',{tools:both})).structuredContent.tools;
    assert.deepEqual(entries.map(t=>t.description),['Run primary','Run probe']);
    assert.deepEqual(entries.map(t=>t.inputSchema.required),[['args'],['args']]);
    assert.deepEqual((await echo(both[0],{args})).args,['primary',...args]);
    assert.deepEqual((await echo(both[1],{args})).args,['probe',...args]);
    assert.equal((await exec(both[1])).isError,true);
    config.example.commands.probe.cacheTtlSec=60;
    await writeFile(file,JSON.stringify(config));
    assert.equal((await exec(both[1],{args})).isError,true);
    delete config.example.commands.probe.cacheTtlSec;
    await writeFile(file,JSON.stringify(config));
    const settings=join(dir,'mcp_settings.json');
    const cfg=JSON.parse(await readFile(settings,'utf8'));
    cfg.mcpServers.example={enabled:false};
    await writeFile(settings,JSON.stringify(cfg));
    assert.equal((await exec('example.help')).isError,true);
    assert.doesNotMatch((await c.call('get_tools')).content[0].text,/Local example/);
  } finally {
    await c.close(true);
    server.closeAllConnections();
    server.close();
  }
});

function httpClient(dir, port, preferred = 31322) {
  const child = spawn(binary, ['--http-only', '--port', String(port), '--profile-dir', dir, '--http-port', String(preferred)], {
    env: { ...env, TEMP: dir, TMP: dir, TMPDIR: dir, MCPHUB_STDIO_LOG: 'off' },
    stdio: ['ignore', 'pipe', 'pipe'], windowsHide: true,
  });
  let log = '', output = '';
  child.stdout.setEncoding('utf8').on('data', chunk => { output += chunk; });
  child.stderr.setEncoding('utf8').on('data', chunk => { log += chunk; });
  const done = once(child, 'close');
  return {
    done,
    log: () => log,
    hasToken: token => output === token + "\n",
    ready: () => eventually(async () => {
      if (!log.includes('START http://')) return false;
      const owner = JSON.parse(await readFile(join(dir, 'runtime.json'), 'utf8'));
      return owner.pid === child.pid && owner;
    }),
    async close() {
      if (child.exitCode === null && child.signalCode === null) child.kill();
      await done;
    },
  };
}

test('independent stdio and singleton HTTP, live logs and preferred port', async () => {
  const dir = await profile();
  const handles = [];
  const backend = createServer(async (req, res) => {
    res.setHeader('content-type','application/json');
    if (req.url !== '/mcp/echo') return res.end(JSON.stringify({nodeId:'fixture',appliedVersion:0,status:'ready',success:true}));
    const chunks = [];
    for await (const chunk of req) chunks.push(chunk);
    const {id,method} = JSON.parse(Buffer.concat(chunks).toString());
    if (method === 'tools/call') handles.push(req.headers['x-mcphub-state-id']);
    const result = method === 'server/discover'
      ? {resultType:'complete',supportedVersions:[modern],serverInfo:info,capabilities:{tools:{}},ttlMs:0,cacheScope:'private'}
      : {resultType:'complete',content:[{type:'text',text:'ok'}]};
    res.end(JSON.stringify({jsonrpc:'2.0',id,result}));
  });
  const port = await listen(backend);
  const blocker = createServer((req,res)=>res.end('occupied'));
  const preferred = await listen(blocker);
  const read = async file => JSON.parse(await readFile(join(dir,file+'.json'),'utf8'));
  const a = client(dir,port,{},undefined,preferred);
  let http, duplicate;
  try {
    await a.open();
    await a.request('tools/list');
    assert.equal(existsSync(join(dir,'runtime.json')),false);
    assert.equal(existsSync(join(dir,'http-token.json')),false);
    http=httpClient(dir,port,preferred);
    const first=await http.ready();
    assert.notEqual(first.port,preferred);
    const token = await read('http-token');
    await eventually(() => http.hasToken(token));
    assert.notEqual(token,(await read('credentials')).token);
    let url = 'http://127.0.0.1:'+first.port+'/mcp';
    const headers = {authorization:'Bearer '+token,'content-type':'application/json',accept:'application/json, text/event-stream'};
    let requestId = 0;
    const post = (method,params,extra={})=>fetch(url,{method:'POST',headers:{...headers,...extra},
      body:JSON.stringify({jsonrpc:'2.0',id:++requestId,method,params}),signal:AbortSignal.timeout(4000)});
    assert.equal((await post('ping',{}, {authorization:'Bearer wrong'})).status,401);
    assert.equal((await post('ping',{}, {origin:'https://example.com'})).status,403);
    const init=await post('initialize',{protocolVersion:legacy,capabilities:{},clientInfo:info});
    assert.equal(init.status,200);
    const session=init.headers.get('mcp-session-id');
    assert.ok(session);
    assert.equal((await rpc(init)).result.protocolVersion,legacy);
    const legacyHeaders={'mcp-session-id':session,'mcp-protocol-version':legacy};
    const initialized=await fetch(url,{method:'POST',headers:{...headers,...legacyHeaders},
      body:JSON.stringify({jsonrpc:'2.0',method:'notifications/initialized'})});
    assert.equal(initialized.status,202);
    const list=await post('tools/list',{},legacyHeaders);
    assert.deepEqual((await rpc(list)).result.tools.map(t=>t.name),starterTools);
    const tag = createHash('sha256').update(session).digest('hex').slice(0,8);
    const sessionHeaders = {...headers,...legacyHeaders};
    if (process.env.HUB_TEST_LONG_IDLE === '1') {
      const stream = await fetch(url,{headers:{...sessionHeaders,accept:'text/event-stream'}});
      assert.equal(stream.status,200);
      await delay(310_000);
      assert.equal((await post('ping',{},legacyHeaders)).status,200);
      await stream.body.cancel();
    }
    const ended = await fetch(url,{method:'DELETE',headers:sessionHeaders});
    assert.ok(ended.ok);
    const expired = await fetch(url+'?secret=DO_NOT_LOG',{headers:{...sessionHeaders,accept:'text/event-stream'}});
    assert.equal(expired.status,404);
    assert.equal((await post('ping',{},legacyHeaders)).status,404);
    await eventually(()=>http.log().includes('HTTP 404 POST /mcp session='+tag));
    assert.ok(http.log().includes('HTTP 200 POST /mcp session='+tag));
    assert.ok(http.log().includes('HTTP '+ended.status+' DELETE /mcp session='+tag));
    assert.ok(http.log().includes('HTTP 404 GET /mcp session='+tag));
    assert.ok(!http.log().includes(session) && !http.log().includes(token) && !http.log().includes('DO_NOT_LOG'));
    duplicate=httpClient(dir,port,preferred);
    const [exit]=await Promise.race([duplicate.done,delay(4000,-1,{ref:false}).then(()=>[-1])]);
    assert.equal(exit,0);
    assert.ok(duplicate.hasToken(token));
    assert.ok(!duplicate.log().includes(token));
    assert.ok(duplicate.log().includes('Already running (PID '+first.pid+') '+url));
    assert.deepEqual(await read('runtime'),first);
    assert.equal((await fetch(url.replace('/mcp','/wake'),{method:'POST',headers})).status,404);
    await new Promise(resolve=>blocker.close(resolve));
    await a.close(true);
    const meta={_meta:{'io.modelcontextprotocol/protocolVersion':modern,'io.modelcontextprotocol/clientInfo':info,'io.modelcontextprotocol/clientCapabilities':{}}};
    const modernHeaders={'mcp-protocol-version':modern};
    const discovery=await post('server/discover',meta,{...modernHeaders,'mcp-method':'server/discover'});
    assert.equal(discovery.status,200,await discovery.clone().text());
    assert.ok((await rpc(discovery)).result.supportedVersions.includes(modern));
    await eventually(()=>http.log().includes('STATS http_ram='));
    assert.match(http.log(),/launcher_processes=\d+/);
    assert.match(http.log(),/initialize/);
    assert.match(http.log(),/tools\/list/);
    assert.match(http.log(),/server\/discover/);
    const settings = await read('mcp_settings');
    settings.mcpServers.echo = {description:'Echo fixture'};
    await writeFile(join(dir,'mcp_settings.json'),JSON.stringify(settings));
    const beforeRestart = await post('initialize',{protocolVersion:legacy,capabilities:{},clientInfo:info,_meta:{secret:'DO_NOT_STORE'}});
    const previous = beforeRestart.headers.get('mcp-session-id');
    assert.ok(previous);
    await rpc(beforeRestart);
    const restored = {...legacyHeaders,'mcp-session-id':previous};
    assert.equal((await fetch(url,{method:'POST',headers:{...headers,...restored},
      body:JSON.stringify({jsonrpc:'2.0',method:'notifications/initialized'})})).status,202);
    const echo = async () => {
      const reply = await rpc(await post('tools/call',{name:'call',arguments:{tool:'echo.test',arguments:{}}},restored));
      assert.equal(reply.result?.content[0].text,'ok',JSON.stringify(reply));
    };
    await echo();
    assert.deepEqual(handles,[previous]);
    const records = join(dir,'http-sessions');
    const files = await readdir(records);
    assert.equal(files.length,1);
    const saved = join(records,files[0]);
    const snapshot = await readFile(saved,'utf8');
    for (const secret of [token,previous,'DO_NOT_STORE']) assert.ok(!snapshot.includes(secret));
    await http.close();
    const ageRecord = async minutes => {
      const time = new Date(Date.now() - minutes * 60_000);
      await utimes(saved,time,time);
      return (await stat(saved)).mtimeMs;
    };
    const old = await ageRecord(23 * 60);
    http=httpClient(dir,port,preferred);
    assert.equal((await http.ready()).port,preferred);
    url='http://127.0.0.1:'+preferred+'/mcp';
    const stream = await fetch(url,{headers:{...headers,...restored,accept:'text/event-stream'},signal:AbortSignal.timeout(4000)});
    assert.equal(stream.status,200);
    await stream.body.cancel();
    assert.equal((await post('ping',{},restored)).status,200);
    await rpc(await post('tools/list',{},restored));
    assert.equal((await stat(saved)).mtimeMs,old);
    const started = Date.now();
    await echo();
    assert.ok((await stat(saved)).mtimeMs >= started - 1000);
    assert.equal(await readFile(saved,'utf8'),snapshot);
    assert.deepEqual(handles,[previous,previous]);
    await http.close();
    const recent = await ageRecord(9);
    http=httpClient(dir,port,preferred);
    await http.ready();
    await Promise.all([echo(),echo()]);
    assert.equal((await stat(saved)).mtimeMs,recent);
    assert.deepEqual(handles,[previous,previous,previous,previous]);
    await http.close();
    const rotated = randomUUID().replaceAll('-','').repeat(2);
    await writeFile(join(dir,'http-token.json'),JSON.stringify(rotated));
    http=httpClient(dir,port,preferred);
    await http.ready();
    assert.equal((await post('ping',{},restored)).status,401);
    assert.equal((await post('ping',{},{...restored,authorization:'Bearer '+rotated})).status,404);
    await http.close();
    await writeFile(join(dir,'http-token.json'),JSON.stringify(token));
    await utimes(saved, new Date(0), new Date(0));
    http=httpClient(dir,port,preferred);
    await http.ready();
    assert.equal((await post('ping',{},restored)).status,404);
    assert.equal(existsSync(saved),false);
    assert.equal((await post('ping',{},legacyHeaders)).status,404);
    const fresh = await post('initialize',{protocolVersion:legacy,capabilities:{},clientInfo:info});
    const current = fresh.headers.get('mcp-session-id');
    assert.ok(current && current !== previous);
    await rpc(fresh);
    const renewed = {...sessionHeaders,'mcp-session-id':current};
    assert.equal((await fetch(url,{method:'POST',headers:renewed,
      body:JSON.stringify({jsonrpc:'2.0',method:'notifications/initialized'})})).status,202);
    assert.deepEqual((await rpc(await post('tools/list',{},renewed))).result.tools.map(t=>t.name),starterTools);
    assert.ok((await fetch(url,{method:'DELETE',headers:renewed})).ok);
    const inventory=await post('tools/call',{...meta,name:'get_tools',arguments:{}},{...modernHeaders,'mcp-method':'tools/call','mcp-name':'get_tools'});
    assert.equal(inventory.status,200,await inventory.clone().text());
    assert.ok((await rpc(inventory)).result.content.length);
    const bad=await post('tools/call',{...meta,name:'call',arguments:{tool:'missing.tool',arguments:{secret:'DO_NOT_LOG'}}},{...modernHeaders,'mcp-method':'tools/call','mcp-name':'call'});
    assert.equal((await rpc(bad)).result.isError,true);
    await eventually(()=>http.log().includes('ERROR call missing.tool'));
    assert.match(http.log(),/#1 BEGIN get_tools/);
    assert.match(http.log(),/#1 OK get_tools \d+ms/);
    if (process.env.HUB_TEST_LIVE === '1') {
      await eventually(() => http.log().split(' STATS ').length >= 3, 40000);
    }
    assert.ok(http.hasToken(token));
    assert.ok(!http.log().includes(token));
    assert.doesNotMatch(http.log(),/DO_NOT_LOG/);
  } finally {
    await duplicate?.close();
    await http?.close();
    await a.close();
    backend.close(); blocker.close();
  }
});
