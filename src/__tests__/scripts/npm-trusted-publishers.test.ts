import * as fs from "fs"
import * as os from "os"
import * as path from "path"

import { describe, expect, it } from "vitest"

const {
  EXPECTED_REPOSITORY,
  EXPECTED_WORKFLOW,
  probeTrust,
  raiseTrustAlarm,
  runProbe,
  runRepair,
  TRUST_ALARM_TITLE,
  validateTrustedPublisherLocalContract,
  waitForApproval,
} = require(path.resolve(__dirname, "../../../scripts/npm-trusted-publishers.cjs"))

function makeRepoFixture(input: {
  rootRepositoryUrl?: string
  wrapperRepositoryUrl?: string
  workflow?: string
} = {}): string {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), "ouro-npm-trust-"))
  fs.mkdirSync(path.join(root, "packages", "ouro.bot"), { recursive: true })
  fs.mkdirSync(path.join(root, ".github", "workflows"), { recursive: true })

  fs.writeFileSync(path.join(root, "package.json"), JSON.stringify({
    name: "@ouro.bot/cli",
    repository: {
      type: "git",
      url: input.rootRepositoryUrl ?? "git+https://github.com/ourostack/ouroboros.git",
    },
  }))
  fs.writeFileSync(path.join(root, "packages", "ouro.bot", "package.json"), JSON.stringify({
    name: "ouro.bot",
    repository: {
      type: "git",
      url: input.wrapperRepositoryUrl ?? "git+https://github.com/ourostack/ouroboros.git",
    },
  }))
  fs.writeFileSync(path.join(root, ".github", "workflows", "coverage.yml"), input.workflow ?? `
publish:
  permissions:
    contents: read
    id-token: write
  steps:
    - uses: actions/setup-node@v6
      with:
        node-version: 24
        registry-url: https://registry.npmjs.org
        package-manager-cache: false
    - name: Verify npm trusted-publishing toolchain (trusted publishing requires npm >=11.5.1 on Node >=22.14)
      run: |
        const fallback = "11.6.4"
    - run: node scripts/npm-publish-idempotency.cjs publish "\${{ steps.cli-publish-tag.outputs.tag }}"
    - run: node ../../scripts/npm-publish-idempotency.cjs publish "\${{ steps.wrapper-publish-tag.outputs.tag }}"
    - run: node scripts/npm-trusted-publishers.cjs probe --run-url "\${{ github.run_id }}"
    - name: Verify selected npm dist-tags
      run: echo "selected npm dist-tags verified"
`)

  return root
}

describe("npm trusted publisher contract", () => {
  it("passes when package metadata and publish workflow match the expected npm OIDC identity", () => {
    const root = makeRepoFixture()
    const result = validateTrustedPublisherLocalContract({ repoRoot: root })
    fs.rmSync(root, { recursive: true, force: true })

    expect(result.ok).toBe(true)
    expect(result.expectedRepository).toBe("ourostack/ouroboros")
    expect(result.messages.join("\n")).toContain("@ouro.bot/cli, ouro.bot")
  })

  it("fails when a published package still points at the old GitHub owner", () => {
    const root = makeRepoFixture({
      rootRepositoryUrl: "git+https://github.com/ouroborosbot/ouroboros.git",
    })
    const result = validateTrustedPublisherLocalContract({ repoRoot: root })
    fs.rmSync(root, { recursive: true, force: true })

    expect(result.ok).toBe(false)
    expect(result.errors.join("\n")).toContain("@ouro.bot/cli repository.url must be")
    expect(result.errors.join("\n")).toContain("ouroborosbot/ouroboros")
  })

  it("fails when the publish workflow loses OIDC permission", () => {
    const root = makeRepoFixture({
      workflow: `
publish:
  permissions:
    contents: read
  steps:
    - run: npm publish --access public --tag "$TAG"
    - run: node ../../scripts/npm-publish-idempotency.cjs publish "\${{ steps.wrapper-publish-tag.outputs.tag }}"
`,
    })
    const result = validateTrustedPublisherLocalContract({ repoRoot: root })
    fs.rmSync(root, { recursive: true, force: true })

    expect(result.ok).toBe(false)
    expect(result.errors.join("\n")).toContain("id-token: write")
  })

  it("fails when the publish workflow self-mutates npm through npm@latest", () => {
    const root = makeRepoFixture({
      workflow: `
publish:
  permissions:
    contents: read
    id-token: write
  steps:
    - uses: actions/setup-node@v6
      with:
        node-version: 24
        registry-url: https://registry.npmjs.org
        package-manager-cache: false
    - name: Install latest npm (trusted publishing requires npm >=11.5.1 on Node >=22.14)
      run: npm install -g npm@latest
    - run: node scripts/npm-publish-idempotency.cjs publish "\${{ steps.cli-publish-tag.outputs.tag }}"
    - run: node ../../scripts/npm-publish-idempotency.cjs publish "\${{ steps.wrapper-publish-tag.outputs.tag }}"
    - run: node scripts/npm-trusted-publishers.cjs probe --run-url "\${{ github.run_id }}"
    - name: Verify selected npm dist-tags
      run: echo "selected npm dist-tags verified"
`,
    })
    const result = validateTrustedPublisherLocalContract({ repoRoot: root })
    fs.rmSync(root, { recursive: true, force: true })

    expect(result.ok).toBe(false)
    expect(result.errors.join("\n")).toContain("must not self-mutate npm with npm@latest")
  })
})

