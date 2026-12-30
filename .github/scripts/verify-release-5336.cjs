const fs = require("node:fs");
const os = require("node:os");
const path = require("node:path");
const { spawn } = require("node:child_process");

const [suite, version, pkg] = process.argv.slice(2);
const work = fs.mkdtempSync(path.join(os.tmpdir(), "released-5336-"));
const actual = JSON.parse(fs.readFileSync(path.join(pkg, "package.json"), "utf8")).version;
if (actual !== version) throw new Error("Installed release does not match the requested version");
console.log(JSON.stringify({ suite, version, installedVersion: actual }));

function scrub(text) {
  for (const prefix of [pkg, work, process.env.RUNNER_TEMP, process.env.GITHUB_WORKSPACE, os.homedir()].filter(Boolean).sort((a, b) => b.length - a.length)) {
    text = text.split(prefix).join("<isolated>");
  }
  return text.replace(/\/tmp\/[^\s"'<>]+/g, "<temporary>").replace(/\/home\/[^\s"'<>]+/g, "<home>");
}

async function fixture(sha, file, name = path.basename(file)) {
  const response = await fetch(`https://raw.githubusercontent.com/ourostack/ouroboros/${sha}/${file}`);
  if (!response.ok) throw new Error(`Public proof fixture could not be read: ${response.status}`);
  const target = path.join(work, name);
  fs.writeFileSync(target, await response.text());
  return target;
}

function run(command, args, env = {}, cwd = work) {
  return new Promise((resolve, reject) => {
    const child = spawn(command, args, { cwd, env: { ...process.env, ...env }, stdio: ["ignore", "pipe", "pipe"] });
    let stdout = "", stderr = "";
    child.stdout.on("data", (chunk) => { stdout += chunk; });
    child.stderr.on("data", (chunk) => { stderr += chunk; });
    child.once("error", reject);
    child.once("close", (code, signal) => resolve({ code, signal, stdout, stderr }));
  });
}

function isolation() {
  const home = fs.mkdtempSync(path.join(work, "home-"));
  const tmp = fs.mkdtempSync(path.join(work, "tmp-"));
  return { HOME: home, USERPROFILE: home, TMPDIR: tmp, TEMP: tmp, TMP: tmp };
}

async function minimax(selected) {
  const file = await fixture("fd66f1595169bb6f423c6ff6d2329ec3fa2e125a", "case.mjs");
  let source = fs.readFileSync(file, "utf8");
  source = source.replace('  exact: { parts: [EXACT], bad: true },', `  exact: { parts: [EXACT], bad: true },
  "ok-inline": { parts: ['An example is ' + String.fromCharCode(96) + '<invoke name="media_queue"></invoke>' + String.fromCharCode(96) + '.'] },
  "ok-fenced": { parts: [String.fromCharCode(96).repeat(3) + '\\n<invoke name="media_queue"></invoke>\\n' + String.fromCharCode(96).repeat(3)] },
  "bare-split": { parts: ['<inv', 'oke name="media_queue">', '</invoke>'], bad: true },`);
  source = source.replace('  "cut-off": {', '  "bare-cutoff": { parts: [\'<invoke name="media_queue\'], bad: true },\n  "cut-off": {');
  fs.writeFileSync(file, source);
  const rows = [];
  for (const setup of ["telegram", "mcp", "telegram-fallback", "telegram-notools"]) {
    for (const text of selected || ["exact", "bare-invoke", "bare-split", "inside-settle", "inside-speak", "one-char-chunks", "ok-prose", "ok-inline", "ok-fenced"]) {
      if (setup.includes("notools") && text.startsWith("inside-")) continue;
      const result = await run(process.execPath, [file, pkg, setup, "corrected", text], isolation());
      const line = result.stdout.split("\n").find((value) => value.startsWith("@@"));
      if (!line) throw new Error(`No completed result for ${setup}/${text}: ${scrub(result.stderr)}`);
      const row = { version, ...JSON.parse(line.slice(2)) };
      rows.push(row);
      console.log(scrub(JSON.stringify(row)));
    }
  }
  for (const text of selected || ["exact", "bare-invoke", "inside-settle"]) {
    const result = await run(process.execPath, [file, pkg, "telegram", "repeat", text], isolation());
    const line = result.stdout.split("\n").find((value) => value.startsWith("@@"));
    if (!line) throw new Error("Retry-exhaustion scenario did not finish");
    const row = { version, ...JSON.parse(line.slice(2)) };
    rows.push(row);
    console.log(scrub(JSON.stringify(row)));
  }
  console.log(JSON.stringify({ completed: rows.length, errors: rows.filter((row) => row.error || row.timeout).length }));
  if (rows.some((row) => row.error || row.timeout)) process.exitCode = 1;
}

async function daemon() {
  const sha = "f18602cafd8c38bc503089f0d4d7e52e097a4fe6";
  const bench = await fixture(sha, ".github/scripts/edge-benchmark.cjs");
  await fixture(sha, "scripts/release-paths.cjs");
  fs.writeFileSync(bench, fs.readFileSync(bench, "utf8").replace('require("../../scripts/release-paths.cjs")', 'require("./release-paths.cjs")'));
  fs.appendFileSync(bench, "\nObject.assign(module.exports, { writeFakes, startFakeVault, seedAgent });\n");
  await fixture(sha, ".github/scripts/edge-benchmark-cli.cjs");
  const file = await fixture(sha, ".github/scripts/see-3898.cjs");
  let source = fs.readFileSync(file, "utf8");
  source = source.replace('await look("after the cold start", 75)', 'await look("after the cold start", 18)');
  source = source.replace('await look("after the restart", 45)', 'await look("after the restart", 18)');
  source = source.replace('await look("after it came back", 30)', 'await look("after it came back", 5)');
  source = source.replace("const all = {", `const all = {
  "verify: checks, restart and recovery": { main: "limit", fallback: true, restart: true, comesBack: true },
  "verify: midrun main then backup fail": { main: "ok", fallback: true, midRun: "credit", backupThenOut: true, comesBack: true },
  "verify: midrun failure without backup": { main: "ok", midRun: "credit" },`);
  source = source.replace('  await say("are you there?")', `  await say("are you there?")
  if (opts.midRun) {
    state.anthropic = opts.midRun;
    await say("after the main stops answering");
    const r = await cli(["status", "--agent", AGENT]);
    console.log("STATUS_AFTER_MIDRUN", r.out, r.err);
  }
  if (opts.backupThenOut) {
    state.copilot = "quota";
    await say("after both providers stop answering");
    const r = await cli(["status", "--agent", AGENT]);
    console.log("STATUS_AFTER_BOTH_FAIL", r.out, r.err);
  }`);
  source = source.replace('    await say("and now?")', `    state.copilot = "ok";
    const refreshed = await cli(["provider", "refresh", "--agent", AGENT]);
    console.log("RECOVERY_REFRESH", refreshed.code, refreshed.out, refreshed.err);
    for (const lane of ["outward", "inner"]) {
      const checked = await cli(["check", "--agent", AGENT, "--lane", lane]);
      console.log("RECOVERY_CHECK", lane, checked.code, checked.out, checked.err);
    }
    await say("and now?");
    const recovered = await cli(["status", "--agent", AGENT]);
    console.log("STATUS_AFTER_RECOVERY", recovered.out, recovered.err);`);
  source = source.replace('const s = await cli(["status"], null, 60_000)', 'const s = await cli(["status", "--agent", AGENT], null, 60_000)');
  source = source.replace('  await say("are you there?")', `  await say("are you there?")
  if (await connects(socket)) {
    for (const lane of ["outward", "inner"]) {
      const checked = await cli(["check", "--agent", AGENT, "--lane", lane], null, 60000)
      const status = await cli(["status", "--agent", AGENT], null, 60000)
      const json = await cli(["status", "--json"], null, 60000)
      console.log("CHECK", lane, checked.code, checked.out, checked.err)
      console.log("STATUS_AFTER_CHECK", lane, status.out, status.err)
      console.log("JSON_AFTER_CHECK", lane, json.out, json.err)
    }
  }`);
  fs.writeFileSync(file, source);
  const result = await run(process.execPath, [file, pkg, version, "verify:"], isolation());
  console.log(scrub(result.stdout));
  if (result.stderr) console.log(scrub(result.stderr));
  if (result.code !== 0 || result.stdout.includes("SCENARIO FAILED TO RUN")) process.exitCode = 1;
}

async function mcp() {
  const sha = "ce9d89a4a091709fab918d4944bebec2ddbaacc0";
  for (const file of ["setup.sh", "try.sh", "model.cjs", "talk.cjs"]) await fixture(sha, `probe/${file}`);
  const setup = path.join(work, "setup.sh");
  let source = fs.readFileSync(setup, "utf8");
  source = source.replace('V=$(npm view @ouro.bot/cli@latest version)', `V=${version}`);
  source = source.replace('SPEC=@ouro.bot/cli@$V', `SPEC=${path.join(process.env.RUNNER_TEMP, "release", `ouro.bot-cli-${version}.tgz`)}`);
  fs.writeFileSync(setup, source);
  const result = await run("bash", ["try.sh", "published"], isolation());
  console.log(scrub(result.stdout));
  if (result.stderr) console.log(scrub(result.stderr));
  if (result.code !== 0 || !result.stdout.includes("checks failed")) process.exitCode = 1;
}

async function vault() {
  const sha = "4584714a5be7b7aa9b22f73d0d23b4bee9790402";
  for (const file of ["setup.sh", "try.sh", "standin.cjs", "put.cjs", "prompted.py"]) await fixture(sha, file);
  const setup = path.join(work, "setup.sh");
  let source = fs.readFileSync(setup, "utf8");
  source = source.replace("@ouro.bot/cli@$V", path.join(process.env.RUNNER_TEMP, "release", `ouro.bot-cli-${version}.tgz`));
  fs.writeFileSync(setup, source);
  const file = path.join(work, "try.sh");
  source = fs.readFileSync(file, "utf8");
  source = source.replace('sudo ss -ltnp "sport = :443"; sudo fuser -k 443/tcp 2>/dev/null; sleep 1; rm -f logs/standin.log', 'sleep 1');
  source += `
echo "== a leading-dash item"
secret 4368 > s
cp s dash-big
node put.cjs "$P" -harbour user@example.test s
ouro vault share --agent pip --item '-harbour' --why "Robin Example asked for this shared copy" </dev/null > dash.txt 2>&1
cat dash.txt
C=$(grep -m1 "^ouro vault item set" dash.txt)
if [ -n "$C" ]; then
  F=$(printf '%s' "$C" | sed 's/^ouro vault item set //')
  { head -c 2184 dash-big; echo; tail -c +2185 dash-big; echo; } > answers
  python3 prompted.py answers "$PWD/bin/ouro" vault item set $(echo "$F" | tr -d "'") 2>&1 | tail -12
  S=$(grep -m1 "^ouro vault share" dash.txt)
  echo "following the printed leading-dash recovery share"
  bash -c "PATH=$PWD/bin:\\$PATH; $S" </dev/null 2>&1
  echo "leading-dash recovery exit $?"
fi
echo "== a sign-in without a website"
printf 'SYNTHETIC_SHORT_PASSWORD' > s
node put.cjs "$P" lighthouse/no-website user@example.test s
ouro vault share --agent pip --item lighthouse/no-website --why "Robin Example asked for this shared copy" </dev/null > website.txt 2>&1
cat website.txt
W=$(grep -o "ouro vault share.*" website.txt | sed 's|<url>|https://sign-in.example.invalid|g;s|<who asked you, and what they said>|Robin Example asked for this shared copy|g')
if [ -n "$W" ]; then
  echo "following the no-website suggestion with its placeholders filled"
  bash -c "PATH=$PWD/bin:\\$PATH; $W" </dev/null 2>&1
  echo "website recovery exit $?"
fi
echo "== required reason stays required"
ouro vault share --agent pip --item lighthouse/short </dev/null 2>&1
echo "missing-reason exit $?"
echo "== malformed provider record"
printf 'SYNTHETIC-NOT-JSON-4704' > invalid-record
node put.cjs "$P" providers/anthropic anthropic invalid-record
ouro check --agent pip --lane outward </dev/null 2>&1
echo "invalid-provider exit $?"
echo "== installed version after"
node -p "require('$P/package.json').version"
`;
  fs.writeFileSync(file, source);
  const result = await run("bash", ["try.sh", version], isolation());
  console.log(scrub(result.stdout));
  if (result.stderr) console.log(scrub(result.stderr));
  if (result.code !== 0 || !result.stdout.includes("parts joined again:")) process.exitCode = 1;
}

async function credentials() {
  const sha = "ce9d89a4a091709fab918d4944bebec2ddbaacc0";
  const setup = await fixture(sha, "probe/setup.sh");
  let source = fs.readFileSync(setup, "utf8");
  source = source.replace('V=$(npm view @ouro.bot/cli@latest version)', `V=${version}`);
  source = source.replace('SPEC=@ouro.bot/cli@$V', `SPEC=${path.join(process.env.RUNNER_TEMP, "release", `ouro.bot-cli-${version}.tgz`)}`);
  fs.writeFileSync(setup, source);
  const tool = path.join(__dirname, "verify-credentials-5336.cjs");
  const script = `
set -e
. ./setup.sh published
echo "== refresh"
node "${tool}" "$P" seed
node "${tool}" "$P" refresh
node "${tool}" "$P" inspect
echo "== new sign-in"
node "${tool}" "$P" seed
node "${tool}" "$P" sign-in
node "${tool}" "$P" inspect
echo "== API key write"
node "${tool}" "$P" seed
node "${tool}" "$P" api-key
node "${tool}" "$P" inspect
docker rm -f vw >/dev/null
`;
  fs.writeFileSync(path.join(work, "credentials.sh"), script);
  const result = await run("bash", ["credentials.sh"], isolation());
  console.log(scrub(result.stdout));
  if (result.stderr) console.log(scrub(result.stderr));
  if (result.code !== 0) process.exitCode = 1;
}

async function invalid() {
  const sourceSha = version.endsWith(".3479") ? "bda6dc756e9a651a1b6db5e625ecd1262cc47bd2" : "a7339a4c1958a8e737548e260338e4fc88c0fc0d";
  const ownerDir = path.join(work, "owner");
  fs.mkdirSync(ownerDir);
  for (const name of ["npm-owner-browser.cjs", "github-owner-browser.cjs", "edge-devtools.cjs", ...(version.endsWith(".3479") ? [] : ["vault-json.cjs"])]) {
    await fixture(sourceSha, `scripts/${name}`, path.join("owner", name));
  }
  const sha = "4584714a5be7b7aa9b22f73d0d23b4bee9790402";
  const setup = await fixture(sha, "setup.sh");
  await fixture(sha, "put.cjs");
  fs.writeFileSync(setup, fs.readFileSync(setup, "utf8").replace("@ouro.bot/cli@$V", path.join(process.env.RUNNER_TEMP, "release", `ouro.bot-cli-${version}.tgz`)));
  const script = `
set -e
. ./setup.sh ${version}
for value in SYNTHETIC-NOT-JSON-4704 '!'; do
  printf '%s' "$value" > invalid-record
  node put.cjs "$P" providers/anthropic anthropic invalid-record
  set +e
  ouro check --agent pip --lane outward </dev/null > answer.txt 2>&1
  code=$?
  set -e
  cat answer.txt
  if grep -Fq "$value" answer.txt; then echo "RECORD_TEXT_LEAKED=true"; else echo "RECORD_TEXT_LEAKED=false"; fi
  echo "invalid-provider exit $code"
done
node "${path.join(__dirname, "verify-credentials-5336.cjs")}" "$P" invalid-doors "${ownerDir}"
node "${path.join(__dirname, "verify-credentials-5336.cjs")}" "$P" invalid-runtime
docker rm -f vw >/dev/null
`;
  fs.writeFileSync(path.join(work, "invalid.sh"), script);
  const result = await run("bash", ["invalid.sh"], isolation());
  console.log(scrub(result.stdout));
  if (result.stderr) console.log(scrub(result.stderr));
  if (result.code !== 0) process.exitCode = 1;
}

async function guide() {
  const sha = "ce9d89a4a091709fab918d4944bebec2ddbaacc0";
  const setup = await fixture(sha, "probe/setup.sh");
  let source = fs.readFileSync(setup, "utf8");
  source = source.replace('V=$(npm view @ouro.bot/cli@latest version)', `V=${version}`);
  source = source.replace('SPEC=@ouro.bot/cli@$V', `SPEC=${path.join(process.env.RUNNER_TEMP, "release", `ouro.bot-cli-${version}.tgz`)}`);
  fs.writeFileSync(setup, source);
  fs.writeFileSync(path.join(work, "guide.sh"), `
set -e
. ./setup.sh published
node "${path.join(__dirname, "verify-guide-5336.cjs")}" "$P" compare
docker rm -f vw >/dev/null
`);
  const result = await run("bash", ["guide.sh"], isolation());
  console.log(scrub(result.stdout));
  if (result.stderr) console.log(scrub(result.stderr));
  if (result.code !== 0) process.exitCode = 1;
}

async function habits() {
  const model = await fixture("8e40d1a14f7bce2a295285cd502eb32cfe0a12f9", "model.cjs");
  fs.writeFileSync(model, fs.readFileSync(model, "utf8").replaceAll("/tmp/out", work));
  if (process.platform === "darwin") {
    const sha = "f18602cafd8c38bc503089f0d4d7e52e097a4fe6";
    const bench = await fixture(sha, ".github/scripts/edge-benchmark.cjs");
    await fixture(sha, "scripts/release-paths.cjs");
    fs.writeFileSync(bench, fs.readFileSync(bench, "utf8")
      .replace('require("../../scripts/release-paths.cjs")', 'require("./release-paths.cjs")')
      .replace('const AGENT = "edgebench"', 'const AGENT = "pip"'));
    fs.appendFileSync(bench, "\nObject.assign(module.exports, { writeFakes, startFakeVault, seedAgent });\n");
    const result = await run(process.execPath, [path.join(__dirname, "verify-habits-5336.cjs"), pkg, work, bench], isolation());
    console.log(scrub(result.stdout));
    if (result.stderr) console.log(scrub(result.stderr));
    if (result.code !== 0) process.exitCode = 1;
    return;
  }
  const sha = "ce9d89a4a091709fab918d4944bebec2ddbaacc0";
  const setup = await fixture(sha, "probe/setup.sh");
  let source = fs.readFileSync(setup, "utf8");
  source = source.replace('V=$(npm view @ouro.bot/cli@latest version)', `V=${version}`);
  source = source.replace('SPEC=@ouro.bot/cli@$V', `SPEC=${path.join(process.env.RUNNER_TEMP, "release", `ouro.bot-cli-${version}.tgz`)}`);
  fs.writeFileSync(setup, source);
  fs.writeFileSync(path.join(work, "habits.sh"), `
set -e
. ./setup.sh published
node "${path.join(__dirname, "verify-habits-5336.cjs")}" "$P" "${work}"
docker rm -f vw >/dev/null
`);
  const result = await run("bash", ["habits.sh"], isolation());
  console.log(scrub(result.stdout));
  if (result.stderr) console.log(scrub(result.stderr));
  if (result.code !== 0) process.exitCode = 1;
}

({ minimax, minimaxCutoff: () => minimax(["cut-off", "bare-cutoff"]), daemon, mcp, vault, credentials, invalid, guide, habits }[suite] || (() => { throw new Error("Unknown comparison suite"); }))()
  .catch((error) => { console.error(scrub(String(error))); process.exitCode = 1; });
