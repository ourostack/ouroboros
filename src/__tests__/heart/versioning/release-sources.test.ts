import { execFileSync } from "child_process"
import { createHash } from "crypto"
import * as fs from "fs"
import * as os from "os"
import * as path from "path"
import { describe, expect, it, vi } from "vitest"

import {
  commandFailure,
  GITHUB_DOWNLOAD_BASE,
  failureTail,
  GITHUB_RELEASES_API,
  githubTarballName,
  hasCustomNpmRegistryConfig,
  installRelease,
  lookupAsRegistryJson,
  lookupLatestRelease,
  NPMJS_DIST_TAGS_URL,
  NPMJS_REGISTRY,
  readGhToken,
  ReleaseTimeout,
  selfUpdateE2eOverrides,
  type ReleaseSourceDeps,
} from "../../../heart/versioning/release-sources"
import { writeHostSelfUpdateConfig } from "../../../heart/versioning/host-self-update"
import { runSelfUpdate } from "../../../heart/versioning/self-update"
import { createDefaultSelfUpdateDeps, releaseSourceDeps } from "../../../heart/versioning/self-update-defaults"

const LEAN = { schemaVersion: 1 as const, enabled: true, lean: true, minMemAvailableMb: 0, reserveMb: 0 }

const BOT = { login: "github-actions[bot]" }

function assetUrl(version: string): string {
  return `${GITHUB_DOWNLOAD_BASE}v${version}/${githubTarballName(version)}`
}

function githubRelease(version: string, withAsset = true, draft = false) {
  return {
    tag_name: `v${version}`,
    draft,
    author: BOT,
    assets: withAsset ? [{ name: githubTarballName(version), browser_download_url: assetUrl(version), uploader: BOT }] : [],
  }
}

function deps(overrides: {
  npmjs?: unknown
  registry?: string | Error
  github?: unknown
  hasCustomNpmRegistry?: () => boolean
} = {}): ReleaseSourceDeps {
  return {
    fetchJson: vi.fn(async (url: string) => {
      const value = url === GITHUB_RELEASES_API ? overrides.github : overrides.npmjs
      if (value instanceof Error) throw value
      return value
    }),
    execFile: vi.fn(async () => {
      if (overrides.registry instanceof Error) throw overrides.registry
      return overrides.registry ?? "\"0.1.0-alpha.853\"\n"
    }),
    hasCustomNpmRegistry: overrides.hasCustomNpmRegistry ?? (() => false),
  }
}

describe("hasCustomNpmRegistryConfig", () => {
  it("returns false when no custom registry, proxy, or cafile is configured", () => {
    expect(hasCustomNpmRegistryConfig({
      env: {},
      npmrcPaths: ["/a/.npmrc", "/b/.npmrc"],
      readFile: (p) => (p === "/a/.npmrc"
        ? "# comment\n; semicolon comment\n\ninvalidline\nempty=\nomit=optional\nregistry=https://registry.npmjs.org/\n"
        : null),
    })).toBe(false)
  })

  it("detects custom registry, proxy, or cafile from environment variables", () => {
    expect(hasCustomNpmRegistryConfig({ env: { npm_config_registry: "https://registry.npmjs.org" }, npmrcPaths: [] })).toBe(false)
    expect(hasCustomNpmRegistryConfig({ env: { npm_config_registry: "https://mirror.example/npm/" }, npmrcPaths: [] })).toBe(true)
    expect(hasCustomNpmRegistryConfig({ env: { NPM_CONFIG_REGISTRY: "https://mirror.example/npm" }, npmrcPaths: [] })).toBe(true)
    expect(hasCustomNpmRegistryConfig({ env: { "npm_config_@ouro.bot:registry": "https://mirror.example/npm" }, npmrcPaths: [] })).toBe(true)
    expect(hasCustomNpmRegistryConfig({ env: { npm_config_proxy: "http://proxy.example:8080" }, npmrcPaths: [] })).toBe(true)
    expect(hasCustomNpmRegistryConfig({ env: { npm_config_https_proxy: "http://proxy.example:8080" }, npmrcPaths: [] })).toBe(true)
    expect(hasCustomNpmRegistryConfig({ env: { npm_config_cafile: "/etc/ssl/corp.pem" }, npmrcPaths: [] })).toBe(true)
  })

  it("detects custom registry, scoped registry, proxy, https-proxy, or cafile in npmrc files", () => {
    for (const line of [
      "registry = https://mirror.example/npm/",
      "@ouro.bot:registry=\"https://mirror.example/npm/\"",
      "proxy=http://proxy.example:8080",
      "https-proxy=http://proxy.example:8080",
      "cafile=/etc/ssl/corp.pem",
    ]) {
      expect(hasCustomNpmRegistryConfig({
        env: {},
        npmrcPaths: ["/fake/.npmrc"],
        readFile: () => `${line}\n`,
      })).toBe(true)
    }
  })

  it("reads NPM_CONFIG_USERCONFIG and default paths cleanly with real filesystem reads", () => {
    const dir = fs.mkdtempSync(path.join(os.tmpdir(), "npmrc-check-"))
    try {
      const userRc = path.join(dir, "custom.npmrc")
      fs.writeFileSync(userRc, "registry=https://mirror.example/npm/\n", "utf8")
      expect(hasCustomNpmRegistryConfig({ env: { NPM_CONFIG_USERCONFIG: userRc } })).toBe(true)
      expect(hasCustomNpmRegistryConfig({ env: { npm_config_userconfig: userRc } })).toBe(true)
      expect(hasCustomNpmRegistryConfig({ env: { NPM_CONFIG_USERCONFIG: "   " }, readFile: () => null })).toBe(false)
      expect(hasCustomNpmRegistryConfig({ env: { npm_config_userconfig: path.join(dir, "missing.npmrc") }, npmrcPaths: [path.join(dir, "missing.npmrc")] })).toBe(false)
      // Default env/paths path completes cleanly without throwing.
      expect(typeof hasCustomNpmRegistryConfig()).toBe("boolean")
    } finally {
      fs.rmSync(dir, { recursive: true, force: true })
    }
  })
})

