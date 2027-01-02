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

function run(deps: LocalSecretDeps, command: string, args: string[], input?: string, timeout?: number, env?: NodeJS.ProcessEnv) {
  const result = (deps.spawnSync ?? defaultSpawnSync)(command, args, { encoding: "utf8", ...(input === undefined ? {} : { input }), ...(timeout === undefined ? {} : { timeout, killSignal: "SIGKILL" }), ...(env && { env }) })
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

/** What `secret-tool` says where nothing answers as the Secret Service. A locked keyring answers, so it isn't here. */
const NO_SECRET_SERVICE = /\bD-?Bus|dbus-launch|message bus|org\.freedesktop\.secrets|activatable|could not connect/i

/** Whether `secret-tool` is here and a Secret Service answers it, asked by looking `slot` up. */
export function secretServiceAnswers(slot: LocalSecretSlot, deps: LocalSecretDeps): boolean {
  if (!secretToolAvailable(deps)) return false
  // In English, whatever language the person reads.
  const asked = run(deps, "secret-tool", ["lookup", "service", slot.service, "account", slot.account], undefined, undefined, { ...process.env, LC_ALL: "C" })
  return !NO_SECRET_SERVICE.test(asked.detail)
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

type Ran = ReturnType<typeof run>

const LOCKED = "the keychain is locked"
const LOCK_STATUS_UNKNOWN = "the keychain's lock status could not be checked"
const CANCELED = "somebody pressed Cancel or Deny when macOS asked about the keychain"
const NOT_AUTHORIZED = "macOS refused access to the keychain"

/** What stands between a command and the keychain, in Ouro AX's `Blocked by <by>: <why>. Fix: <fix>.` words. */
const KEYCHAIN_REFUSALS = [
  { says: /operation not permitted|unable to obtain authorization|SecKeychainSearchCreateFromAttributes: One or more parameters/i, because: "Blocked by the sandbox this command runs in: it closes the keychain. Fix: run it in a terminal, or from the owner's own chat with the agent." },
  { says: new RegExp(`^${LOCKED}$`), because: "Blocked by macOS: it needs its password first. Fix: unlock it in Keychain Access, then try again." },
  { says: /^the keychain's lock status could not be checked/, because: "Blocked by macOS: reading it could leave a password dialog behind. Fix: unlock the login keychain in Keychain Access, then try again." },
  { says: new RegExp(`^${CANCELED}(?::|$)`), because: "Blocked by the person at this Mac. Fix: if the login keychain is locked, unlock it in Keychain Access, then try again and choose Allow if macOS asks." },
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
  const failed = (doing: string, ran: Ran) => {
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
      throw failed(`read ${slot.noun} from`, ran)
    },
    write(slot, secret, { replace = true, haveCopy = false } = {}) {
      const ran = commands.write(slot, secret, replace, haveCopy)
      if (ran.status !== 0) throw failed(`store ${slot.noun} in`, ran)
    },
    remove(slot) {
      const ran = commands.remove(slot)
      if (ran.status === 0) return true
      if (absent(ran)) return false
      throw failed(`clear ${slot.noun} from`, ran)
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
// How long it gets with another copy, or after an unanswered request: #4759's author, 2026-12-29; a guess, since an unlocked keychain answers in well under a second.
const KEYCHAIN_SHORT_WAIT_MS = 5_000
// The daemon retries a vault it can't open, and each read blocks it, so once nobody answered, or somebody pressed Cancel, it isn't asked again until the keychain is open.
let keychainRefused = false
// What `security` exits with after Cancel or Deny, and when authorization fails (errSecAuthFailed), as after a wrong password.
const SECURITY_CANCELED = 128
const SECURITY_AUTH_FAILED = 51

// Asking this opens no dialog, and neither the `security` tool nor Node can ask it: every `security` command that says so asks for the password.
const KEYCHAIN_STATUS_SCRIPT = `ObjC.import("Security")
const keychain = Ref(), status = Ref()
const asked = $.SecKeychainCopyDefault(keychain) === 0 && $.SecKeychainGetStatus(keychain[0], status) === 0
asked ? (status[0] & 1 ? "open" : "locked") : "unknown"`

/** Only a confirmed open keychain can be read without risking an unlock dialog. */
function keychainClosed(deps: LocalSecretDeps): Ran | null {
  const asked = run(deps, "osascript", ["-l", "JavaScript", "-e", KEYCHAIN_STATUS_SCRIPT], undefined, KEYCHAIN_SHORT_WAIT_MS)
  if (asked.timedOut) return asked
  if (asked.status === 0 && asked.stdout === "open") return null
  const detail = asked.status === 0 && asked.stdout === "locked"
    ? LOCKED
    : `${LOCK_STATUS_UNKNOWN}${asked.detail ? `: ${asked.detail}` : ""}`
  return { status: null, stdout: "", detail, timedOut: false }
}

function security(deps: LocalSecretDeps, args: string[], haveCopy: boolean, input?: string): Ran {
  // The password dialog belongs to macOS. On macOS 26 it stayed up after the command that raised it had ended, however it
  // ended (measured in run 52607709302). We cannot cancel that system-owned dialog, so only a first request without a copy may raise it.
  const closed = haveCopy || keychainRefused ? keychainClosed(deps) : null
  if (closed) return closed
  const ran = run(deps, "security", args, input, haveCopy || keychainRefused ? KEYCHAIN_SHORT_WAIT_MS : KEYCHAIN_WAIT_MS)
  if (ran.timedOut || ran.status === SECURITY_CANCELED || ran.status === SECURITY_AUTH_FAILED) keychainRefused = true
  // Only success shows it is open: a locked keychain still says that an item isn't there.
  else if (ran.status === 0) keychainRefused = false
  if (ran.status === SECURITY_CANCELED) return { ...ran, detail: `${CANCELED}: ${ran.detail || "exit 128"}` }
  if (ran.status === SECURITY_AUTH_FAILED) return { ...ran, detail: `${NOT_AUTHORIZED}: ${ran.detail || "exit 51"}` }
  return ran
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
  const item = (slot: LocalSecretSlot) => ["-s", slot.service, "-a", slot.account]
  return keychainStore(
    "macOS Keychain",
    (ran) => ran.status === SECURITY_ITEM_NOT_FOUND || /could not be found in the keychain/i.test(ran.detail),
    {
      read: (slot, haveCopy) => security(deps, ["find-generic-password", ...item(slot), "-w"], haveCopy),
      // The secret goes in on standard input: any process can see another's command line.
      write: (slot, secret, replace, haveCopy) => {
        // Not through `security()`: a locked keychain answers this too.
        const asked = run(deps, "security", ["default-keychain"], undefined, KEYCHAIN_SHORT_WAIT_MS)
        if (asked.timedOut) return asked
        if (lacksDefaultKeychain(asked)) {
          throw new Error(`failed to store ${slot.noun} in macOS Keychain: this account has no default keychain. Fix: choose one in Keychain Access, then try again.`)
        }
        return security(deps, ["-i"], haveCopy, `${["add-generic-password", ...(replace ? ["-U"] : []), ...[...item(slot), "-w", secret].map(quoteSecurityArg)].join(" ")}\n`)
      },
      remove: (slot) => security(deps, ["delete-generic-password", ...item(slot)], false),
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

/**
 * The same script as `DPAPI_SCRIPT` in `engine/crates/ouro-vault/src/local.rs`, which says why it is as it is, and whose
 * tests run it on Windows. Both read each other's files.
 */
const DPAPI_SCRIPT = String.raw`
$ErrorActionPreference = "Stop"
$payload = [Console]::In.ReadToEnd() | ConvertFrom-Json
Add-Type -AssemblyName System.Security
$user = [Security.Cryptography.DataProtectionScope]::CurrentUser
$utf8 = New-Object Text.UTF8Encoding $false, $true
function Mend($bytes) {
  $text = $utf8.GetString($bytes)
  if ($text -notmatch '[^\x00-\x7f]') { return $bytes }
  $pages = @([Console]::OutputEncoding.CodePage, [Console]::InputEncoding.CodePage)
  if ($pages[0] -eq 65001 -and $pages[1] -eq 65001) { return $bytes }
  try {
    $system = Get-ItemProperty 'HKLM:\SYSTEM\CurrentControlSet\Control\Nls\CodePage'
    $pages += [int]$system.OEMCP, [int]$system.ACP
  } catch {}
  foreach ($page in $pages) {
    if ($page -eq 65001) { continue }
    try {
      $set = [Text.Encoding]::GetEncoding($page)
      $given = $set.GetBytes($text)
      if (-not [string]::Equals($set.GetString($given), $text)) { continue }
      [void]$utf8.GetString($given)
      return $given
    } catch {}
  }
  return $bytes
}
if ($payload.mode -eq "protect") {
  $secret = [string]$payload.secret
  $sealed = [Convert]::ToBase64String([Security.Cryptography.ProtectedData]::Protect($utf8.GetBytes($secret), $null, $user))
  if ($secret -match '[^\x00-\x7f]') { $sealed = $sealed.Insert(64, "${"`"}n") }
  [Console]::Out.Write($sealed)
} else {
  $sealed = ([string]$payload.ciphertext).Trim()
  $bytes = [Security.Cryptography.ProtectedData]::Unprotect([Convert]::FromBase64String($sealed), $null, $user)
  if ($sealed -notmatch '\s') { $bytes = [byte[]](Mend $bytes) }
  [Console]::Out.Write([Convert]::ToBase64String($bytes))
}
`

function dpapi(deps: LocalSecretDeps, payload: { mode: "protect"; secret: string } | { mode: "unprotect"; ciphertext: string }): string {
  const asked = JSON.stringify(payload).replace(/[\u0080-\uffff]/g, (unit) => `\\u${unit.charCodeAt(0).toString(16).padStart(4, "0")}`)
  const ran = run(deps, "powershell.exe", ["-NoProfile", "-NonInteractive", "-ExecutionPolicy", "Bypass", "-Command", DPAPI_SCRIPT], asked)
  if (ran.status !== 0) throw new Error(`Windows DPAPI ${payload.mode} failed${ran.detail ? `: ${ran.detail}` : ""}`)
  return payload.mode === "protect" ? ran.stdout : Buffer.from(ran.stdout, "base64").toString("utf8")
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

function identitySources(deps: LocalSecretDeps): MachineIdentitySource[] {
  return localSecretPlatform(deps) === "darwin" ? ["io-platform-uuid"] : Object.keys(MACHINE_IDENTITY_FILES) as MachineIdentitySource[]
}

function readableIdentity(deps: LocalSecretDeps): MachineIdentitySource | undefined {
  return identitySources(deps).find((candidate) => machineIdentity(candidate, deps) !== null)
}

/** Whether this machine has an identity the sealed-file store can seal to. */
export function canSealHere(deps: LocalSecretDeps): boolean {
  return readableIdentity(deps) !== undefined
}

function seal(slot: LocalSecretSlot, secret: string, deps: LocalSecretDeps): string {
  const sources = identitySources(deps)
  const source = readableIdentity(deps)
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
