import * as fs from "fs"
import * as os from "os"
import * as path from "path"
import { execFileSync, spawnSync } from "child_process"

import { afterEach, beforeEach, describe, expect, it, vi } from "vitest"

const {
  comparePackedTarballs,
  lookupPublishedVersion,
  publishPackageIdempotently,
} = require(path.resolve(__dirname, "../../../scripts/npm-publish-idempotency.cjs"))

const NAME = "@ouro.bot/cli"
const VERSION = "0.1.0-alpha.1181"
const SPEC = `${NAME}@${VERSION}`
const PACKAGE_JSON = JSON.stringify({ name: NAME, version: VERSION })
const SAME_FILES = { "package.json": PACKAGE_JSON, "dist/cli.js": "console.log('ouro')" }
const CHANGED_FILES = { "package.json": PACKAGE_JSON, "dist/cli.js": "console.log('ouro v2')" }

type NpmResult = { status: number; stdout: string; stderr: string }
const ok = (stdout = ""): NpmResult => ({ status: 0, stdout, stderr: "" })
const fail = (stderr: string): NpmResult => ({ status: 1, stdout: "", stderr })
const NOT_FOUND = fail("npm error code E404\nnpm error 404 No match found for version")
const FORBIDDEN = fail("npm error code E403\nnpm error 403 You cannot publish over the previously published versions")

let work: string

beforeEach(() => {
  work = fs.mkdtempSync(path.join(os.tmpdir(), "npm-publish-idempotency-"))
  fs.writeFileSync(path.join(work, "package.json"), PACKAGE_JSON)
})

afterEach(() => {
  fs.rmSync(work, { recursive: true, force: true })
})

function tarball(label: string, files: Record<string, string>): string {
  const root = path.join(work, label)
  for (const [relative, body] of Object.entries(files)) {
    const file = path.join(root, "package", relative)
    fs.mkdirSync(path.dirname(file), { recursive: true })
    fs.writeFileSync(file, body)
  }
  const out = path.join(work, `${label}.tgz`)
  execFileSync("tar", ["-czf", out, "-C", root, "package"])
  return out
}

// Stands in for the npm CLI. `remote` is what the registry holds for SPEC; `publish`
// may change it, the way a real PUT (or a retry after a PUT that landed) would.
function fakeNpm(options: {
  local: string
  remote: string | null
  lookupFailure?: string
  publish?: (args: string[]) => NpmResult
}) {
  const calls: string[][] = []
  const state = { remote: options.remote }
  const npm = (args: string[]): NpmResult => {
    calls.push(args)
    const [command] = args
    if (command === "view") {
      if (options.lookupFailure) return fail(options.lookupFailure)
      return state.remote ? ok(JSON.stringify(VERSION)) : NOT_FOUND
    }
    if (command === "publish") {
      return options.publish ? options.publish(args) : ok()
    }
    if (command === "pack") {
      const destination = args[args.indexOf("--pack-destination") + 1]
      const source = args.includes("--ignore-scripts") ? options.local : state.remote
      if (!source) return NOT_FOUND
      fs.copyFileSync(source, path.join(destination, path.basename(source)))
      return ok(JSON.stringify([{ filename: path.basename(source) }]))
    }
    throw new Error(`unexpected npm ${args.join(" ")}`)
  }
  return { npm, calls, state }
}

const publishCalls = (calls: string[][]) => calls.filter(([command]) => command === "publish")

// npm's debug log for a publish whose trusted-publishing token exchange worked and whose upload the registry refused.
const DEBUG_LOG = [
  "0 verbose cli /usr/local/bin/node /usr/local/bin/npm",
  "20 http fetch GET 200 https://token.actions.example/idtoken?api-version=2.0&audience=npm%3Aregistry.npmjs.org 150ms (cache skip)",
  "21 http fetch POST 201 https://registry.npmjs.org/-/npm/v1/oidc/token/exchange/package/@ouro.bot%2fcli 300ms (cache skip)",
  "22 verbose oidc Successfully retrieved and set token",
  "23 notice 1.0kB dist/cli.js",
  "24 http fetch PUT 404 https://registry.npmjs.org/@ouro.bot%2fcli 900ms",
  "25 verbose statusCode 404",
].join("\n")

