import { randomUUID } from "node:crypto"
import { request as httpRequest, type IncomingMessage } from "node:http"
import { request as httpsRequest } from "node:https"
import { parseDidKey, ready, verifyCardDidBinding, type DidKeyIdentity, type SeenLedgerLike, type Sodium } from "@ouro.bot/friends/a2a-client"
import { emitNervesEvent } from "../nerves/runtime"
import { APPROVAL_REQUEST_ACCEPTED, sealApprovalRequest, type ApprovalRequestPayload } from "./approval-request-wire"
import { A2A_REPLY_HEARTBEAT_MS, A2A_TURN_TIMEOUT_MS } from "./config"
import { openChatMessage, sealChatMessage } from "./sealed-chat"
import type { A2AAgentCard, A2AJsonRpcRequest, A2AJsonRpcResponse, A2AMessage, A2ATask } from "./types"

// Queue + turn + one heartbeat for transit: Copilot 2026-12-27, bound a peer that keeps writing but never answers; derived.
const REPLY_TIMEOUT_MS = 2 * A2A_TURN_TIMEOUT_MS + A2A_REPLY_HEARTBEAT_MS
// 5 min: Claude 2026-12-27, what Node's fetch already allowed these sends. An agent's own send holds up its other
// turns, and a peer's heartbeats would now keep it waiting for the whole of the peer's turn (#3953); keeps today's.
const AGENT_SEND_TIMEOUT_MS = 5 * 60_000
// 10 s: Claude 2026-12-27, what Node's fetch allows a connection, so a dead address is still named quickly; documented in undici.
const CONNECT_TIMEOUT_MS = 10_000
// 20: Claude 2026-12-27, what Node's fetch follows, so a waiting send reaches the same peers; documented in the fetch standard.
const MAX_REDIRECTS = 20

/**
 * The part of `fetch` a JSON-RPC POST needs, without its idle limit: fetch gives up after five silent minutes, and an
 * older peer or a buffering proxy sends nothing until the final answer. Only the caller's signal ends the wait.
 * Lifting fetch's own limit takes the undici package, which every install would then carry.
 */
export const patientPost: typeof fetch = async (input, init) => {
  let url = new URL(String(input))
  for (let redirects = 0; redirects <= MAX_REDIRECTS; redirects++) {
    const response = await postOnce(url, init!)
    const location = response.headers.get("location")
    // Only 307 and 308 repeat a POST; any other redirect is no answer to this request.
    if (!location || (response.status !== 307 && response.status !== 308)) return response
    url = new URL(location, url)
  }
  throw new TypeError("fetch failed", { cause: new Error("redirect count exceeded") })
}

async function postOnce(url: URL, init: RequestInit): Promise<Response> {
  try {
    const answer = await new Promise<IncomingMessage>((resolve, reject) => {
      const secure = url.protocol === "https:"
      const req = (secure ? httpsRequest : httpRequest)(url, {
        method: "POST",
        headers: { accept: "*/*", "user-agent": "node", ...(init.headers as Record<string, string>) },
        ...(init.signal ? { signal: init.signal } : {}),
      }, resolve)
      const connecting = setTimeout(() => {
        req.destroy(Object.assign(new Error("connect timeout"), { code: "UND_ERR_CONNECT_TIMEOUT" }))
      }, CONNECT_TIMEOUT_MS)
      const settled = () => clearTimeout(connecting)
      req.on("socket", (socket) => {
        if (req.reusedSocket) settled()
        else socket.once(secure ? "secureConnect" : "connect", settled)
      })
      req.on("close", settled)
      req.on("error", reject)
      req.end(init.body as string)
    })
    const chunks: Buffer[] = []
    for await (const chunk of answer) chunks.push(chunk as Buffer)
    const { location } = answer.headers
    return new Response(chunks.length ? Buffer.concat(chunks) : null, {
      status: answer.statusCode, statusText: answer.statusMessage, headers: location ? { location } : {},
    })
  } catch (error) {
    throw new TypeError("fetch failed", { cause: error })
  }
}

