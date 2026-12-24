import { spawn } from "node:child_process"
import * as crypto from "node:crypto"
import * as fs from "node:fs"
import * as http from "node:http"
import type { AddressInfo } from "node:net"
import * as os from "node:os"
import * as path from "node:path"
import { afterEach, beforeEach, describe, expect, it } from "vitest"
import { NATIVE_VAULT_LOGIN_LIMIT_RETRY_MS, NativeVaultReader, encryptCipherString, nodeVaultRequest, type NativeVaultReaderOptions } from "../../repertoire/bitwarden-native"
import { deriveMasterKey, deriveMasterPasswordHash, deriveStretchedMasterKey } from "../../repertoire/vault-setup"
import { clearVaultUnlockSecret, sharedVaultLogin } from "../../repertoire/vault-unlock"

const EMAIL = "agent@example.test"
const PASSWORD = "correct horse battery staple"

/** A vault server that counts logins, on this machine's loopback address. */
class Vault {
  logins = 0
  prelogins = 0
  iterations = 1000
  password = PASSWORD
  limited = false
  url = ""
  private readonly userKey = crypto.randomBytes(64)
  private tokens = new Set<string>()
  private readonly server = http.createServer((request, response) => {
    let body = ""
    request.on("data", (chunk) => { body += chunk })
    request.on("end", () => void this.answer(request, body).then(([status, answer]) => response.writeHead(status).end(JSON.stringify(answer))))
  })

  async start(): Promise<void> {
    await new Promise<void>((resolve) => this.server.listen(0, "127.0.0.1", resolve))
    this.url = `http://127.0.0.1:${(this.server.address() as AddressInfo).port}`
  }

  stop(): Promise<unknown> {
    this.server.closeAllConnections()
    return new Promise((resolve) => this.server.close(resolve))
  }

  revokeTokens(): void {
    this.tokens = new Set()
  }

  private async answer(request: http.IncomingMessage, body: string): Promise<[number, unknown]> {
    if (request.url === "/identity/accounts/prelogin") {
      this.prelogins += 1
      return [200, { kdf: 0, kdfIterations: this.iterations }]
    }
    if (request.url === "/identity/connect/token") {
      this.logins += 1
      if (this.limited) return [429, { message: "Too many login requests" }]
      const master = await deriveMasterKey(this.password, EMAIL, this.iterations)
      const form = new URLSearchParams(body)
      if (form.get("grant_type") === "password" && form.get("password") !== await deriveMasterPasswordHash(master, this.password)) return [400, { error: "invalid_grant" }]
      const token = `h.${Buffer.from(JSON.stringify({ sub: "user-1", n: this.logins })).toString("base64url")}.s`
      this.tokens.add(token)
      const stretched = deriveStretchedMasterKey(master)
      return [200, { access_token: token, expires_in: 7200, Key: encryptCipherString(this.userKey, stretched) }]
    }
    if (!this.tokens.has(String(request.headers.authorization).replace("Bearer ", ""))) return [401, {}]
    return [200, { ciphers: [{ id: "a", type: 1, name: encryptCipherString("ops/one", this.userKey), login: {} }] }]
  }
}

