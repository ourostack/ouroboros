import { execFileSync } from "child_process"
import * as path from "path"
import { emitNervesEvent } from "../../nerves/runtime"

export const DAEMON_PLIST_LABEL = "bot.ouro.daemon"

/** What sits under {@link DAEMON_PLIST_LABEL} now: the job launchd has loaded and the plist on disk. */
export interface DaemonJobView {
  /** `launchctl print` of the loaded job, or null when it is not loaded. */
  loaded: () => string | null
  /** The plist file's text, or null when there is none. */
  plist: () => string | null
}

export interface LaunchdDeps {
  exec: (cmd: string) => void
  writeFile: (filePath: string, content: string) => void
  removeFile: (filePath: string) => void
  existsFile: (filePath: string) => boolean
  mkdirp: (dir: string) => void
  homeDir: string
  userUid: number
  job: DaemonJobView
}

export interface LaunchdWriteDeps {
  writeFile: (filePath: string, content: string) => void
  mkdirp: (dir: string) => void
  homeDir: string
  job: DaemonJobView
}

/** The program arguments in a plist or in `launchctl print` output, or null when there are none. */
function programArguments(text: string): string[] | null {
  const plist = text.match(/<key>ProgramArguments<\/key>\s*<array>([\s\S]*?)<\/array>/)
  if (plist) return [...plist[1].matchAll(/<string>([^<]*)<\/string>/g)].map((m) => m[1])
  const printed = text.match(/^\s*arguments = \{\n([\s\S]*?)\n\s*\}/m)
  return printed ? printed[1].split("\n").map((line) => line.trim()).filter(Boolean) : null
}

/**
 * The program of a job under {@link DAEMON_PLIST_LABEL} that is not this ouro's Node daemon, loaded
 * or on disk, such as `ouro-v2`; null when the label is free or ours. Ours always runs `<node> <entry>.js`.
 */
export function foreignDaemonProgram(job: DaemonJobView): string | null {
  for (const text of [job.loaded(), job.plist()]) {
    const args = text === null ? null : programArguments(text)
    if (args && args.length > 0 && !args.some((arg) => arg.endsWith(".js"))) return args[0]
  }
  return null
}

/** Whether launchd keeps v1's daemon for `socketPath` running. The label is one per login, so a daemon on another socket, such as a test's, isn't it. */
export function keepsV1Running(job: DaemonJobView, socketPath: string): boolean {
  const args = programArguments(job.loaded() ?? "") ?? []
  return args.some((arg, index) => arg === "--socket" && args[index + 1] === socketPath) && foreignDaemonProgram(job) === null
}

/** Thrown instead of writing over another program's job under {@link DAEMON_PLIST_LABEL}. */
export class ForeignDaemonJobError extends Error {
  constructor(readonly program: string) {
    super(`${DAEMON_PLIST_LABEL} runs ${program}, not the ouro daemon, so ouro leaves it alone. To run both, move that job to its own label (ouro-v2 uses bot.ouro.v2.<agent>); \`ouro-v2 doctor\` shows how.`)
    this.name = "ForeignDaemonJobError"
  }
}

/** The foreign program under the label, logged as left alone, or null when the label is ours to touch. */
function leaveForeignJob(job: DaemonJobView, action: string): string | null {
  const program = foreignDaemonProgram(job)
  if (program === null) return null
  emitNervesEvent({
    level: "warn",
    component: "daemon",
    event: "daemon.launchd_foreign_job_left",
    message: "daemon launchd label belongs to another program; left it alone",
    meta: { label: DAEMON_PLIST_LABEL, program, action },
  })
  return program
}

/* v8 ignore start -- host adapter around launchctl and the real LaunchAgents folder @preserve */
export function hostDaemonJobView(homeDir: string, userUid: number): DaemonJobView {
  return {
    loaded: () => {
      try {
        return execFileSync("launchctl", ["print", `${userLaunchDomain(userUid)}/${DAEMON_PLIST_LABEL}`], { encoding: "utf-8", timeout: 5_000, stdio: ["ignore", "pipe", "ignore"] })
      } catch {
        return null
      }
    },
    plist: () => {
      try {
        // plutil reads binary plists too, which a hand-made job may be saved as.
        return execFileSync("plutil", ["-convert", "xml1", "-o", "-", plistFilePath(homeDir)], { encoding: "utf-8", timeout: 5_000, stdio: ["ignore", "pipe", "ignore"] })
      } catch {
        return null
      }
    },
  }
}
/* v8 ignore stop */

export interface DaemonPlistOptions {
  nodePath: string
  entryPath: string
  socketPath: string
  logDir?: string
  envPath?: string
  /** Scheduling priority (launchd `Nice`), e.g. 10 on a machine whose foreground work comes first. */
  nice?: number
}

function plistFilePath(homeDir: string): string {
  return path.join(homeDir, "Library", "LaunchAgents", `${DAEMON_PLIST_LABEL}.plist`)
}

function userLaunchDomain(userUid: number): string {
  return `gui/${userUid}`
}

