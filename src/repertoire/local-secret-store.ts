import { spawnSync as defaultSpawnSync } from "node:child_process"
import * as crypto from "node:crypto"
import * as fs from "node:fs"
import * as os from "node:os"
import * as path from "node:path"
import { emitNervesEvent } from "../nerves/runtime"

/**
 * Where this machine keeps the few secrets Ouro holds outside the vault: the vault unlock secret and A2A client keys.
 * One adapter per store, each addressed by a slot, so every secret gets the same rules: it never goes on a command line,
 * and "there is none" is only ever the store's own answer. A failed read throws, because a caller that took a failure for
 * "none" would replace a secret that is still there.
 */
export type LocalSecretStoreKind = "macos-keychain" | "windows-dpapi" | "linux-secret-service" | "plaintext-file" | "sealed-file"

/** Hardware or OS identifiers a sealed-file key can come from, most stable first. */
export type MachineIdentitySource = "device-tree-serial" | "dmi-product-uuid" | "machine-id" | "dbus-machine-id" | "io-platform-uuid"

export interface LocalSecretDeps {
  platform?: NodeJS.Platform
  spawnSync?: typeof defaultSpawnSync
  homeDir?: string
  /** Reads one machine identity source for the sealed-file store; injected in tests. */
  readMachineIdentity?: (source: MachineIdentitySource) => string | null
}

export interface LocalSecretSlot {
  service: string
  account: string
  /** Names the slot in the file-backed stores; unique across services. */
  id: string
  /** What the secret is, for messages: "vault unlock secret". */
  noun: string
  /** What a keychain app shows for the item. */
  label: string
  /** What to do when a sealed file can't be opened here. */
  resealFix: string
  /** What to do when this machine has no identity to seal to. */
  noIdentityFix: string
}

export interface LocalSecretStore {
  /** `haveCopy` says the caller has the secret elsewhere, so a macOS Keychain that is locked, or can't say, is an error and nobody is asked to unlock it. */
  read(slot: LocalSecretSlot, options?: { haveCopy?: boolean }): string | null
  /** With `replace: false`, a macOS Keychain item that already exists is an error instead of being overwritten. */
  write(slot: LocalSecretSlot, secret: string, options?: { replace?: boolean; haveCopy?: boolean }): void
  /** Whether there was one to remove. */
  remove(slot: LocalSecretSlot): boolean
}

const FILE_STORES = {
  "windows-dpapi": { dir: path.join("vault-unlock-dpapi", "vault-unlock"), extension: "dpapi" },
  "plaintext-file": { dir: "vault-unlock", extension: "secret" },
  "sealed-file": { dir: "vault-unlock-sealed", extension: "sealed" },
}

export function localSecretPlatform(deps: LocalSecretDeps): NodeJS.Platform {
  return deps.platform ?? process.platform
}

function run(deps: LocalSecretDeps, command: string, args: string[], input?: string, timeout?: number, maxBuffer?: number) {
  const result = (deps.spawnSync ?? defaultSpawnSync)(command, args, { encoding: "utf8", ...(input === undefined ? {} : { input }), ...(timeout === undefined ? {} : { timeout, killSignal: "SIGKILL" }), ...(maxBuffer === undefined ? {} : { maxBuffer }) })
  const stderr = typeof result.stderr === "string" ? result.stderr.trim() : ""
  return {
    status: result.status,
    stdout: typeof result.stdout === "string" ? result.stdout.trim() : "",
    detail: stderr || (result.error instanceof Error ? result.error.message : ""),
    timedOut: (result.error as NodeJS.ErrnoException | undefined)?.code === "ETIMEDOUT",
  }
}

export function secretToolAvailable(deps: LocalSecretDeps): boolean {
  const result = (deps.spawnSync ?? defaultSpawnSync)("secret-tool", ["--version"], { encoding: "utf8" })
  return (result.error as NodeJS.ErrnoException | undefined)?.code !== "ENOENT"
}