describe("lookupLatestRelease", () => {
  it("takes the newest version over lightweight HTTP (dist-tags + GitHub) without spawning npm", async () => {
    const d = deps({
      npmjs: new Error("Recv failure: Socket is not connected"),
      registry: "\"0.1.0-alpha.853\"",
      github: [githubRelease("0.1.0-alpha.895"), githubRelease("0.1.0-alpha.896"), githubRelease("0.1.0-alpha.894"), githubRelease("0.1.0-alpha.897", false), githubRelease("0.1.0-alpha.898", true, true), { tag_name: 42 }],
      hasCustomNpmRegistry: () => true,
    })

    const result = await lookupLatestRelease(d)

    expect(result.latestVersion).toBe("0.1.0-alpha.896")
    expect(result.answers).toEqual([
      { source: "npmjs", error: "Recv failure: Socket is not connected" },
      { source: "github", version: "0.1.0-alpha.896", tarballUrl: assetUrl("0.1.0-alpha.896") },
    ])
    expect(d.fetchJson).toHaveBeenCalledWith(NPMJS_DIST_TAGS_URL, 15_000)
    expect(d.execFile).not.toHaveBeenCalled()
  })

  it("reads flat dist-tags and nested dist-tags from npmjs without spawning npm", async () => {
    const flatDeps = deps({
      npmjs: { latest: "0.1.0-alpha.901" },
      github: { message: "rate limited" },
    })
    const flat = await lookupLatestRelease(flatDeps)
    expect(flat.latestVersion).toBe("0.1.0-alpha.901")
    expect(flat.answers[1]).toEqual({ source: "github", error: "GitHub releases response is not a list" })
    expect(flatDeps.execFile).not.toHaveBeenCalled()

    const nested = await lookupLatestRelease(deps({
      npmjs: { "dist-tags": { latest: "0.1.0-alpha.900" } },
      github: [githubRelease("0.1.0-alpha.896")],
    }))
    expect(nested.latestVersion).toBe("0.1.0-alpha.900")

    const githubNewer = await lookupLatestRelease(deps({
      npmjs: { latest: "0.1.0-alpha.895" },
      github: [githubRelease("0.1.0-alpha.902")],
    }))
    expect(githubNewer.latestVersion).toBe("0.1.0-alpha.902")
  })

  it("does not spawn npm view on a default-registry host even when both HTTP sources fail", async () => {
    const d = deps({
      npmjs: {},
      github: [githubRelease("0.1.0-alpha.1", false)],
      hasCustomNpmRegistry: () => false,
    })
    const result = await lookupLatestRelease(d)
    expect(result.latestVersion).toBeNull()
    expect(d.execFile).not.toHaveBeenCalled()
    expect(result.answers.map((answer) => answer.error)).toEqual([
      "registry response has no latest dist-tag",
      "no GitHub release published by github-actions[bot] carries an npm tarball",
    ])
  })

  it("falls back to npm view only when both HTTP sources fail and a custom npm registry is configured", async () => {
    const okDeps = deps({
      npmjs: new Error("ENOTCONN"),
      github: new Error("HTTP 403"),
      registry: "\"0.1.0-alpha.853\"\n",
      hasCustomNpmRegistry: () => true,
    })
    const okResult = await lookupLatestRelease(okDeps)
    expect(okResult.latestVersion).toBe("0.1.0-alpha.853")
    expect(okResult.answers).toEqual([
      { source: "npmjs", error: "ENOTCONN" },
      { source: "github", error: "HTTP 403" },
      { source: "npm-registry", version: "0.1.0-alpha.853" },
    ])
    expect(okDeps.execFile).toHaveBeenCalledWith("npm", ["view", "@ouro.bot/cli", "dist-tags.latest", "--json"], { timeoutMs: 15_000 })

    const malformedDeps = deps({
      npmjs: {},
      github: [githubRelease("0.1.0-alpha.1", false)],
      registry: "null",
      hasCustomNpmRegistry: () => true,
    })
    const malformed = await lookupLatestRelease(malformedDeps)
    expect(malformed.latestVersion).toBeNull()
    expect(malformed.answers[2]).toEqual({ source: "npm-registry", error: "npm view returned no latest dist-tag" })
  })

  it("uses default hasCustomNpmRegistryConfig when hasCustomNpmRegistry dep is omitted", async () => {
    const d: ReleaseSourceDeps = {
      fetchJson: vi.fn(async () => { throw new Error("offline") }),
      execFile: vi.fn(async () => "\"0.1.0-alpha.999\""),
    }
    const result = await lookupLatestRelease(d)
    expect(result.answers[0]).toEqual({ source: "npmjs", error: "offline" })
    expect(result.answers[1]).toEqual({ source: "github", error: "offline" })
  })

  it("stringifies non-Error failures", async () => {
    const d = deps()
    vi.mocked(d.fetchJson).mockRejectedValue("offline")
    const result = await lookupLatestRelease(d)
    expect(result.answers[0]).toEqual({ source: "npmjs", error: "offline" })
  })

  it("handles a release with no asset list", async () => {
    const result = await lookupLatestRelease(deps({ npmjs: null, github: [{ tag_name: "v0.1.0-alpha.2", author: BOT }] }))
    expect(result.answers[1]?.error).toBe("no GitHub release published by github-actions[bot] carries an npm tarball")
  })

  it("ignores releases and assets that our release workflow did not publish", async () => {
    const good = githubRelease("0.1.0-alpha.896")
    const result = await lookupLatestRelease(deps({
      npmjs: null,
      github: [
        good,
        { ...githubRelease("0.1.0-alpha.901"), author: { login: "mallory" } },
        { ...githubRelease("0.1.0-alpha.902"), author: null },
        { ...githubRelease("0.1.0-alpha.903"), tag_name: "release-903" },
        { ...githubRelease("0.1.0-alpha.904"), assets: [{ name: githubTarballName("0.1.0-alpha.904"), browser_download_url: "https://evil.example/ouro.bot-cli-0.1.0-alpha.904.tgz", uploader: BOT }] },
        { ...githubRelease("0.1.0-alpha.905"), assets: [{ name: githubTarballName("0.1.0-alpha.905"), browser_download_url: assetUrl("0.1.0-alpha.905"), uploader: { login: "mallory" } }] },
        { ...githubRelease("0.1.0-alpha.906"), assets: [{ name: githubTarballName("0.1.0-alpha.906"), browser_download_url: assetUrl("0.1.0-alpha.906"), uploader: null }] },
        { ...githubRelease("0.1.0-alpha.907"), assets: [{ name: githubTarballName("0.1.0-alpha.896"), browser_download_url: assetUrl("0.1.0-alpha.896"), uploader: BOT }] },
      ],
    }))
    expect(result.answers[1]).toEqual({ source: "github", version: "0.1.0-alpha.896", tarballUrl: assetUrl("0.1.0-alpha.896") })
  })

  it("asks only the overridden GitHub source in the package end-to-end test", async () => {
    const overrides = selfUpdateE2eOverrides({ OURO_SELF_UPDATE_E2E: "1", OURO_SELF_UPDATE_E2E_GITHUB_BASE: "http://127.0.0.1:4567/" })
    expect(overrides).toEqual({
      github: { apiUrl: "http://127.0.0.1:4567/releases", downloadBase: "http://127.0.0.1:4567/releases/download/" },
      githubOnly: true,
    })
    const d = deps()
    const url = "http://127.0.0.1:4567/releases/download/v0.1.0-alpha.896/ouro.bot-cli-0.1.0-alpha.896.tgz"
    const release = { ...githubRelease("0.1.0-alpha.896"), assets: [{ name: githubTarballName("0.1.0-alpha.896"), browser_download_url: url, uploader: BOT }] }
    vi.mocked(d.fetchJson).mockResolvedValue([release])
    const result = await lookupLatestRelease({ ...d, ...overrides })
    expect(result.answers).toEqual([{ source: "github", version: "0.1.0-alpha.896", tarballUrl: url }])
    expect(d.fetchJson).toHaveBeenCalledWith("http://127.0.0.1:4567/releases", 15_000)
    expect(d.execFile).not.toHaveBeenCalled()
  })

  it("asks the GitHub API with the gh token when gh is logged in", async () => {
    const release = githubRelease("0.1.0-alpha.896")
    const withDigest = { ...release, assets: [{ ...release.assets[0]!, digest: `sha256:${"a".repeat(64)}` }] }
    const d = { ...deps({ npmjs: new Error("fetch failed"), github: [withDigest] }), githubToken: () => "gho_test" }
    const result = await lookupLatestRelease(d)
    expect(result.answers[1]).toEqual({ source: "github", version: "0.1.0-alpha.896", tarballUrl: assetUrl("0.1.0-alpha.896"), sha256: "a".repeat(64) })
    expect(d.fetchJson).toHaveBeenCalledWith(GITHUB_RELEASES_API, 15_000, { authorization: "Bearer gho_test" })
    expect(d.fetchJson).toHaveBeenCalledTimes(2)
  })

  it("asks again without the token when the authenticated request fails", async () => {
    const d = { ...deps({ npmjs: new Error("fetch failed") }), githubToken: () => "gho_stale" }
    vi.mocked(d.fetchJson).mockImplementation(async (url, _timeout, headers) => {
      if (url !== GITHUB_RELEASES_API) throw new Error("fetch failed")
      if (headers) throw new Error("HTTP 401 from api.github.com")
      return [githubRelease("0.1.0-alpha.896")]
    })
    const result = await lookupLatestRelease(d)
    expect(result.latestVersion).toBe("0.1.0-alpha.896")
    expect(d.fetchJson).toHaveBeenCalledWith(GITHUB_RELEASES_API, 15_000)
  })

  it("asks the GitHub API without a token when gh has none", async () => {
    const d = { ...deps({ github: [githubRelease("0.1.0-alpha.896")] }), githubToken: () => null }
    const result = await lookupLatestRelease(d)
    expect(result.latestVersion).toBe("0.1.0-alpha.896")
    expect(d.fetchJson).toHaveBeenCalledWith(GITHUB_RELEASES_API, 15_000)
    expect(vi.mocked(d.fetchJson).mock.calls.every((call) => call.length === 2)).toBe(true)
  })

  it("never sends the gh token to a host other than api.github.com", async () => {
    const overrides = selfUpdateE2eOverrides({ OURO_SELF_UPDATE_E2E: "1", OURO_SELF_UPDATE_E2E_GITHUB_BASE: "http://127.0.0.1:4567" })
    const githubToken = vi.fn(() => "gho_test")
    const d = { ...deps(), githubToken, ...overrides }
    vi.mocked(d.fetchJson).mockResolvedValue([])
    await lookupLatestRelease(d)
    expect(githubToken).not.toHaveBeenCalled()
    expect(d.fetchJson).toHaveBeenCalledWith("http://127.0.0.1:4567/releases", 15_000)
  })

  it("reads the gh token, or null when gh is missing, logged out or empty", () => {
    const run = vi.fn(() => "gho_test\n") as unknown as Parameters<typeof readGhToken>[0]
    expect(readGhToken(run)).toBe("gho_test")
    expect(vi.mocked(run)).toHaveBeenCalledWith("gh", ["auth", "token", "--hostname", "github.com"], expect.objectContaining({ timeout: 10_000 }))
    expect(readGhToken((() => "  \n") as unknown as Parameters<typeof readGhToken>[0])).toBeNull()
    expect(readGhToken((() => { throw new Error("ENOENT gh") }) as unknown as Parameters<typeof readGhToken>[0])).toBeNull()
  })

  it("honors the end-to-end override only with the flag and a loopback URL", () => {
    expect(selfUpdateE2eOverrides({})).toBeNull()
    expect(selfUpdateE2eOverrides({ OURO_SELF_UPDATE_E2E_GITHUB_BASE: "http://127.0.0.1:1" })).toBeNull()
    expect(selfUpdateE2eOverrides({ OURO_SELF_UPDATE_E2E: "1" })).toBeNull()
    expect(selfUpdateE2eOverrides({ OURO_SELF_UPDATE_E2E: "1", OURO_SELF_UPDATE_E2E_GITHUB_BASE: "https://evil.example" })).toBeNull()
    expect(selfUpdateE2eOverrides({ OURO_SELF_UPDATE_E2E: "1", OURO_SELF_UPDATE_E2E_GITHUB_BASE: "http://localhost:80" })).not.toBeNull()
  })
})

