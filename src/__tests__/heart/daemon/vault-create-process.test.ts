import { spawn } from "node:child_process"
import * as fs from "node:fs"
import * as http from "node:http"
import type { AddressInfo } from "node:net"
import * as os from "node:os"
import * as path from "node:path"
import { afterEach, describe, expect, it } from "vitest"

const SECRET = "Synthetic-vault-secret1!"
const CHAIN_MARKER = "VAULT_CREATE_CHAIN_CONTINUED"
const roots: string[] = []
const servers: http.Server[] = []

afterEach(async () => {
  for (const server of servers.splice(0)) {
    server.closeAllConnections()
    await new Promise<void>((resolve, reject) => server.close(error => error ? reject(error) : resolve()))
  }
  for (const root of roots.splice(0)) fs.rmSync(root, { recursive: true, force: true })
})

async function standIn(refusal?: "verify" | "finish") {
  const requests: string[] = []
  const server = http.createServer((request, response) => {
    requests.push(request.url!)
    request.resume()
    response.setHeader("Content-Type", "application/json")
    if (request.url === "/identity/accounts/register/send-verification-email") {
      response.writeHead(refusal === "verify" ? 403 : 200)
      response.end(JSON.stringify(refusal === "verify" ? { message: "Registration not allowed" } : "synthetic-token"))
    } else if (request.url === "/identity/accounts/register/finish") {
      response.writeHead(refusal === "finish" ? 400 : 200)
      response.end(JSON.stringify(refusal === "finish" ? { message: "Synthetic registration refused" } : {}))
    } else {
      response.writeHead(500).end(JSON.stringify({ message: "Unexpected test request" }))
    }
  })
  await new Promise<void>((resolve) => server.listen(0, "127.0.0.1", resolve))
  const url = `http://127.0.0.1:${(server.address() as AddressInfo).port}`
  return { server, url, requests }
}

async function createThroughShell(serverUrl: string) {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), "vault-create-process-"))
  roots.push(root)
  const agentRoot = path.join(root, "AgentBundles", "synthetic.ouro")
  fs.mkdirSync(agentRoot, { recursive: true })
  const configPath = path.join(agentRoot, "agent.json")
  const originalConfig = JSON.stringify({
    version: 2,
    enabled: true,
    humanFacing: { provider: "anthropic", model: "claude-opus-4-6" },
    agentFacing: { provider: "anthropic", model: "claude-opus-4-6" },
    phrases: { thinking: ["working"], tool: ["running tool"], followup: ["processing"] },
  })
  fs.writeFileSync(configPath, originalConfig)
  const secretFile = path.join(root, "unlock.txt")
  fs.writeFileSync(secretFile, SECRET)
  const script = path.join(root, "entry.cjs")
  // Load source in a real Node process, as the existing cross-process tests do.
  // Only the post-registration credential probe is a stand-in; no live vault is opened.
  fs.writeFileSync(script, `
    const fs = require("node:fs"), ts = require(${JSON.stringify(require.resolve("typescript"))})
    require.extensions[".ts"] = (module, file) => module._compile(ts.transpileModule(fs.readFileSync(file, "utf8"), {
      compilerOptions: { module: ts.ModuleKind.CommonJS, target: ts.ScriptTarget.ES2022, esModuleInterop: true }
    }).outputText, file)
    const credentialAccess = ${JSON.stringify(path.resolve("src/repertoire/credential-access.ts"))}
    require.cache[credentialAccess] = { exports: {
      resetCredentialStore() {},
      getCredentialStore() { return { async get() { fs.writeFileSync(${JSON.stringify(path.join(root, "probe-called"))}, "yes"); return null } } }
    } }
    require(${JSON.stringify(path.resolve("src/heart/daemon/ouro-cli-main.ts"))}).runOuroEntry(process.argv.slice(2))
  `)
  const args = [process.execPath, script, "vault", "create", "--agent", "synthetic", "--email", "synthetic@example.test",
    "--server", serverUrl, "--store", "plaintext-file", "--secret-file", secretFile]
  const command = `${args.map(arg => `"${arg}"`).join(" ")} && echo ${CHAIN_MARKER}`
  const env = { ...process.env, HOME: root, USERPROFILE: root, LOCALAPPDATA: path.join(root, "local"),
    TMPDIR: root, TMP: root, TEMP: root }
  delete env.WEBSITE_SITE_NAME
  const result = await new Promise<{ code: number | null; stdout: string; stderr: string }>((resolve, reject) => {
    const child = spawn(command, { shell: true, env, stdio: ["ignore", "pipe", "pipe"] })
    let stdout = ""
    let stderr = ""
    child.stdout.on("data", chunk => { stdout += chunk })
    child.stderr.on("data", chunk => { stderr += chunk })
    child.on("error", reject)
    child.on("close", code => resolve({ code, stdout, stderr }))
  })
  return { ...result, root, configPath, originalConfig }
}

