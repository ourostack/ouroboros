const fs = require("node:fs");
const path = require("node:path");
const net = require("node:net");
const { spawn, execFileSync } = require("node:child_process");
const [pkg, work, benchPath] = process.argv.slice(2);
const identity = require(path.join(pkg, "dist/heart/identity.js"));
const providers = require(path.join(pkg, "dist/heart/provider-credentials.js"));
const version = JSON.parse(fs.readFileSync(path.join(pkg, "package.json"), "utf8")).version;
identity.setAgentName("pip");
const root = identity.getAgentRoot("pip");
const habits = path.join(root, "habits");
const socket = path.join(work, "habit.sock");
const sleep = (ms) => new Promise((resolve) => setTimeout(resolve, ms));
let daemon, model, vault;

async function until(test, ms) {
  const end = Date.now() + ms;
  while (Date.now() < end) { if (await test()) return true; await sleep(500); }
  return false;
}

function counts(name) {
  const file = path.join(work, name + ".log");
  const lines = fs.existsSync(file) ? fs.readFileSync(file, "utf8").split("\n") : [];
  return { starts: lines.filter((line) => line === "start").length, ends: lines.filter((line) => line === "end").length };
}

function killOwnedTree(child) {
  if (!child || child.exitCode !== null || child.signalCode !== null) return;
  const pairs = execFileSync("ps", ["-axo", "pid=,ppid="], { encoding: "utf8" }).trim().split("\n").map((line) => line.trim().split(/\s+/).map(Number));
  const owned = [child.pid];
  for (let i = 0; i < owned.length; i++) for (const [pid, parent] of pairs) if (parent === owned[i] && !owned.includes(pid)) owned.push(pid);
  for (const pid of owned.reverse()) {
    try { process.kill(pid, "SIGKILL"); } catch (error) { if (error.code !== "ESRCH") throw error; }
  }
}

async function start(label) {
  if (fs.existsSync(socket)) fs.unlinkSync(socket);
  const fd = fs.openSync(path.join(work, label + ".daemon.log"), "a");
  daemon = spawn(process.execPath, [path.join(pkg, "dist/heart/daemon/daemon-entry.js"), "--socket", socket], {
    cwd: process.env.HOME, env: process.env, stdio: ["ignore", fd, fd],
  });
  fs.closeSync(fd);
  const responsive = await until(() => new Promise((resolve) => {
    const client = net.connect(socket);
    client.once("connect", () => { client.destroy(); resolve(true); });
    client.once("error", () => resolve(false));
  }), 30000);
  console.log(JSON.stringify({ version, label, responsive }));
  if (!responsive) throw new Error("The habit daemon did not answer its own socket");
}

function writeHabit(name, cadence, duration, created) {
  const log = JSON.stringify(path.join(work, name + ".log"));
  fs.writeFileSync(path.join(habits, name + ".md"), `---\ntitle: ${name}\ncadence: "${cadence}"\nstatus: active\nlastRun: null\ncreated: ${created}\n---\n\nRUN900000 echo start >> ${log}; sleep ${duration}; echo end >> ${log} ENDRUN\n`);
}

