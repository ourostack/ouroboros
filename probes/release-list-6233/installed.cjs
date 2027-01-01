const fs = require("node:fs");
const path = require("node:path");
const os = require("node:os");
const crypto = require("node:crypto");
const { spawn, spawnSync } = require("node:child_process");

const tag = process.argv[2];
const commits = {
  "v2-2.0.591": "11275612a74b2b7844cd3e2a9e1a93fdef4a1dc3",
  "v2-2.0.684": "a3d39250b69b0320f2d8ed5ddce6795c46a4429a",
  "v2-2.0.694": "e38b312747138341822ed29781143eddf9d9f50c",
  "v2-2.0.720": "377ea25f7ca9d75c730056eb1fd6b5ac6c93b860",
};
if (!commits[tag]) throw new Error("This probe only accepts its three frozen official releases");
const windows = process.platform === "win32";
if (!windows && process.platform !== "darwin") throw new Error("Only standard Windows and Mac jobs are in scope");
const root = fs.mkdtempSync(path.join(os.tmpdir(), "release-list-6233-"));
const home = path.join(root, "home");
const evidence = {
  tag,
  expected_commit: commits[tag],
  platform: process.platform,
  architecture: process.arch,
  started_utc: new Date().toISOString(),
  programs: [],
  scenarios: [],
  errors: [],
  cleanup: [],
  processes: [],
};
const receipt = path.join(__dirname, "receipt.json");
fs.mkdirSync(home);
const cleanEnv = { ...process.env, HOME: home, USERPROFILE: home, APPDATA: home, LOCALAPPDATA: home };
for (const key of ["COPILOT_GITHUB_TOKEN", "OPENAI_API_KEY", "ANTHROPIC_API_KEY"]) delete cleanEnv[key];
const scrub = (text) => String(text).split(root).join("[synthetic-root]");
function run(executable, args, env = cleanEnv) {
  const start = Date.now();
  const result = spawnSync(executable, args, {
    env,
    cwd: root,
    encoding: "utf8",
    timeout: 60000,
    maxBuffer: 4 * 1024 * 1024,
    windowsHide: true,
  });
  if (result.error) throw result.error;
  evidence.processes.push({
    pid: result.pid,
    executable: scrub(executable),
    exited: result.status !== null,
    deadline_seconds: 60,
  });
  return { exit: result.status, seconds: (Date.now() - start) / 1000, stdout: result.stdout, stderr: result.stderr };
}
async function download(url, destination) {
  const response = await fetch(url, { signal: AbortSignal.timeout(60000) });
  if (!response.ok) throw new Error(`Official asset returned HTTP ${response.status}`);
  fs.writeFileSync(destination, Buffer.from(await response.arrayBuffer()));
}
function writeBundle(name, enabled) {
  const bundle = path.join(root, `${name}.ouro`);
  fs.mkdirSync(bundle);
  fs.writeFileSync(path.join(bundle, "agent.json"), JSON.stringify({
    name, engine: "v2", autoUpdate: enabled, senses: {},
  }) + "\n");
  return bundle;
}
function doctor(binary, bundle, scenario, env = cleanEnv) {
  const config = path.join(bundle, "agent.json");
  const before = fs.readFileSync(config);
  const result = run(binary, ["doctor", "--bundle", bundle, "--json"], env);
  const parsed = JSON.parse(result.stdout);
  const update = parsed.data?.auto_update;
  if (!update) throw new Error(`No actual update line for ${scenario}`);
  const record = {
    scenario,
    exit: result.exit,
    seconds: result.seconds,
    configuration_unchanged: before.equals(fs.readFileSync(config)),
    update: {
      ok: update.ok, unproven: update.unproven, unread: update.unread,
      says: scrub(update.says), fix: update.fix == null ? null : scrub(update.fix),
    },
    running: parsed.data?.build?.running,
  };
  evidence.scenarios.push(record);
  console.log(JSON.stringify(record));
  if (!record.configuration_unchanged) throw new Error("Doctor changed the synthetic configuration");
}
function xml(value) {
  return value.replaceAll("&", "&amp;").replaceAll("<", "&lt;").replaceAll(">", "&gt;").replaceAll('"', "&quot;");
}
function plist(label, binary, bundle, starts = true) {
  return `<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
<key>Label</key><string>${xml(label)}</string>
<key>ProgramArguments</key><array><string>${xml(binary)}</string><string>up</string><string>--bundle</string><string>${xml(bundle)}</string><string>--foreground</string><string>--synthetic</string><string>--sense-socket</string><string>${xml(path.join(root, "sense.sock"))}</string></array>
<key>RunAtLoad</key><${starts ? "true" : "false"}/><key>KeepAlive</key><false/>
</dict></plist>`;
}
function publicMetadataAdapter() {
  const folder = path.join(root, "anonymous-metadata");
  fs.mkdirSync(folder);
  const script = path.join(folder, "metadata.cjs");
  fs.writeFileSync(script, `
const args = process.argv.slice(2);
if (args.length !== 4 || args[0] !== "api" || args[1] !== "--hostname" || args[2] !== "github.com" ||
    !args[3].startsWith("/repos/ourostack/ouroboros/")) process.exit(2);
fetch("https://api.github.com" + args[3], { signal: AbortSignal.timeout(8000) })
  .then(async r => { const text = await r.text(); process.stdout.write(text); if (!r.ok) process.exitCode = 1; })
  .catch(e => { process.stderr.write(e.message); process.exitCode = 1; });
`);
  if (windows) {
    const source = path.join(folder, "metadata.rs");
    fs.writeFileSync(source, `
fn main() {
    let status = std::process::Command::new(${JSON.stringify(process.execPath)})
        .arg(${JSON.stringify(script)}).args(std::env::args().skip(1)).status().expect("start node");
    std::process::exit(status.code().unwrap_or(1));
}
`);
    const compiled = run("rustc", [source, "-o", path.join(folder, "gh.exe")], process.env);
    if (compiled.exit !== 0) throw new Error(`Anonymous metadata adapter compile failed: ${scrub(compiled.stderr)}`);
  } else {
    const shim = path.join(folder, "gh");
    fs.writeFileSync(shim, `#!/bin/sh\nexec "${process.execPath}" "${script}" "$@"\n`);
    fs.chmodSync(shim, 0o755);
  }
  const env = { ...cleanEnv, PATH: folder + path.delimiter + cleanEnv.PATH };
  delete env.GH_TOKEN;
  delete env.GITHUB_TOKEN;
  return env;
}
async function windowsLifecycle(binary) {
  for (let round = 1; round <= 3; round++) {
    const children = [];
    try {
      for (let copy = 1; copy <= 6; copy++) {
        const name = `lifecycle-${round}-${copy}`;
        const bundle = writeBundle(name, false);
        const isolatedHome = path.join(root, `${name}-home`);
        fs.mkdirSync(isolatedHome);
        const env = { ...cleanEnv, HOME: isolatedHome, USERPROFILE: isolatedHome, APPDATA: isolatedHome, LOCALAPPDATA: isolatedHome };
        const child = spawn(binary, ["up", "--bundle", bundle, "--foreground", "--synthetic", "--sense-socket", path.join(root, `${name}.sock`)], {
          env, cwd: root, windowsHide: true, stdio: ["ignore", "pipe", "pipe"],
        });
        const item = { child, bundle, env, stdout: "", stderr: "", started: Date.now(), ended: null, error: null };
        child.stdout.on("data", (data) => { item.stdout += data; });
        child.stderr.on("data", (data) => { item.stderr += data; });
        child.on("error", (error) => { item.error = error.message; });
        child.on("exit", () => { item.ended = Date.now(); });
        evidence.processes.push({ pid: child.pid, executable: scrub(binary), deadline_seconds: 600 });
        children.push(item);
      }
      const readyBy = Date.now() + 30000;
      while (Date.now() < readyBy && children.some((item) =>
        item.child.exitCode === null && item.child.signalCode === null && !item.error &&
        !fs.existsSync(path.join(item.bundle, "state", "daemon.json")))) {
        await new Promise((resolve) => setTimeout(resolve, 100));
      }
      for (const item of children) {
        const started = item.child.exitCode === null && item.child.signalCode === null &&
          fs.existsSync(path.join(item.bundle, "state", "daemon.json"));
        const status = run(binary, ["status", "--bundle", item.bundle, "--json"], item.env);
        const down = run(binary, ["down", "--bundle", item.bundle, "--json"], item.env);
        const exitedBy = Date.now() + 10000;
        while (item.ended === null && !item.error && Date.now() < exitedBy) {
          await new Promise((resolve) => setTimeout(resolve, 100));
        }
        const downResult = JSON.parse(down.stdout);
        evidence.scenarios.push({
          scenario: "windows-six-copy-lifecycle", round,
          started, daemon_exit: item.child.exitCode, daemon_exited: item.ended !== null,
          seconds: ((item.ended ?? Date.now()) - item.started) / 1000,
          status_exit: status.exit, down_exit: down.exit,
          down: {
            ok: downResult.ok, state: downResult.state, summary: downResult.summary,
            was_running: downResult.data?.was_running, postcondition: downResult.postcondition,
          },
          record_absent: !fs.existsSync(path.join(item.bundle, "state", "daemon.json")),
          startup_error: item.error ?? (started ? null : scrub(item.stderr.split("\n").find((line) => line.startsWith("ouro-v2:")) ??
            "Startup did not remain alive; raw startup logs are not retained in this bounded receipt")),
        });
      }
    } finally {
      for (const item of children) {
        if (item.child.exitCode === null && item.child.signalCode === null && !item.error) {
          const escaped = binary.replaceAll("'", "''");
          const stopped = run("powershell", ["-NoProfile", "-Command",
            `$p=Get-Process -Id ${item.child.pid} -ErrorAction Stop; if ($p.Path -ne '${escaped}') { throw 'Owned process identity changed' }; Stop-Process -Id ${item.child.pid}`]);
          if (stopped.exit !== 0) throw new Error(`Owned daemon cleanup pending: ${scrub(stopped.stderr)}`);
          const endedBy = Date.now() + 10000;
          while (item.ended === null && Date.now() < endedBy) await new Promise((resolve) => setTimeout(resolve, 100));
          evidence.cleanup.push({ scenario: "windows-six-copy-lifecycle", pid: item.child.pid, forced: true, exited: item.ended !== null });
          if (item.ended === null) throw new Error("Owned daemon exit could not be verified");
        }
      }
    }
  }
}
async function main() {
  const triple = windows ? "x86_64-pc-windows-msvc" :
    `${process.arch === "arm64" ? "aarch64" : "x86_64"}-apple-darwin`;
  const stem = `ouro-v2-${tag}-${triple}`;
  const name = stem + (windows ? ".zip" : ".tar.gz");
  const archive = path.join(root, name);
  const sums = path.join(root, "SHA256SUMS.txt");
  const base = `https://github.com/ourostack/ouroboros/releases/download/${tag}/`;
  await download(base + name, archive);
  await download(base + "SHA256SUMS.txt", sums);
  const hash = crypto.createHash("sha256").update(fs.readFileSync(archive)).digest("hex");
  const expected = fs.readFileSync(sums, "utf8").split("\n").find((line) => line.includes(name))?.split(/\s+/)[0];
  if (hash !== expected) throw new Error("Official archive checksum mismatch");
  evidence.archive_sha256 = hash;
  const extracted = run("tar", ["-xf", archive, "-C", root]);
  if (extracted.exit !== 0) throw new Error(`Archive extraction failed: ${scrub(extracted.stderr)}`);
  const install = path.join(root, stem);
  const extension = windows ? ".exe" : "";
  const binary = path.join(install, "ouro-v2" + extension);
  for (const program of ["ouro-v2", "sense-a2a", "sense-ahp", "sense-imessage", "sense-mail", "sense-teams", "sense-telegram", "sense-voice"]) {
    const result = run(path.join(install, program + extension), ["--version"]);
    const identity = result.stdout.trim();
    const correct = result.exit === 0 && identity.includes(program) && identity.includes(tag) && identity.includes(commits[tag]);
    evidence.programs.push({ program, exit: result.exit, seconds: result.seconds, identity, correct });
    console.log(JSON.stringify(evidence.programs.at(-1)));
    if (!correct) throw new Error(`Published program identity failed: ${program}`);
  }
  if (windows && ["v2-2.0.591", "v2-2.0.720"].includes(tag)) await windowsLifecycle(binary);
  doctor(binary, writeBundle("manualoff", false), "manual-off-public-release-lookup");
  evidence.public_metadata_adapter = "Separate anonymous public HTTP adapter, not official gh; no saved login, credential or invented release metadata";
  doctor(binary, writeBundle("anonymous", false), "manual-off-anonymous-public-metadata", publicMetadataAdapter());
  const noLookup = { ...cleanEnv, PATH: "" };
  delete noLookup.GH_TOKEN;
  delete noLookup.GITHUB_TOKEN;
  doctor(binary, writeBundle("unreachable", false), "manual-off-gh-unavailable", noLookup);
  if (windows) {
    evidence.scenarios.push({ scenario: "native-launchd", outcome: "not applicable on Windows" });
    return;
  }
  const bundle = writeBundle("startup", true);
  doctor(binary, bundle, "startup-job-missing");
  const uid = run("/usr/bin/id", ["-u"]).stdout.trim();
  const domain = `gui/${uid}`;
  const label = "bot.ouro.v2.startup";
  const folder = path.join(home, "Library", "LaunchAgents");
  fs.mkdirSync(folder, { recursive: true });
  const jobFile = path.join(folder, label + ".plist");
  const alternate = path.join(root, "alternate-install");
  fs.mkdirSync(alternate);
  const wrongBinary = path.join(alternate, "ouro-v2");
  fs.copyFileSync(binary, wrongBinary);
  const wrongBundle = writeBundle("other", true);
  for (const [scenario, executable, selectedBundle] of [
    ["startup-job-matching", binary, bundle],
    ["startup-job-wrong-executable", wrongBinary, bundle],
    ["startup-job-wrong-bundle", binary, wrongBundle],
  ]) {
    fs.writeFileSync(jobFile, plist(label, executable, selectedBundle));
    const loaded = run("/bin/launchctl", ["bootstrap", domain, jobFile]);
    if (loaded.exit !== 0) {
      evidence.scenarios.push({ scenario, outcome: "could not load synthetic job", exit: loaded.exit, detail: scrub(loaded.stderr) });
      continue;
    }
    try {
      let actual = run("/bin/launchctl", ["print", `${domain}/${label}`]);
      if (actual.exit !== 0) throw new Error("Synthetic job was not actually loaded");
      const deadline = Date.now() + 15000;
      while (!/\bpid = \d+/.test(actual.stdout) && Date.now() < deadline) {
        await new Promise((resolve) => setTimeout(resolve, 250));
        actual = run("/bin/launchctl", ["print", `${domain}/${label}`]);
      }
      evidence.scenarios.push({
        scenario: scenario + "-actual-launchd-state",
        loaded: actual.exit === 0,
        running_pid_present: /\bpid = \d+/.test(actual.stdout),
      });
      doctor(binary, bundle, scenario);
      if (scenario === "startup-job-matching") {
        fs.writeFileSync(jobFile, plist(label, wrongBinary, bundle));
        doctor(binary, bundle, "startup-job-plist-changed-after-loading");
      }
    } finally {
      const removed = run("/bin/launchctl", ["bootout", `${domain}/${label}`]);
      let absent = run("/bin/launchctl", ["print", `${domain}/${label}`]);
      // Evaluator, 2027-01-01: bootout is asynchronous. Reuse one command's 60-second safety budget, not a product-speed assertion.
      const cleanupBy = Date.now() + 60000;
      while (removed.exit === 0 && absent.exit === 0 && Date.now() < cleanupBy) {
        await new Promise((resolve) => setTimeout(resolve, 250));
        absent = run("/bin/launchctl", ["print", `${domain}/${label}`]);
      }
      evidence.cleanup.push({ scenario, bootout_exit: removed.exit, job_absent: absent.exit !== 0 });
      if (removed.exit !== 0 || absent.exit === 0) throw new Error("Owned synthetic job cleanup failed");
    }
  }
}
main().catch((error) => {
  evidence.errors.push(scrub(error.message));
  process.exitCode = 1;
}).finally(() => {
  evidence.finished_utc = new Date().toISOString();
  fs.writeFileSync(receipt, JSON.stringify(evidence, null, 2) + "\n");
  console.log(`Receipt: ${receipt}`);
});
