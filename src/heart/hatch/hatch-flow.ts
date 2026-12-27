import * as fs from "fs"
import * as os from "os"
import * as path from "path"
import { buildDefaultAgentTemplate, PROVIDER_CREDENTIALS, resolveVaultConfig, type AgentProvider } from "../identity"
import { slugify } from "../config"
import { emitNervesEvent } from "../../nerves/runtime"
import { storeProviderCredentials } from "../auth/auth-flow"
import { getDefaultModelForProvider } from "../provider-models"
import { renderHabitFile } from "../habits/habit-parser"
import { publishNewHabitDefinition } from "../habits/habit-lifecycle"
import { createBundleMeta } from "../../mind/bundle-manifest"
import { resolveDeskRecordPaths } from "../../mind/record-paths"
import {
  getRepoSpecialistIdentitiesDir,
  getSpecialistIdentitySourceDir,
  pickRandomSpecialistIdentity,
  syncSpecialistIdentities,
} from "./hatch-specialist"

export interface HatchCredentialsInput {
  setupToken?: string
  refreshToken?: string
  expiresAt?: number
  oauthAccessToken?: string
  apiKey?: string
  endpoint?: string
  deployment?: string
  githubToken?: string
  baseUrl?: string
  accountPool?: string
  fleetGistToken?: string
  fleetGistId?: string
  fleetMachine?: string
}

export interface HatchFlowInput {
  agentName: string
  humanName: string
  provider: AgentProvider
  credentials: HatchCredentialsInput
  migrationPath?: string
  /** When set (an unattended hatch), create the agent's vault with this unlock secret before storing credentials. */
  vaultUnlockSecret?: string
  /** `v2` makes a bundle ouro-v2 runs. Its caller hands the credentials to ouro-v2, so none are checked or stored here. */
  engine?: "v2"
}

export interface HatchFlowDeps {
  bundlesRoot?: string
  specialistIdentitySourceDir?: string
  specialistIdentityTargetDir?: string
  now?: () => Date
  random?: () => number
  /** Creates the hatchling's vault and saves its local unlock material; returns why, when the vault exists but the unlock material wasn't saved. Defaults to the real vault server. */
  createVault?: (agentName: string, unlockSecret: string) => Promise<Error | void>
}

async function createHatchlingVault(agentName: string, unlockSecret: string): Promise<Error | void> {
  const vault = resolveVaultConfig(agentName)
  const { createVaultAccount } = await import("../../repertoire/vault-setup")
  const { resolveVaultUnlockStore, storeVaultUnlockSecret } = await import("../../repertoire/vault-unlock")
  // Fail before creating the account when this machine has nowhere to keep the unlock secret.
  resolveVaultUnlockStore({ agentName, email: vault.email, serverUrl: vault.serverUrl })
  const created = await createVaultAccount(agentName, vault.serverUrl, vault.email, unlockSecret)
  if (!created.success) throw new Error(`failed to create the vault for ${agentName}: ${created.error}`)
  try {
    storeVaultUnlockSecret({ agentName, email: vault.email, serverUrl: vault.serverUrl }, unlockSecret)
  } catch (error) {
    return error as Error
  }
}

export interface HatchFlowResult {
  bundleRoot: string
  selectedIdentity: string
  /** Null when the caller stores the credentials. */
  credentialPath: string | null
  /** Why this machine can't open the vault it just made for an ouro-v2 agent. */
  vaultLocked?: string
}

function requiredCredentialKeys(provider: AgentProvider): string[] {
  return PROVIDER_CREDENTIALS[provider].required
}

function validateCredentials(provider: AgentProvider, credentials: HatchCredentialsInput): void {
  const missing = requiredCredentialKeys(provider).filter((key) => {
    const value = credentials[key as keyof HatchCredentialsInput]
    return typeof value !== "string" || value.trim().length === 0
  })
  if (missing.length > 0) {
    emitNervesEvent({
      level: "error",
      component: "daemon",
      event: "daemon.hatch_credentials_error",
      message: "hatch flow credentials validation failed",
      meta: { provider, missing },
    })
    throw new Error(`Missing required credentials for ${provider}: ${missing.join(", ")}`)
  }
}

