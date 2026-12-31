import { execFileSync } from "child_process"
import { createHash } from "crypto"
import * as fs from "fs"
import * as os from "os"
import * as path from "path"
import { stripVTControlCharacters } from "node:util"
import { emitNervesEvent } from "../../nerves/runtime"
import { readHostSelfUpdateConfig } from "./host-self-update"
import { compareCliVersions } from "./ouro-version-manager"

/**
 * Where a published @ouro.bot/cli release can be found. Some networks block
 * registry.npmjs.org and route npm through a mirror that can lag for weeks,
 * so the updater asks every source and installs from whichever one serves
 * the newest version. CI attaches the same npm tarball to a GitHub release.
 */
export type ReleaseSourceName = "npmjs" | "npm-registry" | "github"

export const CLI_PACKAGE = "@ouro.bot/cli"
export const NPMJS_REGISTRY = "https://registry.npmjs.org/"
export const NPMJS_DIST_TAGS_URL = `${NPMJS_REGISTRY}-/package/${CLI_PACKAGE.replace("/", "%2f")}/dist-tags`
export const GITHUB_RELEASES_API = "https://api.github.com/repos/ourostack/ouroboros/releases?per_page=20"
const GITHUB_API_HOST = "api.github.com"
export const GITHUB_DOWNLOAD_BASE = "https://github.com/ourostack/ouroboros/releases/download/"
/** Only releases and assets that our release workflow created are trusted. */
export const GITHUB_RELEASE_PUBLISHER = "github-actions[bot]"
const LOOKUP_TIMEOUT_MS = 15_000
const INSTALL_TIMEOUT_MS = 10 * 60_000

export interface GithubReleaseSource {
  apiUrl: string
  downloadBase: string
}

export interface ReleaseSourceDeps {
  fetchJson: (url: string, timeoutMs: number, headers?: Record<string, string>) => Promise<unknown>
  execFile: (command: string, args: string[], options: { timeoutMs: number; env?: Record<string, string> }) => Promise<string>
  /** Defaults to the ourostack/ouroboros GitHub releases. */
  github?: GithubReleaseSource
  /** Ask and install from GitHub only (the package end-to-end test). */
  githubOnly?: boolean
  /** Runs before npm is started, when the release can't share an installed version's dependencies; throws to stop there. */
  beforeNpm?: () => void
  /** Called with the installed versions that have the release's dependencies, before it is unpacked; may remove some of them. */
  beforeUnpack?: (donors: string[]) => void
  /** Report a completed failure before another source can run past the whole pass's deadline. */
  onInstallError?: (kind: "failed" | "missing", source: string, code?: string) => void
  /** Per-source lookup time limit; defaults to 15 s. `ouro up` passes a short one. */
  lookupTimeoutMs?: number
  /**
   * Whether this host configures a non-default npm registry, proxy, or CA.
   * When false (the default on hosts using registry.npmjs.org), lookupLatestRelease
   * avoids spawning an `npm view` subprocess so small devices do not spike CPU/RAM.
   */
  hasCustomNpmRegistry?: () => boolean
  /**
   * The logged-in `gh` CLI's token, or null. Unauthenticated calls to
   * api.github.com share a 60-an-hour limit per address, so a busy network
   * gets HTTP 403 and loses the GitHub source. Sent only to api.github.com.
   */
  githubToken?: () => string | null
  /** Streams a release tarball to a file, so it can be checked against its published digest before anything reads it. */
  download?: (url: string, file: string, timeoutMs: number) => Promise<void>
}

export interface CustomNpmRegistryConfigOptions {
  env?: NodeJS.ProcessEnv
  readFile?: (filePath: string) => string | null
  npmrcPaths?: readonly string[]
}