async function main() {
  if (benchPath) {
    const bench = require(benchPath);
    vault = await bench.startFakeVault("edgebench@ouro.bot", "Benchmark1!");
    const { vaultState } = bench.seedAgent(process.env.HOME, "http://127.0.0.1:9099", vault.url);
    const record = providers.createProviderCredentialRecord({
      provider: "anthropic", credentials: { apiKey: "SYNTHETIC_ANTHROPIC_KEY" },
      config: { baseUrl: "http://127.0.0.1:9099" }, provenance: { source: "manual" },
    });
    const item = vaultState.items[0];
    vaultState.items = [{ ...item, id: "provider-anthropic", name: "providers/anthropic",
      login: { username: "anthropic", password: JSON.stringify({ schemaVersion: 1, kind: "provider-credential", ...record }), uris: [] } }];
    vault.setItems(vaultState.items);
    const bin = path.join(work, "bin"), statePath = path.join(work, "vault.json"), unlockPath = path.join(work, "unlock.json");
    fs.mkdirSync(bin);
    fs.writeFileSync(statePath, JSON.stringify(vaultState));
    fs.writeFileSync(unlockPath, JSON.stringify({ [`ouro.vault:${vault.url}:edgebench@ouro.bot`]: "Benchmark1!" }));
    bench.writeFakes(bin, statePath, unlockPath);
    process.env.PATH = bin + path.delimiter + process.env.PATH;
    process.env.OURO_BW_BINARY = path.join(bin, "bw");
    const at = new Date().toISOString();
    fs.writeFileSync(path.join(root, "friends", "00000000-0000-4000-8000-0000000000aa.json"), JSON.stringify({
      id: "00000000-0000-4000-8000-0000000000aa", name: "Robin Example", role: "primary", trustLevel: "family",
      connections: [], externalIds: [], tenantMemberships: [], toolPreferences: {}, notes: {}, totalTokens: 0,
      createdAt: at, updatedAt: at, schemaVersion: 1,
    }));
  }
  fs.mkdirSync(habits, { recursive: true });
  fs.mkdirSync(path.join(root, "psyche"), { recursive: true });
  for (const name of ["SOUL", "IDENTITY", "LORE", "TACIT", "ASPIRATIONS"]) fs.writeFileSync(path.join(root, "psyche", name + ".md"), "A synthetic verification agent.\n");
  const file = path.join(root, "agent.json");
  const config = JSON.parse(fs.readFileSync(file, "utf8"));
  delete config.privateRuntime;
  config.outward = config.inner = config.humanFacing = config.agentFacing = { provider: "anthropic", model: "claude-opus-4-6" };
  fs.writeFileSync(file, JSON.stringify(config));
  if (!benchPath) await providers.upsertProviderCredential({
    agentName: "pip", provider: "anthropic",
    credentials: { apiKey: "SYNTHETIC_ANTHROPIC_KEY" }, config: { baseUrl: "http://127.0.0.1:9099" }, provenance: { source: "manual" },
  });
  model = spawn(process.execPath, [path.join(work, "model.cjs")], { cwd: work, env: process.env, stdio: "ignore" });
  const answers = await until(async () => { try { return (await fetch("http://127.0.0.1:9099/health")).ok; } catch (error) { if (error.cause?.code === "ECONNREFUSED") return false; throw error; } }, 10000);
  if (!answers) throw new Error("The local synthetic model did not start");
  const past = new Date(Date.now() - 10 * 60000);
  const weekly = `${past.getUTCMinutes()} ${past.getUTCHours()} * * ${past.getUTCDay()}`;
  const created = new Date(Date.now() - 8 * 86400000).toISOString();
  writeHabit("quick", weekly, 1, created);
  writeHabit("slow", weekly, 45, created);
  await start("weekly-first");
  // Match the original report's seven-minute observation, rather than infer a missed firing from a unit test.
  const started = await until(() => counts("slow").starts >= 1, 420000);
  if (started) {
    await until(() => counts("quick").ends >= 1, 60000);
    killOwnedTree(daemon); await sleep(2000);
    await start("weekly-restarted");
    const completed = await until(() => counts("slow").ends >= 1, 90000);
    await sleep(10000);
    console.log(JSON.stringify({ version, case: "weekly-missed-interrupted-completed", completed, quick: counts("quick"), slow: counts("slow") }));
  } else console.log(JSON.stringify({ version, case: "weekly-missed-interrupted-completed", started: false, observedSeconds: 420, quick: counts("quick"), slow: counts("slow") }));
  killOwnedTree(daemon); await sleep(2000);
  for (const name of ["quick", "slow"]) fs.unlinkSync(path.join(habits, name + ".md"));
  writeHabit("interval", "5m", 45, new Date(Date.now() - 11 * 60000).toISOString());
  await start("interval-first");
  if (await until(() => counts("interval").starts >= 1, 30000)) {
    killOwnedTree(daemon); await sleep(2000); await start("interval-second");
    if (await until(() => counts("interval").starts >= 2, 60000)) {
      killOwnedTree(daemon); await sleep(2000); await start("interval-third");
      await sleep(10000);
      console.log(JSON.stringify({ version, case: "interval-after-two-interruptions", ...counts("interval") }));
      const completed = await until(() => counts("interval").ends >= 1, 420000);
      await sleep(10000);
      console.log(JSON.stringify({ version, case: "interval-next-due-completion", completed, ...counts("interval") }));
    } else console.log(JSON.stringify({ version, case: "interval-second-attempt-not-seen", ...counts("interval") }));
  } else console.log(JSON.stringify({ version, case: "interval-first-attempt-not-seen", ...counts("interval") }));
  const logFiles = fs.readdirSync(work).filter((name) => name.endsWith(".daemon.log"));
  const records = logFiles.flatMap((name) => fs.readFileSync(path.join(work, name), "utf8").split("\n"));
  console.log(JSON.stringify({ version, duplicateWakes: records.filter((line) => /duplicate/i.test(line)).length }));
}

main().catch((error) => {
  console.error(String(error));
  for (const name of fs.readdirSync(work).filter((name) => name.endsWith(".daemon.log"))) console.error(fs.readFileSync(path.join(work, name), "utf8").split("\n").slice(-12).join("\n"));
  process.exitCode = 1;
}).finally(() => {
  killOwnedTree(daemon); killOwnedTree(model);
  if (vault) vault.server.close();
});