export async function storeHatchlingProviderCredentials(
  agentName: string,
  provider: AgentProvider,
  credentials: HatchCredentialsInput,
): Promise<string> {
  return (await storeProviderCredentials(agentName, provider, credentials)).credentialPath
}

function writeReadme(dir: string, purpose: string): void {
  fs.mkdirSync(dir, { recursive: true })
  const readmePath = path.join(dir, "README.md")
  if (!fs.existsSync(readmePath)) {
    fs.writeFileSync(readmePath, `# ${path.basename(dir)}\n\n${purpose}\n`, "utf-8")
  }
}

function writeHeartbeatHabit(bundleRoot: string, now: Date): void {
  const content = renderHabitFile(
    {
      title: "Heartbeat check-in",
      cadence: "30m",
      status: "active",
      created: now.toISOString(),
    },
    "Run a lightweight heartbeat cycle. Review task board and inbox.\nCheck on pending obligations. Write important durable outputs to Arc or Desk record.",
  )
  publishNewHabitDefinition({
    agentRoot: bundleRoot,
    habitId: "heartbeat",
    bytes: content,
  })
}

function writeFriendImprint(bundleRoot: string, humanName: string, now: Date): void {
  const friendsDir = path.join(bundleRoot, "friends")
  fs.mkdirSync(friendsDir, { recursive: true })
  const nowIso = now.toISOString()
  const id = `friend-${slugify(humanName) || "friend"}`
  const localExternalId = os.userInfo().username
  const record = {
    id,
    name: humanName,
    role: "primary",
    trustLevel: "family",
    connections: [],
    externalIds: [
      {
        provider: "local",
        externalId: localExternalId,
        linkedAt: nowIso,
      },
    ],
    tenantMemberships: [],
    toolPreferences: {},
    notes: {},
    totalTokens: 0,
    createdAt: nowIso,
    updatedAt: nowIso,
    schemaVersion: 1,
  }
  fs.writeFileSync(path.join(friendsDir, `${id}.json`), `${JSON.stringify(record, null, 2)}\n`, "utf-8")
}

function writeRecordScaffold(bundleRoot: string): void {
  const recordPaths = resolveDeskRecordPaths(bundleRoot)
  fs.mkdirSync(recordPaths.diaryDailyDir, { recursive: true })
  fs.mkdirSync(recordPaths.notesRoot, { recursive: true })
  fs.writeFileSync(recordPaths.factsPath, "", "utf-8")
  fs.writeFileSync(recordPaths.entitiesPath, "{}\n", "utf-8")
  fs.mkdirSync(path.join(bundleRoot, "arc", "flight-recorder", "events"), { recursive: true })
  fs.mkdirSync(path.join(bundleRoot, "arc", "flight-recorder", "habit-receipts"), { recursive: true })
  fs.mkdirSync(path.join(bundleRoot, "arc", "flight-recorder", "context-loss-sentinel", "history"), { recursive: true })
  fs.mkdirSync(path.join(bundleRoot, "arc", "flight-recorder", "context-loss-sentinel", "receipts"), { recursive: true })
  fs.mkdirSync(path.join(bundleRoot, "arc", "claims"), { recursive: true })
}

function writeHatchlingAgentConfig(bundleRoot: string, input: HatchFlowInput): void {
  const template = buildDefaultAgentTemplate(input.agentName)
  const model = getDefaultModelForProvider(input.provider)
  template.provider = input.provider
  template.humanFacing = { provider: input.provider, model }
  template.agentFacing = { provider: input.provider, model }
  // ouro-v2 keeps credentials on this machine without a vault, so its agent has one only when it was asked for.
  if (input.engine !== "v2" || input.vaultUnlockSecret) template.vault = resolveVaultConfig(input.agentName)
  template.enabled = false
  fs.writeFileSync(path.join(bundleRoot, "agent.json"), `${JSON.stringify(template, null, 2)}\n`, "utf-8")
}

function setHatchlingEnabled(bundleRoot: string, enabled: boolean): void {
  const agentJsonPath = path.join(bundleRoot, "agent.json")
  const parsed = JSON.parse(fs.readFileSync(agentJsonPath, "utf-8")) as Record<string, unknown>
  parsed.enabled = enabled
  fs.writeFileSync(agentJsonPath, `${JSON.stringify(parsed, null, 2)}\n`, "utf-8")
}