/** The file a file-backed store keeps this slot in. */
export function localSecretFile(kind: keyof typeof FILE_STORES, slot: LocalSecretSlot, deps: LocalSecretDeps): string {
  const { dir, extension } = FILE_STORES[kind]
  const file = `${crypto.createHash("sha256").update(slot.id).digest("hex").slice(0, 24)}.${extension}`
  if (kind === "windows-dpapi" && process.env.LOCALAPPDATA && localSecretPlatform(deps) === "win32") {
    return path.join(process.env.LOCALAPPDATA, "Ouro", "vault-unlock", file)
  }
  return path.join(deps.homeDir ?? os.homedir(), ".ouro-cli", dir, file)
}

/** `unapproved` says the item's keychain is open, so what is missing is somebody's approval of this item. */
type Ran = ReturnType<typeof run> & { unapproved?: boolean }

const LOCKED = "the keychain is locked"
const LOCK_STATUS_UNKNOWN = "the keychain's lock status could not be checked"
const CANCELED = "somebody pressed Cancel or Deny when macOS asked about the keychain"
const NOT_AUTHORIZED = "macOS refused access to the keychain"
const NOT_APPROVED = "nobody has approved this item since macOS last asked"

/** Always Allow is what a later read can see and use: after Allow, Deny or no answer the item asks again (measured in run 52790633177). */
function approvalFix(slot: LocalSecretSlot): string {
  const quoted = (value: string) => `'${value.replace(/'/g, "'\\''")}'`
  return `Blocked by macOS: the keychain is open, but somebody has to approve this item, and Ouro won't put the same dialog up again. Fix: on this Mac, run \`security find-generic-password -s ${quoted(slot.service)} -a ${quoted(slot.account)} -w >/dev/null\` in a terminal, type the keychain's password and choose Always Allow, then try again. If an older dialog is still up, close it with Deny: it no longer counts.`
}