describe("vault create shell result", () => {
  it.each(["connection", "verify", "finish"] as const)("fails truthfully on %s refusal without saving a vault", async (refusal) => {
    const fixture = await standIn(refusal === "connection" ? undefined : refusal)
    if (refusal === "connection") {
      await new Promise<void>((resolve, reject) => fixture.server.close(error => error ? reject(error) : resolve()))
    } else {
      servers.push(fixture.server)
    }
    const result = await createThroughShell(fixture.url)
    expect(result.code, result.stderr + result.stdout).toBe(1)
    expect(result.stdout, result.stderr).toContain("✗ creating vault account")
    expect(result.stdout).not.toContain("✓ creating vault account")
    expect(result.stdout).not.toContain(CHAIN_MARKER)
    expect(result.stderr).toContain("vault create failed for synthetic:")
    expect(result.stderr).toContain("ouro vault unlock --agent synthetic")
    expect(result.stderr).toContain(fixture.url)
    if (refusal === "connection") expect(result.stderr).toContain("Check network, DNS/TLS, and --server")
    if (refusal === "verify") expect(result.stderr).toContain("ask its admin to invite it")
    if (refusal === "finish") expect(result.stderr).toContain("Check --server")
    expect(result.stdout + result.stderr).not.toContain(SECRET)
    expect(result.stdout).not.toContain("vault created for synthetic")
    expect(fs.readFileSync(result.configPath, "utf8")).toBe(result.originalConfig)
    expect(fs.existsSync(path.join(result.root, ".ouro-cli", "vault-unlock"))).toBe(false)
    expect(fs.existsSync(path.join(result.root, "probe-called"))).toBe(false)
  }, 60_000)

  it("keeps successful registration, saving and shell success chaining", async () => {
    const fixture = await standIn()
    servers.push(fixture.server)
    const result = await createThroughShell(fixture.url)
    expect(result.code, result.stderr + result.stdout).toBe(0)
    expect(result.stdout).toContain("✓ creating vault account")
    expect(result.stdout).toContain("✓ saving local unlock")
    expect(result.stdout).toContain("✓ checking vault access")
    expect(result.stdout).toContain("vault created for synthetic")
    expect(result.stdout).toContain(CHAIN_MARKER)
    expect(result.stderr).toBe("")
    expect(result.stdout).not.toContain(SECRET)
    expect(JSON.parse(fs.readFileSync(result.configPath, "utf8")).vault).toEqual({ email: "synthetic@example.test", serverUrl: fixture.url })
    expect(fs.readdirSync(path.join(result.root, ".ouro-cli", "vault-unlock"))).not.toHaveLength(0)
    expect(fs.readFileSync(path.join(result.root, "probe-called"), "utf8")).toBe("yes")
    expect(fixture.requests).toEqual(["/identity/accounts/register/send-verification-email", "/identity/accounts/register/finish"])
  }, 60_000)
})
