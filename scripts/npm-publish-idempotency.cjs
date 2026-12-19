#!/usr/bin/env node
"use strict";

// Publishes the package in the current directory, or proves the registry already holds
// the same bytes. npm forbids republishing a version, so "version already exists" is not
// enough: a different artifact under an old version is a real conflict.

const crypto = require("crypto");
const { execFileSync, spawnSync } = require("child_process");
const fs = require("fs");
const os = require("os");
const path = require("path");

function runNpm(args, cwd) {
  const result = spawnSync("npm", args, { cwd, encoding: "utf8", stdio: ["ignore", "pipe", "pipe"] });
  if (result.error) {
    // Keep the partial output spawnSync captured (ENOBUFS and timeouts leave some) alongside the code and signal.
    const partial = boundedOutput({ stdout: result.stdout, stderr: result.stderr });
    throw new Error(`npm ${args[0]} did not run to completion (${result.error.code ?? result.error.message}; exit ${result.status ?? "none"}${result.signal ? `, signal ${result.signal}` : ""}); partial output:\n${partial}`);
  }
  const { status, signal, stdout, stderr } = result;
  return { status, signal, stdout, stderr };
}

function lookupPublishedVersion(spec, npm = runNpm) {
  const result = npm(["view", spec, "version", "--json"], process.cwd());
  if (result.status === 0) {
    const output = result.stdout.trim();
    return output ? JSON.parse(output) : null;
  }
  // Only npm's own not-found answer means absence; any other failure is unknown, not absent.
  if (/\bE404\b/.test(`${result.stderr}${result.stdout}`)) return null;
  throw new Error(`could not read ${spec} from npm: ${result.stderr.trim() || `exit ${result.status}`}`);
}

function packLocal(cwd, destination, npm) {
  const result = npm(["pack", "--ignore-scripts", "--json", "--pack-destination", destination], cwd);
  if (result.status !== 0) throw new Error(`npm pack failed: ${result.stderr.trim()}`);
  const [{ filename }] = JSON.parse(result.stdout);
  return path.join(destination, filename);
}

// Readable version metadata is not a readable tarball: right after a publish, `npm pack <spec>` can still answer
// ETARGET ("no matching version") while `npm view` already finds it. Only that answer is polled, bounded; any
// other failure, and an ETARGET that never clears, is an error.
function fetchPublished(spec, destination, npm, { attempts = 1, intervalMs = 0, sleep = sleepSync } = {}) {
  let result;
  for (let attempt = 1; attempt <= attempts; attempt += 1) {
    result = npm(["pack", spec, "--json", "--pack-destination", destination], process.cwd());
    if (result.status === 0) break;
    if (!/\bETARGET\b/.test(`${result.stderr}${result.stdout}`) || attempt === attempts) {
      throw new Error(`could not download ${spec} from npm: ${result.stderr.trim()} (after ${attempt} attempt${attempt === 1 ? "" : "s"})`);
    }
    sleep(intervalMs);
  }
  const [{ filename }] = JSON.parse(result.stdout);
  return path.join(destination, filename);
}

function digestTree(root) {
  const digests = new Map();
  const visit = (directory) => {
    for (const entry of fs.readdirSync(directory, { withFileTypes: true })) {
      const absolute = path.join(directory, entry.name);
      if (entry.isDirectory()) {
        visit(absolute);
      } else if (entry.isFile()) {
        const relative = path.relative(root, absolute).split(path.sep).join("/");
        digests.set(relative, crypto.createHash("sha512").update(fs.readFileSync(absolute)).digest("base64"));
      }
    }
  };
  visit(root);
  return digests;
}

function packageDigests(tarballPath) {
  const extracted = fs.mkdtempSync(path.join(os.tmpdir(), "npm-tarball-"));
  try {
    execFileSync("tar", ["-xzf", tarballPath, "-C", extracted]);
    return digestTree(path.join(extracted, "package"));
  } finally {
    fs.rmSync(extracted, { recursive: true, force: true });
  }
}

