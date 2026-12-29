import * as crypto from "node:crypto"
import * as fs from "node:fs"
import * as os from "node:os"
import * as path from "node:path"
import { emitNervesEvent } from "../nerves/runtime"
import { getVaultServerUrlCandidates, normalizeVaultServerUrl } from "../heart/identity"
import {
  canSealHere, localSecretFile, localSecretPlatform, openLocalSecretStore, secretServiceAnswers, secretToolAvailable,
  type LocalSecretDeps, type LocalSecretSlot, type LocalSecretStoreKind,
} from "./local-secret-store"

export type VaultUnlockStoreKind = "auto" | LocalSecretStoreKind

export interface VaultUnlockConfig {
  agentName?: string
  email: string
  serverUrl: string
}

export interface VaultUnlockDeps extends LocalSecretDeps {
  store?: VaultUnlockStoreKind
  env?: NodeJS.ProcessEnv
}

/** Machine-level unlock store choice used when no explicit `--store` is given. */
export const VAULT_UNLOCK_STORE_ENV = "OURO_VAULT_UNLOCK_STORE"

export interface VaultUnlockStoreSelection {
  kind: LocalSecretStoreKind
  secure: boolean
  location: string
}

export interface VaultUnlockReadResult {
  secret: string
  store: VaultUnlockStoreSelection
  source?: VaultUnlockConfig
}

export interface ConfirmVaultUnlockSecretPrompt {
  promptSecret: (question: string) => Promise<string>
  question: string
  confirmQuestion: string
  emptyError: string
}

export interface VaultUnlockStatus {
  configured: boolean
  stored: boolean
  store?: VaultUnlockStoreSelection
  error?: string
  fix: string
}

const VAULT_UNLOCK_SERVICE = "ouro.vault"
const VAULT_LOGIN_SERVICE = "ouro.vault.login"
const CREDENTIAL_VAULT_NOT_CONFIGURED_PREFIX = "credential vault is not configured in "
const SUPPORTED_STORES: VaultUnlockStoreKind[] = ["auto", "macos-keychain", "windows-dpapi", "linux-secret-service", "plaintext-file", "sealed-file"]
const STORE_NAMES = SUPPORTED_STORES.join("|")

function vaultKey(config: VaultUnlockConfig): string {
  return `${config.serverUrl}:${config.email}`
}

/** What to ask a person for, by whose it is, so nobody reaches for another password: "Slugger's Ouro vault unlock secret (slugger@ouro.bot)". */
export function vaultUnlockSecretName({ agentName, email }: Pick<VaultUnlockConfig, "agentName" | "email">): string {
  const owner = agentName ? `${agentName.charAt(0).toUpperCase()}${agentName.slice(1)}'s ` : ""
  return `${owner}Ouro vault unlock secret (${email})`
}

function vaultLabel(config: VaultUnlockConfig): string {
  return `${config.email} at ${config.serverUrl}`
}

function canonicalizeVaultUnlockConfig(config: VaultUnlockConfig): VaultUnlockConfig {
  return {
    ...config,
    serverUrl: normalizeVaultServerUrl(config.serverUrl),
  }
}

function vaultConfigCandidates(config: VaultUnlockConfig): VaultUnlockConfig[] {
  const canonical = canonicalizeVaultUnlockConfig(config)
  return getVaultServerUrlCandidates(config.serverUrl).map((serverUrl) => ({
    ...canonical,
    serverUrl,
  }))
}

function exactVaultConfig(config: VaultUnlockConfig): VaultUnlockConfig {
  return {
    ...config,
    serverUrl: config.serverUrl.trim().replace(/\/+$/, ""),
  }
}

function unlockSlot(config: VaultUnlockConfig): LocalSecretSlot {
  return {
    service: VAULT_UNLOCK_SERVICE,
    account: vaultKey(config),
    id: vaultKey(config),
    noun: "vault unlock secret",
    label: `Ouro credential vault ${vaultLabel(config)}`,
    resealFix: "run `ouro vault unlock --store sealed-file` on this machine",
    noIdentityFix: "use plaintext-file",
  }
}

