// The buddy escrow for an agent's vault unlock secret: a copy off this machine, held by a buddy agent, that the owner
// can take back after a keychain loss, even with a brand-new A2A key. Another agent's files are only ever read from that
// agent's own bundle (over ssh, or on this machine), never from an agent card, an HTTP port or an A2A message: a DID
// someone hands us is never a key we seal to.
import * as childProcess from "node:child_process"
import * as fs from "node:fs"
import * as path from "node:path"
import { ed25519PubToDidKey, keyAgreementFromDidKey, parseDidKey, type Sodium } from "@ouro.bot/friends/a2a-client"
import { emitNervesEvent } from "../nerves/runtime"
import { writeJsonAtomicSync } from "../heart/atomic-file"

/** A buddy from `agent.json` `vault.escrow.holders`: it holds my copy, and I hold its copy. No `ssh` means its bundle is on this machine. */
export interface EscrowBuddy {
  agent: string
  ssh?: string
}

export const ESCROW_SCHEMA = "ouro.vault-escrow/1"
export const HELD_SCHEMA = "ouro.vault-escrow-held/1"
export const PUBLIC_IDENTITY_PATH = "a2a/public-identity.json"

/** My copy, sealed to `holder`'s key; kept in my bundle at `vault/escrow/<holder>.json`. */
export interface EscrowBlob {
  schema: typeof ESCROW_SCHEMA
  owner: string
  holder: string
  holderDid: string
  account: string
  sealedAt: string
  sealed: string
}

/** `owner`'s copy, re-sealed to `owner`'s current key; kept in the holder's bundle at `vault/escrow-held/<owner>.json`. */
export interface HeldBlob {
  schema: typeof HELD_SCHEMA
  owner: string
  holder: string
  ownerDid: string
  sourceSealedAt: string
  heldAt: string
  sealedForOwner: string
}

export function escrowPath(holder: string): string {
  return `vault/escrow/${holder}.json`
}

export function heldPath(owner: string): string {
  return `vault/escrow-held/${owner}.json`
}

const NAME = /^[A-Za-z0-9][A-Za-z0-9._-]*$/
const SSH_HOST = /^[A-Za-z0-9][A-Za-z0-9._@-]*$/

function isRecord(value: unknown): value is Record<string, unknown> {
  return !!value && typeof value === "object" && !Array.isArray(value)
}

export function escrowNotConfiguredMessage(agent: string, configPath: string): string {
  return [
    `${agent} has no escrow buddy, so its vault unlock secret has no copy off this machine. Nothing was sealed.`,
    `Add the agents that should hold the copy to ${configPath}, inside "vault":`,
    `  "escrow": { "holders": [{ "agent": "<buddy>", "ssh": "<buddy's host>" }] }`,
    `Leave out "ssh" when the buddy's bundle is on this machine. Then run \`ouro vault escrow --agent ${agent}\`.`,
  ].join("\n")
}

/** The buddies in `agent.json`'s `vault` section, or [] when none are configured. Throws on a malformed entry. */
export function readEscrowBuddies(vault: unknown, configPath: string): EscrowBuddy[] {
  const holders = isRecord(vault) && isRecord(vault.escrow) ? vault.escrow.holders : undefined
  if (holders === undefined) return []
  const fix = `Each entry in vault.escrow.holders in ${configPath} is { "agent": "<name>", "ssh": "<host>" }, and "ssh" is optional.`
  if (!Array.isArray(holders)) throw new Error(`vault.escrow.holders must be a list. ${fix}`)
  return holders.map((entry) => {
    if (!isRecord(entry) || typeof entry.agent !== "string" || !NAME.test(entry.agent)) throw new Error(`vault.escrow.holders has an entry without a plain agent name. ${fix}`)
    if (entry.ssh === undefined) return { agent: entry.agent }
    if (typeof entry.ssh !== "string" || !SSH_HOST.test(entry.ssh)) throw new Error(`vault.escrow.holders gives ${entry.agent} an ssh host that isn't a plain host name. ${fix}`)
    return { agent: entry.agent, ssh: entry.ssh }
  })
}

/** A refusal: what happened, and the exact next step. */
export class EscrowRefusal extends Error {
  constructor(message: string, readonly next: string) {
    super(message)
  }
}

