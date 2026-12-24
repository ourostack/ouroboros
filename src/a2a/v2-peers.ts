import * as fs from "node:fs"
import * as path from "node:path"
import { parseDidKey } from "@ouro.bot/friends/a2a-client"
import { emitNervesEvent } from "../nerves/runtime"

type Entry = Record<string, unknown>

export interface V2Target {
  agentRoot: string
  /** The error code of the command that asks, for an agent ouro-v2 could not talk to. */
  refusal: string
}

export interface V2Peers {
  /** Throws when ouro-v2 could not talk to this agent, before anything about it is saved. */
  check(did: string | undefined, url?: string): void
  /** Lists the agent, so ouro-v2 has a way to answer it. False when there is none: no url and no relay. */
  add(peer: { did: string; name: string; url?: string }): boolean
}

const DID_KEYS = ["did", "peerDid", "peer_did"]
const URL_KEYS = ["url", "directUrl", "direct_url"]

const OTHER_KEYS = ["name", "relayHandle", "relay_handle", "relaySendCredential", "relay_send_credential"]

function reachable(url: string): boolean {
  const parsed = URL.canParse(url) ? new URL(url) : undefined
  const here = parsed !== undefined && ["127.0.0.1", "localhost", "[::1]"].includes(parsed.hostname)
  return parsed?.protocol === "https:" || (parsed?.protocol === "http:" && here)
}

const text = (entry: Entry, keys: string[]): string | undefined =>
  keys.map((key) => entry[key]).find((value): value is string => typeof value === "string" && value.trim() !== "")?.trim()

/**
 * The agents an ouro-v2 agent can answer over A2A: `state/senses/a2a/peers.json`, a list or `{ relay, peers }`.
 * Its rules are those of `load_peers_file` in `engine/senses/sense-a2a/src/peers.rs`, which refuses a whole file for one bad entry.
 */
export function openV2Peers({ agentRoot, refusal }: V2Target): V2Peers {
  const refuse = (message: string, fix: string) => Object.assign(new Error(`${message}\nNext: ${fix}`), { code: refusal })
  const file = path.join(agentRoot, "state", "senses", "a2a", "peers.json")
  const unreadable = (why: string) => refuse(`${file} ${why}, so no agent can be added to it. Nothing was saved.`, `Correct ${file}, then run it again.`)
  let raw: unknown = []
  if (fs.existsSync(file)) {
    try {
      raw = JSON.parse(fs.readFileSync(file, "utf-8"))
    } catch {
      throw unreadable("can't be read as JSON")
    }
  }
  const whole = Array.isArray(raw) ? undefined : raw as { relay?: unknown; peers?: unknown } | null
  const peers = whole === undefined ? raw : whole?.peers
  if (!Array.isArray(peers)) throw unreadable("holds no list of peers")
  const hasRelay = typeof whole?.relay === "string" && whole.relay.trim() !== ""

  /** What the sense would refuse the whole file for, leaving out the entry that is about to be replaced. */
  const wrongWith = (replaced: string | undefined): string | undefined => {
    const seen = new Set<string>()
    for (const [at, entry] of peers.entries()) {
      const name = `an entry it can't use (number ${at + 1})`
      if (typeof entry !== "object" || entry === null) return name
      const did = text(entry, DID_KEYS)
      const url = text(entry, URL_KEYS)
      if (!did || parseDidKey(did) === null || seen.has(did)) return name
      seen.add(did)
      const odd = Object.keys(entry).some((key) => ![...DID_KEYS, ...URL_KEYS, ...OTHER_KEYS].includes(key))
      if (did !== replaced && (odd || (url ? !reachable(url) : !hasRelay))) return `${name}: ${text(entry, ["name"]) ?? did}${!odd && !url ? " has no url, and there is no relay to reach it through" : ""}`
    }
    return undefined
  }

  return {
    check(did, url) {
      if (!did || parseDidKey(did) === null) {
        throw refuse(
          "That agent's card names no DID (did:key), which ouro-v2 needs to know who a message is from. Nothing was saved.",
          "Ask its owner to update it, or for its DID, and pass that with --did and --name.",
        )
      }
      const wrong = wrongWith(url && did)
      if (wrong) throw unreadable(`has ${wrong}`)
      if (url === undefined || reachable(url)) return
      throw refuse(
        `That agent's address is ${url}, and ouro-v2 writes to other machines only over https. Nothing was saved.`,
        "Ask its owner for an https address.",
      )
    },
    add({ did, name, url }) {
      const known = (peers as Entry[]).find((entry) => text(entry, DID_KEYS) === did)
      const address = url ?? (known && text(known, URL_KEYS))
      if (!address && !hasRelay) return false
      const entry = { did, name, ...(address ? { url: address } : {}) }
      const next = known ? peers.map((each) => each === known ? entry : each) : [...peers, entry]
      fs.mkdirSync(path.dirname(file), { recursive: true })
      const temporary = `${file}.${process.pid}.tmp`
      fs.writeFileSync(temporary, `${JSON.stringify(whole ? { ...whole, peers: next } : next, null, 2)}\n`)
      fs.renameSync(temporary, file)
      emitNervesEvent({
        component: "channels",
        event: "channel.a2a_v2_peer_listed",
        message: "listed an agent ouro-v2 can answer",
        meta: { file, did, name, byRelay: !address },
      })
      return true
    },
  }
}
