// The provider is a stand-in; the A2A runner, engine and session writer are production code, in fresh child processes.
const assert = require("node:assert/strict")
const fs = require("node:fs")
const os = require("node:os")
const path = require("node:path")
const http = require("node:http")
const { fork } = require("node:child_process")
const { setAgentName } = require("../../dist/heart/identity")
const agentName = "synthetic-3795-engine"
const root = path.join(os.homedir(), "AgentBundles", `${agentName}.ouro`)
setAgentName(agentName)

function syntheticIdentity(sodium, byte) {
  const seed = new Uint8Array(32).fill(byte)
  const keys = sodium.crypto_sign_seed_keypair(seed)
  const { didKeyIdentityFromEd25519 } = require("@ouro.bot/friends/a2a-client")
  return { ...didKeyIdentityFromEd25519({ sodium, ed25519Pub: keys.publicKey, ed25519Priv: keys.privateKey }), seed: Buffer.from(seed).toString("base64url") }
}

async function child() {
  const { createProviderCredentialRecord, cacheProviderCredentialRecords } = require("../../dist/heart/provider-credentials")
  cacheProviderCredentialRecords(agentName, [createProviderCredentialRecord({
    provider: "azure", credentials: { apiKey: "synthetic-not-a-secret" },
    config: { endpoint: process.argv[3], deployment: "stand-in", apiVersion: "2025-04-01-preview" },
    provenance: { source: "manual" },
  })])
  const { ready } = require("@ouro.bot/friends/a2a-client")
  const sodium = await ready()
  const { startA2AServer } = require("../../dist/a2a/server")
  const server = await startA2AServer({ agentName, agentRoot: root, port: 0, identity: syntheticIdentity(sodium, 2) })
  let stopped
  const close = () => stopped ??= server.close()
  await server.replayed
  process.send({ endpoint: server.endpointUrl })
  process.on("message", async (message) => {
    if (message === "query") {
      const { sessionToolDefinitions } = require("../../dist/repertoire/tools-session")
      const query = sessionToolDefinitions.find((entry) => entry.tool.function.name === "query_active_work")
      process.send({ status: await query.handler({}, { signin: async () => undefined }) })
    } else {
      await close()
      process.disconnect()
    }
  })
  process.once("disconnect", () => {
    close().catch((error) => { console.error(error); process.exitCode = 1 })
  })
}

