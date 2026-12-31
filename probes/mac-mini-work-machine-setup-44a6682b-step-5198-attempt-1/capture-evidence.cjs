'use strict';

const fs = require('node:fs');
const path = require('node:path');
const crypto = require('node:crypto');
const assert = require('node:assert/strict');

const [scratch, destination] = process.argv.slice(2);
assert(scratch && destination, 'scratch and destination required');
const read = name => JSON.parse(fs.readFileSync(path.join(scratch, name), 'utf8'));
const trials = read('comparison.json');
const processes = read('processes.json');
assert.equal(trials.length, 16);
assert.equal(processes.length, 16);
assert(processes.every(process => process.disposition === 'exited'));
for (const trial of trials) {
  assert.equal(trial.inbound_count, 1);
  assert.equal(trial.unsupported_requests, 0);
  assert.equal(trial.duplicate_webhook_posts_after_delivery, 2);
  if (trial.mode === 'late') {
    assert.equal(trial.webhook_calls_before_delivery, 0);
    assert(trial.age_at_insertion_ms >= 180000 && trial.age_at_insertion_ms <= 180010);
  }
}
const releases = ['329', '378'].map(number => {
  const archive = fs.readFileSync(path.join(scratch, `release-${number}.zip`));
  const tag = `v2-2.0.${number}`;
  const directory = path.join(scratch, `release-${number}`, `ouro-v2-${tag}-x86_64-pc-windows-msvc`);
  return {
    tag, target: 'x86_64-pc-windows-msvc',
    archive_url: `https://github.com/ourostack/ouroboros/releases/download/${tag}/ouro-v2-${tag}-x86_64-pc-windows-msvc.zip`,
    archive_sha256: crypto.createHash('sha256').update(archive).digest('hex'),
    binaries: ['ouro-v2.exe', 'sense-imessage.exe'].map(name => ({
      name, sha256: crypto.createHash('sha256').update(fs.readFileSync(path.join(directory, name))).digest('hex'),
    })),
  };
});
const evidence = {
  assignment: '5198 independent released-binary synthetic comparison',
  platform: 'Windows x86_64', runtime: process.version,
  probe_commit: 'd7c021349a97ed968eaf04b63aa41e714440fea0',
  corrected_merge_commit: 'a440de979d455c80d9b85fe4c2d2511df0d7933e',
  versions: read('versions.json'), releases,
  method: {
    independent_fixtures: 16, late_trials_per_release: 6, normal_trials_per_release: 2,
    phases_ms: [0, 73, 211, 397, 503, 887], timing: 'performance.now: row insertion to receipt of sense.inbound over stdio',
    synthetic_history_row: 0, initial_next_row: 1, since_ms: 'fixture creation time minus 240000 ms',
    readiness: 'completed initial query responses (at least four), handshake and loopback health HTTP 200',
    normal_control: 'current-dated row plus synthetic authenticated webhook',
    late_control: 'three-minute-old row with no webhook until after delivery',
    duplicates: 'two authenticated posts of the identical row after first delivery; host acknowledges every inbound',
    duplicate_observation_ms: { late: 1600, normal: 11500 },
    safety: 'loopback synthetic servers only; no product build, installed daemon, provider, real account, message or history',
    limitation: 'not a busy-Mac or naturally late-message observation; no screenshot-capable interactive surface',
  },
  process_cleanup: {
    started: processes.length, exited: processes.filter(process => process.disposition === 'exited').length,
    termination_signals: processes.map(process => process.exit),
    note: 'Fixture shutdown requested; owned child processes still running after five seconds were terminated by exact child PID.',
  },
  trials: trials.map(trial => ({
    ...trial,
    host_frames_after_insertion: trial.host_frames_after_insertion
      .filter(item => item.frame.method === 'sense.inbound'),
  })),
};
const text = JSON.stringify(evidence, null, 2) + '\n';
assert(!/systemprofile|session-state|C:\\\\|ouro-hive|tandem-ci/.test(text),
  'public evidence must not contain private resource identifiers');
fs.writeFileSync(destination, process.platform === 'win32' ? text.replace(/\n/g, '\r\n') : text);
console.log(JSON.stringify({ evidence_trials: trials.length, exited_processes: processes.length,
  release_hashes: releases.map(release => release.archive_sha256) }));
