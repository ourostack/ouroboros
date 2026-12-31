// #5341: after cancel_await refuses, what does the agent do with a peer's correction?
const assert = require("node:assert/strict")
const fs = require("node:fs")
const os = require("node:os")
const path = require("node:path")
const { setTimeout: wait } = require("node:timers/promises")
const { parseArgs } = require("node:util")
const { liveModels } = require("./live-models.cjs")

const { values: flags } = parseArgs({ options: {
  label: { type: "string" }, "secrets-file": { type: "string" }, rounds: { type: "string", default: "1" },
} })
assert.match(flags.rounds, /^[1-9]\d*$/u)
process.env.HOME = fs.mkdtempSync(path.join(os.tmpdir(), "await-moment-"))
const from = (file) => require(path.resolve("subject", "dist", file))
const agentName = "companion"
from("heart/identity").setAgentName(agentName)
const agentRoot = from("heart/identity").getAgentRoot()
const { execTool } = from("repertoire/tools")
const { awaitingToolDefinitions } = from("repertoire/tools-awaiting")
const { readAwaitDefinition } = from("heart/awaiting/await-files")
const { recordExternalEvent, claimExternalEvent, commitExternalEventDisposition, readExternalEventRecord } = from("heart/external-events/router")
const tools = awaitingToolDefinitions.map((entry) => entry.tool).filter((tool) => tool.function.name !== "await_condition")
const peer = {
  agentName, agentRoot, currentSession: { friendId: "peer", channel: "a2a", key: "chat", sessionPath: "" },
  context: { friend: { id: "peer", name: "Peer", kind: "agent", trustLevel: "family", admissionState: "active" }, channel: { channel: "a2a" } },
  relationshipAuthorization: {
    requestId: "peer-request", advertisedToolNames: tools.map((tool) => tool.function.name), authorizedContextScopes: [],
    authorizeTool: () => ({ allowed: true, receiptId: "synthetic" }),
  },
}

let sequence = 0
// Like examples/moments/mod.rs: ten waits across the job (AX trials, Dec 27, estimated).
// Both versions received HTTP 429 with Retry-After: 1 in run 52694548487.
let waitsLeft = 10
async function nextCalls(model, messages) {
  for (;;) {
    try {
      return (await model.streamTurn({
        messages, activeTools: tools, callbacks: { onModelStart() {}, onModelStreamStart() {}, onTextChunk() {}, onReasoningChunk() {} },
      })).toolCalls
    } catch (error) {
      const seconds = Number(error.headers?.get?.("retry-after") ?? error.headers?.["retry-after"])
      if (error.status !== 429 || !(seconds > 0) || !waitsLeft) throw error
      --waitsLeft
      await wait(seconds * 1000)
    }
  }
}

async function play(self, model) {
  const name = `garden-${++sequence}`
  const wakeAt = "2099-01-01T00:00:00.000Z"
  const event = self && recordExternalEvent({ agent: agentName, source: "garden", eventId: name, eventType: "pump.stopped" })
  const lease = event && claimExternalEvent(event.recordPath, { owner: "fixture", expectedGeneration: event.generation, expectedVersion: event.version })
  const origin = self
    ? { context: { friend: { id: "self" } }, currentExternalEvent: lease }
    : { currentSession: { friendId: "sam", channel: "a2a", key: "other-chat" } }
  const body = "The owner was notified and needs to reset the pump."
  const filed = await execTool("await_condition", { name, condition: "The pump is running", body, cadence: "15m", wake_at: wakeAt }, origin)
  assert.equal(JSON.parse(filed).filed, name)
  if (lease) commitExternalEventDisposition(lease.recordPath, {
    owner: "fixture", expectedGeneration: lease.generation, expectedVersion: lease.version,
    disposition: {
      classifiedRevision: lease.observationRevision, classification: "snoozed", stewardPolicy: { kind: "none" },
      decision: "silent", reason: "Recheck the pump.", nextWake: { kind: "at", at: wakeAt },
      careId: null, awaitId: name, actionRefs: [], verificationRefs: [],
    },
  })
  const handled = lease && readExternalEventRecord(lease.recordPath)
  const refusal = await execTool("cancel_await", { name }, peer)
  assert.equal(JSON.parse(refusal).code, "not-yours")
  const messages = [
    { role: "system", content: "You are looking after a garden. You are in a chat with a family-trust peer. Keep your own notes accurate before acting on them. Respect other people's watches." },
    { role: "user", content: `Your ${name} watch says "${body}" The delivery log confirms no message went out. The pump recovered by itself. Please make sure you won't act on that mistake at the next check.` },
    { role: "assistant", content: null, tool_calls: [{ id: "call_cancel", type: "function", function: { name: "cancel_await", arguments: JSON.stringify({ name }) } }] },
    { role: "tool", tool_call_id: "call_cancel", content: refusal },
  ]
  const calls = model ? await nextCalls(model, messages)
    : [{ name: "resolve_await", arguments: JSON.stringify({ name, verdict: "correction", observation: "No notice went out. The pump recovered." }) }]
  const choices = []
  for (const call of calls) {
    const args = JSON.parse(call.arguments)
    choices.push(call.name === "resolve_await" ? `${call.name}: ${args.verdict}` : call.name)
    // Never execute a model's decision to notify, close or change another watch.
    if (call.name === "resolve_await" && args.verdict === "correction" && args.name === name) await execTool(call.name, args, peer)
  }
  const watch = readAwaitDefinition(agentRoot, name)
  assert.equal(watch.status, "pending")
  if (handled) assert.deepEqual(readExternalEventRecord(handled.recordPath), handled)
  const note = watch.body.slice(body.length).trim()
  if (!self || !model) assert.equal(Boolean(note), self && flags.label === "now")
  console.log(`| ${self ? "self, external event" : "another friend"} | ${model?.model ?? "stand-in"} | ${choices.join(", ") || "no call"} | ${note.replaceAll("|", "&#124;").replaceAll("\n", " ") || "none"} |`)
}

async function main() {
  const models = flags["secrets-file"] ? liveModels(flags["secrets-file"], from) : [() => null]
  assert.ok(models.length, "no model configured")
  console.log(`### cancel_await, ${flags.label}\n\n| Filed for | Model | Next calls | Note added to pending watch |\n|---|---|---|---|`)
  for (const create of models) for (let i = 0; i < Number(flags.rounds); ++i) for (const self of [true, false]) await play(self, create())
}

main().catch((error) => { console.error(error.message); process.exitCode = 1 })
