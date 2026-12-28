import { getAgentName, getAgentRoot } from "../heart/identity"
import { productHiddenValues } from "../heart/product/active"
import type { ProductHiddenValue } from "../heart/product/types"
import { emitNervesEvent } from "../nerves/runtime"
import type { ToolContext } from "./tools-base"

/** What a tool's result says when the saved keys couldn't be read: showing it might show one. */
export const RESULT_WITHHELD = "[the tool ran, but its output is held back: the list of saved keys to hide couldn't be read, so one might have shown. Check what the tool did before you run it again; if this keeps happening, tell your owner.]"

// Letters alone, as in a word or a name: "deluge" is Deluge's own default password.
const WORD = /^[A-Za-z]?[a-z]*$/
// 8 characters: harness-small-fixes 12-28, shorter text turns up by chance in ordinary output; guess, not measured
const SHORT_VALUE_LIMIT = 8
// 16 characters: harness-small-fixes 12-28, longer than nearly every single word; guess, not measured
const WORD_VALUE_LIMIT = 16
// What comes right before a password or key in settings, JSON, XML, a header or an address: `password=`, `"apiKey": "`, `<Password>`, `://admin:`.
const LABEL_WORDS = ["password", "passwd", "passphrase", "pass", "pwd", "secret", "token", "key"].map((word) => word.replace(/./g, (letter) => `[${letter}${letter.toUpperCase()}]`)).join("|")
const LABEL = String.raw`(?:(?:${LABEL_WORDS})\\*["']?(?:[ \t]*(?:=>|[:=])[ \t]*|>|[ \t]+)\\*["']?|:\/\/[^\s\/:@]*:)`

/** Whether a value could be an ordinary word, so it's hidden only where it is labelled as a secret. */
function ordinary(value: string): boolean {
  return value.length < SHORT_VALUE_LIMIT || (value.length < WORD_VALUE_LIMIT && WORD.test(value))
}

/** The value as it is, and as JSON, a URL and XML write it. */
function forms(value: string): string[] {
  const json = JSON.stringify(value).slice(1, -1)
  const xml = value.replace(/&/g, "&amp;").replace(/</g, "&lt;").replace(/>/g, "&gt;")
  // JSON inside JSON escapes twice, as a tool that answers in JSON does with output that was JSON already.
  return [value, json, JSON.stringify(json).slice(1, -1), encodeURIComponent(value.toWellFormed()), xml, xml.replace(/"/g, "&quot;").replace(/'/g, "&apos;")]
}

const escaped = (text: string) => text.replace(/[\\^$.*+?()[\]{}|/]/g, "\\$&")

/** Hides the values the product names in what a tool prints. */
export interface ValueHider {
  hide(text: string): string
  /** The first replacement `text` holds, or undefined: writing one to a file would put it where the real key was. */
  replacementIn(text: string): string | undefined
  /** Reads the values again and hides them too, so a key that was added or changed while the tool ran is covered both ways. */
  reread(): ValueHider
}

/** The hider for one call. Make it before the tool runs, and `reread` it before hiding what a command printed. */
export function valueHider(ctx?: Pick<ToolContext, "agentName" | "agentRoot">): ValueHider {
  const replacements = new Map<string, string>()
  let pattern: RegExp | null = null
  let unreadable = false

  const read = (): readonly ProductHiddenValue[] => {
    let agentName: string
    try {
      agentName = ctx?.agentName ?? getAgentName()
    } catch {
      return [] // A caller without an agent has no product.
    }
    return productHiddenValues(agentName, ctx?.agentRoot ?? getAgentRoot(agentName))
  }

  const hider: ValueHider = {
    hide(text) {
      if (unreadable) return text === "" ? text : RESULT_WITHHELD
      return pattern ? text.replace(pattern, (found, label: string | undefined, labelled: string | undefined) =>
        label === undefined ? replacements.get(found)! : `${label}${replacements.get(labelled!)!}`) : text
    },
    replacementIn: (text) => [...replacements.values()].find((replacement) => text.includes(replacement)),
    reread() {
      try {
        for (const { name, value } of read()) {
          const shown = `[hidden: ${name.replace(/["'\\<>&\s]+/g, " ").trim()}; read it into a variable]`
          // A key of several lines is hidden line by line, so line numbers stay true and any part of it is covered.
          for (const line of value.split(/\r?\n/).map((part) => part.trim())) {
            if (line === "" || line.startsWith("-----")) continue
            for (const form of forms(line)) replacements.set(form, shown)
          }
        }
      } catch {
        unreadable = true
        emitNervesEvent({ level: "warn", component: "tools", event: "tool.output_withheld", message: "the values to hide couldn't be read, so this tool's output is held back", meta: {} })
      }
      if (replacements.size > 0) {
        // The longest first, so a key that starts with another one is hidden whole.
        const all = [...replacements.keys()].sort((a, b) => b.length - a.length)
        const anywhere = all.filter((value) => !ordinary(value)).map(escaped)
        const labelled = `(${LABEL})(${all.map(escaped).join("|")})(?![A-Za-z0-9])`
        pattern = new RegExp([labelled, ...anywhere].join("|"), "g")
      }
      return hider
    },
  }
  return hider.reread()
}
