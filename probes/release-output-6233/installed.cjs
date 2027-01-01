const fs = require("node:fs");
const path = require("node:path");
const os = require("node:os");
const crypto = require("node:crypto");
const { spawn, spawnSync } = require("node:child_process");

const tag = process.argv[2];
const commits = {
  "v2-2.0.564": "6185727e091ed30923b49f5a55b45b39970b5d7f",
  "v2-2.0.720": "377ea25f7ca9d75c730056eb1fd6b5ac6c93b860",
};
const evidence = { tag, expected_commit: commits[tag], platform: process.platform, architecture: process.arch,
  started_utc: new Date().toISOString(), programs: [], output_closures: [], processes: [], errors: [] };
const root = fs.mkdtempSync(path.join(os.tmpdir(), "release-output-6233-"));
const home = path.join(root, "home");
fs.mkdirSync(home);
const env = { ...process.env, HOME: home, USERPROFILE: home, APPDATA: home, LOCALAPPDATA: home };
for (const key of ["GH_TOKEN", "GITHUB_TOKEN", "COPILOT_GITHUB_TOKEN", "OPENAI_API_KEY", "ANTHROPIC_API_KEY"]) delete env[key];
const scrub = (text) => String(text).split(root).join("[synthetic-root]");
// Evaluator, 2027-01-01: one minute bounds a version/help process, not product performance; these commands normally finish in seconds.
const deadlineMs = 60000;
function run(executable, args) {
  const started = Date.now();
  const result = spawnSync(executable, args, { env, cwd: root, encoding: "utf8", timeout: deadlineMs });
  evidence.processes.push({ pid: result.pid, executable: scrub(executable), exited: result.status !== null, deadline_seconds: deadlineMs / 1000 });
  if (result.error) throw result.error;
  return { exit: result.status, seconds: (Date.now() - started) / 1000, stdout: result.stdout, stderr: result.stderr };
}
async function download(name) {
  const response = await fetch(`https://github.com/ourostack/ouroboros/releases/download/${tag}/${name}`,
    { signal: AbortSignal.timeout(deadlineMs) });
  if (!response.ok) throw new Error(`Official ${name} returned HTTP ${response.status}`);
  const destination = path.join(root, name);
  fs.writeFileSync(destination, Buffer.from(await response.arrayBuffer()));
  return destination;
}
async function closeOutput(binary, after, repetition) {
  await new Promise((resolve, reject) => {
    const started = Date.now();
    const child = spawn(binary, ["help", "--json"], { env, cwd: root, stdio: ["ignore", "pipe", "pipe"] });
    const processRecord = { pid: child.pid, executable: scrub(binary), exited: false, deadline_seconds: deadlineMs / 1000 };
    evidence.processes.push(processRecord);
    let received = 0;
    let stderr = "";
    let exceeded = false;
    if (after === 0) child.stdout.destroy();
    else child.stdout.on("readable", () => {
      const chunk = child.stdout.read(after);
      if (chunk) {
        received += chunk.length;
        child.stdout.destroy();
      }
    });
    child.stderr.on("data", (data) => { stderr += data; });
    const timer = setTimeout(() => {
      exceeded = true;
      const identity = run("/bin/ps", ["-p", String(child.pid), "-o", "command="]);
      if (identity.exit !== 0 || !identity.stdout.trim().startsWith(`${binary} help --json`)) {
        reject(new Error("Owned help identity not confirmed; cleanup_pending, no process stopped"));
        return;
      }
      child.kill("SIGTERM");
    }, deadlineMs);
    child.on("error", (error) => { clearTimeout(timer); reject(error); });
    child.on("close", (exit, signal) => {
      clearTimeout(timer);
      processRecord.exited = true;
      evidence.output_closures.push({ after_bytes: after, repetition, bytes_read: received, exit, signal,
        seconds: (Date.now() - started) / 1000, deadline_exceeded: exceeded, stderr: scrub(stderr) });
      if (exceeded) reject(new Error("Owned help exceeded its recorded deadline and was stopped after identity verification"));
      else resolve();
    });
  });
}
async function main() {
  if (!commits[tag] || process.platform !== "darwin" || process.arch !== "x64") throw new Error("Only the two frozen official Intel Mac releases are in scope");
  const stem = `ouro-v2-${tag}-x86_64-apple-darwin`;
  const name = `${stem}.tar.gz`;
  const archive = await download(name);
  const sums = await download("SHA256SUMS.txt");
  const hash = crypto.createHash("sha256").update(fs.readFileSync(archive)).digest("hex");
  const expected = fs.readFileSync(sums, "utf8").split("\n").find((line) => line.includes(name))?.split(/\s+/)[0];
  if (!expected || hash !== expected) throw new Error("Official archive checksum mismatch");
  evidence.archive_sha256 = hash;
  const extracted = run("/usr/bin/tar", ["-xf", archive, "-C", root]);
  if (extracted.exit !== 0) throw new Error(`Official archive extraction failed: ${scrub(extracted.stderr)}`);
  const install = path.join(root, stem);
  for (const program of ["ouro-v2", "sense-a2a", "sense-ahp", "sense-imessage", "sense-mail", "sense-teams", "sense-telegram", "sense-voice"]) {
    const result = run(path.join(install, program), ["--version"]);
    const identity = result.stdout.trim();
    const correct = result.exit === 0 && identity.includes(program) && identity.includes(tag) && identity.includes(commits[tag]);
    evidence.programs.push({ program, exit: result.exit, seconds: result.seconds, identity, correct, stderr: scrub(result.stderr) });
    if (!correct) {
      evidence.errors.push(`Published program identity/startup failed: ${program}`);
      process.exitCode = 1;
    }
  }
  if (evidence.programs.find((item) => item.program === "ouro-v2")?.correct) {
    for (const after of [0, 64]) for (let repetition = 1; repetition <= 3; repetition++) {
      await closeOutput(path.join(install, "ouro-v2"), after, repetition);
    }
  }
}
main().catch((error) => { evidence.errors.push(scrub(error.message)); process.exitCode = 1; }).finally(() => {
  evidence.finished_utc = new Date().toISOString();
  fs.writeFileSync(path.join(__dirname, "receipt.json"), JSON.stringify(evidence, null, 2) + "\n");
});
