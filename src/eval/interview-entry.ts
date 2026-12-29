/**
 * `npm run interviews -- <flags>` (see `interviews/runner.ts` for the flags and refusals): runs blind-interview sessions
 * from the pre-registration's Appendix B on one model target, writes the private report and the private request log
 * (both opened `wx`, mode 0600, under a 0700 folder) and prints a counts-only summary. With `--sandbox-ssh
 * <host>:<folder>` the sandbox runs on that Docker host, whose harness checkout is synced to `<folder>/harness`;
 * `--bundle` and `--seed-bundle` are then paths on that host. The sandbox never runs on the
 * Butler's host. Model calls and credentials stay on this
 * machine.
 */
import "../heart/connect-time"
import fs from "node:fs"
import os from "node:os"
import path from "node:path"
import { emitNervesEvent } from "../nerves/runtime"
import { loadCases } from "./self-test"
import { writePrivateReport } from "./report"
import { dockerCli, runSandboxed } from "./sandbox/docker"
import { parseSandboxImages, type SandboxImages } from "./sandbox/images"
import { remoteRunCase, sshStart, type RunCase } from "./sandbox/remote"
import { resolveTarget } from "./targets"
import { parseInterviewArgs, runInterviews, X_KIT } from "./interviews/runner"
import { U_KIT } from "./interviews/u/kit"
import { H_KIT } from "./interviews/h/kit"
import { monthLedger } from "./month-ledger"

const REPO = path.resolve(__dirname, "../..")

function take(argv: string[], flag: string): { value: string | undefined; rest: string[] } {
  const at = argv.indexOf(flag)
  if (at < 0) return { value: undefined, rest: argv }
  return { value: argv[at + 1], rest: [...argv.slice(0, at), ...argv.slice(at + 2)] }
}

function sshTarget(spec: string): { host: string; root: string } {
  const split = spec.indexOf(":")
  if (split < 1) throw new Error("--sandbox-ssh must be <host>:<folder>")
  return { host: spec.slice(0, split), root: spec.slice(split + 1) }
}

function runCaseFor(sandboxSsh: string | undefined, bundle: string, seedBundle: string | undefined, images: SandboxImages | undefined): RunCase {
  if (sandboxSsh) {
    const { host, root } = sshTarget(sandboxSsh)
    return remoteRunCase({
      start: sshStart(host, `${root}/harness/dist/eval/remote-entry.js`),
      paths: {
        bundleDir: bundle, seedBundleDir: seedBundle ?? `${root}/harness/src/eval/house/bundle`, workRoot: `${root}/work`,
        ...(images ? { images } : {}),
      },
    })
  }
  const docker = dockerCli()
  return ({ case: c, host, budget, guest }) => runSandboxed({
    case: c, bundleDir: bundle, seedBundleDir: seedBundle ?? path.join(REPO, "src/eval/house/bundle"), host, budget, docker, ...(guest ? { guest } : {}), ...(images ? { images } : {}),
  })
}

function openPrivateLog(file: string): (line: string) => void {
  fs.mkdirSync(path.dirname(file), { recursive: true, mode: 0o700 })
  fs.chmodSync(path.dirname(file), 0o700)
  const fd = fs.openSync(file, "wx", 0o600)
  return (line) => { fs.writeSync(fd, `${line}\n`) }
}

/** Every session ever started on this machine, one id per line, appended before the session reserves its budget. */
const STARTED = path.join(os.homedir(), ".ouro-eval", "reports", "interview-sessions-started.txt")

type Started = { has(id: string): boolean; add(id: string): void }

function startedSessions(): Started {
  const ids = (): string[] => fs.existsSync(STARTED) ? fs.readFileSync(STARTED, "utf8").split("\n") : []
  return {
    has: (id) => ids().includes(id),
    add: (id) => {
      fs.mkdirSync(path.dirname(STARTED), { recursive: true, mode: 0o700 })
      const fd = fs.openSync(STARTED, "a", 0o600)
      fs.writeSync(fd, `${id}\n`)
      fs.fsyncSync(fd)
      fs.closeSync(fd)
    },
  }
}

async function main(): Promise<number> {
  const ssh = take(process.argv.slice(2), "--sandbox-ssh")
  const bundle = take(ssh.rest, "--bundle")
  const seed = take(bundle.rest, "--seed-bundle")
  // `--images <agent>,<household>[,<name>=<agent image>...]`: image tags of this run's own (`parseSandboxImages`).
  const tags = take(seed.rest, "--images")
  if (!bundle.value) throw new Error("--bundle is required")
  const images = tags.value === undefined ? undefined : parseSandboxImages(tags.value)
  const args = parseInterviewArgs(tags.rest)
  return interviews(args, { runCase: runCaseFor(ssh.value, bundle.value, seed.value, images), started: startedSessions() }, Object.keys(images?.named ?? {}))
}

async function interviews(args: ReturnType<typeof parseInterviewArgs>, deps: { runCase: RunCase; started: Started }, agentImages: string[]): Promise<number> {
  const { exitCode } = await runInterviews(args, {
    readText: (file) => fs.readFileSync(file, "utf8"),
    loadCases,
    resolveTarget: (spec, creds) => resolveTarget(spec, creds),
    runCase: deps.runCase,
    kits: { X: X_KIT, U: U_KIT, H: H_KIT },
    agentImages,
    outputExists: (file) => fs.existsSync(file),
    writeReport: writePrivateReport,
    openLog: openPrivateLog,
    started: deps.started,
    print: (text) => { process.stdout.write(`${text}\n`) },
    monthLedger: monthLedger(),
  })
  return exitCode
}

const STOPPED = "budget-stopped"
const FAILED = "eval-error"

main().then((code) => {
  if (code === 2) process.stderr.write(`code: ${STOPPED}\n`)
  process.exitCode = code
}).catch((error: unknown) => {
  emitNervesEvent({ component: "eval", level: "error", event: "eval.interview_entry_error", message: "the interviews command failed", meta: { error: error instanceof Error ? error.message : String(error) } })
  process.stderr.write(`interviews: ${error instanceof Error ? error.message : String(error)}\n`)
  process.stderr.write(`code: ${FAILED}\n`)
  process.exitCode = 1
})