/** The trimmed `did:key` a card serves, or undefined when the card is did-less. */
export function cardDid(card: A2AAgentCard): string | undefined {
  const did = card.did
  return typeof did === "string" && did.trim() ? did.trim() : undefined
}

export function endpointForCard(card: A2AAgentCard): string | undefined {
  const jsonRpc = card.supportedInterfaces?.find((entry) => (entry.protocolBinding ?? entry.transport)?.toUpperCase() === "JSONRPC")
  if (jsonRpc?.url) return jsonRpc.url
  if (card.preferredTransport?.toUpperCase() === "JSONRPC" && card.url) return card.url
  const legacyJsonRpc = card.additionalInterfaces?.find((entry) => entry.transport.toUpperCase() === "JSONRPC")
  return legacyJsonRpc?.url ?? card.url
}

export async function fetchA2AAgentCard(cardUrl: string, fetchImpl: typeof fetch = fetch, signal?: AbortSignal): Promise<A2AAgentCard> {
  emitNervesEvent({
    component: "channels",
    event: "channel.a2a_card_fetch_start",
    message: "fetching A2A agent card",
    meta: { cardUrl },
  })
  const response = await (signal ? fetchImpl(cardUrl, { signal }) : fetchImpl(cardUrl))
  if (!response.ok) {
    throw new Error(`A2A card fetch failed (${response.status} ${response.statusText})`)
  }
  const parsed = await response.json() as A2AAgentCard
  const endpoint = endpointForCard(parsed)
  if (!parsed || typeof parsed !== "object" || typeof endpoint !== "string" || typeof parsed.name !== "string") {
    throw new Error("A2A card is missing required name or JSONRPC endpoint fields")
  }
  emitNervesEvent({
    component: "channels",
    event: "channel.a2a_card_fetch_end",
    message: "fetched A2A agent card",
    meta: { cardUrl, endpoint, name: parsed.name },
  })
  return parsed
}

/**
 * The error for a reply this side refused to open. The request was already delivered, so the peer may have acted on it
 * (an older peer replies unbound, which is refused): say so, so the caller does not resend a command and run it twice.
 */
export function replyRefusedError(what: string, reason: string): Error {
  return new Error(`A2A ${what} reply rejected: ${reason}; the call may already have run on the peer`)
}

/** A JSON-RPC error answer from the peer. `data` carries the peer's structured detail (for a refused delegated command: reason, nothingRan, retry, next). */
export class A2ARpcError extends Error {
  readonly code: number
  readonly data: unknown
  constructor(error: { code: number; message: string; data?: unknown }) {
    super(`A2A error ${error.code}: ${error.message}`)
    this.code = error.code
    this.data = error.data
  }
}

/**
 * POST one JSON-RPC request. A strict send needs a response to this request, not a proxy page or another call's
 * answer. In particular, only a matching method-not-found can justify sending with the other spelling.
 */
export async function postJsonRpc(endpointUrl: string, request: A2AJsonRpcRequest, fetchImpl: typeof fetch, protocolVersion = "1.0", options: { strict?: boolean; signal?: AbortSignal } = {}): Promise<A2AJsonRpcResponse> {
  const response = await fetchImpl(endpointUrl, {
    method: "POST",
    headers: { "content-type": "application/json", "A2A-Version": protocolVersion },
    body: JSON.stringify(request),
    ...(options.signal ? { signal: options.signal } : {}),
  })
  if (!response.ok) {
    // A JSON-RPC body on a non-2xx status is still the peer's answer (the server sends 400 and 413 that way).
    const text = await response.text().catch(() => "")
    const answer = parseJsonRpcEnvelope(text)
    if (answer && (!options.strict || answer.id === request.id || (answer.id === null && "error" in answer && !methodNotFound(answer)))) return answer
    throw new A2AHttpStatusError(response.status, response.statusText, !!answer || agentBegan(text))
  }
  if (!options.strict) return await response.json() as A2AJsonRpcResponse
  const text = await response.text()
  const answer = parseJsonRpcEnvelope(text)
  if (!answer || answer.id !== request.id) {
    // A stream that ended after only the heartbeat is not evidence the agent was unreachable.
    throw new A2AHttpStatusError(response.status, `${response.statusText}, not a JSON-RPC answer`, !!answer || !text.trim() || agentBegan(text))
  }
  return answer
}