/** What stands between a command and the keychain, in Ouro AX's `Blocked by <by>: <why>. Fix: <fix>.` words. */
const KEYCHAIN_REFUSALS = [
  { says: /operation not permitted|unable to obtain authorization|SecKeychainSearchCreateFromAttributes: One or more parameters/i, because: "Blocked by the sandbox this command runs in: it closes the keychain. Fix: run it in a terminal, or from the owner's own chat with the agent." },
  { says: new RegExp(`^${LOCKED}`), because: "Blocked by macOS: it needs its password first. Fix: unlock it in Keychain Access, then try again." },
  { says: /^the keychain's lock status could not be checked/, because: "Blocked by macOS: reading it could leave a password dialog behind. Fix: unlock the login keychain in Keychain Access, then try again." },
  { says: new RegExp(`^${CANCELED}$`), because: "Blocked by the person at this Mac. Fix: if the login keychain is locked, unlock it in Keychain Access, then try again and choose Allow if macOS asks." },
  { says: new RegExp(`^${NOT_AUTHORIZED}`), because: "Blocked by macOS: the password was wrong, or this item doesn't allow it. Fix: if the login keychain is locked, unlock it in Keychain Access. If it is open, allow `security` under the item's Access Control there. Then try again." },
  { says: /user interaction is not allowed/i, because: "Blocked by macOS: the login keychain is locked, or this process is outside the person's login session (as over ssh). Fix: run it in a terminal on this Mac while its owner is logged in." },
]

/** A keychain reached through its command-line tool. `missing` is that tool's way of saying there is no such item. */
function keychainStore(name: string, missing: (ran: Ran) => boolean, commands: {
  read(slot: LocalSecretSlot, haveCopy: boolean): Ran
  write(slot: LocalSecretSlot, secret: string, replace: boolean, haveCopy: boolean): Ran
  remove(slot: LocalSecretSlot): Ran
}): LocalSecretStore {
  const refusalOf = (ran: Ran) => KEYCHAIN_REFUSALS.find(({ says }) => says.test(ran.detail))
  // A sandboxed read says "could not be found" too, after its refusal, so the refusal is looked for first.
  const absent = (ran: Ran) => !ran.timedOut && !refusalOf(ran) && missing(ran)
  const failed = (doing: string, slot: LocalSecretSlot, ran: Ran) => {
    if (ran.unapproved) return Object.assign(new Error(`failed to ${doing} ${name}: ${ran.timedOut ? "the keychain did not respond" : ran.detail.replace(/\.$/, "")}. ${approvalFix(slot)}`), { code: "keychain-refused" })
    if (ran.timedOut) return Object.assign(new Error(`failed to ${doing} ${name}: the keychain did not respond; it may be locked or waiting for approval. Fix: unlock the login keychain and try again. If macOS still shows its password dialog, the password typed there unlocks it too, and Cancel closes it.`), { code: "keychain-refused" })
    const refusal = refusalOf(ran)
    const said = `failed to ${doing} ${name}: ${ran.detail || (ran.status === null ? "the tool was stopped" : `exit ${ran.status}`)}`
    return refusal ? Object.assign(new Error(`${said.replace(/\.$/, "")}. ${refusal.because}`), { code: "keychain-refused" }) : new Error(said)
  }
  return {
    read(slot, { haveCopy = false } = {}) {
      const ran = commands.read(slot, haveCopy)
      if (ran.status === 0) return ran.stdout || null
      if (absent(ran)) return null
      throw failed(`read ${slot.noun} from`, slot, ran)
    },
    write(slot, secret, { replace = true, haveCopy = false } = {}) {
      const ran = commands.write(slot, secret, replace, haveCopy)
      if (ran.status !== 0) throw failed(`store ${slot.noun} in`, slot, ran)
    },
    remove(slot) {
      const ran = commands.remove(slot)
      if (ran.status === 0) return true
      if (absent(ran)) return false
      throw failed(`clear ${slot.noun} from`, slot, ran)
    },
  }
}

/** One argument for `security -i`, which reads its commands a line at a time. */
function quoteSecurityArg(value: string): string {
  if (/[\0\r\n]/.test(value)) throw new Error("a secret or name with a line break can't be kept in macOS Keychain")
  return `"${value.replace(/["\\]/g, "\\$&")}"`
}

const SECURITY_ITEM_NOT_FOUND = 44
// How long the keychain gets to answer, with macOS's password dialog up: v2's SAVE_WAIT (macos_keychain.rs, Ari's agents, 2026-12-23). Under the identity file lock's 45 s, so a second command outlasts it.
const KEYCHAIN_WAIT_MS = 30_000
// How long it gets with another copy, and for a question that opens no dialog: #4759's author, 2026-12-29; a guess, since an unlocked keychain answers in well under a second.
const KEYCHAIN_SHORT_WAIT_MS = 5_000
// Room for a whole keychain's access lists, about 1 KB an item: #5274's author, 2026-12-30; Node's own 1 MB would cut a large one short.
const KEYCHAIN_DUMP_BYTES = 64 * 1024 * 1024
/**
 * The items nobody opened when macOS asked, with the access list each had if its keychain was open. The daemon retries a
 * vault it can't open, and each request blocks it and can leave another dialog, so an item in here is asked for again only
 * once something has changed: its keychain has opened, or its access list differs. An item that answers leaves the list.
 */
const refusals = new Map<string, { access: string | null } | null>()
// What `security` exits with after Cancel or Deny, and when authorization fails (errSecAuthFailed), as after a wrong password.
const SECURITY_CANCELED = 128
const SECURITY_AUTH_FAILED = 51

// Asking this opens no dialog, and neither the `security` tool nor Node can ask it: every `security` command that says so asks for the password.
const KEYCHAIN_STATUS_SCRIPT = `ObjC.import("Security")
function run(argv) {
  const keychain = Ref(), status = Ref()
  const found = argv.length ? $.SecKeychainOpen(argv[0], keychain) : $.SecKeychainCopyDefault(keychain)
  return found === 0 && $.SecKeychainGetStatus(keychain[0], status) === 0 ? (status[0] & 1 ? "open" : "locked") : "unknown"
}`

/** Only a confirmed open keychain can be read without risking an unlock dialog. Without a file, the default one is asked. */
function keychainClosed(deps: LocalSecretDeps, file: string | null): Ran | null {
  const asked = run(deps, "osascript", ["-l", "JavaScript", "-e", KEYCHAIN_STATUS_SCRIPT, ...(file ? [file] : [])], undefined, KEYCHAIN_SHORT_WAIT_MS)
  if (asked.timedOut) return asked
  if (asked.status === 0 && asked.stdout === "open") return null
  const detail = asked.status === 0 && asked.stdout === "locked"
    ? `${LOCKED}${file ? ` (${file})` : ""}`
    : `${LOCK_STATUS_UNKNOWN}${asked.detail ? `: ${asked.detail}` : ""}`
  return { status: null, stdout: "", detail, timedOut: false }
}

const keychainItem = (slot: LocalSecretSlot) => ["-s", slot.service, "-a", slot.account]

/** Which keychain file holds the item, and how `security` describes it. Without `-w` this opens no dialog, even on a locked keychain. */
function locate(deps: LocalSecretDeps, slot: LocalSecretSlot): { file: string | null; described: string } {
  const found = run(deps, "security", ["find-generic-password", ...keychainItem(slot)], undefined, KEYCHAIN_SHORT_WAIT_MS)
  return { file: (found.status === 0 && /^keychain: "(.+)"$/m.exec(found.stdout)?.[1]) || null, described: found.stdout }
}

/** A fingerprint of who may read the item. Only for an open keychain: on a locked one this opens the password dialog. */
function accessList(deps: LocalSecretDeps, file: string, described: string): string | null {
  const { status, stdout } = run(deps, "security", ["dump-keychain", "-a", file], undefined, KEYCHAIN_SHORT_WAIT_MS, KEYCHAIN_DUMP_BYTES)
  const at = status === 0 ? stdout.indexOf(described) : -1
  if (at < 0) return null
  const [access] = stdout.slice(at + described.length).split(/^keychain: "/m)
  return crypto.createHash("sha256").update(access!).digest("hex")
}

/** Why asking now could only repeat a dialog, or null when it is worth asking. */
function notWorthAsking(deps: LocalSecretDeps, slot: LocalSecretSlot, key: string): Ran | null {
  const { file, described } = locate(deps, slot)
  const closed = keychainClosed(deps, file)
  if (closed) return closed
  const refused = refusals.get(key)
  if (!refused || !file) return null
  const access = accessList(deps, file, described)
  if (access !== null && refused.access !== null && access !== refused.access) return null
  // A list that couldn't be read at the time is taken from here, so that an approval after this one shows.
  if (refused.access === null) refusals.set(key, { access })
  return { status: null, stdout: "", detail: NOT_APPROVED, timedOut: false, unapproved: true }
}

function security(deps: LocalSecretDeps, slot: LocalSecretSlot, args: string[], haveCopy: boolean, input?: string): Ran {
  // The password dialog belongs to macOS. On macOS 26 it stayed up after the command that raised it had ended, however it
  // ended (measured in run 52607709302). We cannot cancel that system-owned dialog, so only a first request without a copy may raise it.
  const key = `${slot.service}\0${slot.account}`
  const blocked = haveCopy || refusals.size > 0 ? notWorthAsking(deps, slot, key) : null
  if (blocked) return blocked
  const ran = run(deps, "security", args, input, haveCopy ? KEYCHAIN_SHORT_WAIT_MS : KEYCHAIN_WAIT_MS)
  if (!ran.timedOut && ran.status !== SECURITY_CANCELED && ran.status !== SECURITY_AUTH_FAILED) {
    // Only success shows that it answers: a locked keychain still says that an item isn't there.
    if (ran.status === 0) refusals.delete(key)
    return ran
  }
  const { file, described } = locate(deps, slot)
  const unapproved = file !== null && keychainClosed(deps, file) === null
  refusals.set(key, unapproved ? { access: accessList(deps, file, described) } : null)
  if (ran.status === SECURITY_CANCELED) return { ...ran, detail: CANCELED, unapproved }
  if (ran.status === SECURITY_AUTH_FAILED) return { ...ran, detail: `${NOT_AUTHORIZED}: ${ran.detail || "exit 51"}`, unapproved }
  return { ...ran, unapproved }
}

/**
 * Whether this account has no default keychain, or names one whose file is gone. Saving then opens macOS's
 * "Keychain Not Found" dialog, whose default button resets the person's keychains. Asking opens nothing.
 */
function lacksDefaultKeychain(ran: Ran): boolean {
  if (/default keychain could not be found/i.test(ran.detail)) return true
  const file = ran.stdout.replace(/^"|"$/g, "")
  if (ran.status !== 0 || !path.isAbsolute(file)) return false
  try {
    fs.statSync(file)
    return false
  } catch (error) {
    // A sandbox may refuse the look; only a file that isn't there counts.
    return (error as NodeJS.ErrnoException).code === "ENOENT"
  }
}

function macosKeychain(deps: LocalSecretDeps): LocalSecretStore {
  return keychainStore(
    "macOS Keychain",
    (ran) => ran.status === SECURITY_ITEM_NOT_FOUND || /could not be found in the keychain/i.test(ran.detail),
    {
      read: (slot, haveCopy) => security(deps, slot, ["find-generic-password", ...keychainItem(slot), "-w"], haveCopy),
      // The secret goes in on standard input: any process can see another's command line.
      write: (slot, secret, replace, haveCopy) => {
        // Not through `security()`: a locked keychain answers this too.
        const asked = run(deps, "security", ["default-keychain"], undefined, KEYCHAIN_SHORT_WAIT_MS)
        if (asked.timedOut) return asked
        if (lacksDefaultKeychain(asked)) {
          throw new Error(`failed to store ${slot.noun} in macOS Keychain: this account has no default keychain. Fix: choose one in Keychain Access, then try again.`)
        }
        return security(deps, slot, ["-i"], haveCopy, `${["add-generic-password", ...(replace ? ["-U"] : []), ...[...keychainItem(slot), "-w", secret].map(quoteSecurityArg)].join(" ")}\n`)
      },
      remove: (slot) => security(deps, slot, ["delete-generic-password", ...keychainItem(slot)], false),
    },
  )
}

function linuxSecretService(deps: LocalSecretDeps): LocalSecretStore {
  const item = (slot: LocalSecretSlot) => ["service", slot.service, "account", slot.account]
  return keychainStore(
    "Linux Secret Service",
    // secret-tool exits 1 and prints nothing when no item matches; a real failure says why.
    (ran) => (ran.status === 1 && !ran.detail) || /not found/i.test(ran.detail),
    {
      read: (slot) => run(deps, "secret-tool", ["lookup", ...item(slot)]),
      write: (slot, secret) => run(deps, "secret-tool", ["store", "--label", slot.label, ...item(slot)], secret),
      remove: (slot) => run(deps, "secret-tool", ["clear", ...item(slot)]),
    },
  )
}

const DPAPI_SCRIPT = `
$ErrorActionPreference = "Stop"
$inputJson = [Console]::In.ReadToEnd()
$payload = $inputJson | ConvertFrom-Json
Add-Type -AssemblyName System.Security
if ($payload.mode -eq "protect") {
  $bytes = [Text.Encoding]::UTF8.GetBytes([string]$payload.secret)
  $protected = [Security.Cryptography.ProtectedData]::Protect($bytes, $null, [Security.Cryptography.DataProtectionScope]::CurrentUser)
  [Console]::Out.Write([Convert]::ToBase64String($protected))
} elseif ($payload.mode -eq "unprotect") {
  $protected = [Convert]::FromBase64String([string]$payload.ciphertext)
  $bytes = [Security.Cryptography.ProtectedData]::Unprotect($protected, $null, [Security.Cryptography.DataProtectionScope]::CurrentUser)
  [Console]::Out.Write([Text.Encoding]::UTF8.GetString($bytes))
} else {
  throw "unknown DPAPI mode"
}
`

function dpapi(deps: LocalSecretDeps, payload: { mode: "protect"; secret: string } | { mode: "unprotect"; ciphertext: string }): string {
  const ran = run(deps, "powershell.exe", ["-NoProfile", "-NonInteractive", "-ExecutionPolicy", "Bypass", "-Command", DPAPI_SCRIPT], JSON.stringify(payload))
  if (ran.status !== 0) throw new Error(`Windows DPAPI ${payload.mode} failed${ran.detail ? `: ${ran.detail}` : ""}`)
  return ran.stdout
}

const MACHINE_IDENTITY_FILES: Record<Exclude<MachineIdentitySource, "io-platform-uuid">, string> = {
  // A device-tree serial or DMI UUID is burned into the hardware; machine-id files can be regenerated at boot on a
  // read-only root filesystem, so they come last.
  "device-tree-serial": "/proc/device-tree/serial-number",
  "dmi-product-uuid": "/sys/class/dmi/id/product_uuid",
  "machine-id": "/etc/machine-id",
  "dbus-machine-id": "/var/lib/dbus/machine-id",
}

/* v8 ignore start -- real hardware reads; tests inject readMachineIdentity @preserve */
function readMachineIdentityFromHost(source: MachineIdentitySource, deps: LocalSecretDeps): string | null {
  if (source === "io-platform-uuid") {
    return /"IOPlatformUUID"\s*=\s*"([^"]+)"/.exec(run(deps, "ioreg", ["-rd1", "-c", "IOPlatformExpertDevice"]).stdout)?.[1] ?? null
  }
  try {
    return fs.readFileSync(MACHINE_IDENTITY_FILES[source], "utf8").replace(/\0/g, "")
  } catch {
    return null
  }
}
/* v8 ignore stop */