async function parent() {
  const out = process.argv[2]
  assert(out)
  assert.equal(os.homedir(), path.join(path.dirname(path.resolve(out)), "active-work-home"), "run only in the workflow's isolated HOME")
  assert(!fs.existsSync(root), "refuse a previously used synthetic bundle")
  fs.mkdirSync(out, { recursive: true })
  fs.mkdirSync(path.join(root, "psyche"), { recursive: true })
  for (const name of fs.readdirSync(path.resolve("SerpentGuide.ouro", "psyche"))) {
    if (name.endsWith(".md")) fs.copyFileSync(path.resolve("SerpentGuide.ouro", "psyche", name), path.join(root, "psyche", name))
  }
  fs.writeFileSync(path.join(root, "agent.json"), JSON.stringify({
    version: 2, enabled: true, humanFacing: { provider: "azure", model: "stand-in" },
    agentFacing: { provider: "azure", model: "stand-in" },
    vault: { email: "synthetic@example.invalid", serverUrl: "http://127.0.0.1:1" },
  }))
  const { ready } = require("@ouro.bot/friends/a2a-client")
  const sodium = await ready()
  const sender = syntheticIdentity(sodium, 1)
  const peer = syntheticIdentity(sodium, 2)
  const { FileFriendStore, upsertAgentPeer } = require("@ouro.bot/friends")
  const friends = new FileFriendStore(path.join(root, "friends"))
  await upsertAgentPeer(friends, { name: "Synthetic sender", agentId: sender.did, trustLevel: "family",
    a2a: { did: sender.did, agentId: sender.did, endpointUrl: "http://127.0.0.1:1" } })
  const friend = await friends.findByExternalId("a2a-agent", sender.did)
  assert(friend)
  await friends.put(friend.id, { ...friend, admissionState: "active" })
  let calls = 0
  let sawTurn
  let failTurn
  let releaseTurn
  const seenTurn = new Promise((resolve, reject) => { sawTurn = resolve; failTurn = reject })
  seenTurn.catch(() => undefined)
  const releasedTurn = new Promise((resolve) => { releaseTurn = resolve })
  const model = http.createServer((req, res) => {
    let body = ""
    req.on("data", (chunk) => { body += chunk })
    req.on("end", async () => {
      try {
      const asked = JSON.parse(body)
      fs.appendFileSync(path.join(out, "provider-requests.jsonl"), JSON.stringify(asked) + "\n")
      const n = ++calls
      const item = { type: "function_call", id: `f${n}`, call_id: `c${n}`, name: "settle",
        arguments: JSON.stringify({ answer: "The synthetic request is answered.", intent: "complete" }), status: "completed" }
      const done = { id: `r${n}`, object: "response", status: "completed", output: [item],
        usage: { input_tokens: 1, output_tokens: 1, total_tokens: 2 } }
      if (!asked.stream) {
        res.setHeader("content-type", "application/json")
        res.end(JSON.stringify(done))
        return
      }
      assert(JSON.stringify(asked.input).includes("This is a made-up request."), "the provider must receive the actual synthetic ask")
      sawTurn()
      await releasedTurn
      res.setHeader("content-type", "text/event-stream")
      for (const event of [
        { type: "response.output_item.added", output_index: 0, item: { ...item, arguments: "" } },
        { type: "response.function_call_arguments.delta", output_index: 0, item_id: item.id, delta: item.arguments },
        { type: "response.output_item.done", output_index: 0, item },
        { type: "response.completed", response: done },
      ]) res.write(`event: ${event.type}\ndata: ${JSON.stringify(event)}\n\n`)
      res.end()
      } catch (error) {
        console.error(error)
        failTurn(error)
        res.statusCode = 500
        res.end(JSON.stringify({ error: { message: "synthetic provider proof failed" } }))
      }
    })
  })
  await new Promise((resolve) => model.listen(0, "127.0.0.1", resolve))
  const endpoint = `http://127.0.0.1:${model.address().port}`
  let worker
  let workerEnded
  async function start() {
    worker = fork(__filename, ["--serve", endpoint], { stdio: ["ignore", "inherit", "inherit", "ipc"] })
    const current = worker
    workerEnded = new Promise((resolve) => current.once("exit", (code) => resolve(new Error(`engine exited before provider completion: ${code}`))))
    // Chosen by #3795's synthetic walk, 2026-12-31: bounded provider/engine work, without a persistent worker.
    const deadline = setTimeout(() => { if (current.exitCode === null) current.kill("SIGTERM") }, 90000)
    current.once("exit", () => clearTimeout(deadline))
    return new Promise((resolve, reject) => {
      worker.once("message", (message) => resolve(message.endpoint))
      worker.once("exit", (code) => reject(new Error(`engine exited before readiness: ${code}`)))
    })
  }
  async function stop() {
    const current = worker
    worker = undefined
    if (current.exitCode !== null || current.signalCode !== null) {
      return current.exitCode
    }
    const exited = new Promise((resolve) => current.once("exit", resolve))
    if (current.connected) current.send("stop", (error) => {
      if (error) { console.error(error); current.kill("SIGTERM") }
    })
    else current.kill("SIGTERM")
    return exited
  }
  async function status() {
    const result = new Promise((resolve, reject) => {
      worker.once("message", (message) => resolve(message.status))
      worker.once("exit", (code) => reject(new Error(`engine exited during status: ${code}`)))
    })
    worker.send("query")
    return result
  }
  try {
    const url = await start()
    const { sealChatMessage, openChatMessage } = require("../../dist/a2a/sealed-chat")
    const message = sealChatMessage({ sodium, from: sender, recipientDid: peer.did, recipientEd25519Pub: peer.ed25519Pub,
      text: "This is a made-up request. Answer it with one short sentence.", conversationId: "engine-finished" })
    const response = await fetch(url, { method: "POST", headers: { "content-type": "application/json" },
      body: JSON.stringify({ jsonrpc: "2.0", id: "engine", method: "SendMessage",
        params: { configuration: { returnImmediately: true }, message: { role: "ROLE_USER", messageId: "engine-answer", contextId: "engine-finished",
          parts: message.parts } } }) })
    const accepted = await response.json()
    assert.equal(accepted.result.status.state, "TASK_STATE_WORKING")
    let providerDeadline
    try {
      await Promise.race([
        seenTurn,
        workerEnded.then((error) => { throw error }),
        new Promise((_, reject) => {
          // Chosen by #3795's walk, 2026-12-31: bounded start of a local model request, independent of child lifetime.
          providerDeadline = setTimeout(() => reject(new Error("engine did not reach the synthetic provider")), 30000)
        }),
      ])
    } finally {
      clearTimeout(providerDeadline)
    }
    const waiting = await status()
    fs.writeFileSync(path.join(out, "engine-waiting.txt"), waiting)
    assert.equal(fs.readdirSync(path.join(root, "state", "senses", "a2a", "pending-inbound")).length, 1, "transport must retain the held request")
    releaseTurn()
    let result
    const deadline = Date.now() + 30000 // Chosen by #3795's engine walk, 2026-12-31: bounded local completion after releasing the stand-in.
    do {
      assert(Date.now() < deadline, "engine did not finish the synthetic answer")
      await new Promise((resolve) => setTimeout(resolve, 100))
      result = await (await fetch(url, { method: "POST", headers: { "content-type": "application/json" },
        body: JSON.stringify({ jsonrpc: "2.0", id: "get", method: "GetTask",
          params: { id: accepted.result.id, accessToken: accepted.result.metadata.a2a.accessToken } }) })).json()
    } while (result.result.status.state === "TASK_STATE_WORKING")
    fs.writeFileSync(path.join(out, "engine-reply.json"), JSON.stringify(result, null, 2))
    assert.equal(result.result.status.state, "TASK_STATE_COMPLETED")
    const opened = await openChatMessage({ sodium, self: sender, message: result.result.status.message, senderDid: peer.did, senderEd25519Pub: peer.ed25519Pub })
    assert(opened.ok)
    assert.equal(opened.text, "The synthetic request is answered.")
    assert(calls > 0, "the production engine must call the stand-in provider")
    const before = await status()
    fs.writeFileSync(path.join(out, "engine-before-restart.txt"), before)
    assert(before.includes("this is my current top-level live world-state."))
    assert(!before.includes("/a2a/engine-finished: [active]"))
    const sessions = path.join(root, "state", "sessions")
    const files = fs.readdirSync(sessions, { recursive: true }).filter((file) => file.endsWith("engine-finished.json"))
    assert.equal(files.length, 1)
    const file = path.join(sessions, files[0])
    let saved
    const saveDeadline = Date.now() + 10000 // Chosen by #3795's walk, 2026-12-31: bounded persistence after the transport's completion.
    do {
      assert(Date.now() < saveDeadline, "the raw saved inbound never recorded its answer")
      saved = JSON.parse(fs.readFileSync(file, "utf8"))
      if (!saved.events.some((event) => event.provenance?.inbound?.answered)) await new Promise((resolve) => setTimeout(resolve, 50))
    } while (!saved.events.some((event) => event.provenance?.inbound?.answered))
    assert(saved.events.some((event) => event.toolCalls?.some((call) => call.function.name === "settle")))
    assert(saved.events.some((event) => event.provenance?.inbound?.answered))
    assert.equal(fs.readdirSync(path.join(root, "state", "senses", "a2a", "pending-inbound")).length, 0)
    const { readInboundOutcome } = require("../../dist/heart/session-path")
    const id = saved.events.find((event) => event.provenance.inbound?.answered).provenance.inbound.messageId.slice("a2a:".length)
    assert.equal(readInboundOutcome(root, "a2a", id).outcome, "answered")
    assert.equal(await stop(), 0, "engine process must exit cleanly")
    const beforeCalls = calls
    await start()
    const after = await status()
    fs.writeFileSync(path.join(out, "engine-after-cold-restart.txt"), after)
    assert(after.includes("this is my current top-level live world-state."))
    assert(!after.includes("/a2a/engine-finished: [active]"))
    assert.equal(calls, beforeCalls, "restart must not replay finished work")
    assert.equal(await stop(), 0, "engine process must exit cleanly")
    console.log("| Real engine walk | Result |\n|---|---|\n| Production provider → settle → raw answered inbound and receipt; completed chat absent from tool | passed |\n| New process restart: completed chat absent, no replay | passed |")
  } finally {
    releaseTurn()
    try {
      if (worker) {
        const code = await stop()
        if (code !== 0) { console.error(`engine cleanup exited ${code}`); process.exitCode = 1 }
      }
    } finally {
      await new Promise((resolve) => model.close(resolve))
    }
  }
}
(process.argv[2] === "--serve" ? child() : parent()).catch((error) => { console.error(error); process.exitCode = 1 })