/** A heartbeat or a broken JSON-RPC body came from an agent, not a proxy page: it has the message, whatever became of its answer. */
function agentBegan(text: string): boolean {
  return text.startsWith(" ") || text.includes('"jsonrpc"')
}

/** A response without a usable RPC answer. An answer with a different id does not prove non-delivery. */
export class A2AHttpStatusError extends Error {
  readonly status: number
  constructor(status: number, statusText: string, readonly deliveryUncertain = false) {
    super(`A2A JSON-RPC request failed (${status} ${statusText})`)
    this.status = status
  }
}

function parseJsonRpcEnvelope(text: string): A2AJsonRpcResponse | null {
  try {
    const parsed = JSON.parse(text) as Partial<A2AJsonRpcResponse> | null
    if (!parsed || parsed.jsonrpc !== "2.0" || ("error" in parsed) === ("result" in parsed)) return null
    if ("error" in parsed && (typeof parsed.error?.code !== "number" || typeof parsed.error.message !== "string")) return null
    return parsed as A2AJsonRpcResponse
  } catch {
    return null
  }
}

function methodNotFound(response: A2AJsonRpcResponse): boolean {
  return "error" in response && response.error.code === -32601
}

/** Failures that prove the request never reached the peer's agent. */
const NOT_SENT_CODES = new Set(["ECONNREFUSED", "ENOTFOUND", "EAI_AGAIN", "EHOSTUNREACH", "ENETUNREACH", "UND_ERR_CONNECT_TIMEOUT"])

function causeCodes(error: Error): string[] {
  const cause = error.cause as { code?: unknown; errors?: Array<{ code?: unknown }> } | undefined
  const codes = [cause?.code, ...(cause?.errors ?? []).map((inner) => inner.code)]
  return codes.filter((code): code is string => typeof code === "string")
}

/** Answers that can come after the request reached the agent: an agent that failed mid-turn, a bad gateway after
 * it did, a gateway timeout, and Cloudflare's origin errors and timeouts. */
const MAY_HAVE_ARRIVED_STATUSES = new Set([500, 502, 504, 520, 521, 522, 523, 524])

/** True when the direct attempt certainly did not reach the agent: a refused or unroutable connection, or a reply from
 * something other than the agent (a tunnel or proxy page, except a gateway answer that can follow a delivery). */
export function certainlyNotArrived(error: unknown): boolean {
  if (error instanceof A2AHttpStatusError) return !error.deliveryUncertain && !MAY_HAVE_ARRIVED_STATUSES.has(error.status)
  /* v8 ignore next -- fetch only throws Error instances @preserve */
  if (!(error instanceof Error)) return false
  const codes = causeCodes(error)
  return codes.length > 0 && codes.every((code) => NOT_SENT_CODES.has(code))
}

/** A waiting send is one action. Losing its reply is not a reason to send it a second time. */
async function postWaitingMessage(endpointUrl: string, request: A2AJsonRpcRequest, fetchImpl: typeof fetch, version: string, deadline: AbortSignal): Promise<A2AJsonRpcResponse> {
  try {
    return await postJsonRpc(endpointUrl, request, fetchImpl, version, { strict: true, signal: deadline })
  } catch (error) {
    if (certainlyNotArrived(error)) {
      const why = error instanceof A2AHttpStatusError ? error.message : `Could not connect to the A2A peer (${causeCodes(error as Error)[0]})`
      throw new Error(`${why}. The message was not delivered.`, { cause: error })
    }
    const reason = deadline.aborted ? "Timed out waiting for the A2A reply" : error instanceof A2AHttpStatusError ? error.message : "Lost the connection before receiving the A2A reply"
    throw new Error(`${reason}. The action may already have run. Check with the peer before sending again.`, { cause: error })
  }
}

