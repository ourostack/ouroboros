#!/usr/bin/env node
"use strict";
const fs = require("fs");
const os = require("os");
const path = require("path");
const cp = require("child_process");
const home = path.join(os.homedir(), ".ouro-cli");
const current = path.join(home, "CurrentVersion");
const intentPath = path.join(home, "version-intent.json");
const entryRel = "node_modules/@ouro.bot/cli/dist/heart/daemon/ouro-entry.js";
let intent = null;
try {
  intent = JSON.parse(fs.readFileSync(intentPath, "utf8"));
  if (intent.schemaVersion !== 1 || !["pinned", "latest"].includes(intent.mode) || !intent.targetVersion) throw new Error("invalid fields");
} catch (error) {
  if (error && error.code !== "ENOENT") {
    process.stderr.write("invalid Ouro version intent: " + error.message + "\n");
    process.exit(1);
  }
}
if (intent) {
  const target = path.join(home, "versions", intent.targetVersion);
  const targetEntry = path.join(target, entryRel);
  if (!fs.existsSync(targetEntry)) {
    process.stderr.write("Ouro version intent target is not installed: " + intent.targetVersion + "\n");
    process.exit(1);
  }
  let active = null;
  try { active = path.basename(fs.readlinkSync(current)); } catch {}
  if (active !== intent.targetVersion) {
    const next = current + ".next-" + process.pid;
    try { fs.unlinkSync(next); } catch {}
    fs.symlinkSync(target, next);
    fs.renameSync(next, current);
  }
}
const entry = path.join(current, entryRel);
if (!fs.existsSync(entry)) {
  process.stderr.write("ouro not installed. Run: npx ouro.bot@latest\n");
  process.exit(1);
}
const result = cp.spawnSync(process.execPath, [entry, ...process.argv.slice(2)], { stdio: "inherit" });
if (result.error) throw result.error;
if (result.signal) process.kill(process.pid, result.signal);
process.exit(result.status == null ? 1 : result.status);
