#!/usr/bin/env node

const { spawnSync } = require("child_process")
const fs = require("fs")
const path = require("path")

const REGISTRY = "https://registry.npmjs.org"
const EXPECTED_REPOSITORY = "ourostack/ouroboros"
const EXPECTED_REPOSITORY_URL = "git+https://github.com/ourostack/ouroboros.git"
const EXPECTED_WORKFLOW = "coverage.yml"

const TRUSTED_PUBLISHER_PACKAGES = [
  {
    packageName: "@ouro.bot/cli",
    packageJsonPath: "package.json",
  },
  {
    packageName: "ouro.bot",
    packageJsonPath: path.join("packages", "ouro.bot", "package.json"),
  },
]

function readJson(filePath, readFileSyncImpl = fs.readFileSync) {
  return JSON.parse(readFileSyncImpl(filePath, "utf8"))
}

function validateTrustedPublisherLocalContract(options = {}) {
  const repoRoot = options.repoRoot ?? path.resolve(__dirname, "..")
  const readFileSyncImpl = options.readFileSyncImpl ?? fs.readFileSync
  const errors = []
  const messages = []

  for (const packageConfig of TRUSTED_PUBLISHER_PACKAGES) {
    const packageJson = readJson(path.join(repoRoot, packageConfig.packageJsonPath), readFileSyncImpl)
    if (packageJson.repository?.url !== EXPECTED_REPOSITORY_URL) {
      errors.push(
        `${packageConfig.packageName} repository.url must be ${EXPECTED_REPOSITORY_URL} for npm trusted publishing; got ${packageJson.repository?.url ?? "missing"}`,
      )
    }
  }

  const workflow = readFileSyncImpl(
    path.join(repoRoot, ".github", "workflows", EXPECTED_WORKFLOW),
    "utf8",
  )
  const requiredWorkflowFragments = [
    "publish:",
    "id-token: write",
    "contents: read",
    "node-version: 24",
    "registry-url: https://registry.npmjs.org",
    "package-manager-cache: false",
    "Verify npm trusted-publishing toolchain",
    'fallback = "11.6.4"',
    'node scripts/npm-publish-idempotency.cjs publish "${{ steps.cli-publish-tag.outputs.tag }}"',
    'node ../../scripts/npm-publish-idempotency.cjs publish "${{ steps.wrapper-publish-tag.outputs.tag }}"',
    "node scripts/npm-trusted-publishers.cjs probe",
    "Verify selected npm dist-tags",
    "selected npm dist-tags verified",
  ]

  for (const fragment of requiredWorkflowFragments) {
    if (!workflow.includes(fragment)) {
      errors.push(`coverage publish workflow must include ${fragment}`)
    }
  }

  if (!workflow.includes("trusted publishing requires npm >=11.5.1 on Node >=22.14")) {
    errors.push("coverage publish workflow must document the npm trusted publishing runtime floor")
  }

  if (workflow.includes("npm install -g npm@latest")) {
    errors.push("coverage publish workflow must not self-mutate npm with npm@latest; use the bundled npm when it satisfies the floor and a pinned fallback otherwise")
  }

  if (workflow.includes("Verify supported npm dist-tags") || workflow.includes("supported npm dist-tags verified")) {
    errors.push("coverage publish workflow must verify selected npm dist-tags, not imply every legacy channel is supported")
  }

  if (errors.length === 0) {
    messages.push(
      `npm trusted-publisher local contract: ${EXPECTED_REPOSITORY} ${EXPECTED_WORKFLOW} for ${TRUSTED_PUBLISHER_PACKAGES.map((pkg) => pkg.packageName).join(", ")}`,
    )
  }

  return {
    ok: errors.length === 0,
    expectedRepository: EXPECTED_REPOSITORY,
    expectedWorkflow: EXPECTED_WORKFLOW,
    packages: TRUSTED_PUBLISHER_PACKAGES.map((pkg) => pkg.packageName),
    messages,
    errors,
  }
}

// npm 11, not npm@latest: npm 12 says it does not support Node 22.22.0, which the agents' Macs run (2026-12-20).
const NPM = ["npx", "--yes", "npm@11"]
const LOGIN_HINT = `npx npm@11 login --auth-type=web --registry ${REGISTRY}`

function runCommand(args) {
  const result = spawnSync(args[0], args.slice(1), { encoding: "utf8", stdin: "ignore" })
  return {
    status: result.status ?? 1,
    stdout: result.stdout ?? "",
    stderr: result.stderr ?? "",
    output: `${result.stdout ?? ""}${result.stderr ?? ""}`,
  }
}

/**
 * The 2FA approval npm asks for, from its --json error: npm hides the link in its plain output. Searched for, not parsed:
 * `trust github --json` prints the new record before the error, so stdout holds two JSON documents.
 */
function approvalRequest(stdout) {
  const authUrl = /"authUrl":\s*"([^"]+)"/.exec(stdout)?.[1]
  const doneUrl = /"doneUrl":\s*"([^"]+)"/.exec(stdout)?.[1]
  return /"code":\s*"EOTP"/.test(stdout) && authUrl && doneUrl ? { authUrl, doneUrl } : null
}

