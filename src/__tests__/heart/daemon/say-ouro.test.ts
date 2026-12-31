import * as fs from "fs"
import * as os from "os"
import * as path from "path"
import { afterEach, describe, expect, it, vi } from "vitest"
import { gateCommandArgs } from "../../../heart/daemon/cli-gate"
import { parseOuroCommand } from "../../../heart/daemon/cli-parse"
import { sayOuro, sayOuroIn, sayOuroOfATurn } from "../../../heart/daemon/say-ouro"
import { runV2Command } from "../../../heart/daemon/v2-daemon"

const words = (line: string): string[] => [...line.matchAll(/'([^']*)'|(\S+)/g)].map(([, quoted, bare]) => quoted ?? bare!)

describe("saying ouro-v2's commands as ouro ones", () => {
  it.each([
    ["ouro-v2 doctor --agent ada", "ouro doctor --agent ada"],
    ["ouro-v2 doctor --bundle /b/ada.ouro --fix", "ouro repair --agent ada"],
    ["ouro-v2 doctor --fix --probe", "ouro repair --agent ada"],
    ["ouro-v2 doctor --probe", "ouro doctor --agent ada --probe"],
    ["ouro-v2 doctor --bundle /b/ada.ouro --sense mail", "ouro doctor --agent ada --sense mail"],
    ["ouro-v2 doctor --agent ada --json", "ouro doctor --agent ada --probe --json"],
    ["ouro-v2 auth --provider github-copilot --credential-stdin", "ouro auth --agent ada --provider github-copilot --credential-stdin"],
    ["ouro-v2 auth --provider tavily --credential-stdin", "ouro auth --agent ada --provider tavily --credential-stdin"],
    ["ouro-v2 auth --provider github-copilot --second --credential-stdin", "ouro auth --agent ada --provider github-copilot --second --credential-stdin"],
    ["ouro-v2 auth --bundle /b/ada.ouro --provider anthropic --from-vault --replace", "ouro auth --agent ada --provider anthropic --from-vault --replace"],
    ["ouro-v2 auth --provider anthropic --check --json", "ouro auth --agent ada --provider anthropic --check --json"],
    ["ouro-v2 mcp list --agent ada", "ouro mcp list --agent ada"],
    ["ouro-v2 doctor --moved --agent ada", "ouro doctor --agent ada --moved"],
    ["ouro-v2 clone https://github.com/you/ada.ouro.git --agent ada --stopped-there", "ouro clone https://github.com/you/ada.ouro.git --agent ada --stopped-there"],
    ["ouro-v2 status --agent ada --json", "ouro status --agent ada --json"],
    ["ouro-v2 restart", "ouro restart --agent ada"],
    ["ouro-v2 restart --agent me --json", "ouro restart --json --agent ada"],
    ["ouro-v2 cancel --agent me --session cli --json", "ouro cancel --session cli --json --agent ada"],
    ["ouro-v2 models --agent me --use claude-opus-5.7 --json", "ouro models --use claude-opus-5.7 --json --agent ada"],
    ["ouro-v2 senses --agent ada --json", "ouro senses --json --agent ada"],
    ["ouro-v2 down --bundle ~/AgentBundles/me.ouro", "ouro stop --agent ada"],
    ["ouro-v2 restart --agent bo", "ouro restart --agent bo"],
    ["ouro-v2 models --bundle /b/ada.ouro --use nope --lane outward", "ouro models --use nope --lane outward --agent ada"],
    ["ouro-v2 models --bundle '/a b/ada.ouro' --use 'my model'", "ouro models --use 'my model' --agent ada"],
    ["ouro-v2 backup list", "ouro backup list --agent ada"],
    ["ouro-v2 up", "ouro up --agent ada"],
    ["ouro-v2 down", "ouro stop --agent ada"],
    ["ouro-v2 status --bundle /b/ada.ouro", "ouro status --agent ada"],
    ["ouro-v2 chat", "ouro chat ada"],
    ["ouro-v2 update", "ouro update"],
    ["ouro-v2 update --check", "ouro update --check"],
    ["ouro-v2 connect-messages", "ouro connect-messages"],
    ["ouro-v2 sync", "ouro sync --agent ada"],
    ["ouro-v2 time-turns", "ouro time-turns"],
    ["ouro-v2 time-turns --count 100", "ouro time-turns --count 100"],
    ["ouro-v2 hatch --answers '/a b/hatch.json'", "ouro hatch --answers '/a b/hatch.json'"],
    ["ouro-v2 auth --bundle /b/ada.ouro --provider minimax --credential-stdin", "ouro auth --agent ada --provider minimax --api-key-file /dev/stdin"],
    ["ouro-v2 auth --provider github-copilot", "ouro auth --agent ada --provider github-copilot"],
    ["ouro-v2 doctor --probe --all", "ouro doctor --probe --all"],
    ["ouro-v2 doctor --help", "ouro doctor --help"],
    ["ouro-v2 down --help", "ouro stop --help"],
    ["ouro-v2 rollback", "ouro rollback v2"],
    ["ouro-v2 update --version v2-2.0.1", "ouro rollback v2-2.0.1"],
    ["ouro-v2 update --version <v2-tag>", "ouro update"],
    ["ouro-v2 connect-messages --for", "ouro connect-messages --for"],
    ["ouro-v2 connect-messages --from ann", "ouro connect-messages --from ann"],
    ["ouro-v2 doctor --all --tell bo --json", "ouro doctor --all --tell bo --json"],
    ["ouro-v2 doctor --tell bo", "ouro doctor --tell bo"],
    ["ouro-v2 doctor --agent bo --in-hand senses --owner ops/fix --until 2099-01-31T18:00Z", "ouro doctor --agent bo --in-hand senses --owner ops/fix --until 2099-01-31T18:00Z"],
  ])("%s becomes %s, which ouro takes", (v2, instead) => {
    expect(sayOuro(`run \`${v2}\` first`, "ada")).toBe(`run \`${instead}\` first`)
    expect(sayOuro(`To put it back: ${v2}\nDone.`, "ada")).toBe(`To put it back: ${instead}\nDone.`)
    const gated = gateCommandArgs(words(instead).slice(1))
    expect(gated).toMatchObject({ kind: "pass" })
    expect(() => parseOuroCommand((gated as { args: string[] }).args)).not.toThrow()
  })

  it.each([
    "ouro-v2 connect-messages --for a b",
    "ouro-v2 update --version v2-2.0.1 --install-dir /x",
    "ouro-v2 doctor --all --tell",
    "ouro-v2 mcp serve",
    "ouro-v2 up --foreground",
    "ouro-v2 chat --session pay",
    "ouro-v2 hatch",
    "ouro-v2 hatch --answers '/a b/hatch.json' --sign-in",
    "ouro-v2 restart --bundle",
    "ouro-v2 restart --bundle /b/bo.ouro",
    "ouro-v2 --version",
    "ouro-v2 '",
  ])("leaves %s alone: ouro has nothing that does the same", (v2) => {
    expect(sayOuro(`run \`${v2}\``, "ada")).toBe(`run \`${v2}\``)
  })

  it.each([
    ["start the copy on attic with `ouro-v2 up` there", "start the copy on attic with `ouro up` there (in a container, `ouro-v2 up`)"],
    ["run `ouro-v2 update` on attic; a copy in a container", "run `ouro update` on attic (in a container, `ouro-v2 update`); a copy in a container"],
    ["run `ouro-v2 up` on its machine", "run `ouro up` on its machine (in a container, `ouro-v2 up`)"],
    ["run `ouro-v2 doctor` there", "run `ouro-v2 doctor` there"],
  ])("gives both names for another machine, which may have no ouro: %s", (said, instead) => {
    expect(sayOuro(said, "ada")).toBe(instead)
  })

  it("says ouro stop where the agent's name comes in the words after the command", () => {
    expect(sayOuro("stop it with `ouro-v2 down --agent` and its name", "ada")).toBe("stop it with `ouro stop --agent` and its name")
  })

  it("quotes a name that needs it, and leaves ouro-v2 alone where it names the program", () => {
    expect(sayOuro("`ouro-v2 restart`", "my agent")).toBe("`ouro restart --agent 'my agent'`")
    const said = "ouro-v2, daemon and senses run 04ef267dc; `ouro-v2`'s hourly update job does it"
    expect(sayOuro(said, "ada")).toBe(said)
  })

  it.each(["pipe the credential into", "store the credential with"])("says to sign in instead of piping a Copilot credential: %s", (verb) => {
    const said = `${verb} \`ouro-v2 auth --provider github-copilot --credential-stdin --bundle /b/ada.ouro\``
    expect(sayOuro(said, "ada")).toBe("sign in with `ouro auth --agent ada --provider github-copilot`")
    expect(sayOuro(said, "bo")).toBe(said)
  })

  it("leaves out the flags `ouro chat` doesn't take beside a missing credential", () => {
    const said = "needs a credential. Fix: run `ouro-v2 auth --agent ada --provider anthropic --credential-stdin`, pass `--credential-stdin`, or use `--synthetic`."
    expect(sayOuroOfATurn(said, "ada")).toBe("needs a credential. Fix: run `ouro auth --agent ada --provider anthropic --api-key-file /dev/stdin`.")
    // `ouro run-turn` takes both.
    expect(sayOuro(said, "ada")).toContain(", pass `--credential-stdin`, or use `--synthetic`.")
  })

  it("names each agent here in an answer about several, and leaves what is for another machine", () => {
    expect(sayOuro("run `ouro-v2 restart --bundle /h/AgentBundles/bo.ouro`", "")).toBe("run `ouro restart --agent bo`")
    for (const line of ["run `ouro-v2 restart --bundle ~/AgentBundles/bo.ouro` (on mini)", "`ouro-v2 restart --agent bo` starts it (on mini)", "run `ouro-v2 restart --bundle /x/bo.ouro`"]) expect(sayOuro(line, "")).toBe(line)
  })

  it("says only what needs no agent when it knows none", () => {
    expect(sayOuro("run `ouro-v2 connect-messages`, then `ouro-v2 restart`, then `ouro-v2 restart --agent bo`", "")).toBe("run `ouro connect-messages`, then `ouro-v2 restart`, then `ouro restart --agent bo`")
  })

  it("says ouro-v2's own words in a JSON answer, and leaves what others wrote as it is", () => {
    const title = "try `ouro-v2 restart` tonight"
    expect(sayOuroIn({ ok: false, n: 1, none: null, title, lines: [{ fix: "run `ouro-v2 restart`", repair: "`ouro-v2 doctor`" }] }, "ada")).toEqual({ ok: false, n: 1, none: null, title, lines: [{ fix: "run `ouro restart --agent ada`", repair: "`ouro doctor --agent ada`" }] })
  })

  it("says a plain update where ouro-v2 has to be told which release and which folder", () => {
    expect(sayOuro("run `ouro-v2 update --check --json`, install data.latest_version with `ouro-v2 update --version <tag> --install-dir <daemon directory>`, which restarts the daemon and senses", "")).toBe("run `ouro update`, which restarts the daemon and senses")
    const there = "run `ouro-v2 update --check --json`, install data.latest_version with `ouro-v2 update --version <tag> --install-dir <daemon directory>` (on attic)"
    expect(sayOuro(there, "")).toBe(there)
  })

  it("says a provider has to be named for a sign-in", () => {
    expect(sayOuro("store it again with `ouro-v2 auth`", "ada")).toBe("store it again with `ouro auth --agent ada --provider <provider>`")
  })

  it("says to name an agent instead of its folder", () => {
    const said = "doctor: `/h/AgentBundles/bo.ouro` is not a directory. Fix: point --bundle at a .ouro directory containing agent.json, e.g. `ouro-v2 status --bundle ~/AgentBundles/me.ouro`"
    for (const agent of ["", "bo"]) expect(sayOuro(said, agent)).toBe("doctor: `/h/AgentBundles/bo.ouro` is not a directory. Fix: name an agent that is here: `ouro status` lists them")
  })

  it("offers `ouro repair` alone, which has no rehearsal", () => {
    expect(sayOuro("2 safe repairs ready: `ouro-v2 doctor --agent ada --fix --dry-run` lists them, `ouro-v2 doctor --agent ada --fix` makes them", "ada")).toBe("2 safe repairs ready: `ouro repair --agent ada` makes them")
  })

  it("keeps piping in a second Copilot sign-in, which no sign-in here stores", () => {
    const said = "pipe the credential into `ouro-v2 auth --provider github-copilot --second --credential-stdin --bundle /b/ada.ouro`"
    expect(sayOuro(said, "ada")).toBe("pipe the credential into `ouro auth --agent ada --provider github-copilot --second --credential-stdin`")
  })

  it.each([
    "Fix: run `ouro-v2 doctor --bundle /b/bea.ouro --json` or `ouro-v2 up --bundle /b/bea.ouro --foreground` to inspect startup.",
    "Fix: pipe the credential into `ouro-v2 auth --bundle /b/bea.ouro --provider github-copilot --credential-stdin`.",
  ])("keeps a command for another agent's bundle: %s", (text) => {
    expect(sayOuro(text, "ada")).toBe(text)
  })

  it("says a Copilot sign-in once when ouro-v2 offers two ways", () => {
    const said = "sign in with `ouro auth --agent ada --provider github-copilot`, or pipe its credential into `ouro-v2 auth --bundle /b/ada.ouro --provider github-copilot --credential-stdin`, then run the same command again"
    expect(sayOuro(said, "ada")).toBe("sign in with `ouro auth --agent ada --provider github-copilot`, then run the same command again")
  })
})