// Compares every file's bytes, not the tarball's bytes: gzip and tar metadata can differ
// between packers while the package contents are identical.
function comparePackedTarballs(localTarball, publishedTarball) {
  const local = packageDigests(localTarball);
  const published = packageDigests(publishedTarball);
  const paths = [...new Set([...local.keys(), ...published.keys()])].sort();
  const differences = [];
  for (const file of paths) {
    if (!published.has(file)) differences.push(`only in local build: ${file}`);
    else if (!local.has(file)) differences.push(`only on npm: ${file}`);
    else if (local.get(file) !== published.get(file)) differences.push(`content differs: ${file}`);
  }
  return differences;
}

function readPackageIdentity(cwd) {
  const manifest = JSON.parse(fs.readFileSync(path.join(cwd, "package.json"), "utf8"));
  return { name: manifest.name, version: manifest.version };
}

function sleepSync(milliseconds) {
  Atomics.wait(new Int32Array(new SharedArrayBuffer(4)), 0, 0, milliseconds);
}

// A previous run's publish can be staged (E409) or published (E403) before the registry serves it. Wait,
// bounded, for it to become readable so its contents can be compared; waiting never
// makes different contents acceptable.
function waitForStagedVersion(spec, npm, { attempts, intervalMs, sleep }) {
  for (let attempt = 0; attempt < attempts; attempt += 1) {
    if (lookupPublishedVersion(spec, npm) !== null) return true;
    sleep(intervalMs);
  }
  return lookupPublishedVersion(spec, npm) !== null;
}

// Keeps the start and the end: npm prints its closing lines (tag, provenance, "being processed") last.
function boundedStream(text) {
  const lines = String(text ?? "").split("\n").filter((line) => line.trim().length > 0).map((line) => line.slice(0, 300));
  if (lines.length === 0) return "(no output)";
  if (lines.length <= 20) return lines.join("\n");
  return [...lines.slice(0, 5), `... ${lines.length - 20} lines omitted ...`, ...lines.slice(-15)].join("\n");
}

function boundedOutput(result) {
  return `stdout:\n${boundedStream(result.stdout)}\nstderr:\n${boundedStream(result.stderr)}`;
}

// npm's failure is its "npm error" lines; the "npm notice" file list around them can be thousands of lines long and
// once hid the error entirely. Falls back to the bounded streams when npm printed no error line.
function describeNpmFailure(result) {
  const lines = `${result.stderr ?? ""}\n${result.stdout ?? ""}`.split("\n").map((line) => line.trim()).filter((line) => /^npm (error|ERR!)/.test(line));
  const how = `exit ${result.status ?? "none"}${result.signal ? `, signal ${result.signal}` : ""}`;
  const body = lines.length > 0 ? boundedStream(lines.join("\n")) : boundedOutput(result);
  return `${body} (${how})`;
}

// npm writes its trusted-publishing token exchange ("oidc") and its requests ("http fetch") only to its debug log, and
// an E404 on the upload reads the same whether the exchange failed or the registry refused a valid token (#1555).
function debugLogExcerpt(logsDir) {
  const heading = "From npm's debug log, its trusted-publishing token exchange and upload:";
  try {
    const lines = fs
      .readdirSync(logsDir)
      .filter((file) => /-debug-\d+\.log$/.test(file))
      .sort()
      .flatMap((file) => fs.readFileSync(path.join(logsDir, file), "utf8").split("\n"))
      .filter((line) => /^\d+ (?:\w+ oidc |http fetch (?:PUT|POST) )/.test(line));
    return `${heading}\n${lines.length > 0 ? boundedStream(lines.join("\n")) : "(no such lines)"}`;
  } catch (error) {
    return `${heading}\n(could not read it: ${error.message})`;
  }
}

// npm's debug log line for a token exchange the registry refused, e.g.
// "37 http fetch POST 403 https://registry.npmjs.org/-/npm/v1/oidc/token/exchange/package/@ouro.bot%2fcli 868ms".
const TRUST_EXCHANGE_REFUSED = /^\d+ http fetch POST 403 \S*\/oidc\/token\/exchange\//m;