/** The slot of the login that this machine's processes share; `mode` keeps an API-key login apart from a password login. */
function loginSlot(config: VaultUnlockConfig, mode: "password" | "api-key"): LocalSecretSlot {
  const account = `${vaultKey(exactVaultConfig(config))}:${mode}`
  return {
    service: VAULT_LOGIN_SERVICE,
    account,
    id: `${VAULT_LOGIN_SERVICE}:${account}`,
    noun: "vault login",
    label: `Ouro vault login ${vaultLabel(config)}`,
    resealFix: "delete that file; the next vault read makes a new one",
    noIdentityFix: "use plaintext-file",
  }
}

/**
 * Where one process leaves its vault login for the next: the store that holds the unlock secret, which could make a new
 * login anyway. Without it, every short command logs in, and the vault server limits logins per network address.
 */
export function sharedVaultLogin(config: VaultUnlockConfig, mode: "password" | "api-key", deps: VaultUnlockDeps = {}): { read(): string | null; write(login: string): void } {
  const { store } = locateVaultUnlock(canonicalizeVaultUnlockConfig(config), deps)
  const local = openLocalSecretStore(store.kind, deps)
  const slot = loginSlot(config, mode)
  return { read: () => local.read(slot), write: (login) => local.write(slot, login) }
}

function missingSecureStoreMessage(config: VaultUnlockConfig): string {
  const agentPart = config.agentName ? ` for ${config.agentName}` : ""
  return [
    `No supported secure local secret store was found on this machine${agentPart}.`,
    "",
    `Ouro knows the credential vault is ${vaultLabel(config)}, but it cannot cache the vault unlock secret here yet.`,
    "",
    "On macOS, Ouro uses Keychain automatically.",
    "On Windows, Ouro uses a CurrentUser DPAPI-encrypted local file automatically.",
    "On Linux/WSL, Ouro uses the Secret Service, or a file sealed to this machine where none answers. This machine has neither a Secret Service nor a readable /etc/machine-id: add one, or choose the explicit plaintext fallback on a trusted machine.",
    `On a headless appliance, set ${VAULT_UNLOCK_STORE_ENV}=plaintext-file for the ouro service and every ouro command (hatch, vault, up) so they all use the plaintext fallback.`,
    "",
    config.agentName
      ? `Run \`ouro vault unlock --agent ${config.agentName} --store plaintext-file\` to store the vault unlock secret in a chmod 0600 local file.`
      : "Run `ouro vault unlock --store plaintext-file` to store the vault unlock secret in a chmod 0600 local file.",
  ].join("\n")
}

export function vaultUnlockReplaceRecoverFix(agentName: string, _nextStep?: string): string {
  return `Run 'ouro vault unlock --agent ${agentName}' or 'ouro vault replace --agent ${agentName}' if the secret is lost.`
}

export function credentialVaultNotConfiguredError(agentName: string, configPath: string): string {
  return (
    `${CREDENTIAL_VAULT_NOT_CONFIGURED_PREFIX}${configPath}. ` +
    `Run 'ouro vault create --agent ${agentName}' to create this agent's vault before loading or storing credentials.`
  )
}

export function isCredentialVaultNotConfiguredError(message: string): boolean {
  return message.includes(CREDENTIAL_VAULT_NOT_CONFIGURED_PREFIX)
}

export function vaultCreateRecoverFix(agentName: string, _nextStep?: string): string {
  return `Run 'ouro vault create --agent ${agentName}' to set up this agent's vault.`
}

function vaultUnlockSecretStrengthIssues(secret: string): string[] {
  const issues: string[] = []
  if (secret.length < 8) issues.push("at least 8 characters")
  if (!/[a-z]/.test(secret)) issues.push("a lowercase letter")
  if (!/[A-Z]/.test(secret)) issues.push("an uppercase letter")
  if (!/[0-9]/.test(secret)) issues.push("a number")
  if (!/[^A-Za-z0-9]/.test(secret)) issues.push("a special character")
  return issues
}