function machineIdentity(source: MachineIdentitySource, deps: LocalSecretDeps): string | null {
  /* v8 ignore next -- tests inject readMachineIdentity; the host reader is hardware wiring @preserve */
  const value = (deps.readMachineIdentity ?? ((candidate) => readMachineIdentityFromHost(candidate, deps)))(source)
  return value?.trim() || null
}

/** The key a sealed-file secret is encrypted under: this machine's identity, this user and this slot. */
function sealedKey(slot: LocalSecretSlot, identity: string): Buffer {
  /* v8 ignore next -- process.getuid exists on every platform sealed-file runs on (Linux, macOS) @preserve */
  const uid = typeof process.getuid === "function" ? process.getuid() : 0
  return Buffer.from(crypto.hkdfSync("sha256", identity, "ouro.vault.sealed-file.v1", `${slot.id}\0${uid}`, 32))
}

interface SealedFile {
  schemaVersion: 1
  source: MachineIdentitySource
  iv: string
  tag: string
  ciphertext: string
}

function unseal(slot: LocalSecretSlot, file: string, contents: string, deps: LocalSecretDeps): string {
  let sealed: SealedFile
  try {
    sealed = JSON.parse(contents) as SealedFile
  } catch {
    throw new Error(`sealed ${slot.noun} file at ${file} is not readable JSON; ${slot.resealFix}`)
  }
  const knownSource = sealed.source === "io-platform-uuid" || Object.hasOwn(MACHINE_IDENTITY_FILES, sealed.source)
  const identity = sealed.schemaVersion === 1 && knownSource ? machineIdentity(sealed.source, deps) : null
  try {
    if (!identity) throw new Error("machine identity unavailable")
    const decipher = crypto.createDecipheriv("aes-256-gcm", sealedKey(slot, identity), Buffer.from(sealed.iv, "base64"))
    decipher.setAuthTag(Buffer.from(sealed.tag, "base64"))
    return Buffer.concat([decipher.update(Buffer.from(sealed.ciphertext, "base64")), decipher.final()]).toString("utf8")
  } catch {
    throw new Error(`sealed ${slot.noun} file at ${file} was sealed on another machine (or this machine's ${sealed.source ?? "identity"} changed); ${slot.resealFix}`)
  }
}