/** The buddy's host didn't answer (as opposed to the file not being there, which `readFile` reports as null). */
export class BundleUnreachableError extends EscrowRefusal {
  constructor(readonly agent: string, readonly where: string, reason: string) {
    super(`couldn't reach ${agent}'s bundle (${where}: ${reason})`, where.startsWith("ssh ")
      ? `check that \`${where} true\` works from this machine`
      : `check that ${agent}'s bundle is at ${where}`)
  }
}

/** Reads a file in another agent's bundle on that agent's own host. Null when the file isn't there. */
export interface BundleReader {
  readFile(agent: string, relPath: string): string | null
}

export interface SshResult {
  status: number | null
  stdout: string
  stderr: string
  error?: Error
}

export type RunCommand = (command: string, args: string[]) => SshResult

// 10 s: Ari 12-22, the reviewed escrow design's ssh ConnectTimeout; documented, not measured
const SSH_CONNECT_TIMEOUT_SECONDS = 10
// 30 s: Ari 12-22, well above a connect plus one small cat; guess, not measured
const COMMAND_TIMEOUT_MS = 30_000

/* v8 ignore start -- the real process runner; tests inject a fake so nothing reaches a live host or keychain @preserve */
export const runCommand: RunCommand = (command, args) => {
  const result = childProcess.spawnSync(command, args, { encoding: "utf8", timeout: COMMAND_TIMEOUT_MS })
  return { status: result.status, stdout: result.stdout ?? "", stderr: result.stderr ?? "", ...(result.error ? { error: result.error } : {}) }
}
/* v8 ignore stop @preserve */

function lastLine(text: string): string {
  return text.trim().split("\n").filter(Boolean).pop() ?? "no answer"
}

export function createBundleReader(input: { buddies: EscrowBuddy[]; bundlesRoot: string; run?: RunCommand }): BundleReader {
  const run = input.run ?? runCommand
  return {
    readFile(agent, relPath) {
      if (!NAME.test(agent) || !relPath.split("/").every((part) => NAME.test(part))) throw new Error(`refusing to read ${relPath} in ${agent}'s bundle: not a plain path`)
      const host = input.buddies.find((buddy) => buddy.agent === agent)?.ssh
      if (!host) {
        const file = path.join(input.bundlesRoot, `${agent}.ouro`, relPath)
        try {
          return fs.readFileSync(file, "utf8")
        } catch (error) {
          if ((error as NodeJS.ErrnoException).code === "ENOENT") return null
          throw new BundleUnreachableError(agent, file, (error as Error).message)
        }
      }
      const result = run("ssh", [
        "-o", "BatchMode=yes", "-o", "StrictHostKeyChecking=yes", "-o", `ConnectTimeout=${SSH_CONNECT_TIMEOUT_SECONDS}`,
        host, "cat", `~/AgentBundles/${agent}.ouro/${relPath}`,
      ])
      if (result.status === 0) return result.stdout
      if (result.status === 1 && /No such file or directory/.test(result.stderr)) return null
      throw new BundleUnreachableError(agent, `ssh ${host}`, result.error?.message ?? lastLine(result.stderr))
    },
  }
}

/** The DID published in `agent`'s own bundle, and nowhere else. */
export function readBundleDid(reader: BundleReader, agent: string): string {
  const text = reader.readFile(agent, PUBLIC_IDENTITY_PATH)
  const next = `${agent}'s daemon publishes it when it starts (\`ouro up --agent ${agent}\` on ${agent}'s machine)`
  if (text === null) throw new EscrowRefusal(`${agent}'s bundle has no ${PUBLIC_IDENTITY_PATH}, so there is no key of ${agent}'s to seal to`, next)
  let did: unknown
  try {
    did = (JSON.parse(text) as { did?: unknown }).did
  } catch {
    did = undefined
  }
  if (typeof did !== "string" || !parseDidKey(did)) throw new EscrowRefusal(`${agent}'s ${PUBLIC_IDENTITY_PATH} doesn't name a did:key`, next)
  return did
}

/** One place this machine may keep an agent's A2A seed (base64url, 32 bytes). `read` may throw. */
export interface SeedSource {
  describe: string
  read(): string | null
}

/**
 * The v2 seed, through the supported door: `sense-a2a identity --agent-name <agent> --copy-key-to <file>` writes the
 * key to a new private file, which is read and deleted at once. Throws when the binary is missing or fails, so the
 * next source is tried.
 */