export async function promptConfirmedVaultUnlockSecret(input: ConfirmVaultUnlockSecretPrompt): Promise<string> {
  const secret = (await input.promptSecret(input.question)).trim()
  if (!secret) {
    throw new Error(input.emptyError)
  }
  const issues = vaultUnlockSecretStrengthIssues(secret)
  if (issues.length > 0) {
    throw new Error(`vault unlock secret is too weak: add ${issues.join(", ")}. Use at least 8 characters with uppercase and lowercase letters, one number, and one special character.`)
  }
  const confirmation = (await input.promptSecret(input.confirmQuestion)).trim()
  if (secret !== confirmation) {
    throw new Error("vault unlock secrets did not match. Re-run the command and enter the same secret twice.")
  }
  return secret
}

function lostUnlockSecretGuidance(config: VaultUnlockConfig): string {
  if (!config.agentName) {
    return "If nobody saved that unlock secret, run `ouro vault replace --agent <agent>` to create a new empty vault and re-enter credentials. If you do have a local JSON credential export, run `ouro vault recover --agent <agent> --from <json>` to import it."
  }
  return [
    `If nobody saved that unlock secret, run \`ouro vault replace --agent ${config.agentName}\` to create a new empty vault and re-enter credentials.`,
    `If you do have a local JSON credential export, run \`ouro vault recover --agent ${config.agentName} --from <json>\` to import it.`,
  ].join(" ")
}

function lockedMessage(config: VaultUnlockConfig, store: VaultUnlockStoreSelection): string {
  const agentPart = config.agentName ? ` for ${config.agentName}` : ""
  const command = config.agentName
    ? `ouro vault unlock --agent ${config.agentName}${store.kind === "plaintext-file" ? " --store plaintext-file" : ""}`
    : `ouro vault unlock${store.kind === "plaintext-file" ? " --store plaintext-file" : ""}`
  return [
    `Ouro credential vault is locked on this machine${agentPart}.`,
    "",
    `Vault: ${vaultLabel(config)}`,
    `Local unlock store: ${store.kind} (${store.location})`,
    "",
    "Provider credentials are still stored in the agent vault; only this machine's saved copy of the secret that opens it is missing.",
    "",
    `Run \`${command}\` and enter ${vaultUnlockSecretName(config)}: the one chosen when this vault was created. It is not this computer's login password.`,
    lostUnlockSecretGuidance(config),
  ].join("\n")
}

function validateStoreKind(requested: VaultUnlockStoreKind): VaultUnlockStoreKind {
  if (!SUPPORTED_STORES.includes(requested)) {
    throw new Error(`unknown vault unlock store '${requested}'. Use ${STORE_NAMES}.`)
  }
  return requested
}

function requestedStoreKind(deps: VaultUnlockDeps): VaultUnlockStoreKind {
  if (deps.store !== undefined) return validateStoreKind(deps.store)
  const fromEnv = (deps.env ?? process.env)[VAULT_UNLOCK_STORE_ENV]?.trim()
  if (!fromEnv) return "auto"
  if (!SUPPORTED_STORES.includes(fromEnv as VaultUnlockStoreKind)) {
    throw new Error(`${VAULT_UNLOCK_STORE_ENV}='${fromEnv}' is not a vault unlock store. Use ${STORE_NAMES}.`)
  }
  return fromEnv as VaultUnlockStoreKind
}