function senderMetadata(input: {
  senderAgentId?: string
  senderName?: string
  senderCardUrl?: string
}): Record<string, string> {
  return {
    ...(input.senderAgentId ? { senderAgentId: input.senderAgentId } : {}),
    ...(input.senderName ? { senderName: input.senderName } : {}),
    ...(input.senderCardUrl ? { senderCardUrl: input.senderCardUrl } : {}),
  }
}

export async function sendA2AMessage(input: {
  endpointUrl: string
  message: string
  taskId?: string
  accessToken?: string
  senderAgentId?: string
  senderName?: string
  senderCardUrl?: string
  sessionKey?: string
  fetchImpl?: typeof fetch
}): Promise<A2ATask> {
  const fetchImpl = input.fetchImpl ?? fetch
  const messageId = randomUUID()
  const request: A2AJsonRpcRequest = {
    jsonrpc: "2.0",
    id: randomUUID(),
    method: "message/send",
    params: {
      message: {
        kind: "message",
        role: "user",
        messageId,
        ...(input.taskId ? { taskId: input.taskId } : {}),
        contextId: input.sessionKey ?? "default",
        parts: [{ kind: "text", text: input.message }],
        metadata: senderMetadata(input),
      },
      ...(input.accessToken ? { accessToken: input.accessToken } : {}),
    },
  }

  emitNervesEvent({
    component: "channels",
    event: "channel.a2a_message_send_start",
    message: "sending A2A message",
    meta: { endpointUrl: input.endpointUrl, messageId },
  })

  const deadline = AbortSignal.timeout(AGENT_SEND_TIMEOUT_MS)
  let rpc = await postWaitingMessage(input.endpointUrl, request, fetchImpl, "0.3", deadline)
  if (methodNotFound(rpc)) {
    rpc = await postWaitingMessage(input.endpointUrl, {
      ...request,
      method: "SendMessage",
      params: {
        ...(request.params as Record<string, unknown>),
        message: {
          ...((request.params as { message: Record<string, unknown> }).message),
          role: "ROLE_USER",
        },
      },
    }, fetchImpl, "1.0", deadline)
  }
  if ("error" in rpc) {
    throw new A2ARpcError(rpc.error)
  }
  const result = rpc.result as A2ATask | { task?: A2ATask }
  const task = result && typeof result === "object" && "task" in result && result.task ? result.task : result as A2ATask
  if (typeof task?.id !== "string" || !task.id) throw replyRefusedError("message", "no task id")
  emitNervesEvent({
    component: "channels",
    event: "channel.a2a_message_send_end",
    message: "sent A2A message",
    meta: { endpointUrl: input.endpointUrl, messageId, taskId: task.id },
  })
  return task
}

/**
 * POST a pre-built friends A2A message (a `wrapInDataPart` sealed-envelope message)
 * to a peer endpoint as a JSON-RPC `message/send`. This is the `direct`-rung wire
 * the harness `A2ATransport` uses: friends' `sendShare` builds the sealed message and
 * hands it to the transport, which delivers it here. Unlike `sendA2AMessage` (which
 * builds a text part), this carries the caller's exact `message` (the sealed DataPart)
 * untouched. Throws on a non-2xx response (transport failure).
 */
export async function postA2AMessageEnvelope(input: {
  endpointUrl: string
  message: { messageId?: string; role?: string; parts: unknown[] }
  fetchImpl?: typeof fetch
}): Promise<void> {
  const fetchImpl = input.fetchImpl ?? fetch
  const request: A2AJsonRpcRequest = {
    jsonrpc: "2.0",
    id: randomUUID(),
    method: "message/send",
    params: { message: input.message },
  }
  emitNervesEvent({
    component: "channels",
    event: "channel.a2a_envelope_post_start",
    message: "posting sealed A2A message envelope (direct rung)",
    meta: { endpointUrl: input.endpointUrl },
  })
  const options = { strict: true, signal: AbortSignal.timeout(AGENT_SEND_TIMEOUT_MS) }
  let rpc = await postJsonRpc(input.endpointUrl, request, fetchImpl, "0.3", options)
  if (methodNotFound(rpc)) {
    rpc = await postJsonRpc(input.endpointUrl, { ...request, method: "SendMessage" }, fetchImpl, "1.0", options)
  }
  if ("error" in rpc) {
    throw new A2ARpcError(rpc.error)
  }
  emitNervesEvent({
    component: "channels",
    event: "channel.a2a_envelope_post_end",
    message: "posted sealed A2A message envelope",
    meta: { endpointUrl: input.endpointUrl },
  })
}