describe("one vault login for a machine's processes", () => {
  let vault: Vault
  let home: string
  let now: number

  beforeEach(async () => {
    vault = new Vault()
    await vault.start()
    home = fs.mkdtempSync(path.join(os.tmpdir(), "vault-login-"))
    now = Date.now()
  })
  afterEach(async () => {
    await vault.stop()
    fs.rmSync(home, { recursive: true, force: true })
  })

  const store = () => ({ store: "plaintext-file" as const, homeDir: home })
  /** What a new process starts with: a reader that knows only the master password. */
  const reader = (password = PASSWORD, options: NativeVaultReaderOptions = {}, sharedLogin?: () => ReturnType<typeof sharedVaultLogin>) => new NativeVaultReader(vault.url, EMAIL, password, {
    request: nodeVaultRequest,
    now: () => now,
    hostname: () => "host-a",
    platform: "linux",
    sharedLogin: sharedLogin ?? ((serverUrl, email, mode) => sharedVaultLogin({ serverUrl, email }, mode, store())),
  }, options)
  const names = async (from: NativeVaultReader) => (await from.items()).map((item) => item.name)
  const savedFiles = () => fs.readdirSync(path.join(home, ".ouro-cli", "vault-unlock")).map((file) => path.join(home, ".ouro-cli", "vault-unlock", file))

  it("reads the vault from several processes with one login", async () => {
    // There is no tsx in this repo, so each child compiles the sources as it loads them.
    const script = `
      const fs = require("node:fs"), ts = require("typescript")
      require.extensions[".ts"] = (module, file) => module._compile(ts.transpileModule(fs.readFileSync(file, "utf8"), { compilerOptions: { module: ts.ModuleKind.CommonJS, target: ts.ScriptTarget.ES2022, esModuleInterop: true } }).outputText, file)
      const { NativeVaultReader } = require(process.argv[1])
      new NativeVaultReader(process.argv[2], process.argv[3], fs.readFileSync(0, "utf8")).items().then((items) => process.stdout.write(items.map((item) => item.name).join()))`
    const child = () => new Promise<string>((resolve, reject) => {
      const env = { ...process.env, HOME: home, OURO_VAULT_UNLOCK_STORE: "plaintext-file" }
      const run = spawn(process.execPath, ["-e", script, path.resolve("src/repertoire/bitwarden-native.ts"), vault.url, EMAIL], { env, stdio: ["pipe", "pipe", "inherit"] })
      let out = ""
      run.stdout.on("data", (chunk) => { out += chunk })
      run.on("error", reject)
      run.on("close", () => resolve(out))
      run.stdin.end(PASSWORD)
    })

    expect(await child()).toBe("ops/one")
    expect(await Promise.all([child(), child(), child()])).toEqual(["ops/one", "ops/one", "ops/one"])
    expect([vault.logins, vault.prelogins]).toEqual([1, 1])
  }, 60_000)

  it("keeps neither the master password nor the user key, in a file only its owner can read", async () => {
    await names(reader())
    const [file, ...others] = savedFiles()
    expect(others).toEqual([])
    expect(fs.statSync(file!).mode & 0o777).toBe(0o600)
    const saved = JSON.parse(fs.readFileSync(file!, "utf8"))
    expect(Object.keys(saved).sort()).toEqual(["accessToken", "expiresAt", "kdfIterations", "protectedKey"])
    expect(saved.protectedKey).toMatch(/^2\./)
    expect(JSON.stringify(saved)).not.toContain(PASSWORD)
  })

  it("logs in again once the shared login is about to expire", async () => {
    await names(reader())
    now += 7200_000 - 59_000
    await names(reader())
    expect(vault.logins).toBe(2)
  })

  it("logs in once in a process that starts two reads together", async () => {
    const one = reader()
    expect(await Promise.all([names(one), names(one)])).toEqual([["ops/one"], ["ops/one"]])
    expect(vault.logins).toBe(1)
  })

  it("replaces a login the server no longer accepts, for the next process too", async () => {
    await names(reader())
    vault.revokeTokens()
    vault.iterations = 2000
    expect(await names(reader())).toEqual(["ops/one"])
    expect(await names(reader())).toEqual(["ops/one"])
    expect(vault.logins).toBe(2)
  })

  it("logs in once when two reads of one process are refused together", async () => {
    const one = reader()
    await names(one)
    vault.revokeTokens()
    now += 60_000
    expect(await Promise.all([names(one), names(one)])).toEqual([["ops/one"], ["ops/one"]])
    expect(vault.logins).toBe(2)
  })

  it("still asks the server about another master password", async () => {
    await names(reader())
    await expect(names(reader("not the password"))).rejects.toThrow("(the saved vault unlock secret was rejected)")
    expect(vault.logins).toBe(2)
  })

  it("keeps an API-key login apart from a password login", async () => {
    await names(reader())
    await names(reader(PASSWORD, { apiKey: { clientId: "user.1", clientSecret: "s" }, organizations: true }))
    expect(vault.logins).toBe(2)
    expect(savedFiles()).toHaveLength(2)
  })

  it("reads anyway when the store is closed to this process or holds nonsense", async () => {
    expect(await names(reader(PASSWORD, {}, () => { throw new Error("the login keychain is locked") }))).toEqual(["ops/one"])
    expect(await names(reader(PASSWORD, {}, () => ({ read: () => "cut sho", write: () => undefined })))).toEqual(["ops/one"])
    expect(vault.logins).toBe(2)
  })

  it("waits after the server's login limit, says so, and takes another process's login meanwhile", async () => {
    vault.limited = true
    const waiting = reader()
    const until = new Date(now + NATIVE_VAULT_LOGIN_LIMIT_RETRY_MS).toISOString()
    await expect(names(waiting)).rejects.toThrow(`the vault server's login limit is used up (HTTP 429), and every machine on this network shares it. Try again after ${until}`)
    vault.limited = false
    await expect(names(waiting)).rejects.toThrow("login limit is used up")
    expect(vault.logins).toBe(1)

    await names(reader())
    expect(await names(waiting)).toEqual(["ops/one"])
    expect(vault.logins).toBe(2)
  })

  it("tries the server again once the wait is over", async () => {
    vault.limited = true
    const waiting = reader()
    await expect(names(waiting)).rejects.toThrow("login limit is used up")
    vault.limited = false
    now += NATIVE_VAULT_LOGIN_LIMIT_RETRY_MS
    expect(await names(waiting)).toEqual(["ops/one"])
  })

  it("forgets the shared login when the vault is locked on this machine", async () => {
    await names(reader())
    clearVaultUnlockSecret({ serverUrl: vault.url, email: EMAIL }, store())
    expect(savedFiles()).toEqual([])
  })
})
