import { Socket } from "node:net"
import { DEFAULT_VAULT_SERVER_URL, defaultStableVaultEmail } from "../heart/identity"
import { parseProviderCredentialRecord, providerCredentialItemName, type ProviderCredentialRecord } from "../heart/provider-credentials"
import { emitNervesEvent } from "../nerves/runtime"
import { NativeVaultReader, NativeVaultUnsupportedError, type NativeVaultItem } from "./bitwarden-native"
import { bitwardenAppDataDir, readVaultUnlockRejection, recordVaultUnlockRejection } from "./vault-unlock"

const provider = "github-copilot"

export type CopilotCredential = { githubToken: string; baseUrl?: string }
class RejectedVaultUnlock extends Error {}

export function readCopilotCredential(items: readonly NativeVaultItem[]): CopilotCredential | null {
  const found = items.filter(item => item.name === providerCredentialItemName(provider))
  if (found.length === 0) return null
  const password = found[0].login?.password
  if (found.length !== 1 || !password) throw new Error("ambiguous or unreadable Copilot item")
  return copilotCredentialFromRecord(parseProviderCredentialRecord(password, provider))
}

/** The v2 Copilot credential in a vault record, or an error when the record has no usable one. */
export function copilotCredentialFromRecord(record: ProviderCredentialRecord): CopilotCredential {
  const githubToken = record.credentials.githubToken
  const baseUrl = record.config.baseUrl
  if (typeof githubToken !== "string" || !githubToken.trim()
    || (baseUrl !== undefined && (typeof baseUrl !== "string" || !baseUrl.trim()))) {
    throw new Error("Copilot item has no compatible v2 credential")
  }
  return { githubToken, baseUrl }
}

const V2_COPILOT_FIELDS = new Set(["token", "githubToken", "base_url", "baseUrl"])

/**
 * The Copilot credential in what `ouro-v2 auth` stores: a bare token, or JSON with a token and
 * an optional base URL. Throws on anything the vault's record can't keep, such as an integration id.
 */
export function copilotCredentialFromV2(raw: string): CopilotCredential {
  const text = raw.trim()
  if (!text.startsWith("{")) {
    if (!text) throw new Error("the Copilot credential is empty")
    return { githubToken: text }
  }
  let parsed: unknown
  try {
    parsed = JSON.parse(text)
  } catch {
    throw new Error("the Copilot credential is not valid JSON")
  }
  if (typeof parsed !== "object" || parsed === null || Array.isArray(parsed)) throw new Error("the Copilot credential must be a JSON object")
  const fields = parsed as Record<string, unknown>
  const extra = Object.keys(fields).filter(key => !V2_COPILOT_FIELDS.has(key))
  if (extra.length > 0) throw new Error(`the vault's Copilot record keeps only a token and a base URL, not ${extra.join(", ")}`)
  const githubToken = fields.githubToken ?? fields.token
  const baseUrl = fields.baseUrl ?? fields.base_url
  if (typeof githubToken !== "string" || !githubToken.trim()) throw new Error("the Copilot credential has no token")
  if (baseUrl !== undefined && (typeof baseUrl !== "string" || !baseUrl.trim())) throw new Error("the Copilot credential's base URL is empty")
  return baseUrl === undefined ? { githubToken } : { githubToken, baseUrl }
}

export async function runProviderVaultReader(
  args: readonly string[],
  piped: boolean,
  read: (agent: string) => Promise<CopilotCredential | null>,
  write: (value: string) => unknown,
): Promise<number> {
  const [agent] = args
  if (!piped || args.length !== 1 || !/^[a-z0-9][a-z0-9._-]*$/.test(agent) || agent.endsWith("-")) return 2
  try {
    const credential = await read(agent)
    if (!credential) return 3
    const payload = JSON.stringify(credential)
    if (Buffer.byteLength(payload) > 64 * 1024) throw new Error("Copilot item is too large")
    await write(payload)
    return 0
  } catch (error) {
    emitNervesEvent({
      level: "warn",
      component: "repertoire",
      event: "repertoire.v2_provider_vault_read_failed",
      message: "could not read a provider credential for v2",
    })
    if (error instanceof RejectedVaultUnlock) return 4
    if (error instanceof NativeVaultUnsupportedError) return 5
    return 1
  }
}

export async function readVault(
  input: AsyncIterable<unknown>,
  agentDataDir: string,
  items: (secret: string) => Promise<readonly NativeVaultItem[]>,
): Promise<CopilotCredential | null> {
  const chunks: Buffer[] = []
  let size = 0
  try {
    for await (const chunk of input) {
      if (!Buffer.isBuffer(chunk)) throw new Error("invalid vault reader input")
      chunks.push(chunk)
      size += chunk.length
      if (size > 64 * 1024) throw new Error("vault reader input is too large")
    }
    const bytes = Buffer.concat(chunks)
    try {
      const secret = bytes.toString("utf8").trim()
      if (!secret) throw new Error("vault reader requires an unlock secret")
      if (readVaultUnlockRejection(agentDataDir)) throw new RejectedVaultUnlock()
      let found: readonly NativeVaultItem[]
      try {
        found = await items(secret)
      } catch (error) {
        if (error instanceof Error && error.message.endsWith("(the saved vault unlock secret was rejected)")) {
          recordVaultUnlockRejection(agentDataDir, "the vault rejected the saved Windows unlock")
          throw new RejectedVaultUnlock()
        }
        throw error
      }
      return readCopilotCredential(found)
    } finally {
      bytes.fill(0)
    }
  } finally {
    for (const chunk of chunks) chunk.fill(0)
  }
}

/* v8 ignore start -- entrypoint wiring only; protocol exercised with synthetic pipes and vault reads @preserve */
if (require.main === module) {
  // Pipes keep secrets off the terminal and command line. The caller must already hold the unlock.
  const piped = process.stdin instanceof Socket && !process.stdin.isTTY
    && process.stdout instanceof Socket && !process.stdout.isTTY
  void runProviderVaultReader(process.argv.slice(2), piped, agent => {
    const email = defaultStableVaultEmail(agent)
    const dir = bitwardenAppDataDir(agent, { serverUrl: DEFAULT_VAULT_SERVER_URL, email })
    return readVault(process.stdin, dir, secret =>
      new NativeVaultReader(DEFAULT_VAULT_SERVER_URL, email, secret, undefined, { requireReadableItems: true }).items())
  },
    value => new Promise<void>((resolve, reject) => {
      process.stdout.write(value, error => error ? reject(error) : resolve())
    }))
    .then(status => {
      const code = [
        null, "vault-read-failed", "private-protocol-required", "provider-item-missing",
        "vault-unlock-rejected", "vault-login-unsupported",
      ][status]
      if (code) process.stderr.write(`code: ${code}\n`)
      process.exitCode = status
    })
}
/* v8 ignore stop */
