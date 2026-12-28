// Runs the public mail service's own code (ourostack/ouro-work-substrate, apps/mail-worker) with mail kept in memory; nothing leaves this machine.
import http from "node:http"; import { createHash } from "node:crypto"
import { handleControlRequest } from "../apps/mail-worker/src/control"; import { receiveInboundMail } from "../apps/mail-worker/src/inbound"
import { RegistryStore } from "../apps/mail-worker/src/registry"; import { PreconditionFailedError } from "../apps/mail-worker/src/blobs"
import { cloudflareBindingSender } from "../apps/mail-worker/src/cloudflare-email"
const m = new Map<string, string>(); const tag = (s: string) => '"' + createHash("sha256").update(s).digest("hex").slice(0, 20) + '"'
const blobs = { async get(n: string) { const b = m.get(n); return b === undefined ? null : { body: new TextEncoder().encode(b), etag: tag(b) } },
  async put(n: string, b: string, c: any = {}) { const o = m.get(n); if ((c.ifNoneMatch && o !== undefined) || (c.ifMatch && (o === undefined || tag(o) !== c.ifMatch))) throw new PreconditionFailedError("changed"); m.set(n, b) },
  async list(p: string, l?: number) { return [...m.keys()].filter((k) => k.startsWith(p)).sort().slice(0, l) } }
const domain = "ouro.bot", registry = new RegistryStore(blobs as any, "registry.json", domain), sent: any[] = []; let token = "made-up-mail-token-1"
const outboundSender = cloudflareBindingSender({ domain, binding: { async send(x: any) { sent.push(x); return { messageId: `out-${sent.length}@${domain}` } } } } as any)
http.createServer(async (q, r) => { const parts: Buffer[] = []; for await (const c of q) parts.push(c as Buffer)
  const u = new URL(q.url!, "http://mail.ouro.bot"), g = (k: string) => u.searchParams.get(k) ?? ""; const done = (s: number, b: any) => { r.writeHead(s, { "content-type": "application/json" }); r.end(typeof b === "string" ? b : JSON.stringify(b)) }
  if (u.pathname === "/_sent") return done(200, sent); if (u.pathname === "/_token") { token = g("t"); return done(200, {}) }
  if (u.pathname === "/_arrive") { let no = ""; const d = g("from").split("@")[1]; const raw = `ARC-Authentication-Results: i=1; mx.cloudflare.net; dkim=none; dmarc=pass header.from=${d}; spf=pass smtp.mailfrom=${g("from")}\r\nFrom: ${g("from")}\r\nTo: ${g("to")}\r\nSubject: ${g("subject")}\r\nMessage-ID: <${Date.now()}@${d}>\r\nDate: ${new Date().toUTCString()}\r\n\r\n${g("text")}\r\n`
    try { const x: any = await receiveInboundMail({ email: { from: g("from"), to: g("to"), raw: new Response(raw).body!, rawSize: raw.length, setReject(s: string) { no = s } } as any, registry: (await registry.read()).registry, blobs: blobs as any }); return done(200, { refused: no, placement: x?.placement }) } catch (e: any) { return done(500, { error: String(e?.stack) }) } }
  const h = new Headers(); for (const [k, v] of Object.entries(q.headers)) h.set(k, String(v))
  const a = await handleControlRequest(new Request(u, { method: q.method, headers: h, ...(parts.length ? { body: Buffer.concat(parts) } : {}) }), { registry, blobs: blobs as any, adminToken: token, domain, storage: { bucket: "made-up", registryBlob: "registry.json" }, outboundSender } as any)
  r.writeHead(a.status, Object.fromEntries(a.headers)); r.end(Buffer.from(await a.arrayBuffer())) }).listen(18090, "127.0.0.1", () => console.log("mail service up"))