describe("npm trusted-publisher repair", () => {
  type Run = { status: number; stdout: string; stderr: string; output: string }
  const ok = (stdout = ""): Run => ({ status: 0, stdout, stderr: "", output: stdout })
  const otpNeeded = (n: number): Run => {
    const stdout = JSON.stringify({ error: { code: "EOTP", authUrl: `https://www.npmjs.com/auth/cli/${n}`, doneUrl: `https://registry.npmjs.org/-/v1/done?authId=${n}` } })
    return { status: 1, stdout, stderr: "npm error code EOTP", output: `${stdout}npm error code EOTP` }
  }
  const record = (id: string) => ok(JSON.stringify({ id, type: "github", file: "coverage.yml", repository: "ourostack/ouroboros", permissions: ["createPackage"] }))

  function fakeNpm(answers: Run[]) {
    const calls: string[][] = []
    const run = (args: string[]) => {
      calls.push(args)
      return answers.shift() ?? ok()
    }
    return { run, calls }
  }

  it("replaces each package's record even when it reads correctly, without a terminal, relaying npm's 2FA links", async () => {
    // As real npm does, `trust github --json` prints the new record before its EOTP error.
    const createNeedsApproval = otpNeeded(2)
    createNeedsApproval.stdout = `{\n  "package": "ouro.bot",\n  "file": "coverage.yml"\n}\n${createNeedsApproval.stdout}`
    const npm = fakeNpm([otpNeeded(1), record("old-cli"), ok(), ok(), record("old-wrapper"), ok(), createNeedsApproval, ok()])
    const logs: string[] = []
    const approvals: string[] = []
    await runRepair({ run: npm.run, approve: async ({ doneUrl }: { doneUrl: string }) => (approvals.push(doneUrl), `otp-${approvals.length}`), log: (line: string) => logs.push(line) })

    expect(approvals).toEqual(["https://registry.npmjs.org/-/v1/done?authId=1", "https://registry.npmjs.org/-/v1/done?authId=2"])
    expect(logs[0]).toBe('npm needs the npm owner\'s 2FA approval (tick "skip 2FA for 5 minutes" to cover the rest): https://www.npmjs.com/auth/cli/1')
    const commands = npm.calls.map((args) => args.slice(3).join(" "))
    expect(npm.calls[0].slice(0, 3)).toEqual(["npx", "--yes", "npm@11"])
    expect(commands).toEqual([
      "trust list @ouro.bot/cli --json --registry https://registry.npmjs.org",
      "trust list @ouro.bot/cli --json --registry https://registry.npmjs.org --otp=otp-1",
      "trust revoke @ouro.bot/cli --id old-cli --json --registry https://registry.npmjs.org",
      `trust github @ouro.bot/cli --repo ${EXPECTED_REPOSITORY} --file ${EXPECTED_WORKFLOW} --allow-publish --yes --json --registry https://registry.npmjs.org`,
      "trust list ouro.bot --json --registry https://registry.npmjs.org",
      "trust revoke ouro.bot --id old-wrapper --json --registry https://registry.npmjs.org",
      `trust github ouro.bot --repo ${EXPECTED_REPOSITORY} --file ${EXPECTED_WORKFLOW} --allow-publish --yes --json --registry https://registry.npmjs.org`,
      `trust github ouro.bot --repo ${EXPECTED_REPOSITORY} --file ${EXPECTED_WORKFLOW} --allow-publish --yes --json --registry https://registry.npmjs.org --otp=otp-2`,
    ])
    expect(logs.filter((line) => !line.startsWith("npm needs"))).toEqual([
      "@ouro.bot/cli: trusted publisher replaced (revoked old-cli), now ourostack/ouroboros coverage.yml",
      "ouro.bot: trusted publisher replaced (revoked old-wrapper), now ourostack/ouroboros coverage.yml",
    ])
  })

  it("creates a record where there is none", async () => {
    const npm = fakeNpm([ok(""), ok(), ok(""), ok()])
    const logs: string[] = []
    await runRepair({ run: npm.run, approve: async () => "x", log: (line: string) => logs.push(line) })
    expect(npm.calls.filter((args) => args[4] === "revoke")).toEqual([])
    expect(logs[0]).toBe("@ouro.bot/cli: trusted publisher replaced (there was none), now ourostack/ouroboros coverage.yml")
  })

  it("says how to sign in when npm is signed out, and shows npm's own words for other failures", async () => {
    const signedOut = fakeNpm([{ status: 1, stdout: "", stderr: "npm error code E401", output: "npm error code E401" }])
    await expect(runRepair({ run: signedOut.run, approve: async () => "x", log: () => {} }))
      .rejects.toThrow("npm is not signed in. Run npx npm@11 login --auth-type=web --registry https://registry.npmjs.org, send its link to the npm owner, then run this again.")
    const broken = fakeNpm([{ status: 1, stdout: "", stderr: "npm error code E500", output: "npm error code E500" }])
    await expect(runRepair({ run: broken.run, approve: async () => "x", log: () => {} }))
      .rejects.toThrow("npm trust list @ouro.bot/cli failed:\nnpm error code E500")
    const stubborn = fakeNpm([otpNeeded(1), otpNeeded(2), otpNeeded(3)])
    let approvals = 0
    await expect(runRepair({ run: stubborn.run, approve: async () => (approvals++, "x"), log: () => {} }))
      .rejects.toThrow("npm trust list @ouro.bot/cli still asks for 2FA after two approvals")
    expect(approvals).toBe(2)
  })

  it("waits for the owner's approval as npm does and returns the one-time password", async () => {
    const statuses = [202, 202, 200]
    const seen: string[] = []
    const otp = await waitForApproval("https://registry.npmjs.org/-/v1/done?authId=1", {
      fetchImpl: async (url: string) => {
        seen.push(url)
        const status = statuses.shift()!
        return { status, json: async () => ({ token: "otp-1" }) }
      },
      sleep: async () => {},
    })
    expect(otp).toBe("otp-1")
    expect(seen).toHaveLength(3)
    expect(seen[0]).toBe("https://registry.npmjs.org/-/v1/done?authId=1")
  })

  it("stops waiting on an npm error or when the owner never approves", async () => {
    const options = (status: number) => ({ fetchImpl: async () => ({ status, json: async () => ({}) }), sleep: async () => {}, attempts: 2 })
    await expect(waitForApproval("https://done", options(500))).rejects.toThrow("npm's approval check failed: HTTP 500")
    await expect(waitForApproval("https://done", options(202))).rejects.toThrow("did not approve within")
  })
})