export function v2SeedSource(agent: string, input: { privateDir: string; run: RunCommand }): SeedSource {
  const run = input.run
  return {
    describe: `the v2 key store, through \`sense-a2a identity --agent-name ${agent} --copy-key-to\``,
    read() {
      fs.mkdirSync(input.privateDir, { recursive: true, mode: 0o700 })
      const dir = fs.mkdtempSync(path.join(input.privateDir, "escrow-key-"))
      try {
        fs.chmodSync(dir, 0o700)
        const keyFile = path.join(dir, "key.json")
        const result = run("sense-a2a", ["identity", "--agent-name", agent, "--copy-key-to", keyFile])
        if (result.error) throw new Error(`sense-a2a couldn't run (${result.error.message})`)
        if (result.status !== 0) throw new Error(`sense-a2a failed (${lastLine(result.stderr.split("\n").filter((line) => line.startsWith("sense-a2a: ")).join("\n") || result.stderr)})`)
        const seed = (JSON.parse(fs.readFileSync(keyFile, "utf8")) as { seed?: unknown }).seed
        return typeof seed === "string" ? seed : null
      } finally {
        fs.rmSync(path.join(dir, "key.json"), { force: true })
        fs.rmdirSync(dir)
      }
    },
  }
}

export interface EscrowKey {
  did: string
  x25519Pub: Uint8Array
  x25519Priv: Uint8Array
}

function keyFromSeed(sodium: Sodium, seed: string): EscrowKey {
  const bytes = Buffer.from(seed, "base64url")
  if (bytes.length !== 32) throw new Error("its key isn't a 32-byte seed")
  const pair = sodium.crypto_sign_seed_keypair(new Uint8Array(bytes))
  return {
    did: ed25519PubToDidKey(pair.publicKey),
    x25519Pub: sodium.crypto_sign_ed25519_pk_to_curve25519(pair.publicKey),
    x25519Priv: sodium.crypto_sign_ed25519_sk_to_curve25519(pair.privateKey),
  }
}

/** The key on this machine that makes `did`, the DID `agent`'s bundle publishes. Refuses, naming every place checked, when none does. */
export function resolveOwnEscrowKey(sodium: Sodium, agent: string, did: string, sources: SeedSource[]): EscrowKey {
  const checked: string[] = []
  for (const source of sources) {
    try {
      const seed = source.read()
      if (seed === null) {
        checked.push(`${source.describe}: no key`)
        continue
      }
      const key = keyFromSeed(sodium, seed)
      if (key.did === did) return key
      checked.push(`${source.describe}: a key for ${key.did}`)
    } catch (error) {
      checked.push(`${source.describe}: ${(error as Error).message}`)
    }
  }
  emitNervesEvent({ level: "warn", component: "repertoire", event: "repertoire.vault_escrow_no_key", message: "no A2A key on this machine makes the agent's published DID", meta: { agent, did, checked: checked.length } })
  throw new EscrowRefusal(
    `none of the A2A keys on this machine makes ${agent}'s published DID ${did}. Checked ${checked.join("; ")}`,
    `run this where ${agent}'s current key is, or start ${agent}'s daemon so it publishes the DID of the key it has`,
  )
}

function sealTo(sodium: Sodium, did: string, secret: string): string {
  const x25519Pub = keyAgreementFromDidKey({ sodium, ed25519Pub: parseDidKey(did)!.ed25519Pub })
  return Buffer.from(sodium.crypto_box_seal(Buffer.from(secret, "utf8"), x25519Pub)).toString("base64")
}

function openWith(sodium: Sodium, key: EscrowKey, sealed: string): string | null {
  try {
    return Buffer.from(sodium.crypto_box_seal_open(Buffer.from(sealed, "base64"), key.x25519Pub, key.x25519Priv)).toString("utf8")
  } catch {
    return null
  }
}

function parseJson(text: string | null): Record<string, unknown> | null {
  if (text === null) return null
  try {
    const parsed = JSON.parse(text) as unknown
    return isRecord(parsed) ? parsed : null
  } catch {
    return null
  }
}

function allStrings(record: Record<string, unknown>, keys: string[]): boolean {
  return keys.every((key) => typeof record[key] === "string")
}

export function parseEscrowBlob(text: string | null): EscrowBlob | null {
  const record = parseJson(text)
  return record?.schema === ESCROW_SCHEMA && allStrings(record, ["owner", "holder", "holderDid", "account", "sealedAt", "sealed"]) ? record as unknown as EscrowBlob : null
}

