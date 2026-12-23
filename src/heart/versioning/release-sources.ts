import { execFileSync } from "child_process"
import { createHash } from "crypto"
import * as fs from "fs"
import * as os from "os"
import * as path from "path"
import { emitNervesEvent } from "../../nerves/runtime"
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
  /** Delete npm's and node-gyp's downloads after an install: they came to 137 MB on a KVM with 973 MB of storage. */
  discardDownloads?: boolean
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
  /** Downloads a GitHub release asset, so its bytes can be checked against the release's digest before npm sees them. */
  fetchBytes?: (url: string, timeoutMs: number) => Promise<Buffer>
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

/** A failed command's code and path lines, which name what failed (npm EEXIST names the file), then its last lines. */
export function failureTail(output: string): string {
  // eslint-disable-next-line no-control-regex -- strips ANSI escape sequences
  const text = output.replace(/\x1b\[[0-9;?]*[ -/]*[@-~]/g, "")
  const lines = text.split("\n").map((line) => line.trim()).filter((line) => line !== "" && !/^npm warn\b/i.test(line))
  const kept = new Set([...lines.filter((line) => /^npm error (code|path) /.test(line)), ...lines.slice(-3)])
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

/** Download a release tarball and check it against the digest GitHub published; returns the local file. */
async function downloadVerified(url: string, sha256: string, deps: Pick<ReleaseSourceDeps, "fetchBytes">): Promise<string> {
  if (!deps.fetchBytes) throw new Error("cannot download the release to check its digest")
  const bytes = await deps.fetchBytes(url, INSTALL_TIMEOUT_MS)
  const actual = createHash("sha256").update(bytes).digest("hex")
  if (actual !== sha256) throw new Error(`downloaded tarball sha256 ${actual} does not match the release digest ${sha256}`)
  const file = path.join(fs.mkdtempSync(path.join(os.tmpdir(), "ouro-release-")), path.basename(new URL(url).pathname))
  fs.writeFileSync(file, bytes)
  emitNervesEvent({
    component: "daemon",
    event: "daemon.self_update_tarball_verified",
    message: "downloaded a GitHub release tarball and matched its published sha256",
    meta: { url, sha256 },
  })
  return file
}

/**
 * Install `version` into `~/.ouro-cli/versions/<version>`, trying each source
 * that can serve it. Returns the source that worked.
 *
 * npm writes into a new, empty folder under `staging/`, and the folder becomes
 * `versions/<version>` only once npm succeeds. So npm never installs over a
 * half-written tree that an earlier failed or killed attempt left behind, and
 * two installers never write into the same folder (2026-12-20: three
 * sources in a row failed on npm EEXIST in one shared folder, and the update
 * stalled for hours).
 */
export async function installRelease(
  version: string,
  lookup: ReleaseLookup,
  cliHome: string,
  deps: Pick<ReleaseSourceDeps, "execFile" | "githubOnly" | "fetchBytes" | "discardDownloads">,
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
  const github = lookup.answers.find((answer) => answer.source === "github" && answer.version === version && answer.tarballUrl)
  const attempts: Array<[ReleaseSourceName, string[]]> = [
    ["npm-registry", [`${CLI_PACKAGE}@${version}`]],
    ...(github ? [["github", [github.tarballUrl as string]] as [ReleaseSourceName, string[]]] : []),
    ["npmjs", [`${CLI_PACKAGE}@${version}`, "--registry", NPMJS_REGISTRY]],
  ]
  const failures: string[] = []
  for (const [source, spec] of attempts.filter(([source]) => !deps.githubOnly || source === "github")) {
    const folder = fs.mkdtempSync(path.join(staging, `${version}-`))
    const downloads = deps.discardDownloads ? fs.mkdtempSync(path.join(staging, "downloads-")) : null
    let verified: string | null = null
    try {
      if (source === "github" && github?.sha256) {
        verified = await downloadVerified(github.tarballUrl as string, github.sha256, deps)
        spec[0] = verified
      }
      await deps.execFile("npm", ["install", "--prefix", folder, ...spec], {
        timeoutMs: INSTALL_TIMEOUT_MS,
        ...(downloads ? { env: { npm_config_cache: path.join(downloads, "npm"), npm_config_devdir: path.join(downloads, "node-gyp") } } : {}),
      })
      fs.rmSync(prefix, { recursive: true, force: true })
      fs.renameSync(folder, prefix)
      emitNervesEvent({
        component: "daemon",
        event: "daemon.self_update_installed",
        message: "installed CLI release for self-update",
        meta: { version, source },
      })
      return source
    } catch (error) {
      failures.push(`${source}: ${failureTail(message(error))}`)
    } finally {
      fs.rmSync(folder, { recursive: true, force: true })
      if (downloads) fs.rmSync(downloads, { recursive: true, force: true })
      if (verified) fs.rmSync(path.dirname(verified), { recursive: true, force: true })
    }
  }
  throw Object.assign(new Error(`could not install ${version} from any source (${failures.join("; ")})`), { failures })
}
