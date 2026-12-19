import { createHash } from "crypto"
import * as fs from "fs"
import * as os from "os"
import * as path from "path"
import { describe, expect, it, vi } from "vitest"

import {
  GITHUB_DOWNLOAD_BASE,
  GITHUB_RELEASES_API,
  githubTarballName,
  hasCustomNpmRegistryConfig,
  installRelease,
  lookupAsRegistryJson,
  lookupLatestRelease,
  NPMJS_DIST_TAGS_URL,
  NPMJS_REGISTRY,
  readGhToken,
  selfUpdateE2eOverrides,
  type ReleaseSourceDeps,
} from "../../../heart/versioning/release-sources"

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

describe("installRelease", () => {
  const lookup = {
    latestVersion: "0.1.0-alpha.896",
    answers: [{ source: "github" as const, version: "0.1.0-alpha.896", tarballUrl: "https://github.example/896.tgz" }],
  }

  it("installs from the configured registry first", async () => {
    const execFile = vi.fn(async () => "")
    await expect(installRelease("0.1.0-alpha.896", lookup, "/home/a/.ouro-cli", { execFile })).resolves.toBe("npm-registry")
    expect(execFile).toHaveBeenCalledWith("npm", ["install", "--prefix", "/home/a/.ouro-cli/versions/0.1.0-alpha.896", "@ouro.bot/cli@0.1.0-alpha.896"], { timeoutMs: 600_000 })
  })

  it("falls back to the GitHub tarball when the mirror lacks the version", async () => {
    const execFile = vi.fn()
      .mockRejectedValueOnce(new Error("npm install failed: No matching version found\nmore"))
      .mockResolvedValueOnce("")
    await expect(installRelease("0.1.0-alpha.896", lookup, "/h", { execFile })).resolves.toBe("github")
    expect(execFile).toHaveBeenLastCalledWith("npm", ["install", "--prefix", "/h/versions/0.1.0-alpha.896", "https://github.example/896.tgz"], { timeoutMs: 600_000 })
  })

  it("installs only from GitHub when told to", async () => {
    const execFile = vi.fn(async () => "")
    await expect(installRelease("0.1.0-alpha.896", lookup, "/h", { execFile, githubOnly: true })).resolves.toBe("github")
    expect(execFile).toHaveBeenCalledTimes(1)
  })

  it("installs the GitHub tarball from a local download that matches the release's sha256", async () => {
    const bytes = Buffer.from("tarball bytes")
    const sha256 = createHash("sha256").update(bytes).digest("hex")
    const verifiedLookup = { ...lookup, answers: [{ ...lookup.answers[0]!, sha256 }] }
    let installedFrom = ""
    const execFile = vi.fn(async (_command: string, args: string[]) => {
      installedFrom = args[args.length - 1]!
      expect(fs.readFileSync(installedFrom)).toEqual(bytes)
      return ""
    })
    const fetchBytes = vi.fn(async () => bytes)
    await expect(installRelease("0.1.0-alpha.896", verifiedLookup, "/h", { execFile, fetchBytes, githubOnly: true })).resolves.toBe("github")
    expect(fetchBytes).toHaveBeenCalledWith("https://github.example/896.tgz", 600_000)
    expect(path.basename(installedFrom)).toBe("896.tgz")
    expect(fs.existsSync(installedFrom)).toBe(false)
  })

  it("refuses a GitHub tarball whose bytes do not match the release's sha256", async () => {
    const verifiedLookup = { ...lookup, answers: [{ ...lookup.answers[0]!, sha256: "0".repeat(64) }] }
    const execFile = vi.fn(async () => "")
    await expect(installRelease("0.1.0-alpha.896", verifiedLookup, "/h", { execFile, fetchBytes: async () => Buffer.from("tampered"), githubOnly: true }))
      .rejects.toThrow(`does not match the release digest ${"0".repeat(64)}`)
    await expect(installRelease("0.1.0-alpha.896", verifiedLookup, "/h", { execFile, githubOnly: true }))
      .rejects.toThrow("github: cannot download the release to check its digest")
    expect(execFile).not.toHaveBeenCalled()
  })

  it("keeps the end of npm's output, not its leading deprecation warnings", async () => {
    const execFile = vi.fn().mockRejectedValue(new Error("npm warn deprecated a@1\nnpm warn deprecated b@2\nnpm error code ETIMEDOUT\nnpm error network request failed"))
    await expect(installRelease("0.1.0-alpha.896", { latestVersion: null, answers: [] }, "/h", { execFile, githubOnly: false }))
      .rejects.toThrow("npm-registry: npm error code ETIMEDOUT | npm error network request failed; npmjs: npm error code ETIMEDOUT | npm error network request failed")
  })

  it("falls back to the first line when npm printed only warnings", async () => {
    const execFile = vi.fn().mockRejectedValue(new Error("npm warn deprecated a@1\nnpm warn deprecated b@2"))
    await expect(installRelease("0.1.0-alpha.896", { latestVersion: null, answers: [] }, "/h", { execFile }))
      .rejects.toThrow("npm-registry: npm warn deprecated a@1; npmjs: npm warn deprecated a@1")
  })

  it("tries npmjs directly last and reports every failure", async () => {
    const execFile = vi.fn().mockRejectedValue(new Error("E404"))
    await expect(installRelease("0.1.0-alpha.896", { latestVersion: "0.1.0-alpha.896", answers: [] }, "/h", { execFile }))
      .rejects.toThrow("could not install 0.1.0-alpha.896 from any source (npm-registry: E404; npmjs: E404)")
    expect(execFile).toHaveBeenLastCalledWith("npm", ["install", "--prefix", "/h/versions/0.1.0-alpha.896", "@ouro.bot/cli@0.1.0-alpha.896", "--registry", NPMJS_REGISTRY], { timeoutMs: 600_000 })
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