export function parseHeldBlob(text: string | null): HeldBlob | null {
  const record = parseJson(text)
  return record?.schema === HELD_SCHEMA && allStrings(record, ["owner", "holder", "ownerDid", "sourceSealedAt", "heldAt", "sealedForOwner"]) ? record as unknown as HeldBlob : null
}

function readLocal(file: string): string | null {
  try {
    return fs.readFileSync(file, "utf8")
  } catch {
    return null
  }
}

export interface EscrowContext {
  me: string
  /** My bundle on this machine; my own files are read and written here directly. */
  myBundleRoot: string
  buddies: EscrowBuddy[]
  reader: BundleReader
  sodium: Sodium
  /** Where my A2A seed may be, in order; asked only when a copy must be opened. */
  seedSources: () => SeedSource[]
  now?: () => Date
}

/** My vault unlock secret as this machine has it, with when its local store last changed when that is known. */
export interface OwnerSecret {
  secret: string
  account: string
  changedAt?: Date
}

export type EscrowStepStatus = "sealed" | "already-sealed" | "held" | "already-held" | "nothing-to-hold" | "current" | "behind" | "unknown" | "skipped" | "failed"

export interface EscrowStep {
  ok: boolean
  status: EscrowStepStatus
  message: string
}

export interface EscrowBuddyReport {
  buddy: string
  seal: EscrowStep
  hold: EscrowStep
  receipt: EscrowStep
}

function myDid(ctx: EscrowContext): string {
  const text = readLocal(path.join(ctx.myBundleRoot, PUBLIC_IDENTITY_PATH))
  const did = (parseJson(text) ?? {}).did
  if (typeof did === "string" && parseDidKey(did)) return did
  throw new EscrowRefusal(
    `your bundle has no published A2A DID (${PUBLIC_IDENTITY_PATH}), so no copy can be matched to your key`,
    `start your daemon (\`ouro up\`) so it publishes your DID, then run this again`,
  )
}

function nextOf(error: unknown): string {
  return error instanceof EscrowRefusal ? error.next : "fix that"
}

function failed(what: string, remains: string, next: string): EscrowStep {
  return { ok: false, status: "failed", message: `${what}. ${remains}. Next: ${next}.` }
}

function refusalStep(error: unknown, remains: string, rerun: string): EscrowStep {
  return failed((error as Error).message, remains, `${nextOf(error)}, then run \`${rerun}\``)
}

/** Owner side: seal my unlock secret to `holder`'s current key, unless the copy there already is current. */
function sealFor(ctx: EscrowContext, holder: string, owner: OwnerSecret | Error, force: boolean): { step: EscrowStep; blob?: EscrowBlob } {
  const rerun = `ouro vault escrow --agent ${ctx.me}`
  const file = path.join(ctx.myBundleRoot, escrowPath(holder))
  const existing = parseEscrowBlob(readLocal(file))
  const remains = existing
    ? `The copy sealed to ${holder} at ${existing.sealedAt} still stands`
    : "No copy of your vault unlock secret is off this machine through " + holder + " yet"
  if (owner instanceof Error) {
    return { step: failed(`couldn't read your vault unlock secret on this machine (${owner.message.split("\n")[0]})`, remains, `run \`ouro vault unlock --agent ${ctx.me}\`, then \`${rerun}\``) }
  }
  let holderDid: string
  try {
    holderDid = readBundleDid(ctx.reader, holder)
  } catch (error) {
    return { step: refusalStep(error, remains, rerun) }
  }
  const changedSinceSeal = owner.changedAt !== undefined && existing !== null && owner.changedAt.getTime() > Date.parse(existing.sealedAt)
  if (existing && !force && !changedSinceSeal && existing.owner === ctx.me && existing.holder === holder && existing.holderDid === holderDid && existing.account === owner.account) {
    return { step: { ok: true, status: "already-sealed", message: `already sealed to ${holder}'s key ${holderDid} at ${existing.sealedAt}` }, blob: existing }
  }
  const blob: EscrowBlob = {
    schema: ESCROW_SCHEMA,
    owner: ctx.me,
    holder,
    holderDid,
    account: owner.account,
    sealedAt: (ctx.now?.() ?? new Date()).toISOString(),
    sealed: sealTo(ctx.sodium, holderDid, owner.secret),
  }
  writeJsonAtomicSync(file, blob)
  emitNervesEvent({ component: "repertoire", event: "repertoire.vault_escrow_sealed", message: "sealed the vault unlock secret to a buddy's key", meta: { owner: ctx.me, holder, holderDid, rekeyed: !!existing && existing.holderDid !== holderDid } })
  const why = existing && existing.holderDid !== holderDid ? ` (${holder}'s key changed)` : ""
  return { step: { ok: true, status: "sealed", message: `sealed your vault unlock secret to ${holder}'s key ${holderDid}${why}` }, blob }
}