export async function getA2ATask(input: {
  endpointUrl: string
  taskId: string
  accessToken?: string
  senderAgentId?: string
  senderName?: string
  senderCardUrl?: string
  fetchImpl?: typeof fetch
}): Promise<A2ATask> {
  const fetchImpl = input.fetchImpl ?? fetch
  const metadata = senderMetadata(input)
  const request: A2AJsonRpcRequest = {
    jsonrpc: "2.0",
    id: randomUUID(),
    method: "tasks/get",
    params: {
      id: input.taskId,
      ...(input.accessToken ? { accessToken: input.accessToken } : {}),
      ...(Object.keys(metadata).length > 0 ? { metadata } : {}),
    },
  }
  emitNervesEvent({
    component: "channels",
    event: "channel.a2a_task_get",
    message: "fetching A2A task",
    meta: { endpointUrl: input.endpointUrl, taskId: input.taskId },
  })
  let rpc = await postJsonRpc(input.endpointUrl, request, fetchImpl, "0.3")
  if (methodNotFound(rpc)) {
    rpc = await postJsonRpc(input.endpointUrl, { ...request, method: "GetTask" }, fetchImpl)
  }
  if ("error" in rpc) {
    throw new A2ARpcError(rpc.error)
  }
  return rpc.result as A2ATask
}

export interface SealedA2AChatReply {
  /** The peer's answer. Absent when the peer took the message and answers later (`replyLater`), as a v2 peer does. */
  text?: string
  /** The peer accepted the message (its task is submitted or working) and will reply on its own, not in this response. */
  replyLater?: true
  /** The conversation id to pass back to continue this conversation. */
  conversationId: string
  taskId: string
  peerDid: string
  peerName: string
}

/** Seal `text` to the card's bound DID and build the SendMessage request; shared by the waiting and the non-waiting send. */
async function sealedChatRequest(input: {
  cardUrl: string
  text: string
  conversationId?: string
  onBehalfOf?: "principal"
  identity: DidKeyIdentity
  sodium: Sodium
  fetchImpl: typeof fetch
  signal?: AbortSignal
  /** Ask the peer to answer once it has taken the message, not after its turn (A2A `returnImmediately`, 0.3 `blocking: false`). */
  returnImmediately?: boolean
  /** The DID the caller means to reach; a card serving another DID (a reassigned hostname) is refused. */
  expectedDid?: string
}) {
  const card = await fetchA2AAgentCard(input.cardUrl, input.fetchImpl, input.signal)
  const peerDid = cardDid(card)
  if (!peerDid) throw new Error(`A2A card ${input.cardUrl} serves no DID; sealed chat needs one`)
  if (input.expectedDid && peerDid !== input.expectedDid) throw new Error(`A2A card ${input.cardUrl} serves ${peerDid}, not ${input.expectedDid}`)
  const parsed = parseDidKey(peerDid)
  if (!parsed || !verifyCardDidBinding({ card: { did: peerDid, url: input.cardUrl }, did: peerDid, didDoc: null })) {
    throw new Error(`A2A card↔DID binding failed for ${peerDid}`)
  }
  const conversationId = input.conversationId ?? randomUUID()
  const sealed = sealChatMessage({
    sodium: input.sodium,
    from: input.identity,
    recipientDid: peerDid,
    recipientEd25519Pub: parsed.ed25519Pub,
    text: input.text,
    conversationId,
    ...(input.onBehalfOf ? { onBehalfOf: input.onBehalfOf } : {}),
  })
  const request: A2AJsonRpcRequest = {
    jsonrpc: "2.0",
    id: randomUUID(),
    method: "SendMessage",
    params: {
      message: { kind: "message", role: "ROLE_USER", messageId: randomUUID(), contextId: conversationId, parts: sealed.parts },
      ...(input.returnImmediately ? { configuration: { returnImmediately: true, blocking: false } } : {}),
    },
  }
  return { card, peerDid, peerEd25519Pub: parsed.ed25519Pub, endpointUrl: endpointForCard(card)!, conversationId, request }
}

