import { emitNervesEvent } from "../nerves/runtime"
import {
  localSecretPlatform, openLocalSecretStore, secretToolAvailable,
  type LocalSecretDeps, type LocalSecretSlot, type LocalSecretStoreKind,
} from "../repertoire/local-secret-store"

/** The service v1 and v2 (`sense-a2a`) both keep A2A seeds under, so either finds a key the other moved. */
const A2A_KEY_SERVICE = "bot.ouro.a2a"

/** v2's names for the stores it shares with v1; a moved key file uses them in `movedTo`. */
const STORE_NAMES = {
  "macos-keychain": "macos-keychain",
  "linux-secret-service": "secret-service",
  "windows-dpapi": "windows-dpapi",
  "sealed-file": "sealed-file",
} as const satisfies Partial<Record<LocalSecretStoreKind, string>>
type A2AStoreKind = keyof typeof STORE_NAMES

/** One place an A2A seed is kept. */
export interface A2AKeySlot {
  kind: A2AStoreKind
  /** `macos-keychain (service bot.ouro.a2a, account default)`: public, and enough to find the key again. */
  describe: string
  /** The seed, or null only when the store itself says it has none. With `haveCopy`, a locked keychain throws at once and nobody is asked to unlock it. */
  read(options?: { haveCopy?: boolean }): string | null
  /** Keeps a seed where there is none. `haveCopy` as for `read`. */
  add(seed: string, options?: { haveCopy?: boolean }): void
  /**
   * A second copy, sealed to this machine, for a keychain that can be lost: macOS can replace a login keychain with an
   * empty one, and a lost key would change this identity's DID for good. Each DID has its own copy, so a new identity
   * never overwrites an old one's. Absent where the key is already a file.
   */
  spare?(did: string): { describe: string; read(): string | null; write(seed: string): void }
}

function openSlot(kind: A2AStoreKind, service: string, account: string, deps: LocalSecretDeps): A2AKeySlot {
  const store = openLocalSecretStore(kind, deps)
  const slot: LocalSecretSlot = {
    service,
    account,
    id: `${service}:${account}`,
    noun: "A2A signing key",
    label: `Ouroboros A2A identity (${account})`,
    resealFix: "run this on the machine that made the key; to start a new identity instead, delete that file and the identity file",
    noIdentityFix: "install a Secret Service (gnome-keyring and secret-tool), or give this machine an /etc/machine-id",
  }
  return {
    kind,
    describe: `${STORE_NAMES[kind]} (service ${service}, account ${account})`,
    read: (options) => store.read(slot, options),
    add: (seed, options) => store.write(slot, seed, { replace: false, ...options }),
    ...(kind === "macos-keychain" || kind === "linux-secret-service"
      ? {
          spare: (did: string) => {
            const sealed = openLocalSecretStore("sealed-file", deps)
            const copy = { ...slot, id: `${slot.id}:${did}` }
            return { describe: `sealed-file (service ${service}, account ${account}, ${did})`, read: () => sealed.read(copy), write: (seed: string) => sealed.write(copy, seed) }
          },
        }
      : {}),
  }
}

/**
 * Where this machine keeps `account`'s seed: the OS keychain, or, on a Linux machine whose Secret Service is missing or
 * doesn't answer, a file sealed to the machine. Never plaintext.
 */
export function a2aKeySlot(account: string, deps: LocalSecretDeps = {}): A2AKeySlot {
  const platform = localSecretPlatform(deps)
  if (platform === "darwin") return openSlot("macos-keychain", A2A_KEY_SERVICE, account, deps)
  if (platform === "win32") return openSlot("windows-dpapi", A2A_KEY_SERVICE, account, deps)
  if (secretToolAvailable(deps)) {
    const slot = openSlot("linux-secret-service", A2A_KEY_SERVICE, account, deps)
    try {
      slot.read()
      return slot
    } catch (error) {
      emitNervesEvent({ level: "warn", component: "channels", event: "channel.a2a_secret_service_unusable", message: "the Secret Service did not answer; the A2A key goes in a sealed file", meta: { reason: (error as Error).message } })
    }
  }
  return openSlot("sealed-file", A2A_KEY_SERVICE, account, deps)
}

/** The slot a moved key file names in `movedTo`, or null when it names a store v1 can't read. */
export function a2aKeySlotAt(described: string, deps: LocalSecretDeps = {}): A2AKeySlot | null {
  const [, name, service, account] = /^(\S+) \(service (\S+), account (.+)\)$/u.exec(described) ?? []
  const kind = (Object.keys(STORE_NAMES) as A2AStoreKind[]).find((candidate) => STORE_NAMES[candidate] === name)
  return kind ? openSlot(kind, service!, account!, deps) : null
}