describe("npm trusted-publisher alarm", () => {
  const RUN = "https://github.com/ourostack/ouroboros/actions/runs/1"
  function fakeGh(openIssues: Array<{ number: number; title: string }>, failOn?: string) {
    const calls: string[][] = []
    const gh = (args: string[]) => {
      calls.push(args)
      if (failOn && args[0] === failOn) return { status: 1, stdout: "", stderr: "gh: boom", output: "gh: boom" }
      if (args[0] === "issue" && args[1] === "list") return { status: 0, stdout: JSON.stringify(openIssues), stderr: "", output: "" }
      return { status: 0, stdout: "https://github.com/ourostack/ouroboros/issues/9\n", stderr: "", output: "" }
    }
    return { gh, calls }
  }

  it("opens one blocked issue that says what broke and how to repair it", () => {
    const fake = fakeGh([{ number: 3, title: "something else" }])
    const result = raiseTrustAlarm({ runUrl: RUN, gh: fake.gh })
    expect(result).toEqual({ action: "opened" })
    const create = fake.calls.find((args) => args[1] === "create")!
    expect(create).toEqual(expect.arrayContaining(["--title", TRUST_ALARM_TITLE, "--label", "blocked"]))
    const body = create[create.indexOf("--body") + 1]
    expect(body).toContain(RUN)
    expect(body).toContain("picks this up within 30 minutes")
    expect(body).toContain("node scripts/npm-trusted-publishers.cjs heal")
    expect(body).toContain("Slugger")
  })

  it("comments on the open alarm instead of opening a second one", () => {
    const fake = fakeGh([{ number: 7, title: TRUST_ALARM_TITLE }])
    expect(raiseTrustAlarm({ runUrl: RUN, gh: fake.gh })).toEqual({ action: "commented", issue: 7 })
    const comment = fake.calls.find((args) => args[1] === "comment")!
    expect(comment.slice(0, 3)).toEqual(["issue", "comment", "7"])
    expect(comment[comment.indexOf("--body") + 1]).toContain(RUN)
    expect(fake.calls.some((args) => args[1] === "create")).toBe(false)
  })

  it("fails loudly when GitHub can't be read or written", () => {
    expect(() => raiseTrustAlarm({ runUrl: RUN, gh: fakeGh([], "issue").gh })).toThrow("gh issue list failed: gh: boom")
    const writeFails = (args: string[]) => args[1] === "list"
      ? { status: 0, stdout: "[]", stderr: "", output: "" }
      : { status: 1, stdout: "", stderr: "HTTP 403", output: "HTTP 403" }
    expect(() => raiseTrustAlarm({ runUrl: RUN, gh: writeFails })).toThrow("gh issue create failed: HTTP 403")
    expect(() => raiseTrustAlarm({ runUrl: "", gh: fakeGh([]).gh })).toThrow("alarm needs --run-url")
  })
})

