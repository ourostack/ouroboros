import * as fs from "node:fs"
import * as os from "node:os"
import * as path from "node:path"
import { isTrustedLevel, type TrustLevel } from "@ouro.bot/friends"
import { parse as parseShell, quote as quoteShell, type ControlOperator } from "shell-quote"
import { emitNervesEvent } from "../nerves/runtime"
import { validateCommerceAuthority } from "../commerce/store"
import { getRepoRoot } from "../heart/identity"
import { syncSecretDir } from "../heart/sync"

export interface GuardContext {
  trustLevel?: TrustLevel
  agentRoot?: string
  friendId?: string
  senseType?: string
  isGroupChat?: boolean
  /** Whether the friend in this conversation is a human or another agent. */
  friendKind?: "human" | "agent"
  /** The channel this conversation arrived on (telegram, bluebubbles, teams, a2a, cli, inner, mail, ...). */
  channel?: string
  /** For first-class MCP tools: the server this tool belongs to. */
  mcpServerName?: string
  /** A habit of the agent's own, such as its heartbeat; see `isOwnTurn`. */
  ownTurn?: boolean
}

export type GuardResult = { allowed: true } | { allowed: false; reason: string }

const deny = (reason: string): GuardResult => ({ allowed: false, reason })
const allow: GuardResult = { allowed: true }

// --- reason templates ---
// Structural reasons (always-on, apply to everyone)
const REASONS = {
  protectedPath: "that path is protected — i can read it but not modify it.",
  unresolvedCwd: "this call names a cwd, but no home is known to resolve it from; pass an absolute path instead.",
  unreadablePath: "that path is protected — i can't read it.",
  destructiveCommand: "that command is too dangerous to run — it could cause irreversible damage.",
  // Trust reasons (vary by relationship)
  needsTrust: "i'd need a closer friend to vouch for you before i can do that.",
  needsTrustForWrite: "i'd need a closer friend to vouch for you before i can write files outside my home.",
} as const

// --- read-only tools that never need guardrails ---

const READ_ONLY_TOOLS = new Set(["read_file", "ls", "glob", "grep"])

// --- protected path detection ---

const PROTECTED_PATH_SEGMENTS = [
  ".git/",
  ".ouro-cli/vault-unlock/",
  ".ouro-cli/vault-unlock-dpapi/",
  "state/policy/",
  // The pre-trust-directory home of the escalation grants; the file is no longer read, and a model must not recreate it.
  "state/a2a/escalation-grants.json",
  // Each sense's inbound journal: a forged pending entry would be replayed as a message from a verified sender.
  "state/senses/",
  "state/outbox/",
  "state/reports/",
  // The mailbox's letters, its answering handle and its answered-message ledger: only the daemon's writer and the
  // owner's mailbox handle command write them (design §3.4).
  "state/letters/",
]
const PROTECTED_FILENAMES = ["agent.json", "tool-profiles.json"]

/** How many symlinks a dangling-link walk follows before refusing (the Linux kernel's own limit is 40). */
const MAX_SYMLINK_HOPS = 40

/** A lookup that failed only because part of the path does not exist yet; any other failure leaves the target unknown. */
function rethrowUnlessMissing(error: unknown): void {
  const code = (error as NodeJS.ErrnoException).code
  if (code !== "ENOENT" && code !== "ENOTDIR") throw error
}

/**
 * The real location of `lexical`: `realpathSync.native` of the deepest part that exists, the final file included, with the
 * missing remainder appended. A dangling symlink is followed, from its real parent, to where a write through it would land.
 * Throws when the filesystem cannot say where the path lands (a denied lookup, a symlink loop, too many links), so the
 * guard can refuse rather than fall back to the lexical path.
 */
function canonicalize(lexical: string): string {
  let current = lexical
  const missing: string[] = []
  let hops = 0
  for (;;) {
    try {
      return path.join(fs.realpathSync.native(current), ...missing)
    } catch (error) {
      rethrowUnlessMissing(error)
    }
    let stat: fs.Stats | undefined
    try {
      stat = fs.lstatSync(current)
    } catch (error) {
      rethrowUnlessMissing(error)
    }
    if (stat?.isSymbolicLink()) {
      if (hops >= MAX_SYMLINK_HOPS) throw new Error(`too many symbolic links resolving ${lexical}`)
      hops += 1
      current = path.resolve(fs.realpathSync.native(path.dirname(current)), fs.readlinkSync(current))
      continue
    }
    const parent = path.dirname(current)
    if (parent === current) return path.join(current, ...missing)
    missing.unshift(path.basename(current))
    current = parent
  }
}

/**
 * Every place a file tool could write `p`: resolved against the agent root and against the repo root (which is what
 * `write_file` and `edit_file` use), each in its lexical and canonical form. An absolute `p` is resolved only as itself.
 */
export function canonicalTarget(p: string, agentRoot: string): readonly string[] {
  const lexicals = path.isAbsolute(p) ? [p] : [path.resolve(agentRoot, p), path.resolve(getRepoRoot(), p)]
  return lexicals.flatMap((lexical) => [lexical, canonicalize(lexical)])
}

/** True when any form of `p` is the agent's `folder` (in either its lexical or its canonical form) or under it. */
export function insideAgentFolder(p: string, agentRoot: string, folder: "psyche" | "friends"): boolean {
  const lexicalFolder = path.resolve(agentRoot, folder)
  const folders = [lexicalFolder, canonicalize(lexicalFolder)]
  return canonicalTarget(p, agentRoot).some((target) => folders.some((dir) => target === dir || target.startsWith(`${dir}${path.sep}`)))
}

// --- the psyche belongs to the agent ---
// Every agent writes its own TACIT.md: what it learns about how its house works. The rest of its psyche (who it is) it changes
// too, unprompted, in a habit such as its heartbeat, or with a family human, one to one, on a channel that proves who they are.

export const PSYCHE_REFUSAL = "that file is part of me and mine to change, but not in this turn: i change it at my heartbeat or in another habit, or one to one with my owner on Telegram, iMessage or Teams."

/** A friend's turn reads TACIT but cannot write it, so no friend steers the owner's turns through it. */
export const TACIT_REFUSAL = "TACIT is written from my family's turns and my own; what I learn from this person goes in their friend record (save_friend_note)."

const PSYCHE_IDENTITY_CHANNELS = new Set(["telegram", "bluebubbles", "teams"])

/** `tacit` for the agent's psyche/TACIT.md, `identity` for anything else in psyche/ (the folder and new files included), `null` outside it. */
export function psycheFileClass(filePath: string, agentRoot: string | undefined): "tacit" | "identity" | null {
  if (!filePath || !agentRoot || !insideAgentFolder(filePath, agentRoot, "psyche")) return null
  const lexicalFolder = path.resolve(agentRoot, "psyche")
  const folders = [lexicalFolder, canonicalize(lexicalFolder)]
  const tacits = folders.map((folder) => path.join(folder, "TACIT.md"))
  // Every form of the path that lands in psyche/ must be TACIT: a link that sends one form of it to SOUL makes it identity.
  const inPsyche = canonicalTarget(filePath, agentRoot).filter((target) => folders.some((dir) => target === dir || target.startsWith(`${dir}${path.sep}`)))
  return inPsyche.every((target) => tacits.includes(target)) ? "tacit" : "identity"
}

/** The lstat of `p`, or null when it does not exist; throws on any other lookup failure. */
function lstatIfPresent(p: string): fs.Stats | null {
  try {
    return fs.lstatSync(p)
  } catch (error) {
    if ((error as NodeJS.ErrnoException).code === "ENOENT") return null
    throw error
  }
}

/** Whether this turn may write this psyche file. */
export function psycheWriteAllowed(fileClass: "tacit" | "identity", _filePath: string, context: GuardContext): boolean {
  const agentRoot = context.agentRoot
  /* v8 ignore next -- a file is only classed as psyche when there is an agent root @preserve */
  if (!agentRoot) return false
  try {
    if (lstatIfPresent(path.join(agentRoot, "psyche"))?.isSymbolicLink()) return false
    if (fileClass === "tacit") {
      // A symlink or a hard link would carry the write to some other file.
      const tacit = lstatIfPresent(path.join(agentRoot, "psyche", "TACIT.md"))
      if (tacit && (tacit.isSymbolicLink() || tacit.nlink > 1)) return false
      // Only my own private-runtime turns (no friend) and family turns write TACIT.
      return context.friendId === undefined || context.trustLevel === "family"
    }
  } catch {
    return false
  }
  if (context.ownTurn) return true
  return context.friendKind === "human"
    && context.trustLevel === "family"
    && context.channel !== undefined && PSYCHE_IDENTITY_CHANNELS.has(context.channel)
    && context.isGroupChat !== true
    // On Teams only an explicit one-to-one counts; an unknown conversation type proves nothing.
    && (context.channel !== "teams" || context.isGroupChat === false)
}

// The shell reaches the psyche too. Since #1257 the shell works in the agent's home without path checks, so the rule on who may
// change who it is held only for the file tools; on 0.1.0-alpha.1435 an A2A peer's ask ended in a shell edit of SOUL.md. A turn
// that may not write a psyche file may still read it from the shell: a command that names the psyche runs only when every part
// of it is a plain read. Commands that never name the psyche are untouched.
const PSYCHE_SHELL_FILE = /^(?:SOUL|IDENTITY|LORE|ASPIRATIONS|TACIT)\.md$/i
const SHELL_FOLDER_PATHLIKE: Record<"psyche" | "friends", RegExp> = {
  psyche: /[\w.~/-]*(?:\/psyche(?:\/[\w.*-]*|(?![\w.-]))|psyche\/[\w.*-]*)/g,
  friends: /[\w.~/-]*(?:\/friends(?:\/[\w.*-]*|(?![\w.-]))|friends\/[\w.*-]*)/g,
}
const PSYCHE_SHELL_READERS = new Set(["cat", "head", "tail", "grep", "egrep", "fgrep", "rg", "wc", "ls", "stat", "file", "diff", "cmp", "sha256sum", "shasum", "md5sum", "cd", "pwd", "echo", "printf", "true", "jq", "uniq", "cut", "tr", "nl", "column", "tree", "basename", "dirname", "realpath", "readlink", "od", "xxd", "less", "more", "sleep"])
/** find reads unless it runs, deletes or prints into a file. */
const FIND_ACTIONS = /^-(?:exec|execdir|ok|okdir|delete|fprint|fprint0|fprintf|fls)$/
const PSYCHE_SHELL_GIT_READS = new Set(["log", "show", "diff", "status", "blame"])
const PSYCHE_SHELL_SEPARATORS = /\s*(?:&&|\|\||[;&|\n])\s*/