describe("what ouro passes on from ouro-v2", () => {
  const folders: string[] = []
  afterEach(() => {
    vi.restoreAllMocks()
    for (const folder of folders.splice(0)) fs.rmSync(folder, { recursive: true, force: true })
  })

  /** Runs a stand-in ouro-v2 whose script is `script`, and gives what reached the terminal through `ouro`. */
  async function passedOn(name: string, args: string[], script: string, aboutAgent?: string): Promise<{ out: string; err: string; exitCode: number | null }> {
    const folder = fs.mkdtempSync(path.join(os.tmpdir(), "say-ouro-"))
    folders.push(folder)
    fs.writeFileSync(path.join(folder, "ouro-v2"), `#!/bin/sh\n${script}\n`, { mode: 0o755 })
    const out = vi.spyOn(process.stdout, "write").mockReturnValue(true)
    const err = vi.spyOn(process.stderr, "write").mockReturnValue(true)
    const exitCode = await runV2Command(name, args, { searchPath: folder, homeDir: folder, ...(aboutAgent === undefined ? {} : { aboutAgent }) })
    const text = { out: out.mock.calls.map(([chunk]) => String(chunk)).join(""), err: err.mock.calls.map(([chunk]) => String(chunk)).join("") }
    vi.restoreAllMocks()
    return { ...text, exitCode }
  }

  it.skipIf(process.platform === "win32")("names ouro commands on both outputs, whole lines and unfinished ones, and keeps the exit code", async () => {
    const said = await passedOn("models", ["models", "--bundle", "/b/ada.ouro"], "printf 'caf\\303'; sleep 0.2; printf '\\251\\nPut it back: ouro-v2 models --use m --bundle /b/ada.ouro'; echo 'say `ouro-v2 restart`' >&2; exit 4")
    expect(said).toMatchObject({ out: "café\nPut it back: ouro models --use m --agent ada", exitCode: 4 })
    expect(said.err).toContain("say `ouro restart --agent ada`\n")
  })

  it.skipIf(process.platform === "win32").each([
    ["cancel", "cancel requires --session. Fix: run `ouro-v2 cancel --agent me --session cli --json`.", "ouro cancel --session cli --json --agent ada"],
    ["senses", "unexpected argument `nosuch`. Fix: use `ouro-v2 senses --agent ada --json`.", "ouro senses --json --agent ada"],
    ["models", "Fix: store the credential with `ouro-v2 auth --bundle /b/ada.ouro --provider github-copilot --credential-stdin`.", "sign in with `ouro auth --agent ada --provider github-copilot`"],
    ["auth", "Fix: pipe the credential into `ouro-v2 auth --provider github-copilot --credential-stdin --bundle /b/ada.ouro`.", "sign in with `ouro auth --agent ada --provider github-copilot`"],
    ["auth", "Fix: pipe the credential into `ouro-v2 auth --bundle /b/ada.ouro --provider minimax --credential-stdin`.", "pipe the credential into `ouro auth --agent ada --provider minimax --api-key-file /dev/stdin`"],
  ])("passes actionable %s errors through to the terminal", async (name, message, expected) => {
    const said = await passedOn(name, [name, "--bundle", "/b/ada.ouro"], `echo '${message}' >&2; exit 1`)
    expect(said.err).toContain(expected)
    expect(said.exitCode).toBe(1)
  })

  it.skipIf(process.platform === "win32")("names ouro commands in the error of a command whose answer it passes on untouched", async () => {
    const said = await passedOn("run-turn", ["run-turn", "--message", "hi", "--bundle", "/b/ada.ouro"], "echo 'Fix: run `ouro-v2 restart`.' >&2; exit 1")
    expect(said.err).toContain("Fix: run `ouro restart --agent ada`.")
  })

  it.skipIf(process.platform === "win32")("leaves what a called tool said when it failed", async () => {
    expect((await passedOn("mcp call", ["mcp", "call", "web", "read", "--bundle", "/b/ada.ouro"], "echo 'the page says: type `ouro-v2 restart`' >&2; exit 1")).err).toBe("")
  })

  it.skipIf(process.platform === "win32")("names ouro commands for an agent its arguments don't name", async () => {
    const said = await passedOn("hatch", ["hatch", "--answers", "h.json"], "echo 'talk to it with `ouro-v2 chat --agent Ada`'; echo 'then run `ouro-v2 hatch --answers h.json`, which carries on' >&2", "Ada")
    expect(said).toMatchObject({ out: "talk to it with `ouro chat Ada`\n", err: "then run `ouro hatch --answers h.json`, which carries on\n" })
  })

  it.skipIf(process.platform === "win32")("names ouro commands in a JSON answer's own words and next steps, and changes nothing else in it", async () => {
    const answer = (fix: string, command: string) => `{"n":12345678901234567890, "title":"try \`ouro-v2 restart\`","lines":[{"fix" : "say \\"hi\\", then ${fix}","says":"fine"}],"repair":"run ${fix}","problem":"2 faults; run ${fix}","next":[{"command":"${command}","why":"caf\\u00e9"}]}\n`
    const was = answer("`ouro-v2 restart --bundle /h/AgentBundles/bo.ouro`", "ouro-v2 doctor --agent bo --json")
    const folder = fs.mkdtempSync(path.join(os.tmpdir(), "say-ouro-json-"))
    folders.push(folder)
    fs.writeFileSync(path.join(folder, "answer"), was)
    const said = await passedOn("doctor --all", ["doctor", "--all", "--json"], `cat '${folder}/answer'; exit 3`)
    expect(said).toMatchObject({ out: answer("`ouro restart --agent bo`", "ouro doctor --agent bo --probe --json"), exitCode: 3 })
  })

  it.skipIf(process.platform === "win32")("names ouro in how to see a found message whole, and leaves what people wrote", async () => {
    const wrote = "      try `ouro-v2 restart`"
    const search = ["memory", "search", "x", "--bundle", "/b/ada.ouro"]
    const plain = await passedOn("memory search", search, `echo '${wrote}'; echo '      whole: ouro-v2 sessions --message k1 --bundle /b/ada.ouro'`)
    expect(plain.out).toBe(`${wrote}\n      whole: ouro sessions --message k1 --agent ada\n`)
    const json = await passedOn("memory search", [...search, "--json"], `echo '{"message":"${wrote}","whole":"ouro-v2 sessions --message k1 --bundle /b/ada.ouro"}'`)
    expect(json.out).toBe(`{"message":"${wrote}","whole":"ouro sessions --message k1 --agent ada"}\n`)
  })

  it.skipIf(process.platform === "win32").each([
    ["rollback", ["rollback"], "`ouro-v2 rollback` again undoes it", "`ouro rollback v2` again undoes it"],
    ["undo-later", ["undo-later", "x", "--bundle", "/b/ada.ouro"], "run `ouro-v2 undo-later keep 3 --bundle /b/ada.ouro`. \"try `ouro-v2 restart`\" is undone", "run `ouro undo-later keep 3 --agent ada`. \"try `ouro-v2 restart`\" is undone"],
  ])("names ouro commands in what %s answers", async (name, args, said, expected) => {
    expect((await passedOn(name, args, `echo '${said}'`)).out).toBe(`${expected}\n`)
  })

  // Its output goes straight to this process's own, so there is nothing for the stand-ins to see.
  it.skipIf(process.platform === "win32").each([
    ["sessions", ["sessions", "--json", "--bundle", "/b/ada.ouro"]],
    ["sessions", ["sessions", "--show", "cli", "--bundle", "/b/ada.ouro"]],
    ["models", ["models"]],
    ["models", ["models", "--bundle"]],
  ])("passes %s %j on untouched: a script reads it, or it is an agent's own words", async (name, args) => {
    expect(await passedOn(name, args, "exit 0")).toMatchObject({ out: "", exitCode: 0 })
  })
})
