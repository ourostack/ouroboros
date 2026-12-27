#!/usr/bin/env node
// Bootstrap installer for @ouro.bot/cli.
// Installs into ~/.ouro-cli/ versioned layout, creates wrapper, adds to PATH.
// After first run, the wrapper at ~/.ouro-cli/bin/ouro handles everything.
"use strict";

const { execSync, execFileSync } = require("child_process");
const fs = require("fs");
const path = require("path");
const os = require("os");

const OURO_HOME = path.join(os.homedir(), ".ouro-cli");
const VERSIONS_DIR = path.join(OURO_HOME, "versions");
const BIN_DIR = path.join(OURO_HOME, "bin");
const CURRENT_LINK = path.join(OURO_HOME, "CurrentVersion");
const WRAPPER_PATH = path.join(BIN_DIR, "ouro");
const ENTRY_RELPATH = "node_modules/@ouro.bot/cli/dist/heart/daemon/ouro-entry.js";

const INTENT_PATH = path.join(OURO_HOME, "version-intent.json");
const LAUNCHER_PATH = path.join(BIN_DIR, "ouro-launcher.js");
const WRAPPER_SCRIPT = `#!/bin/sh
exec node "$HOME/.ouro-cli/bin/ouro-launcher.js" "$@"
`;
const LAUNCHER_SCRIPT = `#!/usr/bin/env node
"use strict";
const fs = require("fs");
const os = require("os");
const path = require("path");
const cp = require("child_process");
const home = path.join(os.homedir(), ".ouro-cli");
const current = path.join(home, "CurrentVersion");
const intentPath = path.join(home, "version-intent.json");
const entryRel = "node_modules/@ouro.bot/cli/dist/heart/daemon/ouro-entry.js";
const [command, arg, verb] = process.argv.slice(2);
const inspect = ["status", "doctor", "version"].includes(command) || (command === "--agent" && verb === "status")
  || (command === "self-update" && arg === "status") || (command === "update" && arg);
let entry = path.join(current, entryRel);
let intent = null;
try {
  if (!inspect || !fs.existsSync(entry)) {
    intent = JSON.parse(fs.readFileSync(intentPath, "utf8"));
    if (intent.schemaVersion !== 1 || !["pinned", "latest"].includes(intent.mode) || !intent.targetVersion) throw new Error("invalid fields");
  }
} catch (error) {
  if (error && error.code !== "ENOENT") {
    process.stderr.write("invalid Ouro version intent: " + error.message + "\\n");
    process.exit(1);
  }
}
if (intent) {
  const target = path.join(home, "versions", intent.targetVersion);
  const targetEntry = path.join(target, entryRel);
  if (!fs.existsSync(targetEntry)) {
    process.stderr.write("Ouro version intent target is not installed: " + intent.targetVersion + "\\n");
    process.exit(1);
  }
  let active = null;
  try { active = path.basename(fs.readlinkSync(current)); } catch {}
  if (inspect) {
    entry = targetEntry;
  } else if (active !== intent.targetVersion) {
    const next = current + ".next-" + process.pid;
    try { fs.unlinkSync(next); } catch {}
    fs.symlinkSync(target, next);
    fs.renameSync(next, current);
  }
}
if (!fs.existsSync(entry)) {
  process.stderr.write("ouro not installed. Run: npx ouro.bot@latest\\n");
  process.exit(1);
}
const result = cp.spawnSync(process.execPath, [entry, ...process.argv.slice(2)], { stdio: "inherit" });
if (result.error) throw result.error;
if (result.signal) process.kill(process.pid, result.signal);
process.exit(result.status == null ? 1 : result.status);
`;

function resolveBundledVersion() {
  try {
    const packageJson = JSON.parse(fs.readFileSync(path.join(__dirname, "package.json"), "utf8"));
    if (typeof packageJson.version === "string" && packageJson.version.trim()) {
      return packageJson.version.trim();
    }
  } catch {
    // Fall through to the explicit error below.
  }

  console.error("failed to resolve bundled ouro.bot package version.");
  process.exit(1);
}

function getCurrentVersion() {
  try {
    const version = path.basename(fs.readlinkSync(CURRENT_LINK));
    return fs.existsSync(installedEntryPath(version)) ? version : null;
  } catch {
    return null;
  }
}