/** The command's words, split on unquoted whitespace and shell operators, with their quotes removed. */
function shellWordsLoosely(command: string): string[] {
  const words: string[] = []
  let word = ""
  let quote: string | null = null
  for (const char of command) {
    if (quote) {
      if (char === quote) quote = null
      else word += char
    } else if (char === "'" || char === "\"") {
      quote = char
    } else if (/[\s;&|<>()]/.test(char)) {
      if (word) words.push(word)
      word = ""
    } else {
      word += char
    }
  }
  if (word) words.push(word)
  return words
}

/** The words in one shell word that could name the agent's `folder`: the bare folder name, or a path through it. */
function shellFolderCandidates(word: string, folder: "psyche" | "friends"): Set<string> {
  const candidates = new Set<string>(word === folder || word === `./${folder}` ? [word] : [])
  for (const match of word.matchAll(SHELL_FOLDER_PATHLIKE[folder])) candidates.add(match[0])
  return candidates
}

/** Which psyche files the command names: null for none, else whether any of them is an identity file. */
function shellPsycheTarget(command: string, agentRoot: string): "tacit" | "identity" | null {
  let target: "tacit" | "identity" | null = null
  const note = (fileClass: "tacit" | "identity") => { if (target !== "identity") target = fileClass }
  for (const word of shellWordsLoosely(command)) {
    if (PSYCHE_SHELL_FILE.test(word)) note(/^TACIT\.md$/i.test(word) ? "tacit" : "identity")
    for (const candidate of shellFolderCandidates(word, "psyche")) {
      try {
        const fileClass = psycheFileClass(candidate, agentRoot)
        if (fileClass) note(fileClass)
      } catch {
        // A path whose landing place can't be read is counted as an identity file, as the file tools refuse it.
        note("identity")
      }
    }
  }
  return target
}

/** Whether one simple command (no chaining) only reads. */
function shellSegmentOnlyReads(segment: string): boolean {
  const words = segment.trim().split(/\s+/).filter(Boolean)
  // Leading assignments (FOO=1 cat ...) set the environment of the program that follows.
  while (words.length && /^[A-Za-z_][A-Za-z0-9_]*=/.test(words[0]!)) words.shift()
  const program = words[0]?.split("/").pop() ?? ""
  if (PSYCHE_SHELL_READERS.has(program)) return true
  if (program === "find") return !words.some((word) => FIND_ACTIONS.test(word))
  if (program === "sort") return !words.some((word) => /^-[a-zA-Z]*o/.test(word) || word.startsWith("--output"))
  if (program === "sed") return !words.some((word) => /^-[a-zA-Z]*i/.test(word) || word.startsWith("--in-place"))
  if (program === "git") {
    // The subcommand is the first word that is neither an option nor the value of -C or -c.
    const subcommand = words.find((word, index) => index > 0 && !word.startsWith("-") && words[index - 1] !== "-C" && words[index - 1] !== "-c")
    return PSYCHE_SHELL_GIT_READS.has(subcommand ?? "")
  }
  return false
}

/** The refusal for a shell command that could write a psyche file this turn may not write, or null. */
function shellPsycheRefusal(command: string, context: GuardContext): string | null {
  const agentRoot = context.agentRoot
  if (!agentRoot || !fs.existsSync(path.join(agentRoot, "psyche"))) return null
  const fileClass = shellPsycheTarget(command, agentRoot)
  if (!fileClass || psycheWriteAllowed(fileClass, "", context)) return null
  if (shellCommandOnlyReads(command)) return null
  emitNervesEvent({ component: "repertoire", event: "repertoire.psyche_shell_refused", message: "refused a shell command that could write a psyche file this turn may not write", meta: { fileClass, channel: context.channel ?? null } })
  return fileClass === "tacit" && isFriendTurn(context) ? TACIT_REFUSAL : PSYCHE_REFUSAL
}

/** Whether every part of the command plainly reads: no output into a file, no tee and no substitution. */
export function shellCommandOnlyReads(command: string): boolean {
  // Output into a file (a numbered stream into /dev/null or another stream aside), a substitution or a tee can write.
  const streams = command.replace(/\d>(?:&\d|\s*\/dev\/null)/g, "")
  const writesOut = /(?:^|[^0-9&>])>|&>|>>|\btee\b/.test(streams)
  return !writesOut && !SUBSHELL_PATTERN.test(command) && streams.split(PSYCHE_SHELL_SEPARATORS).filter(Boolean).every(shellSegmentOnlyReads)
}

// What follows decides only whether a repeated shell command counts as getting somewhere. It is wider than
// shellCommandOnlyReads, which also decides what a turn may do, so nothing here may be used for permission.

/** Programs that only look, besides the plain readers. */
const SHELL_LOOKUP_PROGRAMS = new Set(["ps", "pgrep", "lsof", "df", "du", "uptime", "date", "test", "[", "[[", ":", "which", "type", "whoami", "hostname", "uname", "id", "printenv", "seq", "comm", "paste", "netstat", "vm_stat", "sw_vers", "dig", "ping", "mdfind", "exit", "wait", "break", "continue", "for", "done", "fi", "}"])
/** Programs whose first words say whether they look: `gh pr checks`, `npm view`. */
const SHELL_LOOKUP_VERBS: Record<string, ReadonlySet<string>> = {
  gh: new Set(["view", "list", "checks", "status", "diff", "watch", "search"]),
  git: new Set(["fetch", "ls-remote", "ls-files", "ls-tree", "rev-parse", "rev-list", "merge-base", "cat-file", "describe", "for-each-ref", "show-ref", "grep", "shortlog"]),
  npm: new Set(["view", "ls", "outdated"]),
  docker: new Set(["ps", "logs", "images", "inspect"]),
  kubectl: new Set(["get", "describe", "logs"]),
  launchctl: new Set(["list", "print"]),
  brew: new Set(["list", "info"]),
  ouro: new Set(["status", "doctor", "logs"]),
  "ouro-v2": new Set(["status", "doctor", "logs"]),
}
const SHELL_VALUE_FLAGS = new Set(["-R", "--repo", "-C", "-c", "-n", "--namespace", "--agent"])
const SHELL_CONTROL_WORDS = new Set(["do", "then", "else", "if", "elif", "while", "until", "!", "time", "{"])
const GH_API_SENDS = /^(?:-f|-F|--field|--raw-field|--input)/
const CURL_SENDS_OR_SAVES = /^(?:-[a-zA-WYZ]*[dFTOoc]|--(?:data|form|upload-file|output|remote-name|json|cookie-jar))/

