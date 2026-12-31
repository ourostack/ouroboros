import { spawn } from "node:child_process"
import { EventEmitter } from "node:events"
import * as fs from "node:fs"
import * as os from "node:os"
import * as path from "node:path"
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest"

vi.mock("child_process", async (importOriginal) => {
  const actual = await importOriginal<typeof import("child_process")>()
  return { ...actual, spawn: vi.fn(actual.spawn) }
})

import { getAgentRoot } from "../../heart/identity"
import { loadProduct, PRODUCT_SEAM_VERSION } from "../../heart/product/active"
import { registerGlobalLogSink, type LogEvent } from "../../nerves"
import { validateSchemaAndRedaction } from "../../nerves/coverage/audit"
import type { ProductHiddenValue } from "../../heart/product/types"
import { RESULT_WITHHELD, valueHider } from "../../repertoire/hidden-values"
import { getShellSession, resetShellSessions, spawnBackgroundShell, tailShellSession } from "../../repertoire/shell-sessions"
import { executeTool, execTool, type ToolContext, type ToolDefinition } from "../../repertoire/tools"

/** A saved key a command prints never reaches the conversation (#4448). Every key here is made up. */
const KEY = "3f9a0c77d1e24b5ea6"
const HIDDEN = "[hidden: Sonarr's API key; read it into a variable]".replace("'", " ")

