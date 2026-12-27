// A stand-in agent: dist folder, bundle folder, seconds a turn takes (0 = never ends), the sender's DID.
const path = require("path"); const fs = require("fs")
const [dist, root, seconds, clientDid] = process.argv.slice(2)
;(async () => {
  const { startA2AServer } = require(path.join(dist, "a2a/server.js"))
  const { FileFriendStore, upsertAgentPeer } = await import("@ouro.bot/friends")
  const { didKeyIdentityFromEd25519, ready } = await import("@ouro.bot/friends/a2a-client")
  const sodium = await ready()
  const kp = sodium.crypto_sign_keypair()
  const identity = { ...didKeyIdentityFromEd25519({ sodium, ed25519Pub: kp.publicKey, ed25519Priv: kp.privateKey }), seed: Buffer.from(sodium.randombytes_buf(32)).toString("base64url") }
  const agentRoot = path.join(root, "slow.ouro"); fs.mkdirSync(agentRoot, { recursive: true })
  fs.writeFileSync(path.join(agentRoot, "agent.json"), JSON.stringify({ version: 2, enabled: true, humanFacing: { provider: "minimax", model: "m" }, agentFacing: { provider: "minimax", model: "m" }, phrases: { thinking: ["t"], tool: ["t"], followup: ["t"] } }))
  const store = new FileFriendStore(`${agentRoot}/friends`)
  const record = await upsertAgentPeer(store, { name: "Asker", agentId: clientDid, trustLevel: "family", a2a: { did: clientDid, agentId: clientDid, endpointUrl: "https://asker.example/a2a" } })
  await store.put(record.id, { ...record, admissionState: "active" })
  const server = await startA2AServer({ agentName: "slow", agentRoot, port: 0, identity, turnRunner: (input) => { input.onTurnStart?.(); return new Promise((done) => { if (+seconds) setTimeout(() => done({ response: "the made-up answer" }), seconds * 1000) }) } })
  console.log(new URL("/.well-known/agent-card.json", server.url).toString())
})().catch((e) => { console.error(e); process.exit(1) })