describe("npm trusted-publisher probe", () => {
  const ENV = { ACTIONS_ID_TOKEN_REQUEST_URL: "https://token.actions.example/id?x=1", ACTIONS_ID_TOKEN_REQUEST_TOKEN: "request-token" }
  function fakeFetch(exchangeStatus: (url: string) => number, idStatus = 200) {
    const calls: Array<{ url: string; init?: { method?: string; headers?: Record<string, string> } }> = []
    const fetchImpl = async (url: URL | string, init?: { method?: string; headers?: Record<string, string> }) => {
      calls.push({ url: String(url), init })
      if (String(url).startsWith("https://token.actions.example/")) {
        return { ok: idStatus === 200, status: idStatus, json: async () => ({ value: "github-id-token" }), text: async () => "" }
      }
      const status = exchangeStatus(String(url))
      return { ok: status < 300, status, json: async () => ({}), text: async () => (status < 300 ? '{"token":"npm-token"}' : '{"message":"OIDC token exchange error"}') }
    }
    return { fetchImpl, calls }
  }

  it("swaps the job's OIDC token for an npm token for both packages, as npm publish does", async () => {
    const fake = fakeFetch(() => 201)
    const results = await probeTrust({ env: ENV, fetchImpl: fake.fetchImpl })
    expect(results.map((r: { packageName: string; accepted: boolean }) => [r.packageName, r.accepted])).toEqual([["@ouro.bot/cli", true], ["ouro.bot", true]])
    expect(fake.calls[0].url).toBe("https://token.actions.example/id?x=1&audience=npm%3Aregistry.npmjs.org")
    expect(fake.calls[0].init?.headers).toEqual({ Authorization: "Bearer request-token" })
    expect(fake.calls[1]).toEqual({
      url: "https://registry.npmjs.org/-/npm/v1/oidc/token/exchange/package/@ouro.bot%2fcli",
      init: { method: "POST", headers: { Authorization: "Bearer github-id-token" } },
    })
    expect(fake.calls[2].url).toBe("https://registry.npmjs.org/-/npm/v1/oidc/token/exchange/package/ouro.bot")
  })

  it("reports npm refusing a package's exchange with its status and message", async () => {
    const fake = fakeFetch((url) => (url.endsWith("ouro.bot%2fcli") ? 403 : 201))
    const [cli, wrapper] = await probeTrust({ env: ENV, fetchImpl: fake.fetchImpl })
    expect(cli).toEqual({ packageName: "@ouro.bot/cli", status: 403, accepted: false, message: '{"message":"OIDC token exchange error"}' })
    expect(wrapper.accepted).toBe(true)
  })

  it("fails without an alarm when the job has no OIDC token, GitHub refuses one, or npm itself errors", async () => {
    await expect(probeTrust({ env: {}, fetchImpl: fakeFetch(() => 201).fetchImpl })).rejects.toThrow("permissions: id-token: write")
    await expect(probeTrust({ env: ENV, fetchImpl: fakeFetch(() => 201, 500).fetchImpl })).rejects.toThrow("GitHub refused this job an OIDC token: HTTP 500")
    await expect(probeTrust({ env: ENV, fetchImpl: fakeFetch(() => 503).fetchImpl })).rejects.toThrow("npm's token exchange for @ouro.bot/cli failed: HTTP 503")
  })

  const accepted = [{ packageName: "@ouro.bot/cli", status: 201, accepted: true, message: "" }]
  const refused = [
    { packageName: "@ouro.bot/cli", status: 403, accepted: false, message: "OIDC token exchange error" },
    { packageName: "ouro.bot", status: 201, accepted: true, message: "" },
  ]
  async function runProbeOver(looks: unknown[], minutes = 3) {
    const alarms: string[] = []
    const sleeps: number[] = []
    const code = await runProbe("https://run/1", {
      probe: async () => {
        const look = looks.length > 1 ? looks.shift() : looks[0]
        if (look instanceof Error) throw look
        return look
      },
      alarm: ({ runUrl }: { runUrl: string }) => (alarms.push(runUrl), { action: "commented", issue: 2768 }),
      sleep: async (ms: number) => { sleeps.push(ms) },
      minutes,
    })
    return { code, alarms, sleeps }
  }

  it("passes at once, with no alarm, when npm accepts", async () => {
    expect(await runProbeOver([accepted])).toEqual({ code: 0, alarms: [], sleeps: [] })
  })

  it("raises the alarm once when npm refuses, and passes when the healer's repair lands", async () => {
    expect(await runProbeOver([refused, refused, new Error("npm answered 503"), accepted]))
      .toEqual({ code: 0, alarms: ["https://run/1"], sleeps: [60000, 60000, 60000] })
  })

  it("fails when npm still refuses after the wait, even if its last look failed", async () => {
    // The second alarm: the healer may have closed the first after a repair that didn't take.
    expect(await runProbeOver([refused])).toEqual({ code: 1, alarms: ["https://run/1", "https://run/1"], sleeps: [60000, 60000, 60000] })
    expect((await runProbeOver([refused, new Error("npm answered 503")])).code).toBe(1)
  })
})
