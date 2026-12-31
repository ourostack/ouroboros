import { getAgentName, getAgentRoot } from "../heart/identity"
import { productHiddenValues } from "../heart/product/active"
import type { ProductHiddenValue } from "../heart/product/types"
import { emitNervesEvent } from "../nerves/runtime"
import { BASIC_AUTHORIZATION } from "../nerves/redact"
import type { ToolContext } from "./tools-base"

/** What a tool's result says when the saved keys couldn't be read: showing it might show one. */
export const RESULT_WITHHELD = "[the tool ran, but its output is held back: the list of saved keys to hide couldn't be read, so one might have shown. Check what the tool did before you run it again; if this keeps happening, tell your owner.]"

// Letters alone, as in a word or a name: "deluge" is Deluge's own default password.
const WORD = /^[A-Za-z]?[a-z]*$/
// 8 characters: harness-small-fixes 12-28, shorter text turns up by chance in ordinary output; guess, not measured
const SHORT_VALUE_LIMIT = 8
// 16 characters: harness-small-fixes 12-28, longer than nearly every single word; guess, not measured
const WORD_VALUE_LIMIT = 16
const anyCase = (text: string) => text.replace(/[a-z]/gi, (letter) => `[${letter.toLowerCase()}${letter.toUpperCase()}]`)
const oneOf = (...words: string[]) => `(?:${words.map(anyCase).join("|")})`
const SECRET_WORD = oneOf("password", "passwd", "passphrase", "requirepass", "pwd", "secret", "token", "apikey", "api[_-]key", "authkey", "accesskey")
// "pass" and "key" also end ordinary words (bypass, monkey), so before a space they count only as an option's name.
const SHORT_WORD = oneOf("pass", "key")
/** Where a word is labelled as a secret: what comes right before it, and what must come after. */
const LABELLED = [
  // `password=`, `DBPASS=`, `"apiKey": "`, `<Password>`, `password `, `--dbPass `
  { before: String.raw`(?:(?:${SECRET_WORD}|${SHORT_WORD})\\*["']?(?:[ \t]*(?:=>|[:=])[ \t]*|>)\\*["']?|(?:${SECRET_WORD}|(?<![\w-])--?[\w-]{0,40}${SHORT_WORD})[ \t]+["']?)`, after: "(?![A-Za-z0-9])" },
  // The password in an address: `http://admin:deluge@tv`
  { before: String.raw`:\/\/[^\s\/:@]{0,200}:`, after: "(?=@)" },
]

/** Whether a value could be an ordinary word, so it's hidden only where it is labelled as a secret. */
function ordinary(value: string): boolean {
  return value.length < SHORT_VALUE_LIMIT || (value.length < WORD_VALUE_LIMIT && WORD.test(value))
}

const JSON_SHORT: Record<string, string> = { "\t": "t", "\b": "b", "\f": "f", "\r": "r" }
const NAMED: Record<string, string> = { "&": "amp", "<": "lt", ">": "gt", '"': "quot", "'": "apos" }
const AUTHORIZATION_HIDDEN = "[hidden: authorization header]"

/**
 * Matches the value however JSON, a URL or HTML writes it. Which characters each one escapes differs from program to program
 * (`/` may be `/`, `\/`, `%2F`, `%2f` or `&#47;`), so every character but a letter or digit matches in any of its forms.
 */
function matcher(value: string): string {
  return [...value].map((char) => {
    if (/[A-Za-z0-9]/.test(char)) return char
    const code = char.codePointAt(0)!
    const url = [...Buffer.from(char)].map((byte) => `%${anyCase(byte.toString(16).padStart(2, "0"))}`).join("")
    const json = Array.from({ length: char.length }, (_, i) => String.raw`\\{1,8}u${anyCase(char.charCodeAt(i).toString(16).padStart(4, "0"))}`).join("") + (JSON_SHORT[char] ? String.raw`|\\{1,8}${JSON_SHORT[char]}` : "")
    const html = `&#0*${code};|&#[xX]0*${anyCase(code.toString(16))};${NAMED[char] ? `|&${NAMED[char]};` : ""}`
    // JSON inside JSON escapes again, so a character can have several backslashes before it.
    const plain = char === "\\" ? String.raw`\\{1,8}` : String.raw`\\{0,8}${char.replace(/[$^.*+?()[\]{}|/]/g, "\\$&")}`
    return `(?:${plain}|${url}|${json}|${html}${char === " " ? String.raw`|\+` : ""})`
  }).join("")
}

/** Hides the values the product names in what a tool prints. */
export interface ValueHider {
  hide(text: string): string
  /** Whether the values couldn't be read, so every text is held back. A tool that cuts its output says so at once instead. */
  readonly withheld: boolean
  /** The first replacement `text` holds, or undefined: writing one to a file would put it where the real key was. */
  replacementIn(text: string): string | undefined
  /** Reads the values again and hides them too, so a key that was added or changed while the tool ran is covered both ways. */
  reread(): ValueHider
}

