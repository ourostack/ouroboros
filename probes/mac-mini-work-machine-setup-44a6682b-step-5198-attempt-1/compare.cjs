'use strict';

// Black-box evaluation only: no product imports, build, installed daemon or external messaging.
const fs = require('node:fs');
const path = require('node:path');
const http = require('node:http');
const readline = require('node:readline');
const { spawn, spawnSync } = require('node:child_process');
const { performance } = require('node:perf_hooks');
const assert = require('node:assert/strict');

const [scratch, oldDirectory, newDirectory] = process.argv.slice(2);
assert(scratch && oldDirectory && newDirectory, 'scratch and two extracted release directories required');
const resultPath = path.join(scratch, 'comparison.json');
const resourcesPath = path.join(scratch, 'processes.json');
const processes = [];
const results = [];
const sleep = ms => new Promise(resolve => setTimeout(resolve, ms));
const exe = name => name + (process.platform === 'win32' ? '.exe' : '');
const version = binary => {
  const run = spawnSync(binary, ['--version'], { encoding: 'utf8', timeout: 5000 });
  assert.equal(run.status, 0, run.stderr);
  return run.stdout.trim();
};
const row = (id, age, text) => ({
  originalROWID: id, guid: `synthetic-${id}`, text, isFromMe: false,
  handle: { address: '+15550199' }, chats: [{ guid: 'any;-;+15550199' }],
  attachments: [], dateCreated: Date.now() - age,
});
const listen = server => new Promise((resolve, reject) => {
  server.once('error', reject);
  server.listen(0, '127.0.0.1', () => resolve(server.address().port));
});
const close = server => new Promise(resolve => {
  server.closeAllConnections();
  server.close(resolve);
});
async function until(predicate, milliseconds, description) {
  const deadline = performance.now() + milliseconds;
  while (!predicate()) {
    if (performance.now() >= deadline) throw new Error(description);
    await sleep(10);
  }
}
function saveResources() {
  fs.writeFileSync(resourcesPath, JSON.stringify(processes, null, 2) + '\n');
}
async function trial(directory, tag, index, mode, phaseMs) {
  const name = `${tag}-${mode}-${index}`;
  const fixture = path.join(scratch, name);
  fs.mkdirSync(fixture);
  const staging = path.join(fixture, 'staging');
  fs.mkdirSync(staging);
  for (const name of ['token', 'password', 'webhook-secret']) {
    fs.writeFileSync(path.join(fixture, name), `synthetic-${name}\n`);
  }
  fs.writeFileSync(path.join(staging, 'catch-up.json'),
    JSON.stringify({ next_row: 1, since_ms: Date.now() - 240000 }));
  const rows = [row(0, 300000, 'synthetic pre-existing history')];
  const queries = [];
  const unsupported = [];
  const wire = [];
  const inbounds = [];
  let inserted;
  let child;
  let watchdog;
  let resource;
  let bb;
  let stopping = false;
  let childError;
  let exited = false;
  let stderr = '';
  let handshake;
  const hostKeys = new Set();
  const server = http.createServer(async (request, response) => {
    let body = '';
    for await (const part of request) body += part;
    const url = new URL(request.url, 'http://127.0.0.1');
    const reply = data => {
      response.setHeader('Content-Type', 'application/json');
      response.end(JSON.stringify(data));
    };
    if (url.searchParams.get('password') !== 'synthetic-password') {
      unsupported.push({ method: request.method, path: url.pathname, reason: 'wrong password' });
      response.statusCode = 401;
      return reply({ status: 401 });
    }
    if (request.method === 'POST' && url.pathname === '/api/v1/message/query') {
      let ask;
      try { ask = JSON.parse(body); } catch (error) {
        unsupported.push({ reason: String(error) });
        response.statusCode = 400;
        return reply({ status: 400 });
      }
      let found = [...rows];
      const statement = ask.where?.[0]?.statement;
      const args = ask.where?.[0]?.args;
      const allowed = [
        'message.ROWID >= :row',
        'message.ROWID >= :row AND message.ROWID <= :end',
        'message.ROWID IN (SELECT ROWID FROM message WHERE ROWID >= :row ORDER BY ROWID LIMIT :rows)',
      ];
      if (statement !== undefined && !allowed.includes(statement)) {
        unsupported.push({ reason: 'unsupported query', ask });
        response.statusCode = 400;
        return reply({ status: 400 });
      }
      if (args) {
        found = found.filter(message => message.originalROWID >= args.row &&
          (args.end === undefined || message.originalROWID <= args.end));
        if (args.rows !== undefined) {
          found.sort((a, b) => a.originalROWID - b.originalROWID);
          found = found.slice(0, args.rows);
        }
      }
      if (ask.with?.includes('chat')) found = found.filter(message => message.chats.length);
      found.sort((a, b) => a.dateCreated - b.dateCreated);
      if (ask.sort !== 'ASC') found.reverse();
      const total = found.length;
      found = found.slice(0, ask.limit);
      queries.push({ elapsed_ms: inserted === undefined ? null : performance.now() - inserted,
        ask, returned: found.map(message => message.guid) });
      return reply({ status: 200, data: found, metadata: {
        offset: 0, limit: ask.limit, total, count: found.length,
      } });
    }
    if (request.method === 'GET' && url.pathname.startsWith('/api/v1/message/')) {
      const guid = decodeURIComponent(url.pathname.slice('/api/v1/message/'.length));
      const message = rows.find(message => message.guid === guid);
      if (message) return reply({ status: 200, data: message });
    }
    if (request.method === 'GET' && url.pathname === '/api/v1/server/info') {
      return reply({ status: 200, data: { server_version: '1.9.9', private_api: true } });
    }
    if (request.method === 'GET' && url.pathname === '/api/v1/icloud/account') {
      return reply({ status: 200, data: { apple_id: 'synthetic@example.invalid',
        active_alias: 'synthetic@example.invalid', vetted_aliases: [] } });
    }
    unsupported.push({ method: request.method, path: url.pathname });
    response.statusCode = 404;
    reply({ status: 404, error: 'unsupported synthetic endpoint' });
  });
  const port = await listen(server);
  const reservation = http.createServer();
  const webhookPort = await listen(reservation);
  await close(reservation);
  try {
    bb = `http://127.0.0.1:${port}`;
    const binary = path.join(directory, exe('sense-imessage'));
    child = spawn(binary, [
      '--stdio', '--token-file', path.join(fixture, 'token'),
      '--password-file', path.join(fixture, 'password'),
      '--webhook-secret-file', path.join(fixture, 'webhook-secret'),
      '--listen', `127.0.0.1:${webhookPort}`, '--server-url', bb,
      '--staging-dir', staging, '--allow-loopback-http',
    ], { stdio: ['pipe', 'pipe', 'pipe'] });
    resource = { pid: child.pid, binary, fixture, started_utc: new Date().toISOString(),
      deadline_utc: new Date(Date.now() + 75000).toISOString(), disposition: 'running' };
    processes.push(resource);
    saveResources();
    child.on('error', error => { childError = error; });
    const exit = new Promise(resolve => child.once('exit', (code, signal) => {
      exited = true;
      resource.exit = { code, signal };
      resource.disposition = 'exited';
      resource.exited_utc = new Date().toISOString();
      saveResources();
      resolve();
    }));
    watchdog = setTimeout(() => {
      childError = new Error('owned fixture process reached its 75-second deadline');
      if (!exited) child.kill();
    }, 75000);
    child.stderr.on('data', data => { stderr += data; });
    const send = object => child.stdin.write(JSON.stringify(object) + '\n');
    readline.createInterface({ input: child.stdout }).on('line', line => {
      const received = performance.now();
      let frame;
      try { frame = JSON.parse(line); } catch (error) {
        childError = error;
        return;
      }
      wire.push({ elapsed_ms: inserted === undefined ? null : received - inserted, frame });
      if (frame.method === 'sense.handshake') {
        handshake = frame.params;
        assert.equal(handshake.token, 'synthetic-token');
        send({ jsonrpc: '2.0', id: frame.id, result: {
          agent_id: 'synthetic-evaluator', session_nonce: 'synthetic-nonce',
          limits: { max_inflight: 16, max_frame_bytes: 1048576,
            max_media_bytes: 26214400, heartbeat_interval_ms: 15000 },
          paused: false, outbound_recovery: true,
        } });
      } else if (frame.method === 'sense.inbound') {
        const key = frame.params.idempotency_key;
        const duplicate = hostKeys.has(key);
        hostKeys.add(key);
        inbounds.push({ elapsed_ms: received - inserted, duplicate, params: frame.params });
        send({ jsonrpc: '2.0', id: frame.id,
          result: { accepted: true, duplicate, seq: hostKeys.size } });
      }
    });
    await until(() => handshake || childError || exited, 10000, 'no handshake');
    assert(!childError && !exited, String(childError || stderr));
    await until(() => queries.length >= 4 || childError || exited, 35000, 'initial empty pass missing');
    assert(!childError && !exited, String(childError || stderr));
    const health = await fetch(`http://127.0.0.1:${webhookPort}/health`);
    assert.equal(health.status, 200, 'fixture sense health endpoint must be responsive');
    await sleep(phaseMs);
    const message = row(1, mode === 'late' ? 180000 : 0, `synthetic ${mode} text ${index}`);
    inserted = performance.now();
    rows.push(message);
    const insertionUtc = new Date().toISOString();
    let webhookCalls = 0;
    const post = async () => {
      webhookCalls++;
      const response = await fetch(`http://127.0.0.1:${webhookPort}/webhook`, {
        method: 'POST', headers: { 'Content-Type': 'application/json',
          'X-BlueBubbles-Secret': 'synthetic-webhook-secret' },
        body: JSON.stringify({ type: 'new-message', data: message }),
      });
      assert.equal(response.status, 200, await response.text());
    };
    if (mode === 'normal') await post();
    await until(() => inbounds.length || childError || exited, 15000, 'no delivery in 15 seconds');
    assert(!childError && !exited, String(childError || stderr));
    assert.equal(inbounds[0].params.idempotency_key, 'bb:msg:synthetic-1');
    assert.equal(inbounds[0].params.content_blocks[0].text, message.text);
    const deliveryMs = inbounds[0].elapsed_ms;
    const silentWebhookCallsAtDelivery = webhookCalls;
    await post();
    await post();
    // The normal control also crosses the old build's next catch-up scan.
    await sleep(mode === 'normal' ? 11500 : 1600);
    assert.equal(inbounds.length, 1, 'duplicate webhook or catch-up must not redeliver');
    assert.equal(unsupported.length, 0, JSON.stringify(unsupported));
    const observation = {
      tag, index, mode, phase_ms: phaseMs, insertion_utc: insertionUtc,
      age_at_insertion_ms:  Date.parse(insertionUtc) - message.dateCreated,
      delivery_ms: deliveryMs, within_two_seconds: deliveryMs <= 2000,
      inbound_count: inbounds.length, webhook_calls_before_delivery: silentWebhookCallsAtDelivery,
      duplicate_webhook_posts_after_delivery: 2, unsupported_requests: unsupported.length,
      query_count: queries.length, handshake_version: handshake.version,
      queries_after_insertion: queries.filter(query => query.elapsed_ms !== null),
      host_frames_after_insertion: wire.filter(item => item.elapsed_ms !== null),
    };
    results.push(observation);
    fs.writeFileSync(resultPath, JSON.stringify(results, null, 2) + '\n');
    console.log(JSON.stringify({ tag, mode, index, delivery_ms: deliveryMs,
      within_two_seconds: deliveryMs <= 2000, inbound_count: inbounds.length }));
    stopping = true;
    send({ jsonrpc: '2.0', id: 9000, method: 'sense.shutdown',
      params: { nonce: 'synthetic-nonce', seq: 1 } });
    await Promise.race([exit, sleep(5000)]);
    if (!exited) {
      resource.disposition = 'shutdown-timeout';
      saveResources();
      child.kill();
      await Promise.race([exit, sleep(5000)]);
    }
    assert(exited, 'owned child cleanup pending');
  } finally {
    clearTimeout(watchdog);
    if (child && !exited) {
      stopping = true;
      child.kill();
      await until(() => exited, 5000, 'owned fixture child did not exit');
    }
    await close(server);
    fs.writeFileSync(path.join(fixture, 'queries.json'), JSON.stringify({ queries, unsupported }, null, 2) + '\n');
    fs.writeFileSync(path.join(fixture, 'host-wire.json'), JSON.stringify(wire, null, 2) + '\n');
    fs.writeFileSync(path.join(fixture, 'stderr.jsonl'), stderr);
    assert(stopping || !resource || exited, 'fixture still active');
  }
}

