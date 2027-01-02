// A tool server that fails to start until the file named first exists, and writes each call it gets to the second.
import fs from "node:fs"; import readline from "node:readline"
const [flag, log] = process.argv.slice(2)
if (!fs.existsSync(flag)) { console.error("not ready"); process.exit(1) }
const say = (id, result) => process.stdout.write(JSON.stringify({ jsonrpc: "2.0", id, result }) + "\n")
readline.createInterface({ input: process.stdin }).on("line", (line) => {
  const m = JSON.parse(line)
  if (m.method === "initialize") say(m.id, { protocolVersion: m.params.protocolVersion, capabilities: { tools: {} }, serverInfo: { name: "lateshop", version: "1" } })
  else if (m.method === "tools/list") say(m.id, { tools: [{ name: "lookup", description: "Look an item up", inputSchema: { type: "object", properties: { item: { type: "string" } } } }] })
  else if (m.method === "tools/call") { fs.appendFileSync(log, JSON.stringify(m.params) + "\n"); say(m.id, { content: [{ type: "text", text: "four films are waiting" }] }) }
  else if (m.id !== undefined) say(m.id, {})
})