/** npm runs no install script: better-sqlite3 brings its native modules. */
const NPM_FLAGS = ["--ignore-scripts", "--no-audit", "--no-fund"]

describe("installRelease", () => {
  const lookup = {
    latestVersion: "0.1.0-alpha.896",
    answers: [{ source: "github" as const, version: "0.1.0-alpha.896", tarballUrl: "https://github.example/896.tgz" }],
  }
  const home = () => fs.mkdtempSync(path.join(os.tmpdir(), "ouro-install-"))
  /** A fake npm that writes a package into the --prefix it was given, after checking that folder started empty. */
  const npm = (failures: Error[] = []) => vi.fn(async (_command: string, args: string[]) => {
    const prefix = args[args.indexOf("--prefix") + 1]!
    expect(fs.readdirSync(prefix)).toEqual([])
    const failure = failures.shift()
    fs.mkdirSync(path.join(prefix, "node_modules"), { recursive: true })
    if (failure) throw failure
    fs.writeFileSync(path.join(prefix, "node_modules", "installed-from"), args[3 + NPM_FLAGS.length]!)
    return ""
  })
  const installedFrom = (cliHome: string) => fs.readFileSync(path.join(cliHome, "versions", "0.1.0-alpha.896", "node_modules", "installed-from"), "utf8")

  it("installs from the configured registry into a staging folder, then moves it into versions/", async () => {
    const cliHome = home()
    const execFile = npm()
    await expect(installRelease("0.1.0-alpha.896", lookup, cliHome, { execFile })).resolves.toBe("npm-registry")
    expect(execFile).toHaveBeenCalledWith("npm", ["install", "--prefix", expect.stringContaining(path.join(cliHome, "staging", "0.1.0-alpha.896-")), ...NPM_FLAGS, "@ouro.bot/cli@0.1.0-alpha.896"], { timeoutMs: 600_000 })
    expect(installedFrom(cliHome)).toBe("@ouro.bot/cli@0.1.0-alpha.896")
    expect(fs.readdirSync(path.join(cliHome, "staging"))).toEqual([])
  })

  it("on a lean machine, gives npm a cache of its own and deletes it after each attempt", async () => {
    const cliHome = home()
    writeHostSelfUpdateConfig(cliHome, LEAN)
    const write = npm([new Error("npm install failed")])
    const caches: string[] = []
    const execFile: ReleaseSourceDeps["execFile"] = async (command, args, options) => {
      const folder = options.env!.npm_config_cache!
      expect(folder.startsWith(path.join(cliHome, "staging", "downloads-"))).toBe(true)
      fs.mkdirSync(folder, { recursive: true })
      caches.push(folder)
      return write(command, args)
    }
    await expect(installRelease("0.1.0-alpha.896", lookup, cliHome, { execFile })).resolves.toBe("github")
    expect(new Set(caches).size).toBe(2)
    expect(fs.readdirSync(path.join(cliHome, "staging"))).toEqual([])
  })

  it("never installs over a half-written tree an earlier attempt left in versions/", async () => {
    const cliHome = home()
    const leftover = path.join(cliHome, "versions", "0.1.0-alpha.896", "node_modules", "core-js")
    fs.mkdirSync(leftover, { recursive: true })
    await expect(installRelease("0.1.0-alpha.896", lookup, cliHome, { execFile: npm() })).resolves.toBe("npm-registry")
    expect(fs.existsSync(leftover)).toBe(false)
    expect(installedFrom(cliHome)).toBe("@ouro.bot/cli@0.1.0-alpha.896")
  })

  it("starts each source in an empty folder and leaves no failed attempt behind", async () => {
    const cliHome = home()
    const execFile = npm([new Error("npm install failed: No matching version found\nmore")])
    await expect(installRelease("0.1.0-alpha.896", lookup, cliHome, { execFile })).resolves.toBe("github")
    expect(execFile).toHaveBeenLastCalledWith("npm", ["install", "--prefix", expect.any(String), ...NPM_FLAGS, "https://github.example/896.tgz"], { timeoutMs: 600_000 })
    expect(installedFrom(cliHome)).toBe("https://github.example/896.tgz")
    expect(fs.readdirSync(path.join(cliHome, "staging"))).toEqual([])
  })

  it("clears staging folders older than any live install, and keeps newer ones", async () => {
    const cliHome = home()
    const abandoned = path.join(cliHome, "staging", "0.1.0-alpha.895-old")
    const live = path.join(cliHome, "staging", "0.1.0-alpha.896-live")
    for (const folder of [abandoned, live]) fs.mkdirSync(folder, { recursive: true })
    const hourAgo = new Date(Date.now() - 60 * 60_000)
    fs.utimesSync(abandoned, hourAgo, hourAgo)
    await installRelease("0.1.0-alpha.896", lookup, cliHome, { execFile: npm() })
    expect(fs.readdirSync(path.join(cliHome, "staging"))).toEqual(["0.1.0-alpha.896-live"])
  })

  it("passes over a staging entry another installer removed between listing and reading it", async () => {
    const cliHome = home()
    fs.mkdirSync(path.join(cliHome, "staging"))
    fs.symlinkSync(path.join(cliHome, "gone"), path.join(cliHome, "staging", "0.1.0-alpha.896-moved"))
    await expect(installRelease("0.1.0-alpha.896", lookup, cliHome, { execFile: npm() })).resolves.toBe("npm-registry")
    expect(fs.readdirSync(path.join(cliHome, "staging"))).toEqual(["0.1.0-alpha.896-moved"])
  })

  it("installs only from GitHub when told to", async () => {
    const execFile = npm()
    await expect(installRelease("0.1.0-alpha.896", lookup, home(), { execFile, githubOnly: true })).resolves.toBe("github")
    expect(execFile).toHaveBeenCalledTimes(1)
  })

  it("installs the GitHub tarball from a local download that matches the release's sha256", async () => {
    const bytes = Buffer.from("tarball bytes")
    const sha256 = createHash("sha256").update(bytes).digest("hex")
    const verifiedLookup = { ...lookup, answers: [{ ...lookup.answers[0]!, sha256 }] }
    let tarball = ""
    const execFile = vi.fn(async (command: string, args: string[]) => {
      if (command === "tar") throw new Error("tar: not a tarball")
      tarball = args[args.length - 1]!
      expect(fs.readFileSync(tarball)).toEqual(bytes)
      return ""
    })
    const download = vi.fn(async (_url: string, file: string) => fs.writeFileSync(file, bytes))
    await expect(installRelease("0.1.0-alpha.896", verifiedLookup, home(), { execFile, download, githubOnly: true })).resolves.toBe("github")
    expect(download).toHaveBeenCalledWith("https://github.example/896.tgz", expect.any(String), 600_000)
    expect(path.basename(tarball)).toBe("896.tgz")
    expect(fs.existsSync(tarball)).toBe(false)
  })

  it("refuses a GitHub tarball whose bytes do not match the release's sha256", async () => {
    const verifiedLookup = { ...lookup, answers: [{ ...lookup.answers[0]!, sha256: "0".repeat(64) }] }
    const execFile = vi.fn(async () => "")
    await expect(installRelease("0.1.0-alpha.896", verifiedLookup, home(), { execFile, download: async (_url, file) => fs.writeFileSync(file, "tampered"), githubOnly: true }))
      .rejects.toThrow(`does not match the release digest ${"0".repeat(64)}`)
    await expect(installRelease("0.1.0-alpha.896", verifiedLookup, home(), { execFile, githubOnly: true }))
      .rejects.toThrow("github: cannot download the release to check its digest")
    expect(execFile).not.toHaveBeenCalled()
  })

  it("keeps npm's code and path lines, which name the file an EEXIST collided on", async () => {
    const execFile = vi.fn().mockRejectedValue(new Error([
      "npm warn deprecated a@1",
      "npm error code EEXIST",
      "npm error path /h/versions/x/node_modules/.bin/ouro",
      "npm error EEXIST: file already exists",
      "npm error File exists: /h/versions/x/node_modules/.bin/ouro",
      "npm error Remove the existing file and try again, or run npm",
      "npm error with --force to overwrite files recklessly.",
    ].join("\n")))
    await expect(installRelease("0.1.0-alpha.896", { latestVersion: null, answers: [] }, home(), { execFile, githubOnly: false }))
      .rejects.toThrow("npm-registry: npm error code EEXIST | npm error path /h/versions/x/node_modules/.bin/ouro | npm error File exists: /h/versions/x/node_modules/.bin/ouro | npm error Remove the existing file and try again, or run npm | npm error with --force to overwrite files recklessly.;")
  })

  it("says a command was stopped at its time limit, and keeps the reason of one that failed by itself", () => {
    const args = ["install", "--prefix", "/x"]
    expect(failureTail(commandFailure("npm", args, { killed: true, message: "Command failed: npm install" }, "npm warn deprecated a@1", 600_000)))
      .toBe("npm install was stopped after 600 s without finishing. Fix: try again when this machine is less busy")
    expect(commandFailure("npm", args, { killed: false, message: "Command failed" }, "npm error code E404\n", 600_000)).toBe("npm install failed: npm error code E404")
    expect(commandFailure("npm", args, { message: "spawn npm ENOENT" }, "", 600_000)).toBe("npm install failed: spawn npm ENOENT")
  })

  it("strips terminal colours from a failure", () => {
    expect(failureTail("\x1b[31mnpm error code E404\x1b[0m\nnpm error not found")).toBe("npm error code E404 | npm error not found")
  })

  it("keeps the end of npm's output, not its leading deprecation warnings", async () => {
    const execFile = vi.fn().mockRejectedValue(new Error("npm warn deprecated a@1\nnpm warn deprecated b@2\nnpm error code ETIMEDOUT\nnpm error network request failed"))
    await expect(installRelease("0.1.0-alpha.896", { latestVersion: null, answers: [] }, home(), { execFile, githubOnly: false }))
      .rejects.toThrow("npm-registry: npm error code ETIMEDOUT | npm error network request failed; npmjs: npm error code ETIMEDOUT | npm error network request failed")
  })

  it("falls back to the first line when npm printed only warnings", async () => {
    const execFile = vi.fn().mockRejectedValue(new Error("npm warn deprecated a@1\nnpm warn deprecated b@2"))
    await expect(installRelease("0.1.0-alpha.896", { latestVersion: null, answers: [] }, home(), { execFile }))
      .rejects.toThrow("npm-registry: npm warn deprecated a@1; npmjs: npm warn deprecated a@1")
  })

  it("tries npmjs directly last and reports every failure", async () => {
    const execFile = vi.fn().mockRejectedValue(new Error("E404"))
    await expect(installRelease("0.1.0-alpha.896", { latestVersion: "0.1.0-alpha.896", answers: [] }, home(), { execFile }))
      .rejects.toThrow("could not install 0.1.0-alpha.896 from any source (npm-registry: E404; npmjs: E404)")
    expect(execFile).toHaveBeenLastCalledWith("npm", ["install", "--prefix", expect.any(String), ...NPM_FLAGS, "@ouro.bot/cli@0.1.0-alpha.896", "--registry", NPMJS_REGISTRY], { timeoutMs: 600_000 })
  })
})