export function resolveVaultUnlockStore(
  config: VaultUnlockConfig,
  deps: VaultUnlockDeps = {},
): VaultUnlockStoreSelection {
  const canonicalConfig = canonicalizeVaultUnlockConfig(config)
  const requested = requestedStoreKind(deps)
  const currentPlatform = localSecretPlatform(deps)
  const slot = unlockSlot(canonicalConfig)

  if (requested === "macos-keychain") {
    if (currentPlatform !== "darwin") {
      throw new Error(`macos-keychain unlock store is only available on macOS; this machine is ${currentPlatform}.`)
    }
    return { kind: "macos-keychain", secure: true, location: "macOS Keychain" }
  }

  if (requested === "linux-secret-service") {
    if (currentPlatform !== "linux") {
      throw new Error(`linux-secret-service unlock store is only available on Linux/WSL; this machine is ${currentPlatform}.`)
    }
    if (!secretToolAvailable(deps)) {
      throw new Error("linux-secret-service unlock store requires the `secret-tool` command from libsecret.")
    }
    return { kind: "linux-secret-service", secure: true, location: "Secret Service via secret-tool" }
  }

  if (requested === "windows-dpapi") {
    if (currentPlatform !== "win32") {
      throw new Error(`windows-dpapi unlock store is only available on Windows; this machine is ${currentPlatform}.`)
    }
    return { kind: "windows-dpapi", secure: true, location: localSecretFile("windows-dpapi", slot, deps) }
  }

  if (requested === "plaintext-file") {
    return { kind: "plaintext-file", secure: false, location: localSecretFile("plaintext-file", slot, deps) }
  }

  if (requested === "sealed-file") {
    if (currentPlatform !== "linux" && currentPlatform !== "darwin") {
      throw new Error(`sealed-file unlock store is available on Linux and macOS; this machine is ${currentPlatform}. Use windows-dpapi.`)
    }
    return { kind: "sealed-file", secure: false, location: localSecretFile("sealed-file", slot, deps) }
  }

  if (currentPlatform === "darwin") {
    return { kind: "macos-keychain", secure: true, location: "macOS Keychain" }
  }

  if (currentPlatform === "win32") {
    return { kind: "windows-dpapi", secure: true, location: localSecretFile("windows-dpapi", slot, deps) }
  }

  if (currentPlatform === "linux" && secretServiceAnswers(slot, deps)) {
    return { kind: "linux-secret-service", secure: true, location: "Secret Service via secret-tool" }
  }

  if (currentPlatform === "linux" && canSealHere(deps)) {
    return { kind: "sealed-file", secure: false, location: localSecretFile("sealed-file", slot, deps) }
  }

  throw new Error(missingSecureStoreMessage(canonicalConfig))
}

export function noteVaultUnlockSelfHeal(config: VaultUnlockConfig, storeKind: VaultUnlockStoreSelection["kind"], sourceServerUrl: string): void {
  emitNervesEvent({
    component: "repertoire",
    event: "repertoire.vault_unlock_self_healed",
    message: "rewrote local unlock material using canonical vault coordinates",
    meta: {
      store: storeKind,
      email: config.email,
      sourceServerUrl,
      targetServerUrl: config.serverUrl,
    },
  })
}

function readFromStore(config: VaultUnlockConfig, store: VaultUnlockStoreSelection, deps: VaultUnlockDeps, haveCopy = false): { secret: string; source: VaultUnlockConfig } | null {
  const local = openLocalSecretStore(store.kind, deps)
  for (const candidate of vaultConfigCandidates(config)) {
    const secret = local.read(unlockSlot(candidate), { haveCopy })
    if (secret) return { secret, source: exactVaultConfig(candidate) }
  }
  return null
}

function readFromApprovedFile(
  config: VaultUnlockConfig,
  deps: VaultUnlockDeps,
): LocatedVaultUnlock | null {
  if (requestedStoreKind(deps) !== "auto") return null
  const stores = localSecretPlatform(deps) === "darwin" || localSecretPlatform(deps) === "linux"
    ? ["sealed-file", "plaintext-file"] as const
    : ["plaintext-file"] as const
  for (const kind of stores) {
    const store = resolveVaultUnlockStore(config, { ...deps, store: kind })
    const loaded = readFromStore(config, store, deps)
    if (loaded) return { store, loaded }
  }
  return null
}

interface LocatedVaultUnlock {
  store: VaultUnlockStoreSelection
  loaded: { secret: string; source: VaultUnlockConfig } | null
}

/** Whether a sealed copy here is newer than what any other store holds: Linux keeps one only until another store takes the unlock. */
function sealedIsNewest(deps: VaultUnlockDeps): boolean {
  return localSecretPlatform(deps) === "linux"
}