function normalizeRegistryUrl(raw: string): string {
  return raw.trim().replace(/^["']|["']$/g, "").replace(/\/+$/, "").toLowerCase()
}

function parseNpmrcHasCustomRegistry(content: string): boolean {
  const defaultOrigin = normalizeRegistryUrl(NPMJS_REGISTRY)
  for (const rawLine of content.split("\n")) {
    const line = rawLine.trim()
    if (!line || line.startsWith("#") || line.startsWith(";")) continue
    const eq = line.indexOf("=")
    if (eq < 0) continue
    const key = line.slice(0, eq).trim().toLowerCase()
    const value = line.slice(eq + 1).trim()
    if (!value) continue
    if (key === "registry" || key === "@ouro.bot:registry") {
      if (normalizeRegistryUrl(value) !== defaultOrigin) return true
    } else if (key === "proxy" || key === "https-proxy" || key === "cafile") {
      return true
    }
  }
  return false
}

function readOptionalUtf8File(filePath: string): string | null {
  try {
    return fs.readFileSync(filePath, "utf8")
  } catch {
    return null
  }
}

function defaultNpmrcPaths(env: NodeJS.ProcessEnv): string[] {
  const paths: string[] = []
  const userConfig = env.NPM_CONFIG_USERCONFIG ?? env.npm_config_userconfig
  if (typeof userConfig === "string" && userConfig.trim() !== "") {
    paths.push(userConfig.trim())
  }
  paths.push(
    path.join(os.homedir(), ".npmrc"),
    "/etc/npmrc",
    path.resolve(path.dirname(process.execPath), "..", "etc", "npmrc"),
  )
  return paths
}

/**
 * Checks env vars and `.npmrc` files without spawning `npm` to determine
 * whether this machine uses a custom npm registry, proxy, or CA bundle.
 */
export function hasCustomNpmRegistryConfig(options: CustomNpmRegistryConfigOptions = {}): boolean {
  const env = options.env ?? process.env
  const defaultOrigin = normalizeRegistryUrl(NPMJS_REGISTRY)
  for (const key of ["npm_config_registry", "NPM_CONFIG_REGISTRY", "npm_config_@ouro.bot:registry"]) {
    const value = env[key]
    if (typeof value === "string" && value.trim() !== "" && normalizeRegistryUrl(value) !== defaultOrigin) {
      return true
    }
  }
  for (const key of ["npm_config_proxy", "npm_config_https_proxy", "npm_config_cafile"]) {
    const value = env[key]
    if (typeof value === "string" && value.trim() !== "") {
      return true
    }
  }
  const readFile = options.readFile ?? readOptionalUtf8File
  const npmrcPaths = options.npmrcPaths ?? defaultNpmrcPaths(env)
  for (const filePath of npmrcPaths) {
    const content = readFile(filePath)
    if (content && parseNpmrcHasCustomRegistry(content)) return true
  }
  return false
}

/**
 * The package end-to-end test serves a packed build as a GitHub release from
 * a loopback HTTP server. Honored only with OURO_SELF_UPDATE_E2E=1 and a
 * loopback base URL, so it cannot point a real machine at another host.
 */
export function selfUpdateE2eOverrides(env: NodeJS.ProcessEnv): Pick<ReleaseSourceDeps, "github" | "githubOnly"> | null {
  const base = env.OURO_SELF_UPDATE_E2E_GITHUB_BASE?.replace(/\/+$/, "")
  if (env.OURO_SELF_UPDATE_E2E !== "1" || !base) return null
  if (!/^http:\/\/(127\.0\.0\.1|localhost):\d+$/.test(base)) return null
  return { github: { apiUrl: `${base}/releases`, downloadBase: `${base}/releases/download/` }, githubOnly: true }
}

/** The logged-in `gh` CLI's token for github.com, or null when gh is missing or logged out. Never logged or stored. */
export function readGhToken(run: typeof execFileSync = execFileSync): string | null {
  try {
    const token = String(run("gh", ["auth", "token", "--hostname", "github.com"], { encoding: "utf8", timeout: 10_000, stdio: ["ignore", "pipe", "ignore"] })).trim()
    return token === "" ? null : token
  } catch {
    return null
  }
}

export interface SourceAnswer {
  source: ReleaseSourceName
  version?: string
  tarballUrl?: string
  /** The GitHub asset's published sha256 digest, when GitHub lists one. */
  sha256?: string
  error?: string
}

export interface ReleaseLookup {
  latestVersion: string | null
  answers: SourceAnswer[]
}

export function githubTarballName(version: string): string {
  return `ouro.bot-cli-${version}.tgz`
}

/** npm lists a version before it serves its tarball: ETARGET, or a 404 on that release's download. */
export function isTarballNotServedYet(output: string, version: string, githubUrl?: string): boolean {
  const text = stripVTControlCharacters(output)
  const code = /\bnpm (?:error|ERR!) code (\S+)/.exec(text)?.[1] ?? /\b(ETARGET|E404)\b/.exec(text)?.[1]
  if (code !== "E404") return code === "ETARGET"

  // Warnings can name unrelated tarballs. Only the URL of the failed GET identifies what was missing.
  const request = /(?:^|\| )npm (?:error|ERR!) 404 (?:Not Found - )?GET (https?:\/\/[^\s?#]+)/im.exec(text)?.[1]
  if (!request) return false
  if (githubUrl) return request === githubUrl
  const url = request.replace(/%40/g, "@").replace(/%2f/gi, "/")
  return url.endsWith(`/${CLI_PACKAGE}/-/cli-${version}.tgz`)
}

/** A deadline enforced by the updater, not a completed npm error such as ETIMEDOUT. */
export class ReleaseTimeout extends Error {}

/** A 404 from the selected tarball download, not a metadata lookup. */
export class ReleaseTarballMissing extends Error {}
class SharingUnavailable extends Error {}

/** Node's fetch gives up on a silent server before our own deadline, and names why only in the cause. */
const FETCH_TIMEOUT_CODES = new Set(["UND_ERR_CONNECT_TIMEOUT", "UND_ERR_HEADERS_TIMEOUT", "UND_ERR_BODY_TIMEOUT", "ETIMEDOUT"])

function isReleaseTimeout(error: unknown): boolean {
  if (error instanceof ReleaseTimeout || (error instanceof DOMException && error.name === "TimeoutError")) return true
  const cause = error instanceof TypeError ? (error.cause as { code?: string } | undefined) : undefined
  return cause?.code !== undefined && FETCH_TIMEOUT_CODES.has(cause.code)
}

interface InstallFailure {
  detail: string
  kind: "missing" | "timeout" | "failed"
}

export class ReleaseInstallError extends Error {
  readonly failures: string[]
  readonly firstHardFailure?: string
  readonly notServedYet: boolean
  readonly allTimedOut: boolean

  constructor(version: string, attempts: InstallFailure[]) {
    const failures = attempts.map((attempt) => attempt.detail)
    super(`could not install ${version} from any source (${failures.join("; ")})`)
    this.failures = failures
    this.firstHardFailure = attempts.find(attempt => attempt.kind === "failed")?.detail
      ?? attempts.find(attempt => attempt.kind === "timeout")?.detail
    this.notServedYet = attempts.length > 0 && this.firstHardFailure === undefined
    this.allTimedOut = attempts.length > 0 && attempts.every(attempt => attempt.kind === "timeout")
  }
}

/** A failed command's code and path lines, which name what failed (npm EEXIST names the file), then its last lines. */
export function failureTail(output: string): string {
  const text = stripVTControlCharacters(output)
  const lines = text.split("\n").map((line) => line.trim()).filter((line) => line !== "" && !/^npm warn\b/i.test(line))
  const kept = new Set([...lines.filter((line) => /^(?:npm \S+ failed: )?npm (?:error|ERR!) (code|path) /.test(line)), ...lines.slice(-3)])
  return (lines.length === 0 ? text.split("\n")[0] : [...kept].join(" | ")).slice(0, 400)
}

/** Why a child command failed. One stopped at its time limit prints no error of its own, so say that instead of its half-finished output. */
export function commandFailure(command: string, args: string[], error: { killed?: boolean; message: string }, stderr: string, timeoutMs: number): string {
  const name = [command, ...args.slice(0, 1)].join(" ")
  if (error.killed) return `${name} was stopped after ${Math.round(timeoutMs / 1000)} s without finishing. Fix: try again when this machine is less busy`
  return `${name} failed: ${stderr.trim() || error.message}`
}

function message(error: unknown): string {
  return error instanceof Error ? error.message : String(error)
}

async function askNpmjs(deps: ReleaseSourceDeps): Promise<SourceAnswer> {
  const body = await deps.fetchJson(NPMJS_DIST_TAGS_URL, deps.lookupTimeoutMs ?? LOOKUP_TIMEOUT_MS) as {
    "dist-tags"?: Record<string, unknown>
    latest?: unknown
  } | null
  const version = body?.["dist-tags"]?.latest ?? body?.latest
  if (typeof version !== "string") throw new Error("registry response has no latest dist-tag")
  return { source: "npmjs", version }
}

async function askConfiguredRegistry(deps: ReleaseSourceDeps): Promise<SourceAnswer> {
  const stdout = await deps.execFile("npm", ["view", CLI_PACKAGE, "dist-tags.latest", "--json"], { timeoutMs: deps.lookupTimeoutMs ?? LOOKUP_TIMEOUT_MS })
  const version = JSON.parse(stdout.trim()) as unknown
  if (typeof version !== "string") throw new Error("npm view returned no latest dist-tag")
  return { source: "npm-registry", version }
}

interface GithubRelease {
  tag_name?: unknown
  draft?: unknown
  author?: { login?: unknown } | null
  assets?: Array<{ name?: unknown; browser_download_url?: unknown; digest?: unknown; uploader?: { login?: unknown } | null }>
}

async function askGithub(deps: ReleaseSourceDeps): Promise<SourceAnswer> {
  const github = deps.github ?? { apiUrl: GITHUB_RELEASES_API, downloadBase: GITHUB_DOWNLOAD_BASE }
  const timeoutMs = deps.lookupTimeoutMs ?? LOOKUP_TIMEOUT_MS
  const token = new URL(github.apiUrl).host === GITHUB_API_HOST ? deps.githubToken?.() ?? null : null
  let releases: unknown
  if (token) {
    try {
      releases = await deps.fetchJson(github.apiUrl, timeoutMs, { authorization: `Bearer ${token}` })
    } catch (error) {
      // A stale gh login must not cost the source: ask again without it.
      emitNervesEvent({
        level: "warn",
        component: "daemon",
        event: "daemon.self_update_github_token_rejected",
        message: "the GitHub releases lookup failed with the gh token; retrying without it",
        meta: { error: message(error) },
      })
      releases = await deps.fetchJson(github.apiUrl, timeoutMs)
    }
  } else {
    releases = await deps.fetchJson(github.apiUrl, timeoutMs)
  }
  if (!Array.isArray(releases)) throw new Error("GitHub releases response is not a list")
  let best: SourceAnswer | null = null
  for (const release of releases as GithubRelease[]) {
    if (release.draft === true || typeof release.tag_name !== "string") continue
    const tag = /^v(\d+\.\d+\.\d+(?:-[0-9A-Za-z.]+)?)$/.exec(release.tag_name)
    if (!tag || release.author?.login !== GITHUB_RELEASE_PUBLISHER) continue
    const version = tag[1]!
    const name = githubTarballName(version)
    const expectedUrl = `${github.downloadBase}v${version}/${name}`
    const asset = (release.assets ?? []).find((entry) =>
      entry.name === name &&
      entry.browser_download_url === expectedUrl &&
      entry.uploader?.login === GITHUB_RELEASE_PUBLISHER)
    if (!asset) continue
    if (!best || compareCliVersions(version, best.version as string) > 0) {
      const sha256 = typeof asset.digest === "string" ? /^sha256:([0-9a-f]{64})$/.exec(asset.digest)?.[1] : undefined
      best = { source: "github", version, tarballUrl: expectedUrl, ...(sha256 ? { sha256 } : {}) }
    }
  }
  if (!best) throw new Error(`no GitHub release published by ${GITHUB_RELEASE_PUBLISHER} carries an npm tarball`)
  return best
}

/**
 * The update check reads a registry-shaped document. When no source answered,
 * say so in words the `ouro up` phase summary maps to "registry unavailable".
 */
export function lookupAsRegistryJson(lookup: ReleaseLookup): { "dist-tags": { latest: string } } {
  if (!lookup.latestVersion) {
    const detail = lookup.answers.map((answer) => `${answer.source}: ${answer.error}`).join("; ")
    throw new Error(`registry unavailable (${detail})`)
  }
  return { "dist-tags": { latest: lookup.latestVersion } }
}

function newestVersionFromAnswers(answers: readonly SourceAnswer[]): string | null {
  let latestVersion: string | null = null
  for (const answer of answers) {
    if (answer.version && (!latestVersion || compareCliVersions(answer.version, latestVersion) > 0)) {
      latestVersion = answer.version
    }
  }
  return latestVersion
}

export async function lookupLatestRelease(deps: ReleaseSourceDeps): Promise<ReleaseLookup> {
  const httpAsks: Array<[ReleaseSourceName, () => Promise<SourceAnswer>]> = [
    ["npmjs", () => askNpmjs(deps)],
    ["github", () => askGithub(deps)],
  ]
  const answers = await Promise.all(
    httpAsks
      .filter(([source]) => !deps.githubOnly || source === "github")
      .map(async ([source, ask]) => {
        try {
          return await ask()
        } catch (error) {
          return { source, error: message(error) } satisfies SourceAnswer
        }
      }),
  )
  let latestVersion = newestVersionFromAnswers(answers)

  // Spawn `npm view` only when lightweight HTTP sources both failed and this
  // host configures a non-default npm registry, proxy, or CA. On normal and
  // small-disk hosts using registry.npmjs.org, spawning npm duplicates askNpmjs
  // while booting a second Node + npm CLI process that spikes CPU and memory.
  if (!deps.githubOnly && !latestVersion && (deps.hasCustomNpmRegistry ?? hasCustomNpmRegistryConfig)()) {
    let registryAnswer: SourceAnswer
    try {
      registryAnswer = await askConfiguredRegistry(deps)
    } catch (error) {
      registryAnswer = { source: "npm-registry", error: failureTail(message(error)) }
    }
    answers.push(registryAnswer)
    latestVersion = newestVersionFromAnswers(answers)
  }

  emitNervesEvent({
    component: "daemon",
    event: "daemon.self_update_lookup",
    message: "looked up the latest published CLI release",
    meta: {
      latestVersion,
      answers: answers.map((answer) => `${answer.source}=${answer.version ?? `error: ${answer.error}`}`).join("; "),
    },
  })
  return { latestVersion, answers }
}

/** Download a release tarball into `folder` and check it against its published digest (hex); returns the local file. */
async function downloadVerified(url: string, algorithm: "sha256" | "sha512", digest: string, folder: string, deps: Pick<ReleaseSourceDeps, "download">): Promise<string> {
  if (!deps.download) throw new Error("cannot download the release to check its digest")
  const file = path.join(folder, path.basename(new URL(url).pathname))
  await deps.download(url, file, INSTALL_TIMEOUT_MS)
  const hash = createHash(algorithm)
  for await (const chunk of fs.createReadStream(file)) hash.update(chunk as Buffer)
  const actual = hash.digest("hex")
  if (actual !== digest) throw new Error(`downloaded tarball ${algorithm} ${actual} does not match the release digest ${digest}`)
  emitNervesEvent({
    component: "daemon",
    event: "daemon.self_update_tarball_verified",
    message: "downloaded a release tarball and matched its published digest",
    meta: { url, algorithm, digest },
  })
  return file
}

type InstallDeps = Pick<ReleaseSourceDeps, "execFile" | "githubOnly" | "download" | "beforeNpm" | "beforeUnpack" | "onInstallError"> & Partial<Pick<ReleaseSourceDeps, "fetchJson">>

const PACKAGE_IN_PREFIX = path.join("node_modules", ...CLI_PACKAGE.split("/"))

/** What a package's shrinkwrap makes npm install, leaving out the release number and development packages; null without one. */
function lockedDependencies(packageRoot: string): { key: string; required: string[]; optional: string[] } | null {
  const text = readOptionalUtf8File(path.join(packageRoot, "npm-shrinkwrap.json"))
  if (text === null) return null
  const { "": root, ...packages } = (JSON.parse(text) as { packages: Record<string, Record<string, unknown>> }).packages
  const installs = Object.entries(packages).filter(([, entry]) => !entry.dev)
  return {
    key: JSON.stringify([{ ...root, version: undefined, devDependencies: undefined }, installs]),
    required: installs.filter(([, entry]) => !entry.optional && !entry.devOptional).map(([folder]) => folder),
    optional: Object.keys(root!.optionalDependencies ?? {}).map((name) => `node_modules/${name}`),
  }
}

/** Hard-link every file of `from` that `to` doesn't have. Symlinks are made again: macOS would link what they point at. */
function linkMissing(from: string, to: string): void {
  fs.mkdirSync(to, { recursive: true })
  for (const entry of fs.readdirSync(from, { withFileTypes: true })) {
    const [source, target] = [path.join(from, entry.name), path.join(to, entry.name)]
    if (entry.isDirectory()) linkMissing(source, target)
    else if (fs.existsSync(target)) continue
    else if (entry.isSymbolicLink()) fs.symlinkSync(fs.readlinkSync(source), target)
    else fs.linkSync(source, target)
  }
}

/**
 * Build `version` in `folder` without npm: unpack its tarball and hard-link the dependencies of an installed version
 * whose shrinkwrap locks the same ones, as neighbouring releases do. Deleting either version leaves the other's files.
 * Throws when it can't, and npm then installs the release.
 */
async function buildFromInstalled(version: string, lookup: ReleaseLookup, cliHome: string, folder: string, deps: InstallDeps): Promise<ReleaseSourceName> {
  const github = lookup.answers.find((answer) => answer.source === "github" && answer.version === version && answer.sha256)
  let tarball: string
  let source: ReleaseSourceName = "github"
  if (github) {
    tarball = await downloadVerified(github.tarballUrl as string, "sha256", github.sha256 as string, folder, deps)
  } else {
    if (deps.githubOnly || !deps.fetchJson) throw new SharingUnavailable("no source gives this release's digest")
    source = "npmjs"
    const { dist } = await deps.fetchJson(`${NPMJS_REGISTRY}${CLI_PACKAGE.replace("/", "%2f")}/${version}`, LOOKUP_TIMEOUT_MS) as { dist: { tarball: string; integrity: string } }
    tarball = await downloadVerified(dist.tarball, "sha512", Buffer.from(dist.integrity.replace(/^sha512-/, ""), "base64").toString("hex"), folder, deps)
  }
  const unpack = (...only: string[]) => deps.execFile("tar", ["-xzof", tarball, "-C", folder, ...only], { timeoutMs: INSTALL_TIMEOUT_MS })
  const lock = "package/npm-shrinkwrap.json"
  try {
    await unpack(lock)
  } catch (error) {
    if (isReleaseTimeout(error)) throw error
    // tar uses the same exit code for a missing member and an extraction failure.
    const listing = await deps.execFile("tar", ["-tzf", tarball], { timeoutMs: INSTALL_TIMEOUT_MS })
      .catch(() => { throw error })
    const members = listing.split("\n")
    if (members.includes("package/package.json") && !members.includes(lock)) throw new SharingUnavailable("release has no dependency lock")
    throw error
  }
  const wanted = lockedDependencies(path.join(folder, "package"))
  const lean = readHostSelfUpdateConfig(cliHome)?.lean === true
  const versions = path.join(cliHome, "versions")
  // Not from `version` itself: an install over it is there to repair it.
  const donors = fs.readdirSync(versions).filter((name) => {
    if (name === version) return false
    const installed = path.join(versions, name, PACKAGE_IN_PREFIX)
    return wanted !== null && lockedDependencies(installed)?.key === wanted.key
      // It has to hold them all: npm puts them elsewhere when it installs from a downloaded tarball, and a lean install
      // left the optional ones out, which only a lean machine can do without.
      && [...wanted.required, ...(lean ? [] : wanted.optional)].every((folder) => fs.existsSync(path.join(installed, folder)))
  })
  if (donors.length === 0) throw new SharingUnavailable("no installed version has the same dependencies")
  deps.beforeUnpack?.(donors)
  const donor = donors.map((name) => path.join(versions, name)).find((prefix) => fs.existsSync(prefix))!

  await unpack()
  fs.rmSync(tarball)
  const packageRoot = path.join(folder, PACKAGE_IN_PREFIX)
  fs.mkdirSync(path.dirname(packageRoot), { recursive: true })
  fs.renameSync(path.join(folder, "package"), packageRoot)
  linkMissing(path.join(donor, PACKAGE_IN_PREFIX, "node_modules"), path.join(packageRoot, "node_modules"))
  linkMissing(path.join(donor, "node_modules", ".bin"), path.join(folder, "node_modules", ".bin"))
  // npm makes a package's commands executable when it installs them; the tarball doesn't.
  const { bin } = JSON.parse(fs.readFileSync(path.join(packageRoot, "package.json"), "utf8")) as { bin: Record<string, string> }
  for (const command of Object.values(bin)) fs.chmodSync(path.join(packageRoot, command), 0o755)
  return source
}

/**
 * Install `version` into `~/.ouro-cli/versions/<version>`: from an installed
 * version's dependencies when they are the same, else with npm, trying each
 * source that can serve it. Returns the source that worked.
 *
 * Each attempt writes into a new, empty folder under `staging/`, and the folder becomes
 * `versions/<version>` only once it is complete. So npm never installs over a
 * half-written tree that an earlier failed or killed attempt left behind, and
 * two installers never write into the same folder (2026-12-20: three
 * sources in a row failed on npm EEXIST in one shared folder, and the update
 * stalled for hours).
 */
export async function installRelease(
  version: string,
  lookup: ReleaseLookup,
  cliHome: string,
  deps: InstallDeps,
): Promise<ReleaseSourceName> {
  const prefix = path.join(cliHome, "versions", version)
  const staging = path.join(cliHome, "staging")
  for (const folder of [staging, path.dirname(prefix)]) fs.mkdirSync(folder, { recursive: true })
  // A download and an npm run each stop at the install timeout, so an older folder belongs to no live install.
  for (const entry of fs.readdirSync(staging)) {
    const folder = path.join(staging, entry)
    const ageMs = Date.now() - (fs.statSync(folder, { throwIfNoEntry: false })?.mtimeMs ?? Date.now())
    if (ageMs > 2 * INSTALL_TIMEOUT_MS) fs.rmSync(folder, { recursive: true, force: true })
  }
  const finish = (folder: string, source: ReleaseSourceName, sharedDependencies: boolean): ReleaseSourceName => {
    fs.rmSync(prefix, { recursive: true, force: true })
    fs.renameSync(folder, prefix)
    emitNervesEvent({
      component: "daemon",
      event: "daemon.self_update_installed",
      message: "installed CLI release for self-update",
      meta: { version, source, sharedDependencies },
    })
    return source
  }
  const failures: InstallFailure[] = []
  const recordFailure = (source: ReleaseSourceName | "shared install", error: unknown, githubUrl?: string) => {
    const text = message(error)
    // Classify before shortening diagnostics: npm often names the missing tarball near the top.
    const timedOut = isReleaseTimeout(error)
    const missing = error instanceof ReleaseTarballMissing || (source !== "shared install" && isTarballNotServedYet(text, version, githubUrl))
    const detail = `${source}: ${failureTail(text)}`
    const kind = timedOut ? "timeout" : missing ? "missing" : "failed"
    // The fallback could succeed. Keep paths, URLs and other installer output out of the progress report.
    if (kind !== "timeout") deps.onInstallError?.(kind, source, /\bnpm (?:error|ERR!) code ([A-Z0-9_]+)\b/.exec(stripVTControlCharacters(text))?.[1])
    failures.push({ detail, kind })
  }
  const shared = fs.mkdtempSync(path.join(staging, `${version}-`))
  try {
    return finish(shared, await buildFromInstalled(version, lookup, cliHome, shared, deps), true)
  } catch (error) {
    // An unavailable donor isn't a failed attempt. A download, verification or unpacking failure is.
    if (!(error instanceof SharingUnavailable)) recordFailure("shared install", error)
    emitNervesEvent({
      component: "daemon",
      event: "daemon.self_update_needs_npm",
      message: "npm installs this release, since its dependencies could not be taken from an installed version",
      meta: { version, reason: message(error) },
    })
  } finally {
    fs.rmSync(shared, { recursive: true, force: true })
  }
  deps.beforeNpm?.()

  const github = lookup.answers.find((answer) => answer.source === "github" && answer.version === version && answer.tarballUrl)
  const attempts: Array<[ReleaseSourceName, string[]]> = [
    ["npm-registry", [`${CLI_PACKAGE}@${version}`]],
    ...(github ? [["github", [github.tarballUrl as string]] as [ReleaseSourceName, string[]]] : []),
    ["npmjs", [`${CLI_PACKAGE}@${version}`, "--registry", NPMJS_REGISTRY]],
  ]
  for (const [source, spec] of attempts.filter(([source]) => !deps.githubOnly || source === "github")) {
    const folder = fs.mkdtempSync(path.join(staging, `${version}-`))
    // A small machine keeps none of npm's downloads: they came to 137 MB on a KVM with 973 MB of storage.
    const downloads = fs.mkdtempSync(path.join(staging, "downloads-"))
    const discard = readHostSelfUpdateConfig(cliHome)?.lean === true
    try {
      if (source === "github" && github?.sha256) {
        spec[0] = await downloadVerified(github.tarballUrl as string, "sha256", github.sha256, downloads, deps)
      }
      // No install scripts: better-sqlite3 ships its native modules, yet npm runs node-gyp for it, which compiles
      // nothing and cost 110 MB of memory and 110 MB of writes on arm64 Linux (measured 2026-12-23). The self-update
      // package test opens a database on the result.
      await deps.execFile("npm", ["install", "--prefix", folder, "--ignore-scripts", "--no-audit", "--no-fund", ...spec], {
        timeoutMs: INSTALL_TIMEOUT_MS,
        ...(discard ? { env: { npm_config_cache: path.join(downloads, "npm") } } : {}),
      })
      return finish(folder, source, false)
    } catch (error) {
      recordFailure(source, error, source === "github" ? github?.tarballUrl : undefined)
    } finally {
      fs.rmSync(folder, { recursive: true, force: true })
      fs.rmSync(downloads, { recursive: true, force: true })
    }
  }
  throw new ReleaseInstallError(version, failures)
}