async function makeBundleFor(engine: HatchFlowInput["engine"], bundleRoot: string): Promise<void> {
  if (engine !== "v2") return
  const { makeV2Bundle } = await import("./v2-bundle")
  makeV2Bundle(bundleRoot)
}

export async function runHatchFlow(input: HatchFlowInput, deps: HatchFlowDeps = {}): Promise<HatchFlowResult> {
  emitNervesEvent({
    component: "daemon",
    event: "daemon.hatch_flow_start",
    message: "starting hatch flow",
    meta: { agentName: input.agentName, provider: input.provider },
  })

  const onV2 = input.engine === "v2"
  if (!onV2) validateCredentials(input.provider, input.credentials)

  const bundlesRoot = deps.bundlesRoot ?? path.join(os.homedir(), "AgentBundles")
  const sourceIdentities = deps.specialistIdentitySourceDir ?? getSpecialistIdentitySourceDir()
  const targetIdentities = deps.specialistIdentityTargetDir ?? getRepoSpecialistIdentitiesDir()
  const now = deps.now ? deps.now() : new Date()
  const random = deps.random ?? Math.random

  syncSpecialistIdentities({
    sourceDir: sourceIdentities,
    targetDir: targetIdentities,
  })
  const selected = pickRandomSpecialistIdentity({
    identitiesDir: targetIdentities,
    random,
  })

  const bundleRoot = path.join(bundlesRoot, `${input.agentName}.ouro`)
  const createVault = async (): Promise<Error | void> => {
    if (input.vaultUnlockSecret) return (deps.createVault ?? createHatchlingVault)(input.agentName, input.vaultUnlockSecret)
  }
  // Before any file: a vault that can't be made leaves no half-made agent, so the same command works once it can. Once the vault
  // exists that command can't make it again, so the agent is finished with its vault still locked here.
  const vaultLocked = onV2 ? await createVault() : undefined
  fs.mkdirSync(bundleRoot, { recursive: true })

  writeReadme(bundleRoot, "Root of this agent bundle.")
  writeReadme(path.join(bundleRoot, "psyche"), "Identity and behavior files.")
  writeReadme(path.join(bundleRoot, "arc"), "Live continuity, claims, obligations, and resume state.")
  writeReadme(path.join(bundleRoot, "desk"), "Durable work and maintained record.")
  writeReadme(path.join(bundleRoot, "desk", "_record"), "Desk record: diary facts and maintained reference notes.")
  writeReadme(path.join(bundleRoot, "friends"), "Known friend records.")
  writeReadme(path.join(bundleRoot, "tasks"), "Task files.")
  writeReadme(path.join(bundleRoot, "tasks", "one-shots"), "One-shot tasks.")
  writeReadme(path.join(bundleRoot, "tasks", "ongoing"), "Ongoing tasks.")
  writeReadme(path.join(bundleRoot, "habits"), "Recurring habits and autonomous rhythms.")
  writeReadme(path.join(bundleRoot, "skills"), "Local skill files.")
  writeReadme(path.join(bundleRoot, "senses"), "Sense-specific config.")
  writeReadme(path.join(bundleRoot, "senses", "teams"), "Teams sense config.")

  writeHatchlingAgentConfig(bundleRoot, input)
  fs.writeFileSync(path.join(bundleRoot, "bundle-meta.json"), `${JSON.stringify(createBundleMeta(), null, 2)}\n`, "utf-8")
  if (!onV2) {
    const unsaved = await createVault()
    if (unsaved) throw unsaved
  }
  const credentialPath = onV2 ? null : await storeHatchlingProviderCredentials(input.agentName, input.provider, input.credentials)
  writeRecordScaffold(bundleRoot)
  writeFriendImprint(bundleRoot, input.humanName, now)
  writeHeartbeatHabit(bundleRoot, now)
  await makeBundleFor(input.engine, bundleRoot)
  setHatchlingEnabled(bundleRoot, true)

  emitNervesEvent({
    component: "daemon",
    event: "daemon.hatch_flow_end",
    message: "completed hatch flow",
    meta: { bundleRoot, identity: selected.fileName },
  })

  return {
    bundleRoot,
    selectedIdentity: selected.fileName,
    credentialPath,
    ...(vaultLocked ? { vaultLocked: vaultLocked.message } : {}),
  }
}