describe("installRelease beside a version with the same dependencies", () => {
  const VERSION = "0.1.0-alpha.896"
  const INSTALLED = "0.1.0-alpha.895"
  const root = (cliHome: string, version: string) => path.join(cliHome, "versions", version, "node_modules", "@ouro.bot", "cli")
  const write = (file: string, text: string) => { fs.mkdirSync(path.dirname(file), { recursive: true }); fs.writeFileSync(file, text) }
  const lock = (version: string, sqlite = "13.0.2", devTool = "1") => JSON.stringify({
    version,
    packages: {
      "": { version, dependencies: { sqlite }, devDependencies: { tool: devTool }, optionalDependencies: { ink: "3" } },
      "node_modules/sqlite": { version: sqlite },
      "node_modules/tool": { version: devTool, dev: true },
    },
  })
  const pkg = (version: string) => JSON.stringify({ version, bin: { ouro: "dist/ouro.js" } })

  /** A machine with 895 as npm installs it, and 896 as published: its own files, and the copy of one dependency it brings. */
  function machine(options: { lock?: string; ink?: boolean } = {}) {
    const cliHome = path.join(fs.mkdtempSync(path.join(os.tmpdir(), "ouro-shared-")), ".ouro-cli")
    const installed = root(cliHome, INSTALLED)
    write(path.join(installed, "npm-shrinkwrap.json"), lock(INSTALLED))
    write(path.join(installed, "package.json"), pkg(INSTALLED))
    write(path.join(installed, "dist", "ouro.js"), "old")
    write(path.join(installed, "node_modules", "sqlite", "prebuilds", "arm64.node"), "native")
    write(path.join(installed, "node_modules", "brought", "index.js"), "installed copy")
    if (options.ink) write(path.join(installed, "node_modules", "ink", "index.js"), "ink")
    const bin = path.join(cliHome, "versions", INSTALLED, "node_modules", ".bin")
    fs.mkdirSync(bin)
    fs.symlinkSync("../@ouro.bot/cli/dist/ouro.js", path.join(bin, "ouro"))
    write(path.join(cliHome, "versions", ".DS_Store"), "")

    const published = path.join(cliHome, "published")
    if (options.lock !== "") write(path.join(published, "package", "npm-shrinkwrap.json"), options.lock ?? lock(VERSION, "13.0.2", "2"))
    write(path.join(published, "package", "package.json"), pkg(VERSION))
    write(path.join(published, "package", "dist", "ouro.js"), "new")
    write(path.join(published, "package", "node_modules", "brought", "index.js"), "published copy")
    const tarball = path.join(cliHome, "896.tgz")
    execFileSync("tar", ["-czf", tarball, "-C", published, "package"])
    const digest = (algorithm: string, encoding: "hex" | "base64") => createHash(algorithm).update(fs.readFileSync(tarball)).digest(encoding)
    const npm = vi.fn(async () => "")
    const deps = {
      execFile: vi.fn(async (command: string, args: string[]) => command === "npm" ? npm() : String(execFileSync(command, args))),
      download: vi.fn(async (_url: string, file: string) => fs.copyFileSync(tarball, file)),
      fetchJson: vi.fn(async () => ({ dist: { tarball: "https://registry.example/896.tgz", integrity: `sha512-${digest("sha512", "base64")}` } })),
      beforeNpm: vi.fn(),
    }
    const github = { latestVersion: VERSION, answers: [{ source: "github" as const, version: VERSION, tarballUrl: "https://github.example/896.tgz", sha256: digest("sha256", "hex") }] }
    return { cliHome, deps, npm, github, npmjs: { latestVersion: VERSION, answers: [] } }
  }

  it("unpacks the release and hard-links the dependencies, without npm, and survives the other version's removal", async () => {
    const m = machine({ ink: true })
    await expect(installRelease(VERSION, m.github, m.cliHome, m.deps)).resolves.toBe("github")
    expect(m.npm).not.toHaveBeenCalled()
    expect(m.deps.beforeNpm).not.toHaveBeenCalled()
    expect(fs.readdirSync(path.join(m.cliHome, "staging"))).toEqual([])
    expect(fs.readdirSync(path.join(m.cliHome, "versions", VERSION))).toEqual(["node_modules"])

    const [before, after] = [root(m.cliHome, INSTALLED), root(m.cliHome, VERSION)]
    const native = path.join("node_modules", "sqlite", "prebuilds", "arm64.node")
    expect(fs.statSync(path.join(after, native)).ino).toBe(fs.statSync(path.join(before, native)).ino)
    expect(fs.readFileSync(path.join(after, "node_modules", "brought", "index.js"), "utf8")).toBe("published copy")
    expect(fs.readFileSync(path.join(before, "node_modules", "brought", "index.js"), "utf8")).toBe("installed copy")

    fs.rmSync(path.join(m.cliHome, "versions", INSTALLED), { recursive: true })
    expect(fs.readFileSync(path.join(after, native), "utf8")).toBe("native")
    const command = path.join(m.cliHome, "versions", VERSION, "node_modules", ".bin", "ouro")
    expect(fs.readFileSync(command, "utf8")).toBe("new")
    expect(fs.statSync(command).mode & 0o111).toBe(0o111)
  })

  it("takes the tarball and its digest from npmjs when GitHub gave none", async () => {
    const m = machine({ ink: true })
    await expect(installRelease(VERSION, m.npmjs, m.cliHome, m.deps)).resolves.toBe("npmjs")
    expect(m.deps.fetchJson).toHaveBeenCalledWith("https://registry.npmjs.org/@ouro.bot%2fcli/0.1.0-alpha.896", 15_000)
    expect(m.npm).not.toHaveBeenCalled()
  })

  it("shares a lean install's dependencies only on a lean machine", async () => {
    const full = machine()
    await installRelease(VERSION, full.github, full.cliHome, full.deps)
    expect(full.npm).toHaveBeenCalledTimes(1)

    const lean = machine()
    writeHostSelfUpdateConfig(lean.cliHome, LEAN)
    await installRelease(VERSION, lean.github, lean.cliHome, lean.deps)
    expect(lean.npm).not.toHaveBeenCalled()
  })

  it.each([
    ["locks another dependency", { lock: lock(VERSION, "14.0.0") }, () => undefined],
    ["drops its optional packages", { lock: JSON.stringify({ packages: { "": {} } }) }, () => undefined],
    ["has no shrinkwrap", { lock: "" }, () => undefined],
    ["does not match its digest", {}, (m: ReturnType<typeof machine>) => m.deps.download.mockImplementation(async (_url, file) => fs.writeFileSync(file, "tampered"))],
    ["meets an installed version with its dependencies elsewhere", {}, (m: ReturnType<typeof machine>) => fs.renameSync(path.join(root(m.cliHome, INSTALLED), "node_modules", "sqlite"), path.join(m.cliHome, "versions", INSTALLED, "node_modules", "sqlite"))],
  ])("leaves the release to npm when it %s", async (_label, options, change) => {
    const m = machine(options)
    writeHostSelfUpdateConfig(m.cliHome, LEAN)
    change(m)
    await installRelease(VERSION, m.npmjs, m.cliHome, m.deps)
    expect(m.deps.beforeNpm).toHaveBeenCalledTimes(1)
    expect(m.npm).toHaveBeenCalledTimes(1)
  })

  it("does not repair a version from its own dependencies", async () => {
    const m = machine({ ink: true })
    fs.renameSync(path.join(m.cliHome, "versions", INSTALLED), path.join(m.cliHome, "versions", VERSION))
    await installRelease(VERSION, m.github, m.cliHome, m.deps)
    expect(m.npm).toHaveBeenCalledTimes(1)
  })

  it.each(["", lock(VERSION, "14.0.0")])("ignores an absent or different dependency lock when npm times out (%#)", async shrinkwrap => {
    const m = machine({ lock: shrinkwrap })
    m.npm.mockRejectedValue(new ReleaseTimeout("npm install deadline"))
    await expect(installRelease(VERSION, m.npmjs, m.cliHome, m.deps)).rejects.toMatchObject({ allTimedOut: true })
    expect(fs.readFileSync(path.join(root(m.cliHome, INSTALLED), "dist", "ouro.js"), "utf8")).toBe("old")
  })

  it("keeps an extraction error when the archive contains the lock and npm times out", async () => {
    const m = machine({ ink: true })
    m.deps.execFile.mockRejectedValueOnce(new Error("cannot extract shrinkwrap: disk full"))
    m.npm.mockRejectedValue(new ReleaseTimeout("npm install deadline"))
    await expect(installRelease(VERSION, m.npmjs, m.cliHome, m.deps)).rejects.toMatchObject({
      allTimedOut: false, firstHardFailure: expect.stringContaining("disk full"),
    })
  })

  it("preserves the extraction error when tar cannot list the archive either", async () => {
    const m = machine()
    m.deps.execFile.mockRejectedValueOnce(new Error("corrupt archive")).mockRejectedValueOnce(new Error("cannot list"))
    m.npm.mockRejectedValue(new ReleaseTimeout("npm deadline"))
    await expect(installRelease(VERSION, m.npmjs, m.cliHome, m.deps)).rejects.toMatchObject({
      allTimedOut: false, firstHardFailure: expect.stringContaining("corrupt archive"),
    })
  })

  it("counts a deadline while extracting the lock with the npm deadlines", async () => {
    const m = machine()
    m.deps.execFile.mockRejectedValueOnce(new ReleaseTimeout("tar deadline"))
    m.npm.mockRejectedValue(new ReleaseTimeout("npm deadline"))
    await expect(installRelease(VERSION, m.npmjs, m.cliHome, m.deps)).rejects.toMatchObject({ allTimedOut: true })
  })

  it.each([["UND_ERR_CONNECT_TIMEOUT", true], ["ECONNREFUSED", false], [undefined, false]] as const)(
    "counts a download that fetch gave up on with %s as slow: %s", async (code, allTimedOut) => {
      const m = machine()
      m.deps.download.mockRejectedValue(new TypeError("fetch failed", { cause: code && { code } }))
      m.npm.mockRejectedValue(new ReleaseTimeout("npm deadline"))
      await expect(installRelease(VERSION, m.npmjs, m.cliHome, m.deps)).rejects.toMatchObject({ allTimedOut })
    },
  )

  it.each([new ReleaseTimeout("download deadline"), new Error("digest mismatch")])(
    "does not mistake a shared install failure followed by npm ETARGET for a publishing delay (%#)", async error => {
      const m = machine()
      m.deps.download.mockRejectedValue(error)
      m.npm.mockRejectedValue(new Error("npm error code ETARGET"))
      await expect(installRelease(VERSION, m.npmjs, m.cliHome, m.deps)).rejects.toMatchObject({
        notServedYet: false, allTimedOut: false, firstHardFailure: expect.stringContaining(error.message),
      })
    },
  )

  it.each([[404, true], [503, false]] as const)("keeps a selected tarball HTTP %i distinct from an install timeout", async (status, notServedYet) => {
    const m = machine()
    m.npm.mockRejectedValue(new Error("npm error code ETARGET"))
    vi.stubGlobal("fetch", async () => new Response(null, { status }))
    try {
      await expect(installRelease(VERSION, m.github, m.cliHome, { ...m.deps, download: releaseSourceDeps.download }))
        .rejects.toMatchObject({ notServedYet, allTimedOut: false })
    } finally {
      vi.unstubAllGlobals()
    }
  })

  it("does not start npm when there is no room for it", async () => {
    const m = machine({ lock: lock(VERSION, "14.0.0") })
    m.deps.beforeNpm.mockImplementation(() => { throw new Error("not enough free disk") })
    await expect(installRelease(VERSION, m.github, m.cliHome, m.deps)).rejects.toThrow("not enough free disk")
    expect(m.npm).not.toHaveBeenCalled()
    expect(fs.readdirSync(path.join(m.cliHome, "staging"))).toEqual([])
  })

  // The release itself needs 160 MiB and npm 220; removing the previous version makes room for the first only.
  it.each([
    { title: "keeps the previous version and refuses when npm turns out to be needed", sqlite: "14.0.0", donor: INSTALLED, free: 140, outcome: "install-failed", keepsPrevious: true },
    { title: "keeps the previous version and refuses when only it has the dependencies", sqlite: "13.0.2", donor: "0.1.0-alpha.893", free: 140, outcome: "install-failed", keepsPrevious: true },
    { title: "keeps the previous version and refuses without room to look at the release", sqlite: "13.0.2", donor: INSTALLED, free: 129, outcome: "install-failed", keepsPrevious: true },
    { title: "gives up the previous version when npm isn't needed", sqlite: "13.0.2", donor: INSTALLED, free: 140, outcome: "updated", keepsPrevious: false },
    { title: "removes nothing to install when there is room already", sqlite: "13.0.2", donor: INSTALLED, free: 170, outcome: "updated", keepsPrevious: true },
  ])("$title", async ({ sqlite, donor, free, outcome, keepsPrevious }) => {
    const m = machine({ lock: lock(VERSION, sqlite), ink: true })
    const homeDir = path.dirname(m.cliHome)
    const previous = "0.1.0-alpha.893"
    const dir = (v: string) => path.join(m.cliHome, "versions", v)
    if (donor === previous) {
      fs.cpSync(dir(INSTALLED), dir(previous), { recursive: true, verbatimSymlinks: true })
      write(path.join(root(m.cliHome, INSTALLED), "npm-shrinkwrap.json"), lock(INSTALLED, "12.0.0"))
    }
    fs.mkdirSync(dir(previous), { recursive: true })
    fs.writeFileSync(path.join(dir(previous), "own"), Buffer.alloc(36 * 1024 ** 2, 1))
    fs.symlinkSync(dir(INSTALLED), path.join(m.cliHome, "CurrentVersion"))
    fs.symlinkSync(dir(previous), path.join(m.cliHome, "previous"))
    const local = createDefaultSelfUpdateDeps({ homeDir, socketPath: path.join(homeDir, "no-daemon.sock") })
    const result = await runSelfUpdate({
      ...local,
      lookupLatest: async () => m.github,
      isDaemonRunning: async () => false,
      runningDaemonVersion: async () => null,
      memory: () => null,
      diskSpace: (withNpm) => ({
        freeBytes: (free + (fs.existsSync(dir(previous)) ? 0 : 36)) * 1024 ** 2,
        neededBytes: (withNpm ? 220 : 160) * 1024 ** 2,
        downloadBytes: 130 * 1024 ** 2,
      }),
      install: (version, found, beforeNpm, beforeUnpack) => installRelease(version, found, m.cliHome, { ...m.deps, beforeNpm, beforeUnpack }),
      smokeTest: async () => ({ ok: true }),
    })
    expect(result.outcome).toBe(outcome)
    expect(m.npm).not.toHaveBeenCalled()
    expect(fs.existsSync(dir(previous))).toBe(keepsPrevious)
    expect(path.basename(fs.readlinkSync(path.join(m.cliHome, "previous")))).toBe(outcome === "updated" ? INSTALLED : previous)
  })

  it.each([
    { free: 170, healthy: true, keepsPrevious: false, outcome: "updated" },
    { free: 170, healthy: false, keepsPrevious: false, outcome: "rolled-back" },
    { free: 184, healthy: true, keepsPrevious: true, outcome: "updated" },
  ])("installs changed dependencies with $free MiB free: $outcome", async ({ free, healthy, keepsPrevious, outcome }) => {
    const m = machine({ lock: lock(VERSION, "14.0.0") })
    const homeDir = path.dirname(m.cliHome)
    const previous = "0.1.0-alpha.893"
    const spare = "0.1.0-alpha.894"
    const dir = (v: string) => path.join(m.cliHome, "versions", v)
    for (const v of [previous, spare]) fs.mkdirSync(dir(v))
    fs.writeFileSync(path.join(dir(previous), "own"), Buffer.alloc(36 * 1024 ** 2, 1))
    fs.symlinkSync(dir(INSTALLED), path.join(m.cliHome, "CurrentVersion"))
    fs.symlinkSync(dir(previous), path.join(m.cliHome, "previous"))
    writeHostSelfUpdateConfig(m.cliHome, { ...LEAN, keepVersions: 2, reserveMb: 64 })
    const local = createDefaultSelfUpdateDeps({ homeDir, socketPath: path.join(homeDir, "no-daemon.sock") })
    const restarts: string[] = []
    const result = await runSelfUpdate({
      ...local,
      lookupLatest: async () => m.github,
      isDaemonRunning: async () => true,
      runningDaemonVersion: async () => restarts.at(-1) ?? INSTALLED,
      memory: () => null,
      diskSpace: (withNpm) => {
        // Shared dependencies stay on disk: each removed copy frees only its own files.
        const freed = [previous, spare].filter(v => !fs.existsSync(dir(v))).length * 36
        return { freeBytes: (free + freed) * 1024 ** 2, neededBytes: (withNpm ? 220 : 160) * 1024 ** 2 }
      },
      install: (version, found, beforeNpm) => installRelease(version, found, m.cliHome, {
        ...m.deps, beforeNpm,
        execFile: async (command, args) => {
          if (command === "npm") {
            const target = path.join(args[2]!, "node_modules", "@ouro.bot", "cli")
            const published = path.join(m.cliHome, "published", "package")
            const manifest = JSON.parse(fs.readFileSync(path.join(published, "npm-shrinkwrap.json"), "utf8"))
            fs.cpSync(published, target, { recursive: true })
            write(path.join(target, "node_modules", "sqlite", "package.json"), JSON.stringify(manifest.packages["node_modules/sqlite"]))
          }
          return m.deps.execFile(command, args)
        },
      }),
      smokeTest: async version => {
        expect(fs.existsSync(dir(previous))).toBe(keepsPrevious)
        expect(fs.existsSync(dir(spare))).toBe(false)
        expect(fs.readFileSync(path.join(root(m.cliHome, version), "dist", "ouro.js"), "utf8")).toBe("new")
        expect(JSON.parse(fs.readFileSync(path.join(root(m.cliHome, version), "node_modules", "sqlite", "package.json"), "utf8"))).toMatchObject({ version: "14.0.0" })
        return { ok: true }
      },
      restartDaemon: async version => {
        restarts.push(version)
        expect(local.getCurrentVersion()).toBe(version)
        expect(local.validate(version).ok).toBe(true)
        return { ok: healthy || version === INSTALLED }
      },
    })
    expect(result.outcome).toBe(outcome)
    expect(m.npm).toHaveBeenCalledOnce()
    expect(restarts).toEqual(healthy ? [VERSION] : [VERSION, INSTALLED])
    expect(local.getCurrentVersion()).toBe(healthy ? VERSION : INSTALLED)
    expect(fs.existsSync(dir(INSTALLED))).toBe(true)
    if (!healthy) {
      expect(local.readIntent()).toMatchObject({ reason: "auto-rollback", targetVersion: INSTALLED })
      expect(result.state?.removedPrevious).toBe(previous)
    }
  })
})