/** Removes the sealed copy of an unlock that another store on Linux has just taken. */
function dropSealedCopy(config: VaultUnlockConfig, deps: VaultUnlockDeps): void {
  const sealed = openLocalSecretStore("sealed-file", deps)
  for (const candidate of vaultConfigCandidates(config)) {
    sealed.remove(unlockSlot(candidate))
    sealed.remove(loginSlot(candidate, "password"))
  }
}

/** Whether a saved file could stand in for the keychain, so that nobody need be asked to unlock it. */
function haveFileCopy(config: VaultUnlockConfig, deps: VaultUnlockDeps): boolean {
  try {
    return readFromApprovedFile(config, deps) !== null
  } catch {
    // A copy that can't be opened stands in for nothing. If the keychain fails too, reading it again says why.
    return false
  }
}

function locateVaultUnlock(config: VaultUnlockConfig, deps: VaultUnlockDeps): LocatedVaultUnlock {
  if (sealedIsNewest(deps) && requestedStoreKind(deps) === "auto") {
    const store = resolveVaultUnlockStore(config, { ...deps, store: "sealed-file" })
    const loaded = readFromStore(config, store, deps)
    if (loaded) return { store, loaded }
  }
  let primary: LocatedVaultUnlock
  try {
    const store = resolveVaultUnlockStore(config, deps)
    primary = { store, loaded: readFromStore(config, store, deps, store.kind === "macos-keychain" && haveFileCopy(config, deps)) }
  } catch (error) {
    const fallback = readFromApprovedFile(config, deps)
    if (!fallback) throw error
    return fallback
  }
  return primary.loaded ? primary : readFromApprovedFile(config, deps) ?? primary
}

export function clearVaultUnlockSecret(
  config: VaultUnlockConfig,
  deps: VaultUnlockDeps = {},
): VaultUnlockStoreSelection {
  const canonicalConfig = canonicalizeVaultUnlockConfig(config)
  const store = resolveVaultUnlockStore(canonicalConfig, deps)
  const local = openLocalSecretStore(store.kind, deps)
  const deletedAccounts = new Set<string>()
  let deleted = false
  for (const candidate of vaultConfigCandidates(config)) {
    const exactCandidate = exactVaultConfig(candidate)
    const key = vaultKey(exactCandidate)
    if (deletedAccounts.has(key)) continue
    deletedAccounts.add(key)
    deleted = local.remove(unlockSlot(exactCandidate)) || deleted
    local.remove(loginSlot(exactCandidate, "password"))
  }

  emitNervesEvent({
    component: "repertoire",
    event: "repertoire.vault_unlock_cleared",
    message: "cleared local vault unlock material",
    meta: { store: store.kind, secure: store.secure, hasAgentName: !!config.agentName, deleted },
  })
  return store
}

export function readVaultUnlockSecret(
  config: VaultUnlockConfig,
  deps: VaultUnlockDeps = {},
): VaultUnlockReadResult {
  const canonicalConfig = canonicalizeVaultUnlockConfig(config)
  const { store, loaded } = locateVaultUnlock(canonicalConfig, deps)
  if (!loaded) throw new Error(lockedMessage(canonicalConfig, store))

  emitNervesEvent({
    component: "repertoire",
    event: "repertoire.vault_unlock_loaded",
    message: "loaded vault unlock material from local store",
    meta: { store: store.kind, secure: store.secure, hasAgentName: !!config.agentName, sourceServerUrl: loaded.source.serverUrl },
  })
  return { secret: loaded.secret, store, source: loaded.source }
}

const UNLOCK_REJECTED_FILENAME = ".ouro-unlock-rejected"

export interface VaultUnlockRejection {
  reason: string
  rejectedAt: string
}