function installedEntryPath(version) {
  return path.join(VERSIONS_DIR, version, ENTRY_RELPATH);
}

function ensureLayout() {
  fs.mkdirSync(OURO_HOME, { recursive: true });
  fs.mkdirSync(BIN_DIR, { recursive: true });
  fs.mkdirSync(VERSIONS_DIR, { recursive: true });
}

/** npm can serve this wrapper minutes before the cli it names. Same rule as isTarballNotServedYet in src/heart/versioning/self-update.ts. */
function isNotServedYet(text) {
  return /\bETARGET\b/.test(text) || (/\bE404\b/.test(text) && /\.tgz\b/.test(text));
}

/** The one line of npm's output that says what went wrong. */
function npmFailure(error) {
  const lines = `${error.stderr ?? ""}\n${error.message}`.split("\n")
    .map((line) => line.replace(/^npm (error|ERR!)\s*/, "").trim())
    .filter((line) => line && !/^npm (warn|notice)\b/i.test(line));
  const line = lines.find((entry) => !/^(code|errno|syscall|path|dest|command failed)\b/.test(entry)) || lines[0];
  return line.replace(/\.$/, "");
}

/** Installs `version`, or an earlier one when npm doesn't serve it yet, never older than `current`. Returns the version to run. */
function installVersion(version, current) {
  if (fs.existsSync(installedEntryPath(version))) return version;
  // npm writes to a staging folder, so a failed install never leaves a broken versions/<version>.
  const staging = path.join(OURO_HOME, "staging");
  fs.mkdirSync(staging, { recursive: true });
  const folder = fs.mkdtempSync(path.join(staging, `${version}-`));
  // No install scripts, as in the self-update (src/heart/versioning/release-sources.ts): better-sqlite3 ships its native
  // modules, yet npm runs node-gyp for it, which fails on a machine with no compiler, such as a new WSL2 Ubuntu.
  const npmInstall = (range) => execSync(`npm install --prefix "${folder}" --ignore-scripts "@ouro.bot/cli@${range}"`, { stdio: "pipe" });
  try {
    let installed = version;
    console.error(`installing @ouro.bot/cli@${version}...`);
    try {
      npmInstall(version);
    } catch (error) {
      if (!isNotServedYet(String(error.stderr))) throw error;
      console.error(`npm isn't serving ${version} yet; installing the one before it...`);
      npmInstall(`<${version}`);
      installed = JSON.parse(fs.readFileSync(path.join(folder, "node_modules/@ouro.bot/cli/package.json"), "utf8")).version;
      // npm prefers its "latest" tag, which can trail what is already installed here.
      if (current && current.localeCompare(installed, undefined, { numeric: true }) > 0) {
        console.error(`keeping ouro ${current}, which is newer than ${installed}`);
        return current;
      }
    }
    if (!fs.existsSync(installedEntryPath(installed))) {
      fs.rmSync(path.join(VERSIONS_DIR, installed), { recursive: true, force: true });
      fs.renameSync(folder, path.join(VERSIONS_DIR, installed));
    }
    return installed;
  } finally {
    fs.rmSync(folder, { recursive: true, force: true });
  }
}

function activateVersion(version) {
  const previousVersion = getCurrentVersion();
  const newTarget = path.join(VERSIONS_DIR, version);
  const previousLink = path.join(OURO_HOME, "previous");

  // Update previous symlink
  if (previousVersion) {
    try { fs.unlinkSync(previousLink); } catch { /* may not exist */ }
    fs.symlinkSync(path.join(VERSIONS_DIR, previousVersion), previousLink);
  }

  // Update CurrentVersion symlink
  try { fs.unlinkSync(CURRENT_LINK); } catch { /* may not exist */ }
  fs.symlinkSync(newTarget, CURRENT_LINK);
}

function installWrapper() {
  const launcherTemp = `${LAUNCHER_PATH}.next-${process.pid}`;
  try { fs.unlinkSync(launcherTemp); } catch { /* may not exist */ }
  fs.writeFileSync(launcherTemp, LAUNCHER_SCRIPT, { mode: 0o755 });
  fs.chmodSync(launcherTemp, 0o755);
  fs.renameSync(launcherTemp, LAUNCHER_PATH);
  if (fs.readFileSync(LAUNCHER_PATH, "utf8") !== LAUNCHER_SCRIPT) {
    throw new Error("failed to verify installed Ouro recovery launcher");
  }
  const existing = fs.existsSync(WRAPPER_PATH) ? fs.readFileSync(WRAPPER_PATH, "utf-8") : "";
  if (existing === WRAPPER_SCRIPT) return;
  fs.writeFileSync(WRAPPER_PATH, WRAPPER_SCRIPT, { mode: 0o755 });
}