/**
 * Waits for the owner to approve, as npm itself does, and returns the one-time password npm hands back. The done URL's
 * id is its only key: it answers the same with or without the session token (checked 2026-12-20).
 */
async function waitForApproval(doneUrl, { fetchImpl = fetch, sleep = (ms) => new Promise((r) => setTimeout(r, ms)), attempts = 300 } = {}) {
  for (let attempt = 0; attempt < attempts; attempt++) {
    const response = await fetchImpl(doneUrl)
    if (response.status === 200) return (await response.json()).token
    if (response.status !== 202) throw new Error(`npm's approval check failed: HTTP ${response.status}`)
    await sleep(2000)
  }
  throw new Error(`the npm owner did not approve within ${(attempts * 2) / 60} minutes; run the repair again for a fresh link`)
}

/**
 * Replaces each package's trusted publisher with a fresh one for ourostack/ouroboros coverage.yml. It always replaces:
 * twice npm refused a record that still read correctly, and a fresh one fixed it at once (#2458, #2768). Runs without a
 * terminal. Each 2FA approval npm asks for is printed as one link for the npm owner; the repair waits for it.
 */
async function runRepair({ run = runCommand, approve = waitForApproval, log = console.log } = {}) {
  async function npm(args) {
    let otp = ""
    for (let attempt = 0; attempt < 3; attempt++) {
      // trust's subcommands only read the --otp=<code> form.
      const result = run([...NPM, ...args, "--json", "--registry", REGISTRY, ...(otp ? [`--otp=${otp}`] : [])])
      if (result.status === 0) return result.stdout
      const request = approvalRequest(result.stdout)
      // A third approval could never be used, so don't ask the owner for one.
      if (request && attempt < 2) {
        log(`npm needs the npm owner's 2FA approval (tick "skip 2FA for 5 minutes" to cover the rest): ${request.authUrl}`)
        otp = await approve(request.doneUrl)
        continue
      }
      if (request) break
      if (/E401|ENEEDAUTH/.test(result.output)) throw new Error(`npm is not signed in. Run ${LOGIN_HINT}, send its link to the npm owner, then run this again.`)
      throw new Error(`npm ${args.join(" ")} failed:\n${result.output.trim()}`)
    }
    throw new Error(`npm ${args.join(" ")} still asks for 2FA after two approvals`)
  }

  for (const { packageName } of TRUSTED_PUBLISHER_PACKAGES) {
    const ids = [...(await npm(["trust", "list", packageName])).matchAll(/"id":\s*"([^"]+)"/g)].map((match) => match[1])
    for (const id of ids) await npm(["trust", "revoke", packageName, "--id", id])
    await npm(["trust", "github", packageName, "--repo", EXPECTED_REPOSITORY, "--file", EXPECTED_WORKFLOW, "--allow-publish", "--yes"])
    log(`${packageName}: trusted publisher replaced (${ids.length > 0 ? `revoked ${ids.join(", ")}` : "there was none"}), now ${EXPECTED_REPOSITORY} ${EXPECTED_WORKFLOW}`)
  }
}

const TRUST_ALARM_TITLE = "npm trusted publishing refused the publish job's token exchange (OIDC 403)"

function trustAlarmBody(runUrl) {
  return [
    `npm refused this workflow's trusted-publishing token exchange: ${runUrl}`,
    "",
    "npm no longer accepts this repository's GitHub Actions token for @ouro.bot/cli or ouro.bot, so nothing publishes until the trusted publisher on npmjs.com is repaired. Last time: #2458.",
    "",
    "Repair (an agent on the Mac does all of it; the owner only approves on the phone):",
    "1. `npx npm@11 login --auth-type=web --registry https://registry.npmjs.org`. Hand the printed link to Slugger, who sends it to the npm owner.",
    "2. `npm run release:trust:repair`. It replaces both trusted publishers and prints each 2FA approval link npm asks for; send each through Slugger the same way.",
    "3. Re-run the failed publish job, check `npm view @ouro.bot/cli version`, and close this issue.",
  ].join("\n")
}

/** Opens the one open alarm issue, or comments on it, so a repeat failure doesn't open a second one. */
function raiseTrustAlarm({ runUrl, gh = (args) => runCommand(["gh", ...args]) }) {
  if (!runUrl) throw new Error("alarm needs --run-url <url of the failed run>")
  const listed = gh(["issue", "list", "--state", "open", "--search", `"${TRUST_ALARM_TITLE}" in:title`, "--json", "number,title", "--limit", "20"])
  if (listed.status !== 0) throw new Error(`gh issue list failed: ${listed.output.trim()}`)
  const open = JSON.parse(listed.stdout).find((issue) => issue.title === TRUST_ALARM_TITLE)
  if (open) {
    const commented = gh(["issue", "comment", String(open.number), "--body", `Refused again: ${runUrl}`])
    if (commented.status !== 0) throw new Error(`gh issue comment failed: ${commented.output.trim()}`)
    return { action: "commented", issue: open.number }
  }
  const created = gh(["issue", "create", "--title", TRUST_ALARM_TITLE, "--label", "blocked", "--body", trustAlarmBody(runUrl)])
  if (created.status !== 0) throw new Error(`gh issue create failed: ${created.output.trim()}`)
  return { action: "opened" }
}