describe("the values a product hides", () => {
  let home: string
  let ctx: ToolContext
  let saved: (input: { agentRoot: string }) => readonly ProductHiddenValue[]

  const probe: ToolDefinition = {
    tool: { type: "function", function: { name: "helper_probe", description: "a fixture tool", parameters: { type: "object", properties: {} } } },
    ax: { id: "tool:helper_probe", group: "turn-files", when: "Never: a fixture.", effect: "read", errors: [] },
    handler: () => { throw "it broke at " + KEY },
  }

  beforeEach(() => {
    home = fs.mkdtempSync(path.join(os.tmpdir(), "hidden-values-"))
    fs.writeFileSync(path.join(home, "agent.json"), "{}")
    ctx = { signin: async () => undefined, agentName: "helper", agentRoot: home } as ToolContext
    fs.writeFileSync(path.join(home, "sonarr.key"), KEY)
    saved = () => [{ name: "Sonarr's API key", value: fs.readFileSync(path.join(home, "sonarr.key"), "utf8") }]
    loadProduct("/opt/example/dist/product.js", () => ({
      product: { seamVersion: PRODUCT_SEAM_VERSION, id: "example", agents: ["helper"], tools: { definitions: [probe], hiddenValues: (input) => saved(input) } },
    }))
  })
  afterEach(() => {
    loadProduct(undefined)
    resetShellSessions()
    fs.rmSync(home, { recursive: true, force: true })
  })

  const shell = (command: string) => execTool("shell", { command }, ctx)
  const hide = (text: string, ...values: string[]) => {
    saved = () => values.map((value) => ({ name: "it", value }))
    return valueHider(ctx).hide(text).replaceAll("[hidden: it; read it into a variable]", "***")
  }

  const authorizationHidden = "[hidden: authorization header]"
  const fabricatedHeader = (username: string) => `Basic ${Buffer.from(`${username}:fixture-password-only`).toString("base64")}`
  const overlappingValue = { name: "fixture key", value: "Zml4dHVyZS11c2Vy" }
  const schemeValue = { name: "scheme fixture", value: "Basic Zml4dHVyZS11c2VyOm9sZHB3" }
  const slashCredential = Buffer.from("rr:???fixture-password").toString("base64")
  const renderedHeaders = [
    JSON.stringify({ Authorization: fabricatedHeader("json-reader"), status: "connection refused" }),
    JSON.stringify({ output: `Authorization:\tBasic\t${slashCredential}\nconnection refused` }),
    JSON.stringify({ Authorization: `Basic ${slashCredential}`, status: "connection refused" }).replaceAll("/", "\\u002f"),
    JSON.stringify({ output: `Authorization: Basic ${Buffer.from("abcfixture-user:fixture-password").toString("base64")}\nconnection refused` }),
    JSON.stringify({ Authorization: `Basic ${slashCredential}`, status: "connection refused" }).replace(slashCredential, `\\u0063${slashCredential.slice(1)}`),
    JSON.stringify({ Authorization: `Basic ${slashCredential}`, status: "connection refused" }).replace("Basic ", "Basic\\u0020"),
    JSON.stringify({ Authorization: "Basic Zml4dHVyZS11c2VyOm9sZHB3LW5ldy1zZWNyZXQ=", status: "connection refused" }),
  ].map((output) => output.replaceAll("/", "\\/"))
  const mockCommand = (stdout: string, stderr = "", error: Error | null = null) => {
    vi.mocked(spawn).mockImplementationOnce((() => {
      const child = Object.assign(new EventEmitter(), { stdout: new EventEmitter(), stderr: new EventEmitter() })
      queueMicrotask(() => {
        child.stdout.emit("data", Buffer.from(stdout))
        child.stderr.emit("data", Buffer.from(stderr))
        if (error) child.emit("error", error)
        child.emit("close", error ? 1 : 0, null)
      })
      return child
    }) as never)
  }

  it.each(["fixture-reader", "another-reader", "reader with spaces"])("hide sign-in headers for %s without needing a saved value", (username) => {
    const auth = fabricatedHeader(username)
    const diagnostic = "authorization failed; missing authorization header\nport: 8989; deluge is running\n"
    const text = `${diagnostic}> Authorization: ${auth}\r\n> pRoXy-AuThOrIzAtIoN:\t${auth}\nAuthorization: ${auth}`
    const shown = `${diagnostic}> Authorization: Basic ${authorizationHidden}\r\n> pRoXy-AuThOrIzAtIoN:\tBasic ${authorizationHidden}\nAuthorization: Basic ${authorizationHidden}`
    expect(hide(text)).toBe(shown)
    expect(JSON.parse(hide(JSON.stringify({ output: [text] })))).toEqual({ output: [shown] })
    expect(hide(`-H 'Authorization: ${auth}'`)).toBe(`-H 'Authorization: Basic ${authorizationHidden}'`)
    expect(hide(`authorization: bAsIc ${auth.slice(6)}`)).toBe(`authorization: bAsIc ${authorizationHidden}`)
    expect(hide(`X-Authorization: ${auth}\nauthorization policy: Basic public-example`)).toBe(`X-Authorization: ${auth}\nauthorization policy: Basic public-example`)
  })

  it("hide sign-in headers from a real offline command while keeping its benign output useful", async () => {
    const auth = fabricatedHeader("offline-reader")
    const command = `"${process.execPath}" -e "process.stdout.write('connected\\nAuthorization: ${auth}\\nport: 8989\\n')"`
    expect(await shell(command)).toBe(`connected\nAuthorization: Basic ${authorizationHidden}\nport: 8989\n`)
  })

  it.each(renderedHeaders)("hide JSON-rendered sign-in values without breaking their surrounding structure (%s)", (output) => {
    const shown = hide(output, overlappingValue.value, schemeValue.value)
    expect(shown).toContain(authorizationHidden)
    expect(shown).not.toContain("Zml4dHVyZS1wYXNzd29yZA==")
    expect(shown).not.toContain("OmZpeHR1cmUtcGFzc3dvcmQ=")
    expect(shown).not.toContain("LW5ldy1zZWNyZXQ=")
    expect(JSON.stringify(JSON.parse(shown))).toContain("connection refused")
    expect(hide(shown)).toBe(shown)
  })

  it("preserve saved-value masking when a malformed sign-in header contains a saved value", () => {
    const savedValue = "abcd_SECRET-1234567890"
    expect(hide(`Authorization: Basic ${savedValue}\nconnection refused`, savedValue))
      .toBe("Authorization: Basic ***\nconnection refused")
  })

  it("hold sign-in headers back when the saved-value reader fails", () => {
    saved = () => { throw new Error("fixture reader unavailable") }
    const hider = valueHider(ctx)
    expect(hider.hide(`Authorization: ${fabricatedHeader("withheld-reader")}`)).toBe(RESULT_WITHHELD)
    expect(hider.hide("")).toBe("")
  })

  it("hide sign-in headers without changing a valid command or losing neighboring diagnostics and saved-value masking", async () => {
    const command = "fixture-command --verbose"
    const auth = fabricatedHeader("command-reader")
    mockCommand(`connected\n> Authorization: ${auth}\napiKey: ${KEY}\nHTTP/1.1 200 OK\n`)
    expect(await shell(command)).toBe(`connected\n> Authorization: Basic ${authorizationHidden}\napiKey: ${HIDDEN}\nHTTP/1.1 200 OK\n`)
    expect(spawn).toHaveBeenLastCalledWith("/bin/sh", expect.arrayContaining([command]), expect.any(Object))
    expect(valueHider(ctx).replacementIn(`Authorization: Basic ${authorizationHidden}`)).toBe(authorizationHidden)
  })

  it.each([3, "ERR_CHILD_PROCESS_STDIO_MAXBUFFER"])("hide sign-in headers in failed command streams and errors (%s)", async (code) => {
    const logged: LogEvent[] = []
    const stop = registerGlobalLogSink((entry) => { if (entry.event === "tool.error") logged.push(entry) })
    try {
      const auth = fabricatedHeader("failed-reader")
      mockCommand(`output\nAuthorization: ${auth}\n${KEY}\n`, `warning\n> Proxy-Authorization: ${auth}\nconnection refused\n`, Object.assign(new Error(), { code }))
      const outcome = await executeTool("shell", { command: "fixture-command --fail" }, ctx)
      const error = (outcome as { error: Error & { stdout: string; stderr: string } }).error
      for (const text of [outcome.text, error.message, error.stack!, error.stdout, error.stderr]) expect(text).not.toContain(auth)
      expect(error.stdout).toContain(`Authorization: Basic ${authorizationHidden}`)
      expect(error.stdout).toContain(HIDDEN)
      expect(error.stderr).toContain("connection refused")
      expect(error.stderr).toContain(`Proxy-Authorization: Basic ${authorizationHidden}`)
      expect(outcome.text).toContain(code === 3 ? "exited with code 3" : "exceeded the output buffer")
      expect(logged).toHaveLength(1)
      expect(validateSchemaAndRedaction(logged)).toEqual([])
      expect(logged[0]!.message).toContain("connection refused")
      expect(logged[0]!.message).toContain("[REDACTED:basic_authorization]")
      expect(logged[0]!.message).not.toContain(auth)
    } finally { stop() }
  })

  it("hide sign-in headers in a thrown diagnostic and its stack", async () => {
    const logged: LogEvent[] = []
    const stop = registerGlobalLogSink((entry) => { if (entry.event === "tool.error") logged.push(entry) })
    try {
      const auth = fabricatedHeader("error-reader")
      const error = new Error(`request failed\n> Authorization: ${auth}\nconnection refused`)
      const outcome = await executeTool("read_file", { path: "unused-fixture" }, ctx, async () => { throw error })
      expect(outcome.text).toBe(`request failed\n> Authorization: Basic ${authorizationHidden}\nconnection refused`)
      expect(error.stack).not.toContain(auth)
      expect(logged).toHaveLength(1)
      expect(validateSchemaAndRedaction(logged)).toEqual([])
      expect(logged[0]!.message).toContain("request failed")
      expect(logged[0]!.message).toContain("connection refused")
    } finally { stop() }
  })

  it.each(renderedHeaders)("hide JSON-rendered sign-in values in ordinary and exceptional output and saved copies (%s)", async (output) => {
    saved = () => [overlappingValue, schemeValue]
    mockCommand(output)
    const shown = await shell("fixture-command")
    expect(shown).toBe(valueHider(ctx).hide(output))
    mockCommand(output, output, Object.assign(new Error(), { code: 3 }))
    const outcome = await executeTool("shell", { command: "fixture-command --fail" }, ctx)
    const error = (outcome as { error: Error & { stdout: string; stderr: string } }).error
    for (const text of [outcome.text, error.message, error.stack!, error.stdout, error.stderr]) {
      expect(text).toContain(authorizationHidden)
      expect(text).not.toContain("Zml4dHVyZS1wYXNzd29yZA==")
      expect(text).not.toContain("OmZpeHR1cmUtcGFzc3dvcmQ=")
      expect(text).not.toContain("LW5ldy1zZWNyZXQ=")
    }
    mockCommand(`${output}\n${"diagnostic line\n".repeat(2100)}finished\n`)
    expect(await shell("fixture-command --long-output")).toContain("output cut")
    const [file] = fs.readdirSync(path.join(home, "state", "tool-output"))
    const copy = fs.readFileSync(path.join(home, "state", "tool-output", file!), "utf8")
    expect(copy).toContain(authorizationHidden)
    expect(copy).not.toContain("Zml4dHVyZS1wYXNzd29yZA==")
    expect(copy).not.toContain("OmZpeHR1cmUtcGFzc3dvcmQ=")
    expect(copy).not.toContain("LW5ldy1zZWNyZXQ=")
    expect(copy).toContain("finished")
  })

  it("hide sign-in headers before foreground output is cut and saved", async () => {
    const auth = fabricatedHeader("long-output-reader")
    mockCommand(`> Authorization: ${auth}\n${"diagnostic line\n".repeat(2100)}finished\n`)
    const shown = await shell("fixture-command --long-output")
    expect(shown).toContain("output cut")
    expect(shown).toContain("finished")
    const [file] = fs.readdirSync(path.join(home, "state", "tool-output"))
    const copy = fs.readFileSync(path.join(home, "state", "tool-output", file!), "utf8")
    expect(copy).not.toContain(auth)
    expect(copy).toContain(`Authorization: Basic ${authorizationHidden}`)
  })

  it("hide sign-in headers across background chunks and separate streams, including after a long line is cut", async () => {
    const proc = Object.assign(new EventEmitter(), { stdout: new EventEmitter(), stderr: new EventEmitter(), stdin: null, pid: 7, kill: vi.fn() })
    vi.mocked(spawn).mockReturnValueOnce(proc as never)
    const owner = { agentName: "helper", agentRoot: home }
    const { id } = spawnBackgroundShell("fixture-command --background", owner)
    const auth = fabricatedHeader("background-reader")
    proc.stdout.emit("data", Buffer.from("connected\n> Author"))
    proc.stderr.emit("data", Buffer.from("warning\n"))
    proc.stdout.emit("data", Buffer.from(`ization: ${auth.slice(0, 15)}`))
    expect(await execTool("shell_tail", { id }, ctx)).not.toContain(auth.slice(6, 15))
    proc.stderr.emit("data", Buffer.from(`Proxy-Authorization: ${auth}\nport: 8989\n`))
    proc.stdout.emit("data", Buffer.from(`${auth.slice(15)}\nfinished\n`))
    for (const shown of [await execTool("shell_tail", { id }, ctx), await execTool("shell_status", { id }, ctx)]) {
      expect(shown).not.toContain(auth)
      expect(shown).toContain(authorizationHidden)
      expect(shown).toContain("warning")
      expect(shown).toContain("finished")
      expect(shown).toContain("port: 8989")
    }
    proc.stdout.emit("data", Buffer.from(`Authorization: Basic ${"Z".repeat(61_000)}`))
    proc.stdout.emit("data", Buffer.from("R".repeat(100)))
    const shown = await execTool("shell_tail", { id }, ctx)
    expect(shown).not.toContain("Z".repeat(10))
    expect(shown).not.toContain("R".repeat(10))
    expect(shown).toContain(`Authorization: Basic ${authorizationHidden}`)
  })

  it.each(renderedHeaders)("hide JSON-rendered sign-in values across background chunks (%s)", async (output) => {
    saved = () => [overlappingValue, schemeValue]
    const proc = Object.assign(new EventEmitter(), { stdout: new EventEmitter(), stderr: new EventEmitter(), stdin: null, pid: 7, kill: vi.fn() })
    vi.mocked(spawn).mockReturnValueOnce(proc as never)
    const { id } = spawnBackgroundShell("fixture-command", { agentName: "helper", agentRoot: home })
    const split = output.indexOf("Basic") + "Basic".length + 6
    proc.stdout.emit("data", Buffer.from(output.slice(0, split)))
    expect(await execTool("shell_tail", { id }, ctx)).toContain(authorizationHidden)
    proc.stdout.emit("data", Buffer.from(`${output.slice(split)}\nfinished\n`))
    for (const shown of [await execTool("shell_tail", { id }, ctx), await execTool("shell_status", { id }, ctx)]) {
      expect(shown).toContain(authorizationHidden)
      expect(shown).not.toContain("Zml4dHVyZS1wYXNzd29yZA==")
      expect(shown).not.toContain("OmZpeHR1cmUtcGFzc3dvcmQ=")
      expect(shown).not.toContain("LW5ldy1zZWNyZXQ=")
      expect(shown).toContain("connection refused")
      expect(shown).toContain("finished")
    }
  })

  it("are replaced in what a command prints, while the command gets the real one", async () => {
    expect(await shell('key=$(cat sonarr.key); echo "the key is $key."; echo "${#key}"')).toBe(`the key is ${HIDDEN}.\n18\n`)
  })

  it("are replaced in a long output, in its saved copy, and when read_file opens a copy saved before", async () => {
    const shown = await shell(`cat sonarr.key; echo; seq 1 2500; cat sonarr.key`)
    expect(shown).not.toContain(KEY)
    expect(shown.trimEnd().endsWith(HIDDEN)).toBe(true)
    const [file] = fs.readdirSync(path.join(home, "state", "tool-output"))
    const copy = path.join(home, "state", "tool-output", file!)
    expect(fs.readFileSync(copy, "utf8")).not.toContain(KEY)
    fs.writeFileSync(copy, `apiKey: ${KEY}\nport: 8989\n`)
    expect(await execTool("read_file", { path: copy }, ctx)).toBe(`apiKey: ${HIDDEN}\nport: 8989\n`)
  })

  it("are replaced in a failed command's message, stack and streams", async () => {
    const outcome = await executeTool("shell", { command: "cat sonarr.key; cat sonarr.key >&2; exit 3" }, ctx)
    const error = (outcome as { error: Error & { stdout: string; stderr: string } }).error
    expect(outcome.text).toContain("exited with code 3")
    expect(outcome.text.split(HIDDEN)).toHaveLength(3)
    expect([outcome.text, error.message, error.stack, error.stdout, error.stderr].join()).not.toContain(KEY)
  })

  it("are replaced in what any other tool throws, a string or an error without a stack", async () => {
    const text = `it broke at ${HIDDEN}`
    expect(await executeTool("helper_probe", {}, ctx)).toMatchObject({ text, error: text })
    const failing = (error: unknown) => executeTool("read_file", { path: "sonarr.key" }, ctx, async () => { throw error })
    expect(await failing("nothing to hide")).toMatchObject({ error: "nothing to hide" })
    expect(await failing(new DOMException(`aborted ${KEY}`, "AbortError"))).toMatchObject({ text: `aborted ${HIDDEN}`, error: { name: "AbortError", message: `aborted ${HIDDEN}` } })
    expect(await failing(Object.freeze(new TypeError(KEY)))).toMatchObject({ text: HIDDEN, error: { name: "TypeError", message: HIDDEN } })
    const bare = Object.assign(new Error(KEY), { stack: undefined })
    expect(await executeTool("read_file", { path: "sonarr.key" }, ctx, async () => { throw bare })).toMatchObject({ text: HIDDEN })
    expect(bare.message).toBe(HIDDEN)
  })

  it("are replaced in a background command's output, even when a line arrives in two pieces", async () => {
    const proc = Object.assign(new EventEmitter(), { stdout: new EventEmitter(), stderr: new EventEmitter(), stdin: null, pid: 7, kill: vi.fn() })
    vi.mocked(spawn).mockReturnValueOnce(proc as never)
    const { id } = spawnBackgroundShell("print the key", { agentName: "helper", agentRoot: home })
    proc.stdout.emit("data", Buffer.from(`\nstart\nkey ${KEY.slice(0, 9)}`))
    proc.stderr.emit("data", Buffer.from("a warning\n"))
    proc.stdout.emit("data", Buffer.from(`${KEY.slice(9)}\ndone\n`))
    const owner = { agentName: "helper", agentRoot: home }
    expect(getShellSession(id, owner)!.output.filter(Boolean)).toEqual(["start", "a warning", `key ${KEY}`, "done"])
    expect(tailShellSession(id, owner)).toContain(KEY)
    expect(await execTool("shell_tail", { id }, ctx)).toContain(`key ${HIDDEN}\n`)
    const status = JSON.parse(await execTool("shell_status", { id }, ctx))
    expect(status.output).toContain(`key ${HIDDEN}`)
  })

  it("are never left in half when a background line is cut or outlasts the kept lines, and its newest output still shows", () => {
    const proc = Object.assign(new EventEmitter(), { stdout: new EventEmitter(), stderr: new EventEmitter(), stdin: null, pid: 7, kill: vi.fn() })
    vi.mocked(spawn).mockReturnValueOnce(proc as never)
    const owner = { agentName: "helper", agentRoot: home }
    const { id } = spawnBackgroundShell("download", owner)
    const output = () => tailShellSession(id, owner)!
    const print = (text: string) => proc.stdout.emit("data", Buffer.from(text))
    print("x".repeat(40_000) + KEY.slice(0, 9))
    print(KEY.slice(9) + "y".repeat(29_990))
    expect(output()).toHaveLength(30_000)
    expect(output().endsWith("y".repeat(29_990))).toBe(true)
    expect(output()).not.toContain(KEY.slice(-6))
    print(`\nkey ${KEY.slice(0, 9)}`)
    proc.stderr.emit("data", Buffer.from("warning\n".repeat(250)))
    print(`${KEY.slice(9)} FAILED: disk full`)
    expect(output()).toContain(`key ${KEY} FAILED: disk full`)
    expect(getShellSession(id, owner)!.output.length).toBeLessThanOrEqual(202)
  })

  it("are replaced before grep clips a line or read_file cuts one, which could leave half a key", async () => {
    fs.writeFileSync(path.join(home, "long.txt"), `${"x".repeat(485)}${KEY}\n`)
    fs.writeFileSync(path.join(home, "longer.txt"), `${"x".repeat(29_990)}${KEY}\n`)
    expect(await execTool("grep", { pattern: "x", path: "long.txt" }, ctx)).not.toContain(KEY.slice(0, 6))
    const first = await execTool("read_file", { path: "longer.txt" }, ctx)
    expect(first + await execTool("read_file", { path: "longer.txt", offset: "1", char_offset: "30001" }, ctx)).not.toContain(KEY.slice(0, 6))
  })

  it("cover both the old and the new key when a command changes one", async () => {
    const shown = await shell("cat sonarr.key; echo; printf 0b1c2d3e4f5a6b7c > sonarr.key; cat sonarr.key")
    expect(shown).toBe(`${HIDDEN}\n${HIDDEN}`)
  })

  it("are found as JSON, a URL and XML write them, and in each line of a key of several lines", () => {
    const odd = `p"a\\s&s/<w>'9`
    expect(hide(JSON.stringify({ a: odd }), odd)).toBe('{"a":"***"}')
    expect(hide(JSON.stringify(JSON.stringify({ a: odd })), odd)).toBe(String.raw`"{\"a\":\"***\"}"`)
    expect(hide(`?k=${encodeURIComponent(odd)}&n=1`, odd)).toBe("?k=***&n=1")
    expect(hide(`<v>p&quot;a\\s&amp;s/&lt;w&gt;&apos;9</v>`, odd)).toBe("<v>***</v>")
    for (const [text, value] of [
      ["a%2fb%2bc12345", "a/b+c12345"], ["a/b%2Bc12345", "a/b+c12345"], [String.raw`a\/b+c12345`, "a/b+c12345"], [String.raw`a/b\u002Bc12345`, "a/b+c12345"],
      ["it&#39;s-a-longpw", "it's-a-longpw"], ["it&#x27;s-a-longpw", "it's-a-longpw"], ["my+long+pass+1", "my long pass 1"], [String.raw`cl\u00e9-12345`, "clé-12345"], ["cl%C3%A9-12345", "clé-12345"], [String.raw`ab\tcd3f9a0c77`, "ab\tcd3f9a0c77"],
    ]) expect(hide(`<${text}>`, value!)).toBe("<***>")
    const pem = "-----BEGIN KEY-----\nMIIEvQIBADANBg\n\nkqhkiG9w0BAQEF\n-----END KEY-----\n"
    expect(hide(`1 ${pem}`, pem)).toBe("1 -----BEGIN KEY-----\n***\n\n***\n-----END KEY-----\n")
    expect(hide('"apiKey": {\n"id": 7', '{\n"private_key": "3f9a0c77d1e2"\n}')).toBe('"apiKey": {\n"id": 7')
    expect(hide("password=!!", "!!")).toBe("password=***")
    expect(hide("abcd1234efgh abcd1234", "abcd1234", "abcd1234efgh")).toBe("*** ***")
  })

  it("leave an ordinary word alone unless it is labelled as a secret", () => {
    const plain = "deluge is running in /config/deluge\nkey features: deluge\npassword: deluged\nbypass deluge, monkey deluge, any key deluge\nhttp://deluge:8112"
    expect(hide(plain, "deluge")).toBe(plain)
    expect(hide("http://localhost:8112 port 8112", "8112")).toBe("http://localhost:8112 port 8112")
    expect(hide("Transmission transmission", "transmission")).toBe("Transmission transmission")
    for (const [text, shown] of [
      ["DELUGE_PASSWORD=deluge", "DELUGE_PASSWORD=***"], ['{"password": "deluge"}', '{"password": "***"}'], [String.raw`{\"apiKey\":\"deluge\"}`, String.raw`{\"apiKey\":\"***\"}`],
      ["<Password>deluge</Password>", "<Password>***</Password>"], ["http://admin:deluge@tv:8112", "http://admin:***@tv:8112"], ["--password deluge", "--password ***"], ["userPass=deluge", "userPass=***"], ["KEY='deluge'", "KEY='***'"],
      ["DBPASS=deluge", "DBPASS=***"], ["dbpass: deluge", "dbpass: ***"], ["ENCRYPTIONKEY=deluge", "ENCRYPTIONKEY=***"], ["--db-pass deluge", "--db-pass ***"], ["--dbpass deluge", "--dbpass ***"], ["--encryptionKey deluge", "--encryptionKey ***"], ["-pass deluge", "-pass ***"],
      ["machine tv login admin password deluge", "machine tv login admin password ***"], ["requirepass deluge", "requirepass ***"],
    ]) expect(hide(text!, "deluge")).toBe(shown)
  })

  it("are looked for in the agent's own home when a caller doesn't say which", () => {
    saved = ({ agentRoot }) => [{ name: "it", value: agentRoot }]
    expect(valueHider({ agentName: "helper" }).hide(`in ${getAgentRoot("helper")}`)).toBe("in [hidden: it; read it into a variable]")
  })

  it("hold the output back when they can't be read, and never log what the reader quoted", async () => {
    saved = () => { throw new SyntaxError(`Unexpected token in "${KEY}"`) }
    const logged: unknown[] = []
    const stop = registerGlobalLogSink((entry) => { logged.push(entry) })
    expect(await shell("cat sonarr.key; seq 1 2500")).toBe(RESULT_WITHHELD)
    stop()
    expect(JSON.stringify(logged)).toContain("SyntaxError")
    expect(JSON.stringify(logged)).not.toContain(KEY)
    expect(await shell("true")).toBe("")
    expect(await execTool("read_file", { path: "sonarr.key", offset: "10" }, ctx)).toBe(RESULT_WITHHELD)
    expect(await execTool("grep", { pattern: "e", path: "agent.json" }, ctx)).toBe(RESULT_WITHHELD)
    saved = () => { throw "no list" }
    expect(await execTool("read_file", { path: "sonarr.key" }, ctx)).toBe(RESULT_WITHHELD)
  })

  it("can't be lost by writing back what read_file showed", async () => {
    const file = path.join(home, "app.yml")
    fs.writeFileSync(file, `apiKey: ${KEY}\nport: 1\n`)
    const seen = await execTool("read_file", { path: file }, ctx)
    expect(await execTool("write_file", { path: file, content: seen.replace("port: 1", "port: 2") }, ctx)).toContain("hidden-key")
    expect(await execTool("edit_file", { path: file, old_string: "port: 1", new_string: seen }, ctx)).toContain("hidden-key")
    expect(fs.readFileSync(file, "utf8")).toBe(`apiKey: ${KEY}\nport: 1\n`)
    const edited = await execTool("edit_file", { path: file, old_string: "port: 1", new_string: "port: 2" }, ctx)
    expect(edited).not.toContain(KEY)
    expect(fs.readFileSync(file, "utf8")).toBe(`apiKey: ${KEY}\nport: 2\n`)
  })

  it("are none for another agent, a product without any, or a caller without an agent", () => {
    expect(valueHider({ agentName: "slugger", agentRoot: home }).hide(KEY)).toBe(KEY)
    saved = () => []
    expect(valueHider(ctx).hide(KEY)).toBe(KEY)
    expect(valueHider().hide(KEY)).toBe(KEY)
  })
})