function seal(slot: LocalSecretSlot, secret: string, deps: LocalSecretDeps): string {
  const sources: MachineIdentitySource[] = localSecretPlatform(deps) === "darwin" ? ["io-platform-uuid"] : Object.keys(MACHINE_IDENTITY_FILES) as MachineIdentitySource[]
  const source = sources.find((candidate) => machineIdentity(candidate, deps) !== null)
  if (!source) throw new Error(`the sealed-file store needs a machine identity (${sources.join(", ")}) and none is readable here; ${slot.noIdentityFix}`)
  const iv = crypto.randomBytes(12)
  const cipher = crypto.createCipheriv("aes-256-gcm", sealedKey(slot, machineIdentity(source, deps)!), iv)
  const ciphertext = Buffer.concat([cipher.update(secret, "utf8"), cipher.final()])
  const sealed: SealedFile = { schemaVersion: 1, source, iv: iv.toString("base64"), tag: cipher.getAuthTag().toString("base64"), ciphertext: ciphertext.toString("base64") }
  return `${JSON.stringify(sealed)}\n`
}

/** A secret in a file only this user can read. `encode` and `decode` say what the file holds. */
function fileStore(kind: keyof typeof FILE_STORES, deps: LocalSecretDeps, codec: {
  encode(slot: LocalSecretSlot, secret: string): string
  decode(slot: LocalSecretSlot, file: string, contents: string): string
}): LocalSecretStore {
  const posix = localSecretPlatform(deps) !== "win32"
  return {
    read(slot) {
      const file = localSecretFile(kind, slot, deps)
      if (!fs.existsSync(file)) return null
      if (posix && (fs.statSync(file).mode & 0o077) !== 0) {
        throw new Error(`refusing to read the ${slot.noun} file at ${file} because permissions are too broad; run chmod 600 ${file}`)
      }
      const contents = fs.readFileSync(file, "utf8").trim()
      return contents ? codec.decode(slot, file, contents).trim() || null : null
    },
    write(slot, secret) {
      const file = localSecretFile(kind, slot, deps)
      const contents = codec.encode(slot, secret)
      fs.mkdirSync(path.dirname(file), { recursive: true, mode: 0o700 })
      fs.writeFileSync(file, contents, { encoding: "utf8", mode: 0o600 })
      if (posix) {
        fs.chmodSync(path.dirname(file), 0o700)
        fs.chmodSync(file, 0o600)
      }
    },
    remove(slot) {
      const file = localSecretFile(kind, slot, deps)
      const existed = fs.existsSync(file)
      fs.rmSync(file, { force: true })
      return existed
    },
  }
}

export function openLocalSecretStore(kind: LocalSecretStoreKind, deps: LocalSecretDeps = {}): LocalSecretStore {
  emitNervesEvent({ level: "debug", component: "repertoire", event: "repertoire.local_secret_store_opened", message: "opened a local secret store", meta: { store: kind } })
  switch (kind) {
    case "macos-keychain": return macosKeychain(deps)
    case "linux-secret-service": return linuxSecretService(deps)
    case "windows-dpapi": return fileStore(kind, deps, {
      encode: (_slot, secret) => `${dpapi(deps, { mode: "protect", secret })}\n`,
      decode: (_slot, _file, ciphertext) => dpapi(deps, { mode: "unprotect", ciphertext }),
    })
    case "sealed-file": return fileStore(kind, deps, {
      encode: (slot, secret) => seal(slot, secret, deps),
      decode: (slot, file, contents) => unseal(slot, file, contents, deps),
    })
    case "plaintext-file": return fileStore(kind, deps, { encode: (_slot, secret) => secret, decode: (_slot, _file, contents) => contents })
  }
}