/**
 * Swaps this job's GitHub OIDC token for an npm publish token, as `npm publish` does, for each package, and throws the npm
 * token away. Run first in the publish job on every push to main, so a trusted publisher that npm dropped shows up on the
 * next push, whether or not that push releases anything, and before anything is built (#2458, #2768).
 */
async function probeTrust({ env = process.env, fetchImpl = fetch } = {}) {
  if (!env.ACTIONS_ID_TOKEN_REQUEST_URL || !env.ACTIONS_ID_TOKEN_REQUEST_TOKEN) {
    throw new Error("probe needs GitHub Actions' OIDC token: run it in a job with `permissions: id-token: write`")
  }
  const idUrl = new URL(env.ACTIONS_ID_TOKEN_REQUEST_URL)
  idUrl.searchParams.set("audience", `npm:${new URL(REGISTRY).hostname}`)
  const id = await fetchImpl(idUrl, { headers: { Authorization: `Bearer ${env.ACTIONS_ID_TOKEN_REQUEST_TOKEN}` } })
  if (!id.ok) throw new Error(`GitHub refused this job an OIDC token: HTTP ${id.status}`)
  const { value: idToken } = await id.json()

  const results = []
  for (const { packageName } of TRUSTED_PUBLISHER_PACKAGES) {
    const exchange = await fetchImpl(`${REGISTRY}/-/npm/v1/oidc/token/exchange/package/${packageName.replace("/", "%2f")}`, {
      method: "POST",
      headers: { Authorization: `Bearer ${idToken}` },
    })
    const body = await exchange.text()
    // 401, 403 and 404 are npm saying no to this workflow; anything else is npm or the network failing.
    if (!exchange.ok && ![401, 403, 404].includes(exchange.status)) {
      throw new Error(`npm's token exchange for ${packageName} failed: HTTP ${exchange.status} ${body.slice(0, 300)}`)
    }
    results.push({ packageName, status: exchange.status, accepted: exchange.ok, message: exchange.ok ? "" : body.slice(0, 300) })
  }
  return results
}

async function runProbe(runUrl, { probe = probeTrust, alarm = raiseTrustAlarm } = {}) {
  const results = await probe()
  const refused = results.filter((result) => !result.accepted)
  if (refused.length === 0) {
    console.log(`npm trusted publishing: npm accepts this workflow's token for ${results.map((r) => r.packageName).join(" and ")}`)
    return 0
  }
  console.error(
    `npm trusted publishing: npm refused this workflow's token for ${refused.map((r) => r.packageName).join(" and ")}, so nothing can publish. ` +
      "Repair: the steps in the alarm issue (npm run release:trust:repair, with the npm owner's 2FA approval).",
  )
  for (const result of refused) console.error(`${result.packageName}: HTTP ${result.status} ${result.message}`)
  const raised = alarm({ runUrl })
  console.error(`npm trusted-publisher alarm: ${raised.action}${raised.issue ? ` #${raised.issue}` : ""}`)
  return 1
}

async function runCli(argv = process.argv.slice(2)) {
  const command = argv[0] ?? "check"

  if (command === "check") {
    const result = validateTrustedPublisherLocalContract()
    for (const message of result.messages) {
      console.log(message)
    }
    if (!result.ok) {
      console.error("npm trusted-publisher local contract: FAIL")
      for (const error of result.errors) {
        console.error(error)
      }
      return 1
    }
    return 0
  }

  if (command === "repair") {
    await runRepair()
    console.log("npm trusted-publisher repair: done. Re-run the failed publish job to publish.")
    return 0
  }

  if (command === "probe") {
    const at = argv.indexOf("--run-url")
    if (at < 0 || !argv[at + 1]) throw new Error("probe needs --run-url <url of this run>, for the alarm issue")
    return runProbe(argv[at + 1])
  }

  console.error(`unknown command: ${command}`)
  console.error("usage: node scripts/npm-trusted-publishers.cjs [check|repair|probe --run-url <url>]")
  return 1
}

if (require.main === module) {
  runCli().then(
    (code) => {
      process.exitCode = code
    },
    (error) => {
      console.error(error instanceof Error ? error.message : String(error))
      process.exitCode = 1
    },
  )
}

module.exports = {
  EXPECTED_REPOSITORY,
  EXPECTED_REPOSITORY_URL,
  EXPECTED_WORKFLOW,
  REGISTRY,
  TRUSTED_PUBLISHER_PACKAGES,
  TRUST_ALARM_TITLE,
  probeTrust,
  raiseTrustAlarm,
  runProbe,
  runRepair,
  validateTrustedPublisherLocalContract,
  waitForApproval,
}