/** Whether `holder` already holds the copy `blob` is. Never a failure: it only says what the buddy has picked up. */
function receiptFor(ctx: EscrowContext, holder: string, blob: EscrowBlob): EscrowStep {
  let held: HeldBlob | null
  try {
    held = parseHeldBlob(ctx.reader.readFile(holder, heldPath(ctx.me)))
  } catch (error) {
    return { ok: true, status: "unknown", message: `couldn't check whether ${holder} holds it: ${(error as Error).message}` }
  }
  if (held && held.owner === ctx.me && held.holder === holder && held.sourceSealedAt === blob.sealedAt) {
    return { ok: true, status: "current", message: `${holder} holds your current copy` }
  }
  return { ok: true, status: "behind", message: `${holder} hasn't picked up your new copy yet: it picks it up next time it runs \`ouro vault escrow --agent ${holder}\`` }
}

/** Holder side: keep `owner`'s copy re-sealed to whatever key `owner`'s bundle publishes now. */
function holdFor(ctx: EscrowContext, owner: string, ownKey: () => EscrowKey): EscrowStep {
  const rerun = `ouro vault escrow --agent ${ctx.me}`
  const file = path.join(ctx.myBundleRoot, heldPath(owner))
  const existing = parseHeldBlob(readLocal(file))
  const remains = existing ? `The copy you hold for ${owner} from ${existing.heldAt} still stands` : `You hold no copy for ${owner} yet`
  let text: string | null
  try {
    text = ctx.reader.readFile(owner, escrowPath(ctx.me))
  } catch (error) {
    return refusalStep(error, remains, rerun)
  }
  if (text === null) {
    return { ok: true, status: "nothing-to-hold", message: `${owner} hasn't sealed a copy for you to hold; that starts when ${owner} lists you in vault.escrow.holders and runs \`ouro vault escrow --agent ${owner}\`` }
  }
  const blob = parseEscrowBlob(text)
  const askOwner = `ask ${owner} to run \`ouro vault escrow --agent ${owner}\``
  if (!blob || blob.owner !== owner || blob.holder !== ctx.me) return failed(`${owner}'s copy for you isn't a valid escrow file`, remains, askOwner)
  let mine: string
  let ownerDid: string
  try {
    mine = myDid(ctx)
    if (blob.holderDid !== mine) {
      return failed(`${owner}'s copy is sealed to a key I no longer have (${blob.holderDid}; mine is now ${mine})`, remains, askOwner)
    }
    ownerDid = readBundleDid(ctx.reader, owner)
  } catch (error) {
    return refusalStep(error, remains, rerun)
  }
  if (existing && existing.owner === owner && existing.holder === ctx.me && existing.ownerDid === ownerDid && existing.sourceSealedAt === blob.sealedAt) {
    return { ok: true, status: "already-held", message: `already holding ${owner}'s current copy, sealed to ${owner}'s key ${ownerDid}` }
  }
  let secret: string | null
  try {
    secret = openWith(ctx.sodium, ownKey(), blob.sealed)
  } catch (error) {
    return refusalStep(error, remains, rerun)
  }
  if (secret === null) return failed(`${owner}'s copy couldn't be opened with my key ${mine}`, remains, askOwner)
  const held: HeldBlob = {
    schema: HELD_SCHEMA,
    owner,
    holder: ctx.me,
    ownerDid,
    sourceSealedAt: blob.sealedAt,
    heldAt: (ctx.now?.() ?? new Date()).toISOString(),
    sealedForOwner: sealTo(ctx.sodium, ownerDid, secret),
  }
  writeJsonAtomicSync(file, held)
  emitNervesEvent({ component: "repertoire", event: "repertoire.vault_escrow_held", message: "re-sealed a buddy's copy to the buddy's published key", meta: { owner, holder: ctx.me, ownerDid, rekeyed: !!existing && existing.ownerDid !== ownerDid } })
  return { ok: true, status: "held", message: `holding ${owner}'s copy, sealed to ${owner}'s current key ${ownerDid}` }
}