describe("the update check when npm cannot be reached or lags", () => {
  it("finds the GitHub release when npmjs is blocked without spawning npm view", async () => {
    const d = {
      ...deps({ npmjs: new Error("ENOTCONN"), registry: "\"0.1.0-alpha.997\"", github: [githubRelease("0.1.0-alpha.1144")], hasCustomNpmRegistry: () => true }),
      lookupTimeoutMs: 2_500,
    }
    const lookup = await lookupLatestRelease(d)
    expect(lookupAsRegistryJson(lookup)).toEqual({ "dist-tags": { latest: "0.1.0-alpha.1144" } })
    expect(d.execFile).not.toHaveBeenCalled()
  })

  it("uses the short lookup limit for every source queried", async () => {
    const d = { ...deps({ npmjs: new Error("x"), github: [], hasCustomNpmRegistry: () => true }), lookupTimeoutMs: 2_500 }
    await lookupLatestRelease(d)
    expect(d.fetchJson).toHaveBeenCalledWith(NPMJS_DIST_TAGS_URL, 2_500)
    expect(d.fetchJson).toHaveBeenCalledWith(GITHUB_RELEASES_API, 2_500)
    expect(d.execFile).toHaveBeenCalledWith("npm", expect.any(Array), { timeoutMs: 2_500 })
  })

  it("reports registry unavailable, with each source's reason, when nothing answers", async () => {
    const lookup = await lookupLatestRelease(deps({
      npmjs: new Error("ENOTCONN"),
      registry: new Error("npm down"),
      github: new Error("HTTP 403"),
      hasCustomNpmRegistry: () => true,
    }))
    expect(() => lookupAsRegistryJson(lookup)).toThrow("registry unavailable (npmjs: ENOTCONN; github: HTTP 403; npm-registry: npm down)")
  })
})