/** The hider for one call. Make it before the tool runs, and `reread` it before hiding what a command printed. */
export function valueHider(ctx?: Pick<ToolContext, "agentName" | "agentRoot">): ValueHider {
  const replacements = new Map<string, string>()
  let shownFor: string[] = []
  let pattern: RegExp | null = null
  let withheld = false

  const read = (): readonly ProductHiddenValue[] => {
    let agentName: string
    try {
      agentName = ctx?.agentName ?? getAgentName()
    } catch {
      return [] // A caller without an agent has no product.
    }
    return productHiddenValues(agentName, () => ctx?.agentRoot ?? getAgentRoot(agentName))
  }

  const hider: ValueHider = {
    get withheld() { return withheld },
    hide(text) {
      if (withheld) return text === "" ? text : RESULT_WITHHELD
      const spans: { start: number; end: number; shown: string }[] = []
      if (pattern) for (const match of text.matchAll(pattern)) {
        const groups = match.slice(1)
        const part = shownFor.length + 1
        const hit = groups.findIndex((group, i) => i % part > 0 && group !== undefined)
        const label = groups[hit - (hit % part)]!
        spans.push({ start: match.index + label.length, end: match.index + match[0].length, shown: shownFor[(hit % part) - 1]! })
      }
      BASIC_AUTHORIZATION.lastIndex = 0
      for (const match of text.matchAll(BASIC_AUTHORIZATION)) {
        const start = match.index + match[1]!.length
        const prefixHidden = spans.some((span) => span.start < start && span.end > match.index)
        spans.push({ start: prefixHidden ? start - match[4]!.length : start, end: match.index + match[0].length, shown: prefixHidden ? `${match[4]}${AUTHORIZATION_HIDDEN}` : AUTHORIZATION_HIDDEN })
      }
      // Locate both kinds on the original text: replacing one first can split the other's match.
      spans.sort((a, b) => a.start - b.start || b.end - a.end)
      const merged: typeof spans = []
      for (const span of spans) {
        const previous = merged.at(-1)
        if (previous && span.start < previous.end) previous.end = Math.max(previous.end, span.end)
        else merged.push(span)
      }
      let shown = ""
      let offset = 0
      for (const span of merged) {
        shown += text.slice(offset, span.start) + span.shown
        offset = span.end
      }
      return shown + text.slice(offset)
    },
    replacementIn: (text) => [...shownFor, AUTHORIZATION_HIDDEN].find((replacement) => text.includes(replacement)),
    reread() {
      try {
        for (const { name, value } of read()) {
          const shown = `[hidden: ${name.replace(/["'\\<>&\s]+/g, " ").trim()}; read it into a variable]`
          // A key of several lines is hidden line by line, so line numbers stay true and any part of it is covered.
          const lines = value.split(/\r?\n/).map((part) => part.trim()).filter((line) => line !== "")
          for (const line of lines) {
            // A line such as "{" or a PEM's own heading isn't secret.
            if (lines.length === 1 || (/[A-Za-z0-9]/.test(line) && !line.startsWith("-----"))) replacements.set(line, shown)
          }
        }
      } catch {
        withheld = true
        emitNervesEvent({ level: "warn", component: "tools", event: "tool.output_withheld", message: "the values to hide couldn't be read, so this tool's output is held back", meta: {} })
      }
      if (replacements.size > 0) {
        // The longest first, so a key that starts with another one is hidden whole.
        const values = [...replacements.keys()].sort((a, b) => b.length - a.length)
        shownFor = values.map((value) => replacements.get(value)!)
        const all = values.map((value) => `(${matcher(value)})`).join("|")
        // An ordinary word never matches without a label: `[]` matches nothing.
        const unlabelled = values.map((value) => `(${ordinary(value) ? "[]" : matcher(value)})`).join("|")
        // Looking for labels is slow in a long output, so it's done only when a value needs one.
        const labelled = values.some(ordinary) ? LABELLED : []
        pattern = new RegExp([...labelled.map(({ before, after }) => `(${before})(?:${all})${after}`), `()(?:${unlabelled})`].join("|"), "g")
      }
      return hider
    },
  }
  return hider.reread()
}

/** What a tool threw, with the values hidden in it: the engine shows the error's own message, not only the result's text. */
export function hiddenError(error: unknown, hider: ValueHider): unknown {
  if (!(error instanceof Error)) {
    const shown = hider.hide(String(error))
    return shown === String(error) ? error : shown
  }
  const changed = (["message", "stack"] as const).filter((part) => error[part] && hider.hide(error[part]) !== error[part])
  try {
    // Defined, not assigned: an aborted fetch's error has a message that can't be assigned.
    for (const part of changed) Object.defineProperty(error, part, { value: hider.hide(error[part]!), configurable: true, writable: true })
    return error
  } catch {
    return Object.assign(new Error(hider.hide(error.message)), { name: error.name })
  }
}