/** Task states that mean the peer has the message and is still on it. */
const ACCEPTED_STATES = new Set(["TASK_STATE_SUBMITTED", "TASK_STATE_WORKING", "submitted", "working"])

/**
 * Talk to an A2A agent as a verified friend: seal `text` to the agent's card DID,
 * signed by `identity`, send it, and open the sealed reply. The card must serve a
 * did:key bound to it (the same check onboarding applies), so the reply can only be
 * accepted from that key. Neither direction ever travels in plaintext.
 */
export async function sendSealedA2AChat(input: {
  cardUrl: string
  text: string
  conversationId?: string
  /** Relay this text as a command from the sender's own principal (signed marker). */
  onBehalfOf?: "principal"
  identity: DidKeyIdentity
  sodium?: Sodium
  fetchImpl?: typeof fetch
  /** A durable seen ledger for replies (see `openChatMessage`). */
  seen?: SeenLedgerLike
}): Promise<SealedA2AChatReply> {
  const fetchImpl = input.fetchImpl ?? fetch
  const sodium = input.sodium ?? await ready()
  const { card, peerDid, peerEd25519Pub, endpointUrl, conversationId, request } = await sealedChatRequest({ ...input, sodium, fetchImpl })
  emitNervesEvent({ component: "channels", event: "channel.a2a_chat_send_start", message: "sending sealed A2A chat message", meta: { endpointUrl, peerDid } })
  const rpc = await postWaitingMessage(endpointUrl, request, input.fetchImpl ?? patientPost, "1.0", AbortSignal.timeout(REPLY_TIMEOUT_MS))
  if ("error" in rpc) throw new A2ARpcError(rpc.error)
  const task = rpc.result as A2ATask
  const replyMessage = task?.status?.message as A2AMessage | undefined
  if (!replyMessage) {
    // A peer that takes the message and answers later (v2's sense-a2a: TASK_STATE_SUBMITTED) has it: delivered, not failed.
    if (typeof task?.id === "string" && task.id && ACCEPTED_STATES.has(String(task.status?.state))) {
      emitNervesEvent({ component: "channels", event: "channel.a2a_chat_send_end", message: "the peer took the sealed A2A chat message; its reply comes later", meta: { endpointUrl, peerDid, taskId: task.id, state: task.status.state } })
      return { replyLater: true, conversationId, taskId: task.id, peerDid, peerName: card.name }
    }
    throw replyRefusedError("chat", "no reply message")
  }
  if (typeof task.id !== "string" || !task.id) throw replyRefusedError("chat", "no task id")
  const opened = await openChatMessage({ sodium, self: input.identity, message: replyMessage, senderDid: peerDid, senderEd25519Pub: peerEd25519Pub, ...(input.seen ? { seen: input.seen } : {}) })
  if (!opened.ok) throw replyRefusedError("chat", opened.reason)
  if (opened.conversationId !== conversationId) throw replyRefusedError("chat", "wrong conversation")
  emitNervesEvent({ component: "channels", event: "channel.a2a_chat_send_end", message: "received sealed A2A chat reply", meta: { endpointUrl, peerDid, taskId: task.id } })
  return { text: opened.text, conversationId, taskId: task.id, peerDid, peerName: card.name }
}

/**
 * Hand a sealed chat message to an A2A agent without waiting for its turn: the peer answers once it has taken the
 * message, so this returns when the message is delivered, not when it is answered. For notices that need no reply.
 */