export function bootoutLaunchAgentByLabel(deps: Pick<LaunchdDeps, "exec" | "userUid" | "job">): void {
  if (leaveForeignJob(deps.job, "bootout") !== null) return
  const domain = userLaunchDomain(deps.userUid)
  try {
    deps.exec(`launchctl bootout ${domain}/${DAEMON_PLIST_LABEL}`)
    emitNervesEvent({
      component: "daemon",
      event: "daemon.launchd_label_bootout",
      message: "booted out daemon launch agent by label",
      meta: { label: DAEMON_PLIST_LABEL, domain },
    })
  } catch (error) {
    emitNervesEvent({
      component: "daemon",
      event: "daemon.launchd_label_bootout_skipped",
      message: "daemon launch agent label bootout skipped",
      meta: { label: DAEMON_PLIST_LABEL, domain, reason: error instanceof Error ? error.message : String(error) },
    })
  }
}

export function generateDaemonPlist(options: DaemonPlistOptions): string {
  emitNervesEvent({
    component: "daemon",
    event: "daemon.launchd_generate_plist",
    message: "generating daemon plist",
    meta: { entryPath: options.entryPath, socketPath: options.socketPath },
  })

  const lines = [
    `<?xml version="1.0" encoding="UTF-8"?>`,
    `<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">`,
    `<plist version="1.0">`,
    `<dict>`,
    `  <key>Label</key>`,
    `  <string>${DAEMON_PLIST_LABEL}</string>`,
    `  <key>ProgramArguments</key>`,
    `  <array>`,
    `    <string>${options.nodePath}</string>`,
    `    <string>${options.entryPath}</string>`,
    `    <string>--socket</string>`,
    `    <string>${options.socketPath}</string>`,
    `  </array>`,
    `  <key>RunAtLoad</key>`,
    `  <true/>`,
    `  <key>KeepAlive</key>`,
    `  <true/>`,
  ]

  if (options.nice !== undefined && Number.isInteger(options.nice) && options.nice !== 0) {
    lines.push(`  <key>Nice</key>`, `  <integer>${options.nice}</integer>`)
  }

  if (options.envPath) {
    lines.push(
      `  <key>EnvironmentVariables</key>`,
      `  <dict>`,
      `    <key>PATH</key>`,
      `    <string>${options.envPath}</string>`,
      `  </dict>`,
    )
  }

  if (options.logDir) {
    // PR 1 decision: we no longer emit `StandardErrorPath` for the daemon.
    // The daemon's structured nerves ndjson pipeline (rotated + gzipped via
    // createNdjsonFileSink) is the source of truth for diagnostics. Writing
    // raw process stderr to an unrotated file grew to 366 MB in the wild;
    // dropping the key lets launchd forward stray stderr to the system log
    // where it gets rotated by the OS.
    lines.push(
      `  <key>StandardOutPath</key>`,
      `  <string>${path.join(options.logDir, "ouro-daemon-stdout.log")}</string>`,
    )
  }

  lines.push(`</dict>`, `</plist>`, ``)

  return lines.join("\n")
}

export function writeLaunchAgentPlist(deps: LaunchdWriteDeps, options: DaemonPlistOptions): string {
  const foreign = leaveForeignJob(deps.job, "write")
  if (foreign !== null) throw new ForeignDaemonJobError(foreign)
  const launchAgentsDir = path.join(deps.homeDir, "Library", "LaunchAgents")
  deps.mkdirp(launchAgentsDir)

  if (options.logDir) {
    deps.mkdirp(options.logDir)
  }

  const fullPath = plistFilePath(deps.homeDir)
  const xml = generateDaemonPlist(options)
  deps.writeFile(fullPath, xml)

  emitNervesEvent({
    component: "daemon",
    event: "daemon.launchd_plist_written",
    message: "daemon launch agent plist written",
    meta: { plistPath: fullPath, entryPath: options.entryPath, socketPath: options.socketPath },
  })

  return fullPath
}

export function uninstallLaunchAgent(deps: Pick<LaunchdDeps, "exec" | "existsFile" | "removeFile" | "homeDir" | "userUid" | "job">): boolean {
  if (leaveForeignJob(deps.job, "uninstall") !== null) return false
  emitNervesEvent({
    component: "daemon",
    event: "daemon.launchd_uninstall",
    message: "uninstalling launch agent",
    meta: {},
  })

  const fullPath = plistFilePath(deps.homeDir)
  bootoutLaunchAgentByLabel(deps)

  if (deps.existsFile(fullPath)) {
    deps.removeFile(fullPath)
  }

  emitNervesEvent({
    component: "daemon",
    event: "daemon.launchd_uninstalled",
    message: "launch agent uninstalled",
    meta: { plistPath: fullPath },
  })
  return true
}

export function isDaemonInstalled(deps: Pick<LaunchdDeps, "existsFile" | "homeDir">): boolean {
  emitNervesEvent({
    component: "daemon",
    event: "daemon.launchd_check_installed",
    message: "checking if daemon is installed",
    meta: {},
  })

  return deps.existsFile(plistFilePath(deps.homeDir))
}