function writeDebugLog(args: string[], text: string) {
  expect(args).toContain("--logs-dir")
  const logsDir = args[args.indexOf("--logs-dir") + 1]
  fs.mkdirSync(logsDir, { recursive: true })
  fs.writeFileSync(path.join(logsDir, "2026-12-13T19_46_33_914Z-debug-0.log"), text)
}

describe("npm publish idempotency", () => {
  it("publishes when the exact version is absent from npm", () => {
    const local = tarball("local", SAME_FILES)
    const fake = fakeNpm({ local, remote: null, publish: () => {
      fake.state.remote = local
      return ok()
    } })

    expect(publishPackageIdempotently({ cwd: work, tag: "latest" }, fake.npm)).toEqual({
      outcome: "published",
      spec: SPEC,
    })
    expect(publishCalls(fake.calls)).toEqual([["publish", "--access", "public", "--tag", "latest", "--logs-dir", expect.stringMatching(/npm-logs$/)]])
  })

  it("records npm's bounded output when a publish exits 0", () => {
    const local = tarball("local", SAME_FILES)
    const fake = fakeNpm({ local, remote: null, publish: () => {
      fake.state.remote = local
      return { status: 0, stdout: `+ ${SPEC}`, stderr: `warn first\n${"x".repeat(400)}\n${Array.from({ length: 30 }, (_, i) => `line ${i}`).join("\n")}` }
    } })
    const log = vi.spyOn(console, "error").mockImplementation(() => {})
    try {
      publishPackageIdempotently({ cwd: work, tag: "latest" }, fake.npm)
      const message = String(log.mock.calls.at(-1)?.[0])
      expect(message).toContain(`npm publish ${SPEC} exited 0`)
      expect(message).toContain(`+ ${SPEC}`)
      expect(message).toContain(`stdout:\n+ ${SPEC}\nstderr:\nwarn first`)
      expect(message).not.toContain("x".repeat(301))
      expect(message).toContain("line 29")
      expect(message).toContain("... 12 lines omitted ...")
      expect(message).not.toContain("line 10")
    } finally {
      log.mockRestore()
    }
  })

  it("says so when a publish that exits 0 printed nothing", () => {
    const local = tarball("local", SAME_FILES)
    const fake = fakeNpm({ local, remote: null, publish: () => {
      fake.state.remote = local
      return ok()
    } })
    const log = vi.spyOn(console, "error").mockImplementation(() => {})
    try {
      publishPackageIdempotently({ cwd: work, tag: "latest" }, fake.npm)
      expect(String(log.mock.calls.at(-1)?.[0])).toContain("stdout:\n(no output)\nstderr:\n(no output)")
    } finally {
      log.mockRestore()
    }
  })

  it("skips without publishing when npm already holds identical contents", () => {
    const local = tarball("local", SAME_FILES)
    const fake = fakeNpm({ local, remote: tarball("remote", SAME_FILES) })

    expect(publishPackageIdempotently({ cwd: work, tag: "latest" }, fake.npm)).toEqual({
      outcome: "already-published",
      spec: SPEC,
    })
    expect(publishCalls(fake.calls)).toEqual([])
  })

  it("fails on a real content conflict instead of skipping the new artifact", () => {
    const local = tarball("local", SAME_FILES)
    const fake = fakeNpm({ local, remote: tarball("remote", CHANGED_FILES) })

    expect(() => publishPackageIdempotently({ cwd: work, tag: "latest" }, fake.npm))
      .toThrow(`${SPEC} is already on npm with different contents: content differs: dist/cli.js`)
    expect(publishCalls(fake.calls)).toEqual([])
  })

  it("does not treat a failed registry lookup as absence", () => {
    const local = tarball("local", SAME_FILES)
    const fake = fakeNpm({ local, remote: null, lookupFailure: "npm error code ETIMEDOUT" })

    expect(() => publishPackageIdempotently({ cwd: work, tag: "latest" }, fake.npm))
      .toThrow(`could not read ${SPEC} from npm`)
    expect(publishCalls(fake.calls)).toEqual([])
    expect(() => lookupPublishedVersion(SPEC, fake.npm)).toThrow("could not read")
  })

  it("passes when a publish fails after identical contents already landed (the E403 retry)", () => {
    const local = tarball("local", SAME_FILES)
    const landed = tarball("landed", SAME_FILES)
    const fake = fakeNpm({ local, remote: null, publish: () => {
      fake.state.remote = landed
      return FORBIDDEN
    } })

    expect(publishPackageIdempotently({ cwd: work, tag: "latest" }, fake.npm)).toEqual({
      outcome: "already-published",
      spec: SPEC,
    })
    expect(publishCalls(fake.calls)).toHaveLength(1)
  })

  it("fails when a publish error leaves different contents on npm", () => {
    const local = tarball("local", SAME_FILES)
    const landed = tarball("landed", CHANGED_FILES)
    const fake = fakeNpm({ local, remote: null, publish: () => {
      fake.state.remote = landed
      return FORBIDDEN
    } })

    expect(() => publishPackageIdempotently({ cwd: work, tag: "latest" }, fake.npm))
      .toThrow(`${SPEC} is already on npm with different contents`)
  })

  it("keeps npm's error lines, status and signal when a long file list surrounds them", () => {
    const local = tarball("local", SAME_FILES)
    const notices = Array.from({ length: 3000 }, (_, i) => `npm notice 1.0kB vendor/desk/file-${i}.ts`).join("\n")
    const fake = fakeNpm({
      local,
      remote: null,
      publish: () => ({ status: null, signal: "SIGKILL", stdout: "", stderr: `${notices}\nnpm error code E500\nnpm error 500 registry exploded` } as unknown as NpmResult),
    })

    let message = ""
    try {
      publishPackageIdempotently({ cwd: work, tag: "latest" }, fake.npm)
    } catch (error) {
      message = (error as Error).message
    }
    expect(message).toContain("npm error code E500\nnpm error 500 registry exploded")
    expect(message).toContain("(exit none, signal SIGKILL)")
    expect(message).not.toContain("npm notice")
  })

  it("adds the trusted-publishing token exchange and the upload from npm's debug log to a failed publish", () => {
    const local = tarball("local", SAME_FILES)
    const fake = fakeNpm({ local, remote: null, publish: (args) => {
      writeDebugLog(args, DEBUG_LOG)
      return fail("npm error code E404\nnpm error 404 Not Found - PUT https://registry.npmjs.org/@ouro.bot%2fcli - Not found")
    } })

    let message = ""
    try {
      publishPackageIdempotently({ cwd: work, tag: "latest" }, fake.npm)
    } catch (error) {
      message = (error as Error).message
    }
    expect(message).toBe(
      `npm publish ${SPEC} failed: npm error code E404\nnpm error 404 Not Found - PUT https://registry.npmjs.org/@ouro.bot%2fcli - Not found (exit 1)\n` +
        "From npm's debug log, its trusted-publishing token exchange and upload:\n" +
        "21 http fetch POST 201 https://registry.npmjs.org/-/npm/v1/oidc/token/exchange/package/@ouro.bot%2fcli 300ms (cache skip)\n" +
        "22 verbose oidc Successfully retrieved and set token\n" +
        "24 http fetch PUT 404 https://registry.npmjs.org/@ouro.bot%2fcli 900ms",
    )
  })

  it("names a refused trusted-publishing token exchange (OIDC 403) and marks the error for the release alarm", () => {
    const local = tarball("local", SAME_FILES)
    const refused = DEBUG_LOG
      .replace("21 http fetch POST 201", "21 http fetch POST 403")
      .replace("22 verbose oidc Successfully retrieved and set token", "22 verbose oidc Failed token exchange request with body message: OIDC token exchange error")
    const fake = fakeNpm({ local, remote: null, publish: (args) => {
      writeDebugLog(args, refused)
      return fail("npm error code E404\nnpm error 404 Not Found - PUT https://registry.npmjs.org/@ouro.bot%2fcli - Not found")
    } })

    let caught: (Error & { trustRefused?: boolean }) | undefined
    try {
      publishPackageIdempotently({ cwd: work, tag: "latest" }, fake.npm)
    } catch (error) {
      caught = error as Error & { trustRefused?: boolean }
    }
    expect(caught?.trustRefused).toBe(true)
    expect(caught?.message.split("\n")[0]).toBe(
      `npm refused the trusted-publishing token exchange for ${NAME} (OIDC 403): its trusted publisher on npmjs.com is missing or stale. ` +
        "Repair it with npm run release:trust:repair (an npm owner's sign-in and one 2FA approval); see ourostack/ouroboros#2458.",
    )
    expect(caught?.message).toContain("21 http fetch POST 403 https://registry.npmjs.org/-/npm/v1/oidc/token/exchange/package/@ouro.bot%2fcli")
  })

  it("does not mark an ordinary failed publish as a refused token exchange", () => {
    const local = tarball("local", SAME_FILES)
    const fake = fakeNpm({ local, remote: null, publish: (args) => {
      writeDebugLog(args, DEBUG_LOG)
      return fail("npm error code E500 boom")
    } })
    let caught: (Error & { trustRefused?: boolean }) | undefined
    try {
      publishPackageIdempotently({ cwd: work, tag: "latest" }, fake.npm)
    } catch (error) {
      caught = error as Error & { trustRefused?: boolean }
    }
    expect(caught?.message.startsWith(`npm publish ${SPEC} failed:`)).toBe(true)
    expect(caught?.trustRefused).toBeUndefined()
  })

  it("the CLI writes trust_refused=true to the step's outputs when the token exchange is refused", () => {
    const bin = fs.mkdtempSync(path.join(os.tmpdir(), "fake-npm-bin-"))
    const outputs = path.join(bin, "github-output")
    const refused = DEBUG_LOG.replace("21 http fetch POST 201", "21 http fetch POST 403")
    try {
      const fakeNpm = [
        "#!/usr/bin/env node",
        "const a = process.argv[2]",
        "if (a === 'pack') { console.log(JSON.stringify([{ filename: 'x.tgz' }])); process.exit(0) }",
        "if (a === 'view') { console.error('npm error code E404'); process.exitCode = 1; return }",
        "const at = process.argv.indexOf('--logs-dir')",
        "require('fs').mkdirSync(process.argv[at + 1], { recursive: true })",
        `require('fs').writeFileSync(process.argv[at + 1] + '/x-debug-0.log', ${JSON.stringify(refused)})`,
        "console.error('npm error code E404'); process.exitCode = 1",
      ].join("\n")
      fs.writeFileSync(path.join(bin, "npm"), fakeNpm, { mode: 0o755 })
      const run = spawnSync(process.execPath, [path.resolve(__dirname, "../../../scripts/npm-publish-idempotency.cjs"), "publish", "latest"], {
        cwd: work,
        encoding: "utf8",
        env: { ...process.env, PATH: `${bin}${path.delimiter}${process.env.PATH}`, GITHUB_OUTPUT: outputs },
      })
      expect(run.status).toBe(1)
      expect(run.stderr).toContain("(OIDC 403)")
      expect(fs.readFileSync(outputs, "utf8")).toBe("trust_refused=true\n")
    } finally {
      fs.rmSync(bin, { recursive: true, force: true })
    }
  })

  it("says when npm's debug log has none of those lines, and when there is no log to read", () => {
    const local = tarball("local", SAME_FILES)
    const quiet = fakeNpm({ local, remote: null, publish: (args) => {
      writeDebugLog(args, "0 verbose cli /usr/local/bin/node /usr/local/bin/npm\n1 notice 1.0kB dist/cli.js")
      return fail("npm error code E500 boom")
    } })
    expect(() => publishPackageIdempotently({ cwd: work, tag: "latest" }, quiet.npm))
      .toThrow("token exchange and upload:\n(no such lines)")

    const silent = fakeNpm({ local, remote: null, publish: () => fail("npm error code E500 boom") })
    expect(() => publishPackageIdempotently({ cwd: work, tag: "latest" }, silent.npm))
      .toThrow(/token exchange and upload:\n\(could not read it: ENOENT/)
  })

  it("the CLI, run with a fake npm over piped stderr, prints npm's error and debug-log lines in full and exits 1", () => {
    const bin = fs.mkdtempSync(path.join(os.tmpdir(), "fake-npm-bin-"))
    try {
      const fakeNpm = [
        "#!/usr/bin/env node",
        "const a = process.argv[2]",
        "if (a === 'pack') { console.log(JSON.stringify([{ filename: 'x.tgz' }])); process.exit(0) }",
        "if (a === 'view') { console.error('npm error code E404'); process.exitCode = 1; return }",
        "const at = process.argv.indexOf('--logs-dir')",
        "if (at > 0) require('fs').mkdirSync(process.argv[at + 1], { recursive: true })",
        `if (at > 0) require('fs').writeFileSync(process.argv[at + 1] + '/x-debug-0.log', ${JSON.stringify(DEBUG_LOG)})`,
        "for (let i = 0; i < 3000; i += 1) console.error('npm notice 1.0kB vendor/desk/file-' + i + '.ts')",
        "console.error('npm error code E500'); console.error('npm error 500 registry exploded'); process.exitCode = 1",
      ].join("\n")
      fs.writeFileSync(path.join(bin, "npm"), fakeNpm, { mode: 0o755 })
      const run = spawnSync(process.execPath, [path.resolve(__dirname, "../../../scripts/npm-publish-idempotency.cjs"), "publish", "latest"], {
        cwd: work,
        encoding: "utf8",
        env: { ...process.env, PATH: `${bin}${path.delimiter}${process.env.PATH}` },
      })
      expect(run.status).toBe(1)
      expect(run.stderr).toContain("npm error 500 registry exploded (exit 1)")
      expect(run.stderr).not.toContain("npm notice")
      expect(run.stderr.trimEnd().endsWith("24 http fetch PUT 404 https://registry.npmjs.org/@ouro.bot%2fcli 900ms")).toBe(true)
    } finally {
      fs.rmSync(bin, { recursive: true, force: true })
    }
  })

  it("the CLI names a spawn failure by its code", () => {
    const empty = fs.mkdtempSync(path.join(os.tmpdir(), "no-npm-bin-"))
    try {
      const run = spawnSync(process.execPath, [path.resolve(__dirname, "../../../scripts/npm-publish-idempotency.cjs"), "publish", "latest"], {
        cwd: work,
        encoding: "utf8",
        env: { ...process.env, PATH: empty },
      })
      expect(run.status).toBe(1)
      expect(run.stderr).toContain("npm pack did not run to completion (ENOENT")
    } finally {
      fs.rmSync(empty, { recursive: true, force: true })
    }
  })

  it("shows the bounded streams when npm printed no error line", () => {
    const local = tarball("local", SAME_FILES)
    const fake = fakeNpm({ local, remote: null, publish: () => fail(Array.from({ length: 40 }, (_, i) => `npm notice line ${i}`).join("\n")) })

    expect(() => publishPackageIdempotently({ cwd: work, tag: "latest" }, fake.npm)).toThrow(/lines omitted[\s\S]*\(exit 1\)/)
  })

  it("rethrows the publish error when npm still has no such version", () => {
    const local = tarball("local", SAME_FILES)
    const fake = fakeNpm({ local, remote: null, publish: () => fail("npm error code E500 boom") })

    expect(() => publishPackageIdempotently({ cwd: work, tag: "latest" }, fake.npm))
      .toThrow(`npm publish ${SPEC} failed: npm error code E500 boom`)
  })

  describe("E409 while the staged version is not yet readable", () => {
    const STAGED = fail("npm error code E409\nnpm error Cannot publish over previously staged version")
    const noSleep = { attempts: 3, intervalMs: 0, sleep: () => {} }

    function stagedFake(landed: string | null, local: string, rejection: NpmResult = STAGED) {
      let views = 0
      const fake = fakeNpm({ local, remote: null, publish: () => rejection })
      const inner = fake.npm
      const npm = (args: string[]): NpmResult => {
        if (args[0] === "view" && ++views >= 4) fake.state.remote = landed
        return inner(args)
      }
      return { ...fake, npm }
    }

    it("accepts identical contents once the staged version becomes readable", () => {
      const local = tarball("local", SAME_FILES)
      const fake = stagedFake(tarball("landed", SAME_FILES), local)
      expect(publishPackageIdempotently({ cwd: work, tag: "latest" }, fake.npm, noSleep))
        .toEqual({ outcome: "already-published", spec: SPEC })
      expect(publishCalls(fake.calls)).toHaveLength(1)
    })

    it("also waits on E403 over a previously published version that is not yet readable", () => {
      const local = tarball("local", SAME_FILES)
      const fake = stagedFake(tarball("landed", SAME_FILES), local, FORBIDDEN)
      expect(publishPackageIdempotently({ cwd: work, tag: "latest" }, fake.npm, noSleep))
        .toEqual({ outcome: "already-published", spec: SPEC })
    })

    it("does not wait on a generic E403 policy or auth denial", () => {
      const local = tarball("local", SAME_FILES)
      const fake = stagedFake(tarball("landed", SAME_FILES), local, fail("npm error code E403\nnpm error 403 Forbidden - token lacks permission"))
      expect(() => publishPackageIdempotently({ cwd: work, tag: "latest" }, fake.npm, noSleep))
        .toThrow(`npm publish ${SPEC} failed: npm error code E403`)
    })

    it("fails on different contents after the wait instead of accepting E409", () => {
      const local = tarball("local", SAME_FILES)
      const fake = stagedFake(tarball("landed", CHANGED_FILES), local)
      expect(() => publishPackageIdempotently({ cwd: work, tag: "latest" }, fake.npm, noSleep))
        .toThrow(`${SPEC} is already on npm with different contents: content differs: dist/cli.js`)
    })

    it("fails saying it is staged but unreadable when it never appears", () => {
      const local = tarball("local", SAME_FILES)
      const fake = stagedFake(null, local)
      expect(() => publishPackageIdempotently({ cwd: work, tag: "latest" }, fake.npm, noSleep))
        .toThrow("published or staged by another publish but still unreadable after 3 polls")
    })

    it("waits for the tarball when the version is readable but npm pack still answers ETARGET", () => {
      const local = tarball("local", SAME_FILES)
      const fake = stagedFake(tarball("landed", SAME_FILES), local)
      let downloads = 0
      const npm = (args: string[]): NpmResult =>
        args[0] === "pack" && !args.includes("--ignore-scripts") && ++downloads <= 2
          ? fail("npm error code ETARGET\nnpm error notarget No matching version found")
          : fake.npm(args)
      expect(publishPackageIdempotently({ cwd: work, tag: "latest" }, npm, noSleep))
        .toEqual({ outcome: "already-published", spec: SPEC })
      expect(downloads).toBe(3)
    })

    it("still fails on different bytes after the tarball appears", () => {
      const local = tarball("local", SAME_FILES)
      const fake = stagedFake(tarball("landed", CHANGED_FILES), local)
      let downloads = 0
      const npm = (args: string[]): NpmResult =>
        args[0] === "pack" && !args.includes("--ignore-scripts") && ++downloads <= 1 ? fail("npm error code ETARGET") : fake.npm(args)
      expect(() => publishPackageIdempotently({ cwd: work, tag: "latest" }, npm, noSleep))
        .toThrow("content differs: dist/cli.js")
    })

    it("fails explicitly when the tarball never becomes available, and on any other download error at once", () => {
      const local = tarball("local", SAME_FILES)
      const never = stagedFake(tarball("landed", SAME_FILES), local)
      const neverNpm = (args: string[]): NpmResult =>
        args[0] === "pack" && !args.includes("--ignore-scripts") ? fail("npm error code ETARGET") : never.npm(args)
      expect(() => publishPackageIdempotently({ cwd: work, tag: "latest" }, neverNpm, noSleep))
        .toThrow(`could not download ${SPEC} from npm: npm error code ETARGET (after 3 attempts)`)
      const other = stagedFake(tarball("landed2", SAME_FILES), local)
      let tries = 0
      const otherNpm = (args: string[]): NpmResult =>
        args[0] === "pack" && !args.includes("--ignore-scripts") && ++tries ? fail("npm error code ETIMEDOUT") : other.npm(args)
      expect(() => publishPackageIdempotently({ cwd: work, tag: "latest" }, otherNpm, noSleep))
        .toThrow("(after 1 attempt)")
      expect(tries).toBe(1)
    })

    it("surfaces a registry read error during the wait", () => {
      const local = tarball("local", SAME_FILES)
      let views = 0
      // view 1 is the initial lookup, view 2 the immediate post-publish read; the third is inside the wait.
      const fake = fakeNpm({ local, remote: null, publish: () => STAGED })
      const npm = (args: string[]): NpmResult =>
        args[0] === "view" && ++views >= 3 ? fail("npm error code ETIMEDOUT") : fake.npm(args)
      expect(() => publishPackageIdempotently({ cwd: work, tag: "latest" }, npm, noSleep))
        .toThrow(`could not read ${SPEC} from npm`)
    })
  })
})