/** The command with everything quoted turned to plain letters, character for character, so its operators and comments stand out. */
function shellQuotesMasked(command: string): string {
  let quote: string | null = null
  let masked = ""
  for (let index = 0; index < command.length; index++) {
    const char = command[index]!
    if (char === "\\" && quote !== "'") {
      masked += "__".slice(0, command.length - index)
      index++
    } else if (quote) {
      if (char === quote) quote = null
      masked += quote && /[\s;&|<>#()]/.test(char) ? "_" : char
    } else {
      if (char === "'" || char === "\"") quote = char
      masked += char
    }
  }
  return masked
}

/** The command without its comments. A command that hands text over (`<<`) is left whole, since that text may hold a `#`. */
export function shellWithoutComments(command: string): string {
  if (command.includes("<<")) return command
  let kept = ""
  let from = 0
  for (const comment of shellQuotesMasked(command).matchAll(/(?<![^\s;&|(])#[^\n]*/g)) {
    kept += command.slice(from, comment.index)
    from = comment.index + comment[0].length
  }
  return (kept + command.slice(from)).trim()
}

/** Whether curl or `gh api` is asked for anything but a plain fetch. */
function shellRequestChanges(words: string[]): boolean {
  const method = words.flatMap((word, index) => /^(?:-[a-zA-WYZ]*X|--request|--method)$/.test(word) ? [words[index + 1] ?? ""] : /^(?:-[a-zA-WYZ]*X|--request=|--method=)(.+)$/.exec(word)?.[1] ?? [])
  return method.some((name) => !/^["']?(?:GET|HEAD)["']?$/i.test(name))
}

function shellSegmentLooksUp(segment: string): boolean {
  if (shellSegmentOnlyReads(segment)) return true
  const words = segment.replace(/-o\s*\/dev\/null/g, "").trim().split(/\s+/).filter(Boolean)
  while (words.length && (SHELL_CONTROL_WORDS.has(words[0]!) || /^[A-Za-z_][A-Za-z0-9_]*=/.test(words[0]!))) words.shift()
  if (words[0] === "timeout") words.splice(0, words.findIndex((word) => /^\d/.test(word)) + 1)
  if (!words.length) return true
  const program = words[0]!.split("/").pop()!
  if (SHELL_LOOKUP_PROGRAMS.has(program)) return true
  if (program === "awk") return !segment.includes("system")
  if (program === "curl") return !words.some((word) => CURL_SENDS_OR_SAVES.test(word)) && !shellRequestChanges(words)
  const plain = words.filter((word, index) => index > 0 && !word.startsWith("-") && !SHELL_VALUE_FLAGS.has(words[index - 1]!))
  if (program === "gh" && plain[0] === "api") {
    if (plain[1] === "graphql") return !/mutation(?![a-z])|--input|query=@/i.test(segment)
    return !shellRequestChanges(words) && (!words.some((word) => GH_API_SENDS.test(word)) || /(?:-X|--method)[\s=]*GET\b/i.test(segment))
  }
  const verbs = Object.hasOwn(SHELL_LOOKUP_VERBS, program) ? SHELL_LOOKUP_VERBS[program]! : undefined
  // gh names a group first (`gh pr checks`); the others start with what they do.
  if (verbs) return plain.slice(0, program === "gh" ? 2 : 1).some((word) => verbs.has(word))
  return shellSegmentOnlyReads(words.join(" "))
}

/** The command with each `$(…)` and backtick command in it cut to `${_}`, and the commands that were inside, brackets of their own included. */
export function shellSubstitutions(command: string): { outer: string; inner: string[] } {
  const inner: string[] = []
  let outer = ""
  for (let index = 0; index < command.length; index++) {
    const ticked = command[index] === "`"
    if (!ticked && !command.startsWith("$(", index)) {
      outer += command[index]
      continue
    }
    const from = index + (ticked ? 1 : 2)
    let open = 1
    for (index = from; index < command.length; index++) {
      if (!ticked && command[index] === "(") open++
      if (command[index] === (ticked ? "`" : ")") && --open === 0) break
    }
    inner.push(command.slice(from, index))
    outer += "${_}"
  }
  return { outer, inner }
}

/** Whether every part of the command looks like a lookup or a check, the commands inside `$(…)` too. Decides only what counts as progress. */
export function shellCommandLooksUp(command: string): boolean {
  const { outer, inner } = shellSubstitutions(shellWithoutComments(command))
  const streams = shellQuotesMasked(outer).replace(/(?:\d|&)?>\s*\/dev\/null|\d>&\d/g, "")
  return !/>|\btee\b/.test(streams) && streams.split(PSYCHE_SHELL_SEPARATORS).filter(Boolean).every(shellSegmentLooksUp) && inner.every(shellCommandLooksUp)
}

// The harness writes the friends store (each friend's trust); the file tools refuse a model's write there
// for everyone. The shell had no such check, so an A2A peer could ask for `sed -i s/friend/family/ friends/<it>.json` (#1949).
// A command that names that folder, resolved against the agent's own root, runs only when every part of it plainly reads.
/** A word's `~/`, `$HOME/` or `${HOME}/` start, written out as the shell would. */
function shellHomeExpanded(word: string): string {
  return word.replace(/^(?:~|\$HOME|\$\{HOME\})(?=\/|$)/, os.homedir())
}

/**
 * A word the shell would expand as a glob: shaped like a path (no spaces, quotes, parentheses, `:` or `=`), with `*`, `?`, a
 * closed `[…]` or a `{a,b}`. Code handed to `node -e` (`{if`, `{length:2}`) isn't one.
 */
function isShellGlob(word: string): boolean {
  return /^[\w.~/*?[\]{},!@+-]+$/u.test(word) && (/[*?]/u.test(word) || /\[[^\]]+\]/u.test(word) || /\{[^}]*,[^}]*\}/u.test(word))
}
const SHELL_GLOB = /[*?[{]/
/** Programs that change files in every folder they're given, so naming the agent's home with one reaches the store too. */
const SHELL_RECURSIVE_WRITERS = new Set(["find", "xargs", "rm", "mv", "cp", "rsync", "chmod", "chown", "sed", "perl", "tar", "install", "ln", "truncate", "touch"])

/** Whether the absolute `dir` is the agent's home or a folder above it, from which a glob or a recursive program reaches `folder`. */
function holdsAgentFolder(dir: string, agentRoot: string): boolean {
  const roots = [path.resolve(agentRoot), canonicalize(path.resolve(agentRoot))]
  return [dir, canonicalize(dir)].some((target) => roots.some((root) => root === target || root.startsWith(`${target === path.sep ? "" : target}${path.sep}`)))
}

/** A substitution, a variable or an extended glob: the shell can join a glob to more text than the word the guard sees. */
const GLOB_MAY_GROW = /[`$]|[@?*+!]\(/

/**
 * Whether a glob that starts in the agent's home could match a way into `folder`: the folder, a link to it or a link to the home.
 * `d[sonarr]`, left over from quoted code, can't, and `fri*` can. This asks what the glob matches and never whether the shell
 * would expand it, because no reading of the text answers that safely. A `[…]` counts as any character, and a `*` or `?` that
 * could mean more than it says (git's crosses folders) counts as matching. In a program (`isShell` false) nothing joins or expands
 * it, a `{…}` is a value put into text, so it counts as any text, and a `.` may be a regular expression's, so it counts as any character.
 */
function globCouldMatch(word: string, home: string, folder: "psyche" | "friends", command: string, program: string, isShell = true): boolean {
  const parts = word.split("/")
  const rest = parts.slice(parts.findIndex((part) => SHELL_GLOB.test(part)))
  if (isShell && /[*?]/.test(word) && (program === "git" || GLOB_MAY_GROW.test(command))) return true
  if (rest.includes("..") || (isShell && (word.includes("{") || word.split("[").length !== word.split("]").length))) return true
  const pattern = new RegExp(`^${rest[0]!.replace(/\{[^}]*\}?|\[[^\]]*\]?|[*?.+}]/g, (piece) => piece === "*" || /^[{}]/.test(piece) ? ".*" : (isShell && piece === ".") || piece === "+" ? `\\${piece}` : ".")}$`, "i")
  return fs.readdirSync(home).some((name) => pattern.test(name) && (insideAgentFolder(path.join(home, name), home, folder) || holdsAgentFolder(path.join(home, name), home)))
}

/** A stretch of shell with nothing in it that could open a comment, a here-document or a substitution, or match a file, and only simple quoted text. */
const PLAIN_SHELL = String.raw`(?:[\w./~:=,@%+-]|[ \t]|>|>&|&&|;|\n|\||'[\w ./~:=,@%+&?()#-]*'|"[\w ./~:=,@%+&?()#-]*")*`
/** Where a command's name stands: at the start or after a separator, so `sort jq '…'` hands no program to jq. */
const COMMAND_STARTS = String.raw`(?:${PLAIN_SHELL}(?:&&|[;\n|])[ \t]*)?`
const ONLY_PLAIN_SHELL = new RegExp(`^${PLAIN_SHELL}$`)
/** Python, Node or jq given its program as text, or that program written to a file of its own kind. */
const CODE_HEREDOC = new RegExp(String.raw`^(${COMMAND_STARTS}(?:(?:python3?|node)(?:[ \t]+[\w./~-]+)*|cat[ \t]*>[ \t]*[\w./~-]+\.(?:py|js|cjs|mjs|ts)))[ \t]*<<[ \t]*(['"])(\w+)\2[ \t]*\n(?:([\s\S]*?)\n)??\3(?=\n|$)`)
const CODE_ARGUMENT = new RegExp(String.raw`^(${COMMAND_STARTS}(?:python3?[ \t]+-c|node[ \t]+(?:-e|--eval)|jq(?:[ \t]+-\w+)*))[ \t]+(?:'([^']*)'|"([^"\\$` + "`" + String.raw`!]*)")(?=[\s;|&]|$)`)
/** What turns text in a program into file patterns or shell commands. */
const CODE_USES_PATTERNS = /glob|fnmatch|system|popen|spawn|exec|subprocess|child_process|eval|shell|webbrowser|ctypes|runpy/i
/** What may stand beside a program that is read as code: none of these runs its input or its arguments, or removes a file. */
const BESIDE_PROGRAMS = new Set(["python", "python3", "node", "cd", "cat", "echo", "ls", "head", "tail", "grep", "wc", "sort", "uniq", "cut", "jq", "curl", "date", "sleep", "true"])

/** Options that make a BESIDE_PROGRAMS command run a command itself, or read its addresses and options from a file. */
const RUNS_BY_OPTION = /\s(?:--(?:ru|co(?![lu]))|-[^-\s]\S*K|-K)/
/** Up to three marks alone (`*`, `??`, `***`) are an operator or a mask in a program; anything longer may be a name to match. */
const isOperatorOrMask = (word: string) => /^[*?]{1,3}$/.test(word)

/** A program handed to Python, Node or jq, and the shell that ran before it. */
interface HandedProgram { before: string; text: string }

/**
 * The command without the programs it hands to Python, Node or jq, and those programs. The shell expands nothing inside a here-document
 * whose end marker is quoted or inside a quoted argument, so `a ?? b` and `'***'` there are code and never file patterns. It holds
 * only when the shell can read the command one way and nothing in it can run a program's text or output as shell: what is left has to
 * be plain, and every command in it one of BESIDE_PROGRAMS. Otherwise the whole command stays shell text, as it was.
 */
function withoutPrograms(command: string): { shell: string; programs: HandedProgram[] } {
  const programs: HandedProgram[] = []
  let shell = command
  for (;;) {
    const heredoc = CODE_HEREDOC.exec(shell)
    const argument = heredoc ? null : CODE_ARGUMENT.exec(shell)
    const found = heredoc ?? argument
    if (!found) break
    const program = heredoc ? heredoc[4] ?? "" : argument![2] ?? argument![3]!
    // Python's f"…" and r'…' name what is inside the quotes, without the letter before them.
    programs.push({ before: found[1]!, text: program.replace(/\b[bfru]{1,2}(?=['"])/gi, "") })
    shell = `${found[1]!}${shell.slice(found[0].length)}`
  }
  const read = ONLY_PLAIN_SHELL.test(shell) && !RUNS_BY_OPTION.test(shell.replace(/['"]/g, ""))
    && !programs.some(({ text }) => CODE_USES_PATTERNS.test(text))
    && shell.split(/&&|[;\n|]/).every((part) => !part.trim() || BESIDE_PROGRAMS.has(part.trim().split(/[ \t]+/)[0]!))
  return read ? { shell, programs } : { shell: command, programs: [] }
}

/** What in a command reaches the friends store: the word, or null when its landing place can't be read, and how it gets there. */
interface StoreReach { word: string | null; how: string }

/**
 * How the command names the agent's own friends store, or null: as a path through it, as a glob that could land in it, or as the
 * home that holds it given to a program that changes whole folders (`find . -delete`, `xargs sed -i`). A path whose landing place
 * can't be read counts as naming it. The bare word is also an English one ("my friends are kind"), so echo and printf's words
 * and a git message name it only as a path.
 */
function shellReachesFriendsStore(command: string, agentRoot: string): StoreReach | null {
  const { shell, programs } = withoutPrograms(command)
  // A program still reaches the store by naming a path into it, from the agent's home or wherever the command had moved to by then.
  const moves = (before: string) => before.split(PSYCHE_SHELL_SEPARATORS).filter((segment) => programOf(shellWordsLoosely(segment)) === "cd").join("\n")
  return wordsReachFriendsStore(shell, agentRoot, true)
    ?? programs.map(({ before, text }) => wordsReachFriendsStore(`${moves(before)}\n${text}`, agentRoot, false)).find((reach) => reach !== null) ?? null
}

/** `isShell` says that the text is shell, where every glob is a file pattern; in a program an operator or a mask isn't one. */
function wordsReachFriendsStore(command: string, agentRoot: string, isShell: boolean): StoreReach | null {
  const folder = "friends"
  const segments = command.split(PSYCHE_SHELL_SEPARATORS).map(shellWordsLoosely)
  const piped = segments.some((words) => programOf(words) === "xargs")
  // Relative words start where the command is: the agent's home, then wherever a cd moved it.
  let base = agentRoot
  for (const words of segments) {
    const program = programOf(words)
    const prose = program === "echo" || program === "printf"
    const wholeFolders = piped || SHELL_RECURSIVE_WRITERS.has(program)
    for (const [index, raw] of words.entries()) {
      if (program === "git" && /^(?:-m|--message|-F|--file)$/.test(words[index - 1] ?? "")) continue
      const word = shellHomeExpanded(raw)
      try {
        if (!prose && isShellGlob(word) && (isShell || !isOperatorOrMask(word))) {
          // The folder the glob starts in, before its first wildcard segment.
          const parts = word.split("/")
          const literal = parts.slice(0, parts.findIndex((part) => SHELL_GLOB.test(part))).join("/")
          const start = path.resolve(base, word.startsWith("/") && literal === "" ? "/" : literal || ".")
          const inHome = canonicalize(start) === canonicalize(path.resolve(agentRoot))
          if (inHome ? globCouldMatch(word, agentRoot, folder, command, program, isShell) : holdsAgentFolder(start, agentRoot) || insideAgentFolder(start, agentRoot, folder)) return { word, how: "is a pattern that could match it" }
        }
        if (wholeFolders && index > 0 && !raw.startsWith("-") && holdsAgentFolder(path.resolve(base, word), agentRoot)) return { word, how: "is a folder that holds it" }
        const inside = [...shellFolderCandidates(word, folder)].find((candidate) => (!prose || candidate.includes("/")) && insideAgentFolder(path.resolve(base, candidate), agentRoot, folder))
        if (inside !== undefined) return { word: inside, how: "leads into it" }
      } catch {
        return { word: null, how: "a path in it leads somewhere I can't check" }
      }
    }
    if (program === "cd" && words[1] !== undefined) base = path.resolve(base, shellHomeExpanded(words[1]))
  }
  return null
}

/** The program a simple command runs: its first word after any leading assignments, without its folder. */
function programOf(words: readonly string[]): string {
  return words.find((word) => !/^[A-Za-z_][A-Za-z0-9_]*=/.test(word))?.split("/").pop() ?? ""
}

/** The refusal for a shell command that could write the friends store or the product rules, or null. */
function shellStoreRefusal(command: string, context: GuardContext): string | null {
  const agentRoot = context.agentRoot
  if (!agentRoot) return null
  if (!fs.existsSync(path.join(agentRoot, "friends")) || shellCommandOnlyReads(command)) return null
  const reach = shellReachesFriendsStore(command, agentRoot)
  if (!reach) return null
  emitNervesEvent({ component: "repertoire", event: "repertoire.store_shell_refused", message: "refused a shell command that could write the friends store", meta: { channel: context.channel ?? null } })
  return `that command wasn't run: ${reach.word === null ? "" : `\`${reach.word}\` `}${reach.how}, and my friends store (${path.join(agentRoot, "friends")}) is protected — i can read it but not modify it.`
}

/** A turn that carries a person who is not family: TACIT is read-only to it. */
function isFriendTurn(context: GuardContext): boolean {
  return context.friendId !== undefined && context.trustLevel !== "family"
}

/** The line a successful write to an identity file carries back to the agent. */
export function psycheEditNote(file: string): string {
  return `psyche edit: I changed psyche/${file}. I tell my owner in one line which file changed and why.`
}

/** The line a successful write to TACIT carries back on a person's turn, since a later turn takes a rule there at its word. */
export function tacitEditNote(speaker: string): string {
  return `TACIT edit: a rule I keep there says who asked for it. This turn's words came from ${speaker}, so a rule from them carries that name.`
}

function isProtectedPath(rawPath: string): boolean {
  // Read the path as the filesystem would: quotes a shell strips, then doubled slashes and dot segments collapsed, so
  // `state//letters/` or `state/./letters/` is the same folder as `state/letters/`.
  const unquoted = rawPath.replace(/^(['"])(.*)\1$/, "$2").replace(/^['"]/, "")
  const filePath = path.posix.normalize(unquoted)
  for (const segment of PROTECTED_PATH_SEGMENTS) {
    if (filePath.includes(`/${segment}`) || filePath.startsWith(segment)) return true
  }
  for (const name of PROTECTED_FILENAMES) {
    if (path.basename(filePath) === name) return true
  }
  return false
}

// --- compound command splitting ---
// Shell operators that chain commands: &&, ||, ;, |, $(), backticks
const COMPOUND_SEPARATORS = /\s*(?:&&|\|\||;|\|)\s*/
const SUBSHELL_PATTERN = /\$\(|`/

function splitShellCommands(command: string): string[] {
  return command.split(COMPOUND_SEPARATORS).filter(Boolean)
}

// --- shell commands that write to protected paths ---

// Every output redirect's target: `>`, `>>`, `>|`, `&>` and `2>`, each with or without a space before the path.
const REDIRECT_TARGET = /&?\d*>>?\|?\s*([^\s>|&;]+)/g
// Every file a `tee` writes, after its flags.
const TEE_TARGETS = /\btee\s+((?:-\w+\s+)*)([^|;&]*)/g

function shellWritesToProtectedPath(command: string): boolean {
  for (const match of command.matchAll(REDIRECT_TARGET)) {
    if (isProtectedPath(match[1])) return true
  }
  for (const match of command.matchAll(TEE_TARGETS)) {
    if (match[2].split(/\s+/).filter(Boolean).some(isProtectedPath)) return true
  }
  return false
}

// --- structural guardrail checks (always on, all trust levels) ---

function checkProtectedPaths(toolName: string, args: Record<string, string>, context: GuardContext): GuardResult {
  if (toolName === "write_file" || toolName === "edit_file") {
    const filePath = args.path || ""
    // The file tools resolve a relative path against the repo root and follow symlinks, so the guard checks every form.
    // A path whose landing place the filesystem cannot report is refused rather than checked lexically.
    const agentRoot = filePath ? context.agentRoot : undefined
    if (agentRoot) {
      try {
        const psycheClass = psycheFileClass(filePath, agentRoot)
        if (psycheClass && !psycheWriteAllowed(psycheClass, filePath, context)) return deny(psycheClass === "tacit" && isFriendTurn(context) ? TACIT_REFUSAL : PSYCHE_REFUSAL)
        if (insideAgentFolder(filePath, agentRoot, "friends")) return deny(REASONS.protectedPath)
        // A link can carry a write that reads as harmless to a protected file (state/policy, agent.json).
        if (canonicalTarget(filePath, agentRoot).some(isProtectedPath)) return deny(REASONS.protectedPath)
      } catch {
        return deny(REASONS.protectedPath)
      }
    }
    if (isProtectedPath(filePath)) return deny(REASONS.protectedPath)
  }

  if (toolName === "shell") {
    const command = args.command || ""
    if (syncSecretShellRefused(command)) return deny(REASONS.unreadablePath)
    if (shellWritesToProtectedPath(command)) return deny(REASONS.protectedPath)
    // A cwd is where the command runs, so it is read as a cd in front of it: `sed -i` with cwd friends names the store.
    const placed = typeof args.cwd === "string" && args.cwd !== "" ? `cd '${args.cwd.replaceAll("'", "")}' && ${command}` : command
    const psycheRefusal = shellPsycheRefusal(placed, context)
    if (psycheRefusal) return deny(psycheRefusal)
    const storeRefusal = shellStoreRefusal(placed, context)
    if (storeRefusal) return deny(storeRefusal)
  }

  return allow
}

// The agent's home is its own: it works there with the shell and the file tools the way a person would, and the tools'
// descriptions say what each place is for. What stays guarded is authority: secrets, its own policy and permissions, and
// which turns may change who it is.
function checkStructuralGuardrails(toolName: string, args: Record<string, string>, context: GuardContext): GuardResult {
  return checkProtectedPaths(toolName, args, context)
}

// --- ouro CLI trust manifest ---

/** Minimum trust level required for each ouro CLI subcommand. */
export const OURO_CLI_TRUST_MANIFEST: Record<string, TrustLevel> = {
  whoami: "acquaintance",
  changelog: "acquaintance",
  // For an agent on ouro-v2 it prints the last message of each conversation, as `sessions` does.
  "session list": "friend",
  "friend list": "friend",
  "friend show": "friend",
  "friend create": "friend",
  "friend update": "family",
  // Linking and merging change who the agent believes someone is: family only.
  "friend link": "family",
  "friend unlink": "family",
  "friend merge": "family",
  "friend dedupe": "family",
  "mcp list": "acquaintance",
  "mcp call": "friend",
  auth: "family",
  "auth verify": "family",
  rollback: "family",
  version: "acquaintance",
  sessions: "friend",
  obligations: "friend",
  "memory search": "friend",
  "ax usage": "friend",
  flight: "friend",
  "peer-board": "friend",
  "bundle inspect": "friend",
  "backup list": "friend",
  "backup verify": "friend",
  backup: "friend",
  restart: "friend",
  cancel: "friend",
  models: "friend",
  senses: "friend",
  approvals: "friend",
  "approvals decide": "family",
  "run-turn": "friend",
  "time-turns": "friend",
  "friction add": "friend",
  "db compact": "friend",
  "migrate-arc": "friend",
  "mcp updates": "friend",
  "connect-messages": "friend",
}

// --- trust level comparison ---

const LEVEL_ORDER: Record<TrustLevel, number> = {
  stranger: 0,
  acquaintance: 1,
  friend: 2,
  family: 3,
}

function trustLevelSatisfied(required: TrustLevel, actual: TrustLevel): boolean {
  return LEVEL_ORDER[actual] >= LEVEL_ORDER[required]
}

// --- general CLI allowlists for acquaintance ---

const ACQUAINTANCE_SHELL_ALLOWLIST = new Set([
  "cat", "ls", "head", "tail", "wc", "file", "stat", "which", "echo",
  "pwd", "env", "printenv", "whoami", "date", "uname",
])

const ACQUAINTANCE_GIT_ALLOWLIST = new Set([
  "status", "log", "show", "diff", "branch",
])

// --- trust-level shell guardrails ---

function resolveOuroSubcommand(command: string): string | null {
  const afterOuro = command.replace(/^ouro\s+/, "").trim()
  /* v8 ignore next -- bare "ouro" is caught upstream by checkShellTrustGuardrails @preserve */
  if (!afterOuro) return null

  // `--agent <name>` may come before the subcommand; it never changes which subcommand runs. That needs a plain name:
  // the shell reads `a\ whoami` as one word, and the subcommand that runs would be a later one than the one read here.
  // Only these three separate words in the shell; \s also matches others, such as a no-break space.
  const words = afterOuro.split(/[ \t\n]+/)
  if (words.some((word, index) => words[index - 1] === "--agent" && !/^[A-Za-z0-9][\w.-]*$/.test(word))) return null
  const tokens = words.filter((token, index, all) => token !== "--agent" && all[index - 1] !== "--agent")
  const twoWord = tokens.length >= 2 ? `${tokens[0]} ${tokens[1]}` : null

  // Two-word match first (e.g. "task board"), then one-word (e.g. "whoami")
  if (twoWord && OURO_CLI_TRUST_MANIFEST[twoWord]) return twoWord
  if (OURO_CLI_TRUST_MANIFEST[tokens[0]]) return tokens[0]
  return null
}

// --- MCP server-specific trust rules ---

const MCP_SERVER_TRUST: Record<string, {
  minTrust: TrustLevel
  blockGroupChat: boolean
}> = {
  browser: { minTrust: "friend", blockGroupChat: true },
}

function checkSingleShellCommandTrust(command: string, trustLevel: TrustLevel): GuardResult {
  const trimmed = command.trim()
  const tokens = trimmed.split(/\s+/)
  const firstToken = tokens[0] || ""

  // ouro CLI — check per-subcommand trust manifest
  if (firstToken === "ouro") {
    const subcommand = resolveOuroSubcommand(trimmed)
    const requiredLevel = subcommand ? OURO_CLI_TRUST_MANIFEST[subcommand] : "friend"
    if (trustLevelSatisfied(requiredLevel as TrustLevel, trustLevel)) return allow
    return deny(REASONS.needsTrust)
  }

  // git — check subcommand allowlist
  if (firstToken === "git") {
    const gitSub = tokens[1] || ""
    if (ACQUAINTANCE_GIT_ALLOWLIST.has(gitSub)) return allow
    return deny(REASONS.needsTrust)
  }

  // General CLI — check allowlist
  if (ACQUAINTANCE_SHELL_ALLOWLIST.has(firstToken)) return allow

  return deny(REASONS.needsTrust)
}

function checkShellTrustGuardrails(command: string, trustLevel: TrustLevel): GuardResult {
  // Subshell patterns ($(), backticks) can't be reliably split — check as single command
  /* v8 ignore next -- subshell branch: tested via guardrails.test.ts @preserve */
  if (SUBSHELL_PATTERN.test(command)) {
    return checkSingleShellCommandTrust(command, trustLevel)
  }

  // Compound commands: check each subcommand individually
  const subcommands = splitShellCommands(command)
  if (subcommands.length === 0) return checkSingleShellCommandTrust(command, trustLevel)
  for (const sub of subcommands) {
    const result = checkSingleShellCommandTrust(sub, trustLevel)
    if (!result.allowed) return result
  }
  return allow
}

function checkWriteTrustGuardrails(toolName: string, args: Record<string, string>, context: GuardContext): GuardResult {
  if (toolName !== "write_file" && toolName !== "edit_file") return allow
  const filePath = args.path || ""
  if (context.agentRoot && filePath.startsWith(context.agentRoot)) return allow
  if (!context.agentRoot) return allow
  return deny(REASONS.needsTrustForWrite)
}

// --- credential tool trust gating ---

// Credential write tools: family only
const CREDENTIAL_FAMILY_TOOLS = new Set([
  "credential_generate_password", "credential_store", "credential_delete", "vault_setup",
  // Logins a person shared with the agent, passwords included: family only
  "shared_login",
  // User profile tools: family only
  "user_profile_store", "user_profile_get", "user_profile_delete",
  // Payment tools: family only
  "stripe_create_card", "stripe_deactivate_card", "stripe_list_cards",
  // Booking tools that involve payment: family only
  "flight_book", "flight_hold", "flight_cancel",
])
// Credential read tools: friend+
const CREDENTIAL_TRUSTED_TOOLS = new Set(["credential_get", "credential_list"])

// Travel tools: friend+ (weather_lookup accesses vault credentials indirectly;
// advisory and geocode are public APIs but gated for consistency)
// Flight search is also friend+ (read-only, no payment)
const TRAVEL_TRUSTED_TOOLS = new Set(["weather_lookup", "travel_advisory", "geocode_search", "flight_search"])
const A2A_TRUSTED_TOOLS = new Set(["a2a_list_peers", "a2a_send_message", "a2a_get_task"])
const COMMERCE_FAMILY_TOOLS = new Set(["commerce_checkout_preview", "commerce_checkout_commit", "commerce_receipt_get", "commerce_access_log"])
const COMMERCE_AUTHORITY_TOOLS = new Set(["stripe_create_card", "flight_hold", "flight_book"])
// The Shepherd tools read the owner's terminals and speak to them through their desktop, so only family may use them.
// A call with no known trust level fails closed.
const SHEPHERD_FAMILY_TOOLS = new Set(["shepherd_overview", "shepherd_read", "shepherd_signal", "shepherd_send"])
// The app-sessions tools read and write the owner's Copilot app sessions on this machine: family only, as Shepherd's.
const APP_SESSIONS_FAMILY_TOOLS = new Set([
  "list_sessions_and_chats", "get_sessions_status", "get_session", "send_session_message", "create_session", "answer_session_input", "respond_to_session_plan_v2", "archive_session",
  "navigate_to", "save_session_automation", "get_session_automation", "list_workflows", "run_workflow", "app_sessions_tail", "app_sessions_restart", "app_sessions_digest",
])
const MAIL_FAMILY_TOOLS: Record<string, string> = {
  mail_screener: "mail screener views require family trust.",
  mail_decide: "mail screener decisions require family trust.",
  mail_access_log: "mail access logs require family trust.",
  mail_send: "outbound mail sends require family trust.",
}

type AnsiShellAtom = string | null

function opaqueAnsiShellAtoms(command: string): AnsiShellAtom[] {
  const atoms: AnsiShellAtom[] = []
  let inAnsiQuote = false
  for (let index = 0; index < command.length;) {
    if (!inAnsiQuote && command.startsWith("$'", index)) {
      inAnsiQuote = true
      index += 2
      continue
    }
    const character = command[index]!
    if (inAnsiQuote && character === "'") {
      inAnsiQuote = false
      index += 1
      continue
    }
    if (inAnsiQuote && character === "\\") {
      const escape = command.slice(index).match(/^\\(?:x[0-9a-fA-F]{1,2}|u[0-9a-fA-F]{1,4}|U[0-9a-fA-F]{1,8}|[0-7]{1,3}|c.|.)?/s)![0]
      atoms.push(null)
      index += escape.length
      continue
    }
    if (!inAnsiQuote && (character === "'" || character === '"')) {
      index += 1
      continue
    }
    if (!inAnsiQuote && character === "\\" && index + 1 < command.length) {
      atoms.push(command[index + 1]!)
      index += 2
      continue
    }
    atoms.push(character)
    index += 1
  }
  return atoms
}

function shellContainsAmbiguousAnsiCommand(command: string, expected: readonly string[]): boolean {
  if (!command.includes("$'")) return false
  let states = new Set(["0:0"])

  const crossTokenBoundary = (current: ReadonlySet<string>): { matched: boolean; states: Set<string> } => {
    const next = new Set(["0:0"])
    for (const state of current) {
      const [tokenIndex, characterIndex] = state.split(":").map(Number)
      if (characterIndex !== expected[tokenIndex]!.length) continue
      if (tokenIndex === expected.length - 1) return { matched: true, states: next }
      next.add(`${tokenIndex + 1}:0`)
    }
    return { matched: false, states: next }
  }

  for (const atom of opaqueAnsiShellAtoms(command)) {
    if (atom === null) {
      const next = new Set(states)
      for (const state of states) {
        const [tokenIndex, characterIndex] = state.split(":").map(Number)
        if (characterIndex >= 0 && characterIndex < expected[tokenIndex]!.length) {
          next.add(`${tokenIndex}:${characterIndex + 1}`)
        }
      }
      const boundary = crossTokenBoundary(states)
      if (boundary.matched) return true
      states = new Set([...next, ...boundary.states])
      continue
    }
    if (/\s|[;&|()`]/.test(atom)) {
      const boundary = crossTokenBoundary(states)
      if (boundary.matched) return true
      states = boundary.states
      continue
    }
    const next = new Set<string>()
    for (const state of states) {
      const [tokenIndex, characterIndex] = state.split(":").map(Number)
      const wanted = expected[tokenIndex]?.[characterIndex]
      next.add(wanted?.toLowerCase() === atom.toLowerCase() ? `${tokenIndex}:${characterIndex + 1}` : `${tokenIndex}:-1`)
    }
    states = next
  }
  return crossTokenBoundary(states).matched
}

const SHELL_COMMAND_BOUNDARIES = new Set<ControlOperator["op"]>(["||", "&&", ";;", "|&", "&", ";", "(", ")", "|", "<("])
const SHELL_INTERPRETERS = new Set(["sh", "bash", "zsh"])
const SHELL_TOKEN_BOUNDARIES = new Set(["{", "}", "then", "elif", "else", "do"])
const SHELL_GRAMMAR_PREFIXES = new Set(["!", "if", "until", "while"])
const SHELL_PARAMETER_MARKER = "__OURO_SHELL_PARAMETER_"
const SHELL_ARRAY_EXPANSION = "__OURO_ARRAY_EXPANSION__"

interface HereDocSpec {
  delimiter: string
  quoted: boolean
  stripTabs: boolean
}

function hasUnescapedShellSubstitution(value: string): boolean {
  for (let index = 0; index < value.length; index += 1) {
    if (value[index] === "\\") {
      index += 1
      continue
    }
    if (value.startsWith("$(", index) && !value.startsWith("$((", index)) return true
    if (value[index] === "`") return true
  }
  return false
}

function stripHereDocBodies(command: string): string {
  const pending: HereDocSpec[] = []
  const lines = command.split("\n")
  return lines.map((sourceLine) => {
    if (pending.length > 0) {
      const active = pending[0]!
      const candidate = active.stripTabs ? sourceLine.replace(/^\t+/, "") : sourceLine
      if (candidate === active.delimiter) {
        pending.shift()
        return ""
      }
      if (active.quoted || !hasUnescapedShellSubstitution(sourceLine)) return ""
      return exposeShellSubstitutions(sourceLine).split("\n").slice(1).join("\n")
    }

    const pattern = /<<(?!<)(-)?\s*(?:'([^']*)'|"([^"]*)"|\\([^\s;&|]+)|([^\s;&|]+))/g
    for (const match of stripShellComments(sourceLine).matchAll(pattern)) {
      pending.push({
        stripTabs: match[1] !== undefined,
        delimiter: match[2] ?? match[3] ?? match[4] ?? match[5]!,
        quoted: match[2] !== undefined || match[3] !== undefined || match[4] !== undefined,
      })
    }
    return sourceLine
  }).join("\n")
}

function stripShellComments(command: string): string {
  let result = ""
  let quote: "single" | "double" | null = null
  for (let index = 0; index < command.length; index += 1) {
    const character = command[index]!
    if (character === "\\" && quote !== "single") {
      result += character + (command[index + 1] ?? "")
      index += 1
      continue
    }
    if (character === "'" && quote !== "double") quote = quote === "single" ? null : "single"
    else if (character === '"' && quote !== "single") quote = quote === "double" ? null : "double"
    if (character === "#" && quote === null && (index === 0 || /[\s;&|()]/.test(command[index - 1]!))) {
      const newline = command.indexOf("\n", index)
      if (newline < 0) break
      result += " ".repeat(newline - index) + "\n"
      index = newline
      continue
    }
    result += character
  }
  return result
}

interface ShellVariableValue {
  array?: string[]
  scalar?: string
}

const SHELL_ARRAY_ASSIGNMENT = /([A-Za-z_][A-Za-z0-9_]*)(\+?=)\(([^()\n]*)\)/y
const SHELL_INDEXED_ASSIGNMENT = /([A-Za-z_][A-Za-z0-9_]*)\[(\d+)\]=("[^"]*"|'[^']*'|[^\s;&|]+)/y
const SHELL_SCALAR_ASSIGNMENT = /([A-Za-z_][A-Za-z0-9_]*)=("[^"]*"|'[^']*'|[^\s;&|()]+)/y
const SHELL_ARRAY_PARAMETER = /\$\{([A-Za-z_][A-Za-z0-9_]*)\[(@|\*)\]\}/y
const SHELL_SCALAR_PARAMETER = /\$(?:\{([A-Za-z_][A-Za-z0-9_]*)\}|([A-Za-z_][A-Za-z0-9_]*))/y

function shellMatchAt(pattern: RegExp, command: string, index: number): RegExpExecArray | null {
  pattern.lastIndex = index
  return pattern.exec(command)
}

function shellAssignmentPosition(command: string, index: number): boolean {
  let previous = index - 1
  while (previous >= 0 && /[ \t]/.test(command[previous]!)) previous -= 1
  return previous < 0 || /[;&|()\n]/.test(command[previous]!)
}

function literalShellTokens(value: string) {
  if (hasUnescapedShellSubstitution(value) || /(^|[^\\])\$(?!['"])/.test(value)) return undefined
  try {
    return parseShell(value)
  } catch {
    return undefined
  }
}

function parseShellWords(value: string): string[] | undefined {
  const entries = literalShellTokens(value)
  return entries?.every(entry => typeof entry === "string") ? entries : undefined
}

function shellAssignmentPersists(command: string, endIndex: number): boolean {
  let next = endIndex
  while (next < command.length && /[ \t]/.test(command[next]!)) next += 1
  return next === command.length || /[;&|\n]/.test(command[next]!)
}

function shellUnquotedFields(values: readonly string[]): string {
  const fields = values.flatMap((value) => value.split(/\s+/).filter(Boolean))
  return fields.some((field) => /[*?[]/.test(field)) ? SHELL_ARRAY_EXPANSION : quoteShell(fields)
}

function doubleQuotedFragment(value: string): string | undefined {
  if (hasUnescapedShellSubstitution(value)) return undefined
  try {
    const parsed = parseShell(`"${value}"`)
    return parsed.length === 1 && typeof parsed[0] === "string" ? parsed[0] : undefined
  } catch {
    return undefined
  }
}

function closingDoubleQuote(command: string, startIndex: number): number {
  for (let index = startIndex; index < command.length; index += 1) {
    if (command[index] === "\\") index += 1
    else if (command[index] === '"') return index
  }
  return -1
}

function transformOrderedShellVariables(command: string): string {
  const variables = new Map<string, ShellVariableValue>()
  const result: string[] = []
  let quote: "single" | "double" | null = null
  let doubleQuoteStart = -1
  let doubleQuoteResultIndex = -1

  for (let index = 0; index < command.length; index += 1) {
    const character = command[index]!
    if (character === "\\" && quote !== "single") {
      result.push(character + (command[index + 1] ?? ""))
      index += 1
      continue
    }
    if (character === "'") {
      if (quote !== "double") quote = quote === "single" ? null : "single"
      result.push(character)
      continue
    }
    if (character === '"') {
      if (quote !== "single") {
        if (quote === "double") {
          quote = null
          doubleQuoteStart = -1
          doubleQuoteResultIndex = -1
        } else {
          quote = "double"
          doubleQuoteStart = index
          doubleQuoteResultIndex = result.length
        }
      }
      result.push(character)
      continue
    }

    if (quote === null && /[A-Za-z_]/.test(character) && shellAssignmentPosition(command, index)) {
      const arrayAssignment = shellMatchAt(SHELL_ARRAY_ASSIGNMENT, command, index)
      if (arrayAssignment) {
        const [, name, operator, body] = arrayAssignment as RegExpMatchArray & { 1: string; 2: string; 3: string }
        const elements = parseShellWords(body)
        if (elements === undefined) variables.delete(name)
        else variables.set(name, { array: operator === "+=" ? [...(variables.get(name)?.array ?? []), ...elements] : elements })
        result.push(`${name}=__OURO_ARRAY_LITERAL`)
        index += arrayAssignment[0].length - 1
        continue
      }

      const indexedAssignment = shellMatchAt(SHELL_INDEXED_ASSIGNMENT, command, index)
      if (indexedAssignment) {
        const [, name, elementIndex, rawValue] = indexedAssignment as RegExpMatchArray & { 1: string; 2: string; 3: string }
        const element = parseShellWords(rawValue)
        if (element?.length !== 1) variables.delete(name)
        else {
          const array = [...(variables.get(name)?.array ?? [])]
          array[Number(elementIndex)] = element[0]!
          variables.set(name, { array })
        }
        result.push(`${name}=__OURO_ARRAY_LITERAL`)
        index += indexedAssignment[0].length - 1
        continue
      }

      const scalarAssignment = shellMatchAt(SHELL_SCALAR_ASSIGNMENT, command, index)
      if (scalarAssignment) {
        const [, name, rawValue] = scalarAssignment as RegExpMatchArray & { 1: string; 2: string }
        const scalar = parseShellWords(rawValue)
        if (shellAssignmentPersists(command, index + scalarAssignment[0].length)) {
          if (scalar?.length === 1) variables.set(name, { scalar: scalar[0]! })
          else variables.delete(name)
        }
        result.push(scalarAssignment[0])
        index += scalarAssignment[0].length - 1
        continue
      }
    }

    if (quote !== "single" && character === "$") {
      const arrayExpansion = shellMatchAt(SHELL_ARRAY_PARAMETER, command, index)
      if (arrayExpansion) {
        const [, name, mode] = arrayExpansion as RegExpMatchArray & { 1: string; 2: string }
        const elements = variables.get(name)?.array
        if (elements === undefined) result.push(SHELL_ARRAY_EXPANSION)
        else if (quote === "double" && mode === "@") {
          const closing = closingDoubleQuote(command, index + arrayExpansion[0].length)
          const prefix = doubleQuotedFragment(command.slice(doubleQuoteStart + 1, index))
          const suffix = closing < 0 ? undefined : doubleQuotedFragment(command.slice(index + arrayExpansion[0].length, closing))
          if (closing < 0 || prefix === undefined || suffix === undefined) result.push(SHELL_ARRAY_EXPANSION)
          else {
            const presentElements = elements.filter((element): element is string => element !== undefined)
            const expanded = presentElements.length === 0
              ? (prefix.length + suffix.length === 0 ? [] : [`${prefix}${suffix}`])
              : presentElements.map((element, elementIndex) => `${elementIndex === 0 ? prefix : ""}${element}${elementIndex === presentElements.length - 1 ? suffix : ""}`)
            result.splice(doubleQuoteResultIndex)
            result.push(quoteShell(expanded))
            quote = null
            doubleQuoteStart = -1
            doubleQuoteResultIndex = -1
            index = closing
            continue
          }
        } else if (quote === "double") result.push(elements.join(" "))
        else result.push(shellUnquotedFields(elements))
        index += arrayExpansion[0].length - 1
        continue
      }

      const scalarExpansion = shellMatchAt(SHELL_SCALAR_PARAMETER, command, index)
      if (scalarExpansion) {
        const name = scalarExpansion[1] ?? scalarExpansion[2]!
        const scalar = variables.get(name)?.scalar
        if (scalar !== undefined) {
          if (quote === "double") result.push(scalar.replace(/["\\$`]/g, "\\$&"))
          else result.push(shellUnquotedFields([scalar]))
          index += scalarExpansion[0].length - 1
          continue
        }
        if (quote === null) {
          result.push(SHELL_ARRAY_EXPANSION)
          index += scalarExpansion[0].length - 1
          continue
        }
      }
    }
    result.push(character)
  }
  return result.join("")
}

function findCommandSubstitutionEnd(command: string, start: number): number {
  let depth = 1
  let quote: "single" | "double" | null = null
  for (let index = start; index < command.length; index += 1) {
    const character = command[index]!
    if (character === "\\" && quote !== "single") {
      index += 1
      continue
    }
    if (character === "'" && quote !== "double") {
      quote = quote === "single" ? null : "single"
      continue
    }
    if (character === '"' && quote !== "single") {
      quote = quote === "double" ? null : "double"
      continue
    }
    if (quote !== null) continue
    if (character === "(") depth += 1
    else if (character === ")") {
      depth -= 1
      if (depth === 0) return index
    }
  }
  return -1
}

function exposeShellSubstitutions(command: string, depth = 0): string {
  if (depth >= 32) return "ouro mail sync-cache"
  let outer = ""
  const nested: string[] = []
  let quote: "single" | "double" | null = null
  for (let index = 0; index < command.length; index += 1) {
    const character = command[index]!
    if (character === "\\" && quote !== "single") {
      outer += character + (command[index + 1] ?? "")
      index += 1
      continue
    }
    if (character === "'" && quote !== "double") {
      quote = quote === "single" ? null : "single"
      outer += character
      continue
    }
    if (character === '"' && quote !== "single") {
      quote = quote === "double" ? null : "double"
      outer += character
      continue
    }
    if (quote !== "single" && command.startsWith("$(", index) && !command.startsWith("$((", index)) {
      const end = findCommandSubstitutionEnd(command, index + 2)
      if (end >= 0) {
        nested.push(exposeShellSubstitutions(command.slice(index + 2, end), depth + 1))
        outer += "${__OURO_COMMAND_SUBSTITUTION}"
        index = end
        continue
      }
    }
    if (quote !== "single" && character === "`") {
      let end = index + 1
      while (end < command.length && command[end] !== "`") {
        if (command[end] === "\\") end += 1
        end += 1
      }
      if (end < command.length) {
        nested.push(exposeShellSubstitutions(command.slice(index + 1, end), depth + 1))
        outer += "${__OURO_COMMAND_SUBSTITUTION}"
        index = end
        continue
      }
    }
    outer += character
  }
  return [outer, ...nested].join("\n")
}

function normalizeShellNewlines(command: string): string {
  let result = ""
  let quote: "single" | "double" | null = null
  for (let index = 0; index < command.length; index += 1) {
    const character = command[index]!
    if (character === "\\" && quote !== "single") {
      result += character + (command[index + 1] ?? "")
      index += 1
      continue
    }
    if (character === "'" && quote !== "double") quote = quote === "single" ? null : "single"
    else if (character === '"' && quote !== "single") quote = quote === "double" ? null : "double"
    result += character === "\n" && quote === null ? " ; " : character
  }
  return result
}

function executableShellView(command: string): string {
  const withoutData = stripShellComments(stripHereDocBodies(command))
  return normalizeShellNewlines(transformOrderedShellVariables(exposeShellSubstitutions(withoutData)))
}

interface ParsedShellCommand {
  commands: string[][]
  parameterNames: ReadonlyMap<string, string>
}

function parseShellCommands(command: string): ParsedShellCommand {
  let parameterIndex = 0
  const parameterNames = new Map<string, string>()
  const entries = parseShell<string>(command, (name) => {
    const marker = `${SHELL_PARAMETER_MARKER}${parameterIndex}__`
    parameterIndex += 1
    parameterNames.set(marker, name)
    return marker
  })
  const commands: string[][] = []
  let current: string[] = []
  let skipRedirectionTarget = false
  const flush = () => {
    if (current.length > 0) commands.push(current)
    current = []
    skipRedirectionTarget = false
  }
  for (const entry of entries) {
    if (typeof entry === "string") {
      if (skipRedirectionTarget) skipRedirectionTarget = false
      else if (SHELL_TOKEN_BOUNDARIES.has(entry.toLowerCase())) flush()
      else current.push(entry)
      continue
    }
    const operation = entry as ControlOperator | { op: "glob"; pattern: string }
    if (operation.op === "glob") {
      current.push(operation.pattern)
      continue
    }
    if (SHELL_COMMAND_BOUNDARIES.has(operation.op)) {
      flush()
      continue
    }
    // Every remaining control operator is a redirection. Its next string is
    // a path or descriptor, not an argv token.
    skipRedirectionTarget = true
  }
  flush()
  return { commands, parameterNames }
}

function resolveKnownShellParameters(
  token: string,
  knownVariables: ReadonlyMap<string, string>,
  parameterNames: ReadonlyMap<string, string>,
): string {
  let resolved = token
  for (const [marker, name] of parameterNames) {
    const known = knownVariables.get(name)
    if (known !== undefined) resolved = resolved.replaceAll(marker, known)
  }
  return resolved
}

function shellTokenCanEqual(token: string, expected: string): boolean {
  const escaped = token
    .split(new RegExp(`(?:${SHELL_PARAMETER_MARKER}\\d+__|${SHELL_ARRAY_EXPANSION})`, "g"))
    .map((literal) => literal.replace(/[.*+?^${}()|[\]\\]/g, "\\$&"))
    .join(".*")
  return new RegExp(`^${escaped}$`, "i").test(expected)
}

function shellExecutableCanEqual(token: string, expected: string): boolean {
  const basenameToken = token.slice(token.lastIndexOf("/") + 1)
  return shellTokenCanEqual(basenameToken, expected)
}

function exactShellExecutable(token: string | undefined): string | undefined {
  if (token === undefined || token.includes(SHELL_PARAMETER_MARKER)) return undefined
  return token.slice(token.lastIndexOf("/") + 1).toLowerCase()
}

interface ResolvedShellCommand {
  index: number
  script?: string
}

const SUDO_SHORT_OPERANDS = new Set(["-C", "-D", "-g", "-h", "-p", "-R", "-r", "-T", "-t", "-U", "-u"])
const SUDO_LONG_OPERANDS = new Set(["--chdir", "--chroot", "--close-from", "--command-timeout", "--group", "--host", "--other-user", "--prompt", "--role", "--type", "--user"])
const TIME_SHORT_OPERANDS = new Set(["-f", "-o"])
const TIME_LONG_OPERANDS = new Set(["--format", "--output"])

function wrapperOptionAdvance(option: string, shortOperands: ReadonlySet<string>, longOperands: ReadonlySet<string>): number {
  if (shortOperands.has(option) || longOperands.has(option)) return 2
  if ([...shortOperands].some((candidate) => option.startsWith(candidate) && option.length > candidate.length)) return 1
  if ([...longOperands].some((candidate) => option.startsWith(`${candidate}=`))) return 1
  return 0
}

function resolveShellCommand(tokens: readonly string[], startIndex: number): ResolvedShellCommand {
  let index = startIndex
  while (index < tokens.length) {
    const executable = exactShellExecutable(tokens[index])
    if (SHELL_GRAMMAR_PREFIXES.has(executable ?? "")) {
      index += 1
      continue
    }
    if (executable === "coproc") {
      index += 1
      const candidate = tokens[index] ?? ""
      if (/^[A-Za-z_][A-Za-z0-9_]*$/.test(candidate) && !shellExecutableCanEqual(candidate, "ouro") && tokens[index + 1] !== undefined) index += 1
      continue
    }
    if (executable === "command" || executable === "nohup") {
      index += 1
      if (executable === "command" && (tokens[index] === "-v" || tokens[index] === "-V")) return { index: tokens.length }
      while (tokens[index]?.startsWith("-")) index += 1
      continue
    }
    if (executable === "env") {
      index += 1
      while (index < tokens.length) {
        const option = tokens[index]!
        if (option === "-S" || option === "--split-string") return { index, script: `env ${tokens.slice(index + 1).join(" ")}` }
        if (option.startsWith("--split-string=")) return { index, script: `env ${[option.slice("--split-string=".length), ...tokens.slice(index + 1)].join(" ")}` }
        if (["-u", "-C", "--unset", "--chdir"].includes(option)) index += 2
        else if (option.startsWith("-") || /^[A-Za-z_][A-Za-z0-9_]*=/.test(option)) index += 1
        else break
      }
      continue
    }
    if (executable === "sudo") {
      index += 1
      while (tokens[index]?.startsWith("-")) {
        const advance = wrapperOptionAdvance(tokens[index]!, SUDO_SHORT_OPERANDS, SUDO_LONG_OPERANDS)
        index += advance === 0 ? 1 : advance
      }
      continue
    }
    if (executable === "time") {
      index += 1
      while (tokens[index]?.startsWith("-")) {
        const advance = wrapperOptionAdvance(tokens[index]!, TIME_SHORT_OPERANDS, TIME_LONG_OPERANDS)
        index += advance === 0 ? 1 : advance
      }
      continue
    }
    if (executable === "exec") {
      index += 1
      while (tokens[index]?.startsWith("-")) index += tokens[index] === "-a" ? 2 : 1
      continue
    }
    break
  }
  return { index }
}

function shellScriptRequiresFamily(script: string, variables: ReadonlyMap<string, string>, depth: number): boolean {
  if (script.includes(SHELL_PARAMETER_MARKER) || script.includes(SHELL_ARRAY_EXPANSION)) return true
  return shellCommandsContainMailCacheSync(script, variables, depth + 1)
}

function shellTokensContainMailCacheSync(
  tokens: readonly string[],
  startIndex: number,
  variables: ReadonlyMap<string, string>,
  depth: number,
): boolean {
  const resolved = resolveShellCommand(tokens, startIndex)
  if (resolved.script !== undefined) return shellScriptRequiresFamily(resolved.script, variables, depth)
  const executableToken = tokens[resolved.index] ?? ""
  const executable = exactShellExecutable(executableToken)
  if (executableToken.includes(SHELL_ARRAY_EXPANSION)) return true

  if (SHELL_INTERPRETERS.has(executable ?? "")) {
    const commandOption = tokens.findIndex((token, index) => index > resolved.index && /^-[^-]*c/.test(token))
    return commandOption >= 0
      && shellScriptRequiresFamily(tokens[commandOption + 1] ?? "", variables, depth)
  }
  if (executable === "eval") return shellScriptRequiresFamily(tokens.slice(resolved.index + 1).join(" "), variables, depth)
  return shellExecutableCanEqual(executableToken, "ouro")
    && shellTokenCanEqual(tokens[resolved.index + 1] ?? "", "mail")
    && shellTokenCanEqual(tokens[resolved.index + 2] ?? "", "sync-cache")
}

function shellCommandsContainMailCacheSync(
  command: string,
  inheritedVariables: ReadonlyMap<string, string> = new Map(),
  depth = 0,
): boolean {
  if (depth >= 32) return true
  let parsed: ParsedShellCommand
  try {
    parsed = parseShellCommands(command)
  } catch {
    return false
  }
  const knownVariables = new Map(inheritedVariables)
  for (const rawTokens of parsed.commands) {
    const tokens = rawTokens.map((token) => resolveKnownShellParameters(token, knownVariables, parsed.parameterNames))
    const invocationVariables = new Map(knownVariables)
    let commandIndex = 0
    while (commandIndex < tokens.length) {
      const assignment = tokens[commandIndex]!.match(/^([A-Za-z_][A-Za-z0-9_]*)=(.*)$/s)
      if (!assignment) break
      if (assignment[2]!.includes(SHELL_PARAMETER_MARKER)) invocationVariables.delete(assignment[1]!)
      else invocationVariables.set(assignment[1]!, assignment[2]!)
      commandIndex += 1
    }
    if (commandIndex === tokens.length) {
      knownVariables.clear()
      for (const [name, value] of invocationVariables) knownVariables.set(name, value)
      continue
    }
    if (shellTokensContainMailCacheSync(tokens, commandIndex, invocationVariables, depth)) return true
  }
  return false
}

// v2's shell keeps the same rule and lists, with their reasons, in engine/crates/ouro-hands/src/vault_pipe.rs.
const VAULT_ITEM_GET = /\bvault\s+(?:-.*\s)?item\s+(?:-.*\s)?get\b/
const ONLY_MENTION = new Set(["grep", "egrep", "rg", "git", "gh"])
const ONLY_SAY = new Set(["echo", "printf"])
const DEFINES_FUNCTION = /^\s*\S+\s*\(\s*\)/
const COULD_RUN_WHAT_IS_SAID = /[$`|]|[<>]\(/
const SHOWS = new Set("awk base bat cat column cut dd echo egrep expand fmt fold gawk grep head hexdump iconv jq less more nl od openssl paste pr printf rev rg sed sort strings tac tail tee tr uniq xxd yq ! builtin busybox caffeinate command doas env eval exec nice nohup script setsid source stdbuf sudo time timeout uv uvx xargs".split(" "))
const TAKES_SCRIPT = new Set("bash bun dash deno fish ksh node osascript perl php python ruby sh zsh".split(" "))

/** Whether a here-document's text may be run: a shell is on its line, or the `<<` is itself inside quotes. */
function mayRunWrittenText(command: string): boolean {
  return command.split("\n").some(line => {
    const start = line.search(/<<(?!<)/)
    return start >= 0 && (/(?:^|[\s;&|(/])(?:bash|dash|fish|ksh|sh|zsh)(?=[\s;&|<>)]|$)/.test(line)
      || /['"]/.test(line.slice(0, start).replace(/'[^']*'|"[^"]*"/g, "")))
  })
}

function readsVaultItem(command: string, said: boolean): boolean {
  return command.replace(/['"\\]/g, "").split(/[;&|\n`]|[$<>]\(/)
    .some(part => {
      const program = path.posix.basename(part.trim().split(/\s+/)[0]!)
      return VAULT_ITEM_GET.test(part) && (DEFINES_FUNCTION.test(part) || (!ONLY_MENTION.has(program) && !(said && ONLY_SAY.has(program))))
    })
}

function privateCommandGuardrail(toolName: string, args: Record<string, string>, context: GuardContext): GuardResult {
  if (toolName !== "shell") return allow
  const command = args.command ?? ""
  const executable = executableShellView(command)
  const said = !COULD_RUN_WHAT_IS_SAID.test(command)
  // The shell captures stdout for the conversation. Its capture pipe is not a recipient for a vault value.
  // A shell joins continued lines before it reads a word, but not after a comment, so both readings count.
  const joined = command.replace(/\\\r?\n/g, "")
  if (readsVaultItem(executable, said) || readsVaultItem(executableShellView(joined), said) || (mayRunWrittenText(command) && readsVaultItem(command, said)) || shellContainsAmbiguousAnsiCommand(executable, ["ouro", "vault", "item", "get"])) {
    const words = literalShellTokens(normalizeShellNewlines(joined)) ?? []
    if (words[0] === "ouro" && words.every(word => typeof word === "string") && (words[1] === "help" || words.includes("--help") || words.includes("-h"))) return allow
    if (context.trustLevel !== "family" || !context.agentRoot) return deny("piping a vault item requires family trust in the owning agent's chat.")
    const pipe = words.findIndex(word => typeof word !== "string" && "op" in word && word.op === "|")
    const owner = words.indexOf("--agent")
    const consumer = words.slice(pipe + 1).map(String)
    const program = path.posix.basename(consumer[0] ?? "").replace(/[\d.]+$/, "")
    const script = consumer[1] !== undefined && !consumer[1].startsWith("-") && (!consumer[1].startsWith("/") || path.posix.extname(consumer[1]) !== "")
    const agent = path.basename(context.agentRoot, ".ouro")
    if (pipe < 0 || pipe === words.length - 1 || owner < 0 || owner >= pipe || words[owner + 1] !== agent
      || words.some((word, index) => index !== pipe && typeof word !== "string")
      || words.slice(0, 4).join(" ") !== "ouro vault item get" || words.lastIndexOf("--agent", pipe) !== owner
      || !program || program.includes("=") || SHOWS.has(program) || (TAKES_SCRIPT.has(program) && !script) || VAULT_ITEM_GET.test(consumer.join(" "))) {
      return deny("pipe only your own vault item directly into the command that uses it, not one that shows it: ouro vault item get --agent <your-name> --item <path> | your-command.")
    }
  }
  if (!shellContainsAmbiguousAnsiCommand(executable, ["ouro", "mail", "sync-cache"]) && !shellCommandsContainMailCacheSync(executable)) return allow
  if (context.trustLevel === undefined || context.trustLevel === "family") return allow
  return deny("hosted mail cache convergence requires family trust.")
}

function mailTrustGuardrail(toolName: string, context: GuardContext): GuardResult {
  const reason = Object.hasOwn(MAIL_FAMILY_TOOLS, toolName) ? MAIL_FAMILY_TOOLS[toolName] : undefined
  if (!reason || context.trustLevel === undefined || context.trustLevel === "family") return allow
  return deny(reason)
}

function checkCredentialTrustGuardrails(toolName: string, context: GuardContext): GuardResult {
  if (CREDENTIAL_FAMILY_TOOLS.has(toolName) || COMMERCE_FAMILY_TOOLS.has(toolName)) {
    if (context.trustLevel === "family") return allow
    return deny(REASONS.needsTrust)
  }
  if (CREDENTIAL_TRUSTED_TOOLS.has(toolName) || TRAVEL_TRUSTED_TOOLS.has(toolName) || A2A_TRUSTED_TOOLS.has(toolName)) {
    if (isTrustedLevel(context.trustLevel)) return allow
    return deny(REASONS.needsTrust)
  }
  return allow
}

function checkCommerceAuthorityGuardrails(toolName: string, args: Record<string, string>, context: GuardContext): GuardResult {
  if (!COMMERCE_AUTHORITY_TOOLS.has(toolName)) return allow
  if (!context.agentRoot) return deny("commerce authority unavailable: agent root could not be resolved.")
  const result = validateCommerceAuthority({
    agentRoot: context.agentRoot,
    token: args.commerce_authority,
    toolName,
    args,
    friendId: context.friendId,
  })
  if (result.ok) return allow
  return deny(`commerce authority required: ${result.reason}`)
}

function checkFirstClassMcpTrust(context: GuardContext): GuardResult {
  if (!context.mcpServerName) return allow
  const rules = MCP_SERVER_TRUST[context.mcpServerName] ?? { minTrust: "friend" as TrustLevel, blockGroupChat: false }
  if (!trustLevelSatisfied(rules.minTrust, context.trustLevel ?? "friend")) {
    return deny(REASONS.needsTrust)
  }
  if (rules.blockGroupChat && context.isGroupChat) {
    return deny("browser tools are only available in 1:1 conversations, not group chats.")
  }
  return allow
}

function checkTrustLevelGuardrails(toolName: string, args: Record<string, string>, context: GuardContext): GuardResult {
  if (toolName === "send_file" && context.trustLevel !== "family") {
    return deny("sending files from this machine requires family trust.")
  }
  if (toolName === "surface" && args.imagePath && context.trustLevel !== "family") {
    return deny("sending files from this machine requires family trust.")
  }
  // `ouro vault shared-login` prints what the shared_login tool returns, so no friend may run it, however it is spelled.
  if (toolName === "shell" && (args.command ?? "").includes("shared-login") && context.trustLevel !== "family") {
    return deny("logins people share with the agent require family trust.")
  }
  const privateCommand = privateCommandGuardrail(toolName, args, context)
  if (!privateCommand.allowed) return privateCommand

  const mailResult = mailTrustGuardrail(toolName, context)
  if (!mailResult.allowed) return mailResult

  if (SHEPHERD_FAMILY_TOOLS.has(toolName) && context.trustLevel !== "family") {
    return deny("the owner's terminals require family trust.")
  }
  if (APP_SESSIONS_FAMILY_TOOLS.has(toolName) && context.trustLevel !== "family") {
    return deny("the owner's Copilot app sessions require family trust.")
  }

  // Credential tools have their own trust rules that apply at all levels
  const credentialResult = checkCredentialTrustGuardrails(toolName, context)
  if (!credentialResult.allowed) return credentialResult

  const commerceAuthorityResult = checkCommerceAuthorityGuardrails(toolName, args, context)
  if (!commerceAuthorityResult.allowed) return commerceAuthorityResult

  // First-class MCP tool trust (e.g. browser_navigate) — applies at all trust levels
  const firstClassMcpResult = checkFirstClassMcpTrust(context)
  if (!firstClassMcpResult.allowed) return firstClassMcpResult

  // Trusted levels (family/friend) — no further trust guardrails. Undefined defaults to friend.
  if (isTrustedLevel(context.trustLevel)) return allow

  if (toolName === "shell") {
    return checkShellTrustGuardrails(args.command || "", context.trustLevel!)
  }

  return checkWriteTrustGuardrails(toolName, args, context)
}

// --- the sync key's directory, closed to the read-only file tools ---

/**
 * The directories read_file, glob and grep would read for these arguments. A relative path starts in the agent's home;
 * the repo root and the process directory are checked too, so a tool that resolves differently still cannot reach the key.
 */
function readToolTargets(toolName: string, args: Record<string, string>, agentRoot: string | undefined): Array<{ target: string; recursive: boolean }> {
  const home = agentRoot ? [agentRoot] : []
  const local = (p: string): string[] => path.isAbsolute(p) ? [p] : [...home, getRepoRoot()].map((base) => path.resolve(base, p))
  if (toolName === "read_file" || toolName === "ls") return local(args.path ?? "").map((target) => ({ target, recursive: false }))
  if (toolName === "grep") return local(args.path ?? "").map((target) => ({ target, recursive: true }))
  const cwds = args.cwd ? local(args.cwd) : [...home, process.cwd()]
  // The part of the pattern before its first glob segment is a directory the glob reads.
  const segments = (args.pattern ?? "").split("/")
  const firstGlob = segments.findIndex((segment) => /[*?[\]{}()!]/.test(segment))
  const literal = (firstGlob < 0 ? segments : segments.slice(0, firstGlob)).join("/")
  return cwds.flatMap((cwd) => [{ target: cwd, recursive: false }, { target: path.resolve(cwd, literal || "."), recursive: false }])
}

function syncSecretReadRefused(toolName: string, args: Record<string, string>, agentRoot: string | undefined): boolean {
  try {
    const lexical = path.resolve(syncSecretDir())
    const secrets = [lexical, canonicalize(lexical)]
    return readToolTargets(toolName, args, agentRoot).some(({ target, recursive }) => [target, canonicalize(target)].some((form) => secrets.some((secret) =>
      form === secret || form.startsWith(`${secret}${path.sep}`) || (recursive && (form === path.parse(form).root || secret.startsWith(`${form}${path.sep}`))))))
  } catch {
    return true
  }
}

/**
 * A shell command that names the key's directory. The agent's uid cannot read
 * the key; this only turns an accidental attempt into a plain refusal.
 */
function syncSecretShellRefused(command: string): boolean {
  return command.includes(path.resolve(syncSecretDir()))
}

// --- main entry point ---

/** The file tools whose path may start from a cwd the call names. */
const CWD_FILE_TOOLS = new Set(["read_file", "write_file", "edit_file", "grep"])

/**
 * Where a file tool's path lands: an absolute path as given; a relative one from `cwd` when the call names one (itself
 * relative to home unless absolute), else from home. The guard and the tool both use this, so they check the same file.
 */
export function fileToolPath(target: string, cwd: string | undefined, home: string): string {
  if (path.isAbsolute(target)) return target
  const base = cwd ? path.resolve(home, cwd) : home
  return path.resolve(base, target)
}

/** The call with its path made absolute from cwd, so every check below sees the file the tool will touch; null if it can't be. */
function withCwdResolved(toolName: string, args: Record<string, string>, home: string | undefined): Record<string, string> | null {
  if (!CWD_FILE_TOOLS.has(toolName) || typeof args.cwd !== "string" || args.cwd === "") return args
  if (!home) return null
  const target = args.path || (toolName === "grep" ? "." : "")
  return target ? { ...args, path: fileToolPath(target, args.cwd, home) } : args
}

export function guardInvocation(
  toolName: string,
  rawArgs: Record<string, string>,
  context: GuardContext,
): GuardResult {
  emitNervesEvent({
    component: "tools",
    event: "tools.guard_check",
    message: "guardrail check",
    meta: { toolName },
  })
  const args = withCwdResolved(toolName, rawArgs, context.agentRoot)
  if (!args) return deny(REASONS.unresolvedCwd)

  // Read-only tools skip the structural and trust guardrails; only the sync key's directory is closed to them.
  if (READ_ONLY_TOOLS.has(toolName)) return syncSecretReadRefused(toolName, args, context.agentRoot) ? deny(REASONS.unreadablePath) : allow
  // send_file reads the file it sends, so the sync key's directory is closed to it the same way.
  if (toolName === "send_file" && syncSecretReadRefused("read_file", args, context.agentRoot)) return deny(REASONS.unreadablePath)

  // surface's imagePath is read off this machine and sent, so the sync key's directory is closed to it too.
  if (toolName === "surface" && args.imagePath && syncSecretReadRefused("read_file", { path: args.imagePath }, context.agentRoot)) return deny(REASONS.unreadablePath)

  // Layer 1: structural guardrails (always on)
  const structuralResult = checkStructuralGuardrails(toolName, args, context)
  if (!structuralResult.allowed) return structuralResult

  // Layer 2: trust-level guardrails (varies by friend's trust)
  return checkTrustLevelGuardrails(toolName, args, context)
}