/** The agent's bw folder under ~/.ouro-cli/bitwarden; bw profiles live beneath it. */
export function bitwardenAppDataDir(
  agentName: string,
  vaultConfig: { serverUrl: string; email: string },
  homeDirValue: string = os.homedir(),
): string {
  const digest = crypto
    .createHash("sha256")
    .update(`${agentName}:${vaultConfig.serverUrl}:${vaultConfig.email}`)
    .digest("hex")
    .slice(0, 24)
  return path.join(homeDirValue, ".ouro-cli", "bitwarden", digest)
}

/**
 * The vault server rejected the saved unlock secret. Every process honors the
 * record so none retries the same secret against the server; saving a secret
 * or any successful login clears it.
 */
export function readVaultUnlockRejection(agentDataDir: string): VaultUnlockRejection | null {
  try {
    const parsed = JSON.parse(fs.readFileSync(path.join(agentDataDir, UNLOCK_REJECTED_FILENAME), "utf8")) as Partial<VaultUnlockRejection>
    return {
      reason: typeof parsed.reason === "string" ? parsed.reason : "rejected",
      rejectedAt: typeof parsed.rejectedAt === "string" ? parsed.rejectedAt : "",
    }
  } catch {
    return null
  }
}

export function recordVaultUnlockRejection(agentDataDir: string, reason: string, now: Date = new Date()): void {
  fs.mkdirSync(agentDataDir, { recursive: true, mode: 0o700 })
  const record: VaultUnlockRejection = { reason, rejectedAt: now.toISOString() }
  fs.writeFileSync(path.join(agentDataDir, UNLOCK_REJECTED_FILENAME), `${JSON.stringify(record)}\n`, { mode: 0o600 })
  emitNervesEvent({
    level: "warn",
    component: "repertoire",
    event: "repertoire.vault_unlock_rejection_recorded",
    message: "recorded that the vault rejected the saved unlock secret",
    meta: { agentDataDir },
  })
}

export function clearVaultUnlockRejection(agentDataDir: string): void {
  const rejectionPath = path.join(agentDataDir, UNLOCK_REJECTED_FILENAME)
  if (!fs.existsSync(rejectionPath)) return
  fs.rmSync(rejectionPath, { force: true })
  emitNervesEvent({
    component: "repertoire",
    event: "repertoire.vault_unlock_rejection_cleared",
    message: "cleared the recorded vault unlock rejection",
    meta: { agentDataDir },
  })
}

export function storeVaultUnlockSecret(
  config: VaultUnlockConfig,
  secret: string,
  deps: VaultUnlockDeps = {},
): VaultUnlockStoreSelection {
  const canonicalConfig = canonicalizeVaultUnlockConfig(config)
  const trimmed = secret.trim()
  if (!trimmed) {
    throw new Error("vault unlock secret is required")
  }

  const store = resolveVaultUnlockStore(canonicalConfig, deps)
  openLocalSecretStore(store.kind, deps).write(unlockSlot(canonicalConfig), trimmed)
  if (sealedIsNewest(deps) && store.kind !== "sealed-file") dropSealedCopy(canonicalConfig, deps)
  if (canonicalConfig.agentName) {
    clearVaultUnlockRejection(bitwardenAppDataDir(canonicalConfig.agentName, canonicalConfig, deps.homeDir))
  }

  emitNervesEvent({
    component: "repertoire",
    event: "repertoire.vault_unlock_stored",
    message: "stored vault unlock material in local store",
    meta: { store: store.kind, secure: store.secure, hasAgentName: !!config.agentName },
  })
  return store
}

export function getVaultUnlockStatus(
  config: VaultUnlockConfig,
  deps: VaultUnlockDeps = {},
): VaultUnlockStatus {
  try {
    const canonicalConfig = canonicalizeVaultUnlockConfig(config)
    const { store, loaded } = locateVaultUnlock(canonicalConfig, deps)
    const stored = !!loaded
    return {
      configured: true,
      stored,
      store,
      fix: stored
        ? "Vault unlock secret is available on this machine."
        : lockedMessage(canonicalConfig, store),
    }
  } catch (error) {
    return {
      configured: false,
      stored: false,
      error: error instanceof Error ? error.message : String(error),
      fix: error instanceof Error ? error.message : String(error),
    }
  }
}
