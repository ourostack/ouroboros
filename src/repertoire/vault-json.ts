import { emitNervesEvent } from "../nerves/runtime"

/** A vault item's text, parsed. `JSON.parse` quotes what it can't read, so its own error could give the start of a secret away. */
export function parseVaultJson(raw: string, item: string): unknown {
  try {
    return JSON.parse(raw) as unknown
  } catch {
    emitNervesEvent({ level: "error", component: "repertoire", event: "repertoire.vault_item_not_json", message: "a vault item is not valid JSON", meta: { item } })
    throw new Error(`vault item ${item} is not valid JSON`)
  }
}
