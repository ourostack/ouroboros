import { spawn } from "node:child_process"
import { once } from "node:events"
import { mkdtempSync, readFileSync, writeFileSync } from "node:fs"
import { tmpdir } from "node:os"
import { join } from "node:path"
import { expect, it } from "vitest"

// Every child loads its own copy of the real notice path. The fake transport accepts
// every delivery, even identical IDs, so a duplicate is visible in the owner's inbox.
const childScript = String.raw`
  const fs = require("node:fs")
  const ts = require("typescript")
  require.extensions[".ts"] = (module, file) => module._compile(ts.transpileModule(fs.readFileSync(file, "utf8"), {
    compilerOptions: { module: ts.ModuleKind.CommonJS, target: ts.ScriptTarget.ES2022, esModuleInterop: true },
  }).outputText, file)
  const fallback = require("./src/heart/provider-fallback")
  const sync = require("./src/heart/sync")
  const [agentRoot, inbox, time, action] = process.argv.slice(1)
  const now = Number(time)
  const chain = [{ provider: "anthropic", model: "opus" }, { provider: "minimax", model: "backup" }]
  const input = { agentRoot, agentName: "agent", chain }
  sync.setSyncOwnerNotifier(async (_agent, notice) => {
    await new Promise(resolve => setImmediate(resolve))
    if (action === "reject") throw new Error("fake transport unavailable")
    fs.appendFileSync(inbox, notice.text + "\n")
  })
  process.stdout.write("ready\n")
  process.stdin.once("data", async () => {
    const start = fallback.firstReadyChainIndex(agentRoot, chain, now)
    if (action === "recover") {
      require("node:assert/strict").equal(start, 0)
      await fallback.noteProviderServed({ ...input, lane: "outward", index: 0, now })
      return
    }
    if (action === "one-off") require("node:assert/strict").equal(start, 1)
    if (start === 0) fallback.coolDownProviderEntry(agentRoot, chain[0], "usage-limit", new Error("credit"), now)
    await fallback.noteProviderServed({ ...input, lane: "outward", index: 1, now: now + 1 })
    fallback.coolDownProviderEntry(agentRoot, chain[1], "server-error", new Error("outage"), now + 2)
    await fallback.noteProviderChainFailed({ ...input, now: now + 3 })
    process.exit(0)
  })
`

async function runTogether(root: string, inbox: string, times: number[], action: "fail" | "one-off" | "recover" | "reject"): Promise<void> {
  const workers = times.map((time) => {
    const child = spawn(process.execPath, ["-e", childScript, root, inbox, String(time), action], { stdio: ["pipe", "pipe", "inherit"] })
    const exit = once(child, "exit").then(([code]) => expect(code).toBe(0))
    return { child, ready: once(child.stdout, "data"), exit }
  })
  try {
    await Promise.all(workers.map(({ ready, exit }) => Promise.race([ready, exit])))
    for (const { child } of workers) child.stdin.end("go")
    await Promise.all(workers.map(({ exit }) => exit))
  } finally {
    for (const { child } of workers) if (child.exitCode === null) child.kill()
  }
}

it("delivers one backup and one chain-failed message across simultaneous processes, a one-off and a restart", async () => {
  const root = mkdtempSync(join(tmpdir(), "provider-notices-"))
  const inbox = join(root, "inbox")
  writeFileSync(inbox, "")
  const now = Date.parse("2026-12-27T23:50:00Z")
  const expectDeliveries = (count: number) => {
    const messages = readFileSync(inbox, "utf8").trim().split("\n")
    expect(messages).toHaveLength(2 * count)
    expect(messages.filter(text => text.includes("answering on MiniMax (backup)"))).toHaveLength(count)
    expect(messages.filter(text => text.includes("I can't answer anyone right now"))).toHaveLength(count)
  }
  await runTogether(root, inbox, [now, now + 1], "fail")
  expectDeliveries(1)
  await runTogether(root, inbox, [now + 20 * 60_000], "one-off")
  await runTogether(root, inbox, [now + 40 * 60_000], "one-off")
  expectDeliveries(1)
  await runTogether(root, inbox, [now + 2 * 60 * 60_000], "recover")
  await runTogether(root, inbox, [now + 25 * 60 * 60_000], "fail")
  expectDeliveries(2)
}, 30_000)

it("lets the next process retry both notices if neither was delivered or queued", async () => {
  const root = mkdtempSync(join(tmpdir(), "provider-retry-"))
  const inbox = join(root, "inbox")
  writeFileSync(inbox, "")
  const now = Date.now()
  await runTogether(root, inbox, [now], "reject")
  expect(readFileSync(inbox, "utf8")).toBe("")
  await runTogether(root, inbox, [now + 20 * 60_000], "one-off")
  expect(readFileSync(inbox, "utf8").trim().split("\n")).toEqual([
    expect.stringContaining("answering on MiniMax (backup)"),
    expect.stringContaining("I can't answer anyone right now"),
  ])
}, 30_000)