export async function deliverSealedA2AChat(input: {
  cardUrl: string
  text: string
  /** The conversation the message belongs to, so a reply lands in the peer's own thread. */
  conversationId?: string
  expectedDid?: string
  identity: DidKeyIdentity
  sodium?: Sodium
  fetchImpl?: typeof fetch
  /** Aborts the card fetch and the request, so a peer that hangs can't hold the caller. */
  signal?: AbortSignal
}): Promise<{ taskId: string }> {
  const fetchImpl = input.fetchImpl ?? fetch
  const sodium = input.sodium ?? await ready()
  const { peerDid, endpointUrl, request } = await sealedChatRequest({ ...input, sodium, fetchImpl, returnImmediately: true })
  const rpc = await postJsonRpc(endpointUrl, request, fetchImpl, "1.0", { strict: true, ...(input.signal ? { signal: input.signal } : {}) })
  if ("error" in rpc) throw new A2ARpcError(rpc.error)
  const taskId = (rpc.result as A2ATask | undefined)?.id
  if (typeof taskId !== "string") throw new Error("A2A chat delivery returned no task")
  emitNervesEvent({ component: "channels", event: "channel.a2a_chat_delivered", message: "the peer took a sealed A2A chat message", meta: { endpointUrl, peerDid, taskId } })
  return { taskId }
}

/**
 * Hand one approval request to the owner route's peer (the approval relay, design v3 step 1). The request is a single
 * sealed `approval_request` part with no text, so no model reads it on the way. The peer's harness answers with a sealed
 * `APPROVAL_REQUEST_ACCEPTED`; any other answer throws, so the caller treats the peer as unreachable and Ari gets the
 * card with a sound.
 */
export async function sendSealedApprovalRequest(input: {
  cardUrl: string
  /** The route's pinned DID: the request is sealed to it, and a card serving another DID is refused. */
  peerDid: string
  payload: ApprovalRequestPayload
  identity: DidKeyIdentity
  sodium?: Sodium
  fetchImpl?: typeof fetch
  /** Aborts the card fetch and the request, so a peer that hangs can't hold the card past its window. */
  signal?: AbortSignal
}): Promise<void> {
  const fetchImpl = input.fetchImpl ?? fetch
  const sodium = input.sodium ?? await ready()
  const card = await fetchA2AAgentCard(input.cardUrl, fetchImpl, input.signal)
  const served = cardDid(card)
  const parsed = served === input.peerDid ? parseDidKey(served) : null
  if (!parsed || !verifyCardDidBinding({ card: { did: input.peerDid, url: input.cardUrl }, did: input.peerDid, didDoc: null })) {
    throw new Error(`A2A card ${input.cardUrl} doesn't serve the pinned ${input.peerDid}`)
  }
  const endpointUrl = endpointForCard(card)!
  const sealed = sealApprovalRequest({ sodium, from: input.identity, recipientDid: input.peerDid, recipientEd25519Pub: parsed.ed25519Pub, payload: input.payload })
  const request: A2AJsonRpcRequest = {
    jsonrpc: "2.0",
    id: randomUUID(),
    method: "SendMessage",
    params: { message: { kind: "message", role: "ROLE_USER", messageId: randomUUID(), contextId: randomUUID(), parts: sealed.parts } },
  }
  emitNervesEvent({ component: "channels", event: "channel.a2a_approval_request_send_start", message: "handing an approval request to the owner route's peer", meta: { endpointUrl, peerDid: input.peerDid } })
  const rpc = await postJsonRpc(endpointUrl, request, fetchImpl, "1.0", input.signal ? { signal: input.signal } : {})
  if ("error" in rpc) throw new A2ARpcError(rpc.error)
  const replyMessage = (rpc.result as A2ATask)?.status?.message as A2AMessage | undefined
  if (!replyMessage) throw new Error("A2A approval request returned no reply message")
  const opened = await openChatMessage({ sodium, self: input.identity, message: replyMessage, senderDid: input.peerDid, senderEd25519Pub: parsed.ed25519Pub })
  if (!opened.ok) throw replyRefusedError("approval request", opened.reason)
  // The peer's words are not logged: only how long they were.
  if (opened.text !== APPROVAL_REQUEST_ACCEPTED) throw new Error(`the peer didn't take the approval request (it answered ${opened.text.length} characters)`)
  emitNervesEvent({ component: "channels", event: "channel.a2a_approval_request_send_end", message: "the owner route's peer took the approval request", meta: { endpointUrl, peerDid: input.peerDid } })
}