function addToPath() {
  const shell = process.env.SHELL;
  if (!shell) return;
  const base = path.basename(shell);
  let profilePath;
  if (base === "zsh") profilePath = path.join(os.homedir(), ".zshrc");
  else if (base === "bash") profilePath = process.platform === "darwin"
    ? path.join(os.homedir(), ".bash_profile")
    : path.join(os.homedir(), ".bashrc");
  else if (base === "fish") profilePath = path.join(os.homedir(), ".config", "fish", "config.fish");
  else return;

  try {
    const content = fs.existsSync(profilePath) ? fs.readFileSync(profilePath, "utf-8") : "";
    if (content.includes(BIN_DIR)) return; // Already in PATH
    const line = base === "fish"
      ? `\n# Added by ouro\nset -gx PATH ${BIN_DIR} $PATH\n`
      : `\n# Added by ouro\nexport PATH="${BIN_DIR}:$PATH"\n`;
    fs.appendFileSync(profilePath, line);
  } catch {
    // Best effort
  }
}

function cleanupOldWrapper() {
  const oldWrapper = path.join(os.homedir(), ".local", "bin", "ouro");
  const oldBinDir = path.join(os.homedir(), ".local", "bin");
  try {
    if (fs.existsSync(oldWrapper)) {
      fs.unlinkSync(oldWrapper);
      // Remove directory if empty
      try {
        const entries = fs.readdirSync(oldBinDir);
        if (entries.length === 0) fs.rmdirSync(oldBinDir);
      } catch { /* best effort */ }
    }
  } catch { /* best effort */ }
}

// ── Main ──

const previousVersion = getCurrentVersion();
const bundledVersion = resolveBundledVersion();
ensureLayout();
installWrapper();
let version;
try {
  version = installVersion(bundledVersion, previousVersion);
} catch (error) {
  const kept = previousVersion ? ` ouro ${previousVersion} is still installed.` : "";
  console.error(`could not install ouro ${bundledVersion}: ${npmFailure(error)}.${kept} To try again, run: npx ouro.bot@latest`);
  process.exit(1);
}
// "latest", not "pinned": a pin holds unattended updates back for a week, and only `ouro rollback` asks for that.
const nextIntent = { schemaVersion: 1, mode: "latest", targetVersion: version };
const intentTemp = `${INTENT_PATH}.${process.pid}.tmp`;
fs.writeFileSync(intentTemp, JSON.stringify(nextIntent, null, 2) + "\n", { mode: 0o600 });
fs.renameSync(intentTemp, INTENT_PATH);

if (previousVersion !== version) {
  activateVersion(version);
  if (previousVersion) {
    console.error(`ouro updated to ${version} (was ${previousVersion})`);
  } else {
    console.error(`ouro installed ${version}`);
  }
}

addToPath();
cleanupOldWrapper();

// Run the CLI with the original args
const entry = path.join(CURRENT_LINK, ENTRY_RELPATH);
if (!fs.existsSync(entry)) {
  console.error(`installation failed: ${entry} not found`);
  process.exit(1);
}

const cliArgs = process.argv.slice(2);
if (previousVersion === null) {
  // First install — tell user about PATH (shell-aware)
  const userShell = process.env.SHELL ? path.basename(process.env.SHELL) : "";
  const bashProfile = process.platform === "darwin" ? "~/.bash_profile" : "~/.bashrc";
  const sourceHint = userShell === "zsh" ? "source ~/.zshrc"
    : userShell === "bash" ? `source ${bashProfile}`
    : userShell === "fish" ? "source ~/.config/fish/config.fish"
    : "restart your shell";
  console.error(`\nouro is ready! Open a new terminal or run: ${sourceHint}`);
}

// Always pass through to CLI — first install triggers hatch-or-clone choice
try {
  execFileSync("node", [entry, ...cliArgs], { stdio: "inherit" });
} catch (err) {
  process.exitCode = err.status ?? 1;
}