(async () => {
  const verified = [oldDirectory, newDirectory].map(directory => ({
    engine: version(path.join(directory, exe('ouro-v2'))),
    sense: version(path.join(directory, exe('sense-imessage'))),
  }));
  assert.match(verified[0].engine, /v2-2\.0\.329 \(88226860c9140b8c3bdf36766959dca3b8323094\)/);
  assert.match(verified[0].sense, /v2-2\.0\.329 \(88226860c9140b8c3bdf36766959dca3b8323094\)/);
  assert.match(verified[1].engine, /v2-2\.0\.378 \(d85569f8a17beaafcb2756fac7d2499f9f7e9c89\)/);
  assert.match(verified[1].sense, /v2-2\.0\.378 \(d85569f8a17beaafcb2756fac7d2499f9f7e9c89\)/);
  fs.writeFileSync(path.join(scratch, 'versions.json'), JSON.stringify(verified, null, 2) + '\n');
  for (const [directory, tag] of [[oldDirectory, 'v2-2.0.329'], [newDirectory, 'v2-2.0.378']]) {
    for (const [index, phase] of [0, 73, 211, 397, 503, 887].entries()) {
      await trial(directory, tag, index + 1, 'late', phase);
    }
    for (let index = 1; index <= 2; index++) await trial(directory, tag, index, 'normal', 100);
  }
  assert(results.filter(result => result.tag === 'v2-2.0.329' && result.mode === 'late')
    .some(result => !result.within_two_seconds), 'baseline did not reproduce failure');
  assert(results.filter(result => result.tag === 'v2-2.0.378' && result.mode === 'late')
    .every(result => result.within_two_seconds), 'released build missed the two-second budget');
  assert(results.filter(result => result.mode === 'normal').every(result => result.within_two_seconds),
    'normal arrival regression');
  console.log('All fixture processes exited; comparison assertions passed.');
})().catch(error => {
  console.error(error.stack);
  process.exitCode = 1;
});