function cachedOwnKey(ctx: EscrowContext): () => EscrowKey {
  let key: EscrowKey | undefined
  return () => key ??= resolveOwnEscrowKey(ctx.sodium, ctx.me, myDid(ctx), ctx.seedSources())
}

/** The owner side only, for every buddy: what runs after the unlock secret changes or is stored again. */
export function sealForBuddies(ctx: EscrowContext, owner: OwnerSecret | Error, options: { force?: boolean } = {}): Array<{ buddy: string; step: EscrowStep }> {
  return ctx.buddies.map((buddy) => ({ buddy: buddy.agent, step: sealFor(ctx, buddy.agent, owner, options.force ?? false).step }))
}

/** Both sides for every buddy, idempotently: seal mine to it, hold its copy for it, and say whether it holds mine. */
export function runEscrow(ctx: EscrowContext, owner: OwnerSecret | Error): EscrowBuddyReport[] {
  const ownKey = cachedOwnKey(ctx)
  const reports = ctx.buddies.map((buddy) => {
    const sealed = sealFor(ctx, buddy.agent, owner, false)
    return {
      buddy: buddy.agent,
      seal: sealed.step,
      hold: holdFor(ctx, buddy.agent, ownKey),
      receipt: sealed.blob ? receiptFor(ctx, buddy.agent, sealed.blob) : { ok: true, status: "skipped" as const, message: `not checked, since nothing is sealed to ${buddy.agent}` },
    }
  })
  emitNervesEvent({ component: "repertoire", event: "repertoire.vault_escrow_run", message: "ran the vault escrow for every buddy", meta: { agent: ctx.me, buddies: reports.length, failed: reports.filter((report) => !report.seal.ok || !report.hold.ok).length } })
  return reports
}

/**
 * Owner side of a recovery: the copy `buddy` holds for me, opened with my current key. The copy must be sealed to the
 * DID my own bundle publishes; no requester DID is taken from anywhere else.
 */
export function openHeldCopy(ctx: EscrowContext, buddy: string): string {
  const rerun = `ouro vault unlock --agent ${ctx.me} --from-escrow ${buddy}`
  const refuse = (what: string, next: string): never => {
    emitNervesEvent({ level: "warn", component: "repertoire", event: "repertoire.vault_escrow_refused", message: "refused to open a buddy's held copy", meta: { agent: ctx.me, buddy } })
    throw new Error(`can't restore ${ctx.me}'s vault unlock from ${buddy}: ${what}. Next: ${next}.`)
  }
  if (!ctx.buddies.some((entry) => entry.agent === buddy)) {
    return refuse(`${buddy} isn't in vault.escrow.holders`, `add { "agent": "${buddy}", "ssh": "<host>" } there, then run \`${rerun}\``)
  }
  let text: string | null
  let mine: string
  try {
    mine = myDid(ctx)
    text = ctx.reader.readFile(buddy, heldPath(ctx.me))
  } catch (error) {
    return refuse((error as Error).message, `${nextOf(error)}, then run \`${rerun}\``)
  }
  const held = parseHeldBlob(text)
  const buddyRuns = `${buddy} runs \`ouro vault escrow --agent ${buddy}\``
  if (!held || held.owner !== ctx.me || held.holder !== buddy) return refuse(`${buddy} holds no valid copy for you`, `have ${buddy} hold one (${buddyRuns}), then run \`${rerun}\``)
  if (held.ownerDid !== mine) {
    return refuse(`the copy ${buddy} holds is sealed to ${held.ownerDid}, not to your current key ${mine}`, `${buddy} must run \`ouro vault escrow --agent ${buddy}\` now that your DID is published, then run \`${rerun}\``)
  }
  let key: EscrowKey
  try {
    key = resolveOwnEscrowKey(ctx.sodium, ctx.me, mine, ctx.seedSources())
  } catch (error) {
    return refuse((error as Error).message, nextOf(error))
  }
  const secret = openWith(ctx.sodium, key, held.sealedForOwner)
  if (secret === null) return refuse(`the copy ${buddy} holds couldn't be opened with your key ${mine}`, `${buddyRuns} again, then run \`${rerun}\``)
  emitNervesEvent({ component: "repertoire", event: "repertoire.vault_escrow_opened", message: "opened the copy a buddy holds with the agent's current key", meta: { agent: ctx.me, buddy, did: mine } })
  return secret
}