function publishPackageIdempotently({ cwd, tag }, npm = runNpm, wait = {}) {
  const { attempts = 40, intervalMs = 15000, sleep = sleepSync } = wait;
  const { name, version } = readPackageIdentity(cwd);
  const spec = `${name}@${version}`;
  const workspace = fs.mkdtempSync(path.join(os.tmpdir(), "npm-publish-"));
  const logsDir = path.join(workspace, "npm-logs");
  try {
    const local = packLocal(cwd, workspace, npm);
    if (lookupPublishedVersion(spec, npm) === null) {
      const published = npm(["publish", "--access", "public", "--tag", tag, "--logs-dir", logsDir], cwd);
      if (published.status === 0) {
        // npm's own words, bounded, so a version that never becomes readable can be compared with what npm said it did.
        console.error(`npm publish ${spec} exited 0; its output (each stream: first 5 and last 15 lines, 300 characters each):\n${boundedOutput(published)}`);
        return { outcome: "published", spec };
      }
      if (lookupPublishedVersion(spec, npm) === null) {
        const output = `${published.stderr}${published.stdout}`;
        // Only the registry's own "version already exists" answers; any other 403 is policy or auth.
        const staged = /\bE409\b/.test(output) || (/\bE403\b/.test(output) && /previously published versions/.test(output));
        if (!staged || !waitForStagedVersion(spec, npm, { attempts, intervalMs, sleep })) {
          const excerpt = debugLogExcerpt(logsDir);
          const failure =
            `npm publish ${spec} failed: ${describeNpmFailure(published)}` +
            (staged ? ` (published or staged by another publish but still unreadable after ${attempts} polls)` : "") +
            `\n${excerpt}`;
          if (TRUST_EXCHANGE_REFUSED.test(excerpt)) {
            // The registry turned the token exchange away before the upload, so the E404 that follows is not the cause (#2458).
            const error = new Error(
              `npm refused the trusted-publishing token exchange for ${name} (OIDC 403): its trusted publisher on npmjs.com is missing or stale. ` +
                `Repair it with npm run release:trust:repair (an npm owner's sign-in and one 2FA approval); see ourostack/ouroboros#2458.\n${failure}`,
            );
            error.trustRefused = true;
            throw error;
          }
          throw new Error(failure);
        }
      }
      console.error(`npm publish ${spec} failed, but the registry now holds ${spec}; verifying its contents`);
    }

    const differences = comparePackedTarballs(local, fetchPublished(spec, workspace, npm, { attempts, intervalMs, sleep }));
    if (differences.length > 0) {
      throw new Error(
        `${spec} is already on npm with different contents: ${differences.join("; ")}. ` +
          "Bump the version before publishing this change.",
      );
    }
    return { outcome: "already-published", spec };
  } finally {
    fs.rmSync(workspace, { recursive: true, force: true });
  }
}

if (require.main === module) {
  const [command, tag] = process.argv.slice(2);
  if (command !== "publish" || !tag) {
    console.error("usage: node scripts/npm-publish-idempotency.cjs publish <dist-tag>");
    process.exit(2);
  }
  try {
    const result = publishPackageIdempotently({ cwd: process.cwd(), tag });
    console.log(`${result.spec}: ${result.outcome}`);
  } catch (error) {
    console.error(error instanceof Error ? error.message : String(error));
    // Tells the publish job to raise the trusted-publisher alarm (scripts/npm-trusted-publishers.cjs alarm).
    if (error && error.trustRefused && process.env.GITHUB_OUTPUT) fs.appendFileSync(process.env.GITHUB_OUTPUT, "trust_refused=true\n");
    // Avoids process.exit with a long message possibly still queued on a piped stderr (suspected, not shown, to have cut one).
    process.exitCode = 1;
  }
}

module.exports = {
  comparePackedTarballs,
  lookupPublishedVersion,
  publishPackageIdempotently,
};
