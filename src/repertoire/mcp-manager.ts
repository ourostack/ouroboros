import * as path from "node:path"
import { McpClient, isMcpTransportError } from "./mcp-client"
import type { McpToolInfo } from "./mcp-client"
import { loadAgentConfig, type McpServerConfig } from "../heart/identity"
import { emitNervesEvent } from "../nerves/runtime"
import { getCredentialStore } from "./credential-access"
import { listPluginMcpServers, pluginMcpServerToConfig } from "./plugin-mcp"
import { listDeskMcpServers } from "./desk-mcp"
import { digestJson, freezeToolValue } from "./tool-arguments"
import { McpCallRejectedError, mcpToolSchema } from "./mcp-tools"
import { loadDeclaredTools, type DeclaredTools } from "./mcp-declared-tools"

export type McpOwner = Readonly<{ agentName: string; agentRoot: string }>
export type RuntimeMcpServers = Record<string, McpServerConfig>
type McpSource = "builtin" | "plugin" | "runtime" | "desk"
type ToolResult = Awaited<ReturnType<McpClient["callTool"]>>

interface DesiredServer {
  config: McpServerConfig
  source: McpSource
  pluginId?: string
}

interface ServerEntry extends DesiredServer {
  owner: McpOwner
  name: string
  client: McpClient
  cachedTools: McpToolInfo[]
  configDigest: string
  generation: number
  consecutiveFailures: number
  /** Its tools have been listed. Until then a turn that starts goes without them. */
  started?: true
  /** Why its last start failed. */
  startFailure?: string
  /** Every restart has been used up. */
  gaveUp?: true
  restartTimer?: ReturnType<typeof setTimeout>
}

/** What one start of a server is given; the rest of its entry comes from how that start goes. */
type ServerStart = Omit<ServerEntry, "client" | "cachedTools" | "started" | "gaveUp" | "restartTimer">

/** Why a view has none of a server's tools: another start is on its way, or none is. */
export type McpServerMissing = Readonly<{ state: "starting" | "failed"; reason: string }>

export interface McpServerView {
  readonly server: string
  readonly source: McpSource
  readonly pluginId?: string
  readonly configDigest: string
  readonly generation: number
  readonly tools: readonly McpToolInfo[]
  /** The bundle's declaration of these tools (agent.json `mcpServers.<name>.tools`), for its own servers only. */
  readonly declared?: DeclaredTools
  /** Set when the server didn't start, so `tools` is empty because of that and not because it has none. */
  readonly missing?: McpServerMissing
}

export interface McpTurnView {
  readonly manager: McpManager
  readonly owner: McpOwner
  readonly entries: readonly McpServerView[]
}

export interface McpToolBinding {
  readonly manager: McpManager
  readonly agentName: string
  readonly agentRoot: string
  readonly server: string
  readonly rawName: string
  readonly surfacedName: string
  readonly source: McpSource
  readonly pluginId?: string
  readonly configDigest: string
  readonly generation: number
  readonly schemaDigest: string
}

const MAX_RESTART_RETRIES = 5
const RESTART_DELAY_MS = 1000

/** Why a start failed, in words an agent may repeat: the log has the server's own error, which can carry anything. */
function startFailureReason(detail: string): string {
  return detail.startsWith("MCP request timeout") ? "it took too long to start" : "it failed while starting"
}

function isOwner(value: unknown): value is McpOwner {
  return typeof value === "object" && value !== null
    && "agentName" in value && typeof value.agentName === "string" && value.agentName.length > 0
    && "agentRoot" in value && typeof value.agentRoot === "string" && path.isAbsolute(value.agentRoot)
}

function captureOwner(owner: McpOwner): McpOwner {
  if (!isOwner(owner)) {
    emitNervesEvent({
      level: "warn", event: "mcp.owner_invalid", component: "repertoire",
      message: "MCP requires an explicit owner", meta: { reason: "agent name and absolute root are required" },
    })
    throw new McpCallRejectedError("MCP requires an explicit owner")
  }
  return Object.freeze({ agentName: owner.agentName, agentRoot: owner.agentRoot })
}

function sameOwner(left: McpOwner, right: McpOwner): boolean {
  return left.agentName === right.agentName && left.agentRoot === right.agentRoot
}

function serverKey(owner: McpOwner, name: string): string {
  return JSON.stringify([owner.agentName, owner.agentRoot, name])
}

/** Desk's servers are built in, so their names are taken: another server declared under one is left out, and said so. */
function reservedName(desired: Map<string, DesiredServer>, name: string, declaredBy: string): boolean {
  if (desired.get(name)?.source !== "desk") return false
  emitNervesEvent({
    level: "warn", event: "mcp.server_name_reserved", component: "repertoire",
    message: `${declaredBy} declares MCP server "${name}", which is the built-in Desk's; it is left out`,
    meta: { server: name, declaredBy },
  })
  return true
}

function buildMergedServerConfig(owner: McpOwner, runtimeServers?: RuntimeMcpServers): Map<string, DesiredServer> {
  const config = loadAgentConfig(owner)
  const desired = new Map<string, DesiredServer>()
  for (const [name, server] of Object.entries(listDeskMcpServers(owner, config))) {
    // Desk's servers are the Desk plugin's, run from the package, so their tools take the plugin's names.
    desired.set(name, { config: server, source: "desk", pluginId: "desk" })
  }
  for (const plugin of listPluginMcpServers(undefined, owner)) {
    if (reservedName(desired, plugin.serverName, `plugin ${plugin.pluginId}`)) continue
    if (desired.has(plugin.serverName)) throw new McpCallRejectedError(`MCP server name collision: ${plugin.serverName}`)
    desired.set(plugin.serverName, {
      config: pluginMcpServerToConfig(plugin), source: "plugin", pluginId: plugin.pluginId,
    })
  }
  for (const [name, server] of Object.entries(config.mcpServers ?? {})) {
    if (reservedName(desired, name, "agent.json mcpServers")) continue
    desired.set(name, { config: server, source: "builtin" })
  }
  for (const [name, server] of Object.entries(runtimeServers ?? {})) {
    if (reservedName(desired, name, "a runtime server")) continue
    desired.set(name, { config: server, source: "runtime" })
  }
  return desired
}

function configurationDigest(owner: McpOwner, desired: DesiredServer): string {
  return digestJson({
    agentName: owner.agentName, agentRoot: owner.agentRoot,
    source: desired.source, pluginId: desired.pluginId ?? null,
    command: desired.config.command, args: desired.config.args ?? [],
    env: desired.config.env ?? {}, cwd: desired.config.cwd ?? "",
  })
}

export class McpManager {
  private servers = new Map<string, ServerEntry>()
  private desiredGenerations = new Map<string, number>()
  /** Servers left out because their secrets couldn't be read, so a turn can be told. The next turn tries them again. */
  private leftOut = new Map<string, { owner: McpOwner; view: McpServerView }>()
  /** Turns waiting for a server's next start to finish, by server key. */
  private startWaiters = new Map<string, Set<() => void>>()
  private nextGeneration = 0
  private lifecycle: Promise<void> = Promise.resolve()
  private shutdownPromise?: Promise<void>

  constructor() {
    emitNervesEvent({
      event: "mcp.manager_start", component: "repertoire",
      message: "starting MCP manager", meta: { serverCount: 0 },
    })
  }

  // One lifecycle tail; external tool and canary results do not hold it.
  private enqueue<T>(operation: () => T | Promise<T>): Promise<T> {
    const result = this.lifecycle.then(operation)
    this.lifecycle = result.then(() => undefined, () => undefined)
    return result
  }

  private enqueueBackground(operation: () => void | Promise<void>): void {
    void this.enqueue(operation).catch((error: unknown) => {
      emitNervesEvent({
        level: "error", event: "mcp.lifecycle_error", component: "repertoire",
        message: "MCP background lifecycle operation failed",
        meta: { reason: error instanceof Error ? error.message : String(error) },
      })
    })
  }

  async start(
    ownerInput: McpOwner,
    servers: Record<string, McpServerConfig>,
    pluginOrigins: Record<string, string> = {},
  ): Promise<McpTurnView | null> {
    const owner = captureOwner(ownerInput)
    const desired = new Map(Object.entries(structuredClone(servers)).map(([name, config]) => [
      name, { config, source: pluginOrigins[name] ? "plugin" as const : "builtin" as const, pluginId: pluginOrigins[name] },
    ]))
    return this.enqueue(async () => {
      if (this.shutdownPromise) return null
      await this.applyDesired(owner, desired)
      return this.shutdownPromise ? null : this.freezeView(owner)
    })
  }

  async reconcile(ownerInput: McpOwner, runtimeServers?: RuntimeMcpServers): Promise<McpTurnView | null> {
    const owner = captureOwner(ownerInput)
    const runtime = runtimeServers ? structuredClone(runtimeServers) : undefined
    return this.enqueue(async () => {
      if (this.shutdownPromise) return null
      try {
        const desired = buildMergedServerConfig(owner, runtime)
        await this.applyDesired(owner, desired)
        return this.shutdownPromise || desired.size === 0 ? null : this.freezeView(owner)
      } catch (error) {
        emitNervesEvent({
          level: "warn", event: "mcp.reconcile_error", component: "repertoire",
          message: "failed to reconcile MCP servers",
          meta: { reason: error instanceof Error ? error.message : String(error) },
        })
        for (const entry of this.ownedEntries(owner)) this.removeEntry(entry)
        return null
      }
    })
  }

  listAllTools(owner: McpOwner): Array<{ server: string; tools: McpToolInfo[]; pluginId?: string }> {
    captureOwner(owner)
    return this.ownedEntries(owner).filter((entry) => this.isCurrentEntry(entry)).map((entry) => ({
      server: entry.name, tools: structuredClone(entry.cachedTools), pluginId: entry.pluginId,
    }))
  }

  /** `beforeCall` runs once the binding is current and its server connected, just before the call goes to the server. */
  async callTool(binding: McpToolBinding, args: Record<string, unknown>, ownerInput: McpOwner, beforeCall?: () => void | Promise<void>): Promise<ToolResult> {
    const owner = captureOwner(ownerInput)
    const call = await this.enqueue(async () => {
      let entry = this.currentBinding(binding, owner)
      if (!entry.client.isConnected()) {
        await this.recoverStaleTransport(entry, "pre-call disconnected")
        entry = this.currentBinding(binding, owner)
        if (!entry.client.isConnected()) throw new McpCallRejectedError(`Server "${entry.name}" is disconnected`)
      }
      await beforeCall?.()
      return { entry, result: entry.client.callTool(binding.rawName, args) }
    })
    try {
      return await call.result
    } catch (error) {
      if (!isMcpTransportError(error)) throw error
      const reason = error instanceof Error ? error.message : String(error)
      // Recovery prepares later calls; the server may already have performed this one.
      this.enqueueBackground(async () => {
        if (this.isCurrentEntry(call.entry)) await this.recoverStaleTransport(call.entry, reason)
      })
      throw error
    }
  }

  async validateToolBinding(binding: McpToolBinding, ownerInput: McpOwner): Promise<void> {
    const owner = captureOwner(ownerInput)
    await this.enqueue(() => { this.currentBinding(binding, owner) })
  }

  async runCanaries(ownerInput: McpOwner): Promise<Array<{ server: string; ok: boolean; detail: string }>> {
    const owner = captureOwner(ownerInput)
    const entries = await this.enqueue(() => this.ownedEntries(owner))
    const results: Array<{ server: string; ok: boolean; detail: string }> = []
    for (const entry of entries) {
      let current = entry
      try {
        const refresh = await this.enqueue(async () => {
          if (!this.isCurrentEntry(entry)) return null
          if (!entry.client.isConnected()) await this.recoverStaleTransport(entry, "canary disconnected")
          const recovered = this.servers.get(serverKey(owner, entry.name))
          if (!recovered || !this.isCurrentEntry(recovered) || !recovered.client.isConnected()) return null
          current = recovered
          return { result: recovered.client.refreshTools() }
        })
        if (!refresh) {
          results.push({ server: entry.name, ok: false, detail: "disconnected after recovery attempt" })
          continue
        }
        const tools = await refresh.result
        const updated = await this.enqueue(() => {
          if (!this.isCurrentEntry(current)) return false
          current.cachedTools = structuredClone(tools)
          current.started = true
          current.consecutiveFailures = 0
          return true
        })
        results.push({
          server: entry.name, ok: updated,
          detail: updated ? `${tools.length} tools listed` : "server changed during canary",
        })
      } catch (error) {
        const reason = error instanceof Error ? error.message : String(error)
        if (isMcpTransportError(error)) {
          await this.enqueue(async () => {
            if (this.isCurrentEntry(current)) await this.recoverStaleTransport(current, reason)
          })
        }
        results.push({ server: entry.name, ok: false, detail: reason })
      }
    }
    return results
  }

  shutdown(): Promise<void> {
    if (this.shutdownPromise) return this.shutdownPromise
    // Publish closing before queued cleanup so pending network work cannot revive clients.
    this.shutdownPromise = this.enqueue(() => {
      emitNervesEvent({
        event: "mcp.manager_end", component: "repertoire",
        message: "shutting down MCP manager", meta: { serverCount: this.servers.size },
      })
      try {
        for (const entry of [...this.servers.values()]) this.removeEntry(entry)
      } finally {
        this.desiredGenerations.clear()
        this.leftOut.clear()
        for (const key of [...this.startWaiters.keys()]) this.startFinished(key)
      }
    })
    return this.shutdownPromise
  }

  /**
   * The same view, with any server it was missing brought up to date: its tools once it's up, or why it still isn't.
   * Every server the view already had stays exactly as it was, and the same view comes back when nothing changed.
   */
  refreshMissing(view: McpTurnView): McpTurnView {
    let changed = false
    const entries = view.entries.map((seen) => {
      if (!seen.missing) return seen
      const now = this.currentServerView(view.owner, seen, seen.missing.reason)
      if (now.missing?.state === seen.missing.state && now.missing.reason === seen.missing.reason) return seen
      changed = true
      return now
    })
    return changed ? Object.freeze({ ...view, entries: Object.freeze(entries) }) : view
  }

  /** Resolves when the next start of a missing server has finished, well or badly; at once when no start is coming. */
  async waitForStart(view: McpTurnView, server: string, signal?: AbortSignal): Promise<void> {
    const seen = view.entries.find((entry) => entry.server === server)
    if (!seen?.missing || signal?.aborted) return
    if (this.currentServerView(view.owner, seen, seen.missing.reason).missing?.state !== "starting") return
    const key = serverKey(view.owner, server)
    await new Promise<void>((resolve) => {
      const waiters = this.startWaiters.get(key) ?? new Set<() => void>()
      const finish = (): void => {
        signal?.removeEventListener("abort", finish)
        waiters.delete(finish)
        resolve()
      }
      waiters.add(finish)
      this.startWaiters.set(key, waiters)
      signal?.addEventListener("abort", finish, { once: true })
    })
  }

  private startFinished(key: string): void {
    const waiters = this.startWaiters.get(key)
    this.startWaiters.delete(key)
    for (const finish of [...waiters ?? []]) finish()
  }

  private currentServerView(owner: McpOwner, seen: McpServerView, lastReason: string): McpServerView {
    const key = serverKey(owner, seen.server)
    const missing = (state: McpServerMissing["state"], reason: string): McpServerView =>
      Object.freeze({ ...seen, tools: Object.freeze([]), missing: Object.freeze({ state, reason }) })
    const entry = this.servers.get(key)
    const digest = entry?.configDigest ?? this.leftOut.get(key)?.view.configDigest
    if (digest !== undefined && digest !== seen.configDigest) return missing("failed", "its settings changed after this turn began")
    if (entry && this.isCurrentEntry(entry)) return this.freezeEntry(entry)
    const leftOut = this.leftOut.get(key)
    if (leftOut) return leftOut.view
    // Between two starts there is no entry, only the generation being started.
    if (!this.shutdownPromise && this.desiredGenerations.has(key)) return missing("starting", lastReason)
    return missing("failed", "it was stopped after this turn began")
  }

  private ownedEntries(owner: McpOwner): ServerEntry[] {
    return [...this.servers.values()].filter((entry) => sameOwner(entry.owner, owner))
  }

  private isCurrentEntry(entry: ServerEntry): boolean {
    const key = serverKey(entry.owner, entry.name)
    return !this.shutdownPromise && this.servers.get(key) === entry
      && this.desiredGenerations.get(key) === entry.generation
  }

  private freezeEntry(entry: ServerEntry): McpServerView {
    const declared = entry.source === "builtin" && typeof entry.config.tools === "string"
      ? loadDeclaredTools(entry.owner.agentRoot, entry.config.tools, entry.name)
      : null
    return Object.freeze({
      server: entry.name, source: entry.source, pluginId: entry.pluginId,
      configDigest: entry.configDigest, generation: entry.generation,
      tools: freezeToolValue(structuredClone(entry.cachedTools)),
      ...(declared ? { declared } : {}),
      ...(entry.started ? {} : {
        missing: Object.freeze({
          state: entry.gaveUp ? "failed" as const : "starting" as const,
          reason: entry.startFailure ?? "it is being started",
        }),
      }),
    })
  }

  private freezeView(owner: McpOwner): McpTurnView {
    const entries = this.ownedEntries(owner).filter((entry) => this.isCurrentEntry(entry)).map((entry) => this.freezeEntry(entry))
    const leftOut = [...this.leftOut.values()].filter((left) => sameOwner(left.owner, owner)).map((left) => left.view)
    return Object.freeze({ manager: this, owner, entries: Object.freeze([...entries, ...leftOut]) })
  }

  private matchesBinding(entry: ServerEntry, binding: McpToolBinding, owner: McpOwner): boolean {
    if (binding.manager !== this || !sameOwner(binding, owner) || !sameOwner(entry.owner, owner)
      || !this.isCurrentEntry(entry) || entry.name !== binding.server
      || entry.source !== binding.source || entry.pluginId !== binding.pluginId
      || entry.configDigest !== binding.configDigest || entry.generation !== binding.generation) return false
    const tools = entry.cachedTools.filter((tool) => tool.name === binding.rawName)
    if (tools.length !== 1) return false
    const schema = mcpToolSchema({ server: entry.name, pluginId: entry.pluginId }, tools[0])
    return schema.function.name === binding.surfacedName && digestJson(schema) === binding.schemaDigest
  }

  private currentBinding(binding: McpToolBinding, owner: McpOwner): ServerEntry {
    const entry = this.servers.get(serverKey(owner, binding.server))
    if (!entry || !this.matchesBinding(entry, binding, owner)) {
      emitNervesEvent({
        level: "warn", event: "mcp.tool_rejected", component: "repertoire",
        message: "MCP tool binding is no longer current", meta: { reason: "stale or unavailable owned tool" },
      })
      throw new McpCallRejectedError("MCP tool binding is stale or unavailable")
    }
    return entry
  }

  private removeEntry(entry: ServerEntry): void {
    try {
      this.dropEntry(entry)
    } finally {
      this.startFinished(serverKey(entry.owner, entry.name))
    }
  }

  private dropEntry(entry: ServerEntry): void {
    const key = serverKey(entry.owner, entry.name)
    this.desiredGenerations.delete(key)
    if (entry.restartTimer) clearTimeout(entry.restartTimer)
    entry.client.shutdown()
    this.servers.delete(key)
  }

  private async applyDesired(owner: McpOwner, desired: Map<string, DesiredServer>): Promise<void> {
    for (const [name, requested] of desired) {
      if (this.shutdownPromise) return
      const descriptor = { ...requested, config: structuredClone(requested.config) }
      const configDigest = configurationDigest(owner, descriptor)
      const current = this.servers.get(serverKey(owner, name))
      if (current && this.isCurrentEntry(current) && current.configDigest === configDigest) continue
      if (current) {
        emitNervesEvent({
          event: "mcp.server_changed", component: "repertoire",
          message: `reconnecting changed MCP server: ${name}`, meta: { server: name },
        })
        this.removeEntry(current)
      } else {
        emitNervesEvent({
          event: "mcp.server_added", component: "repertoire",
          message: `connecting new MCP server: ${name}`, meta: { server: name },
        })
      }
      await this.connectServer({
        ...descriptor, owner, name, configDigest, generation: ++this.nextGeneration, consecutiveFailures: 0,
      })
    }
    for (const entry of this.ownedEntries(owner)) {
      if (desired.has(entry.name)) continue
      emitNervesEvent({
        event: "mcp.server_removed", component: "repertoire",
        message: `disconnecting removed MCP server: ${entry.name}`, meta: { server: entry.name },
      })
      this.removeEntry(entry)
    }
    for (const [key, left] of this.leftOut) {
      if (sameOwner(left.owner, owner) && !desired.has(left.view.server)) this.leftOut.delete(key)
    }
  }

  private async resolveVaultEnv(env: Record<string, string>, owner: McpOwner): Promise<Record<string, string>> {
    const resolved = { ...env }
    if (!Object.values(resolved).some((value) => /^vault:/.test(value))) return resolved
    const store = getCredentialStore(owner.agentName)
    for (const [key, value] of Object.entries(resolved)) {
      const match = value.match(/^vault:([^/]+)\/(.+)$/)
      if (!match) continue
      const [, domain, field] = match
      try {
        resolved[key] = await store.getRawSecret(domain, field)
      } catch (error) {
        const reason = error instanceof Error ? error.message : String(error)
        const classification = reason.includes("no credential found") ? "item not found"
          : reason.includes("field") && reason.includes("not found") ? "field empty" : "vault unreachable"
        throw new Error(`vault:${domain}/${field} could not be resolved: ${classification}`)
      }
    }
    return resolved
  }

  private async connectServer(desired: ServerStart): Promise<void> {
    try {
      await this.startServer(desired)
    } finally {
      this.startFinished(serverKey(desired.owner, desired.name))
    }
  }

  private async startServer(desired: ServerStart): Promise<void> {
    const key = serverKey(desired.owner, desired.name)
    this.desiredGenerations.set(key, desired.generation)
    this.leftOut.delete(key)
    let config = desired.config
    if (config.env) {
      try {
        config = { ...config, env: await this.resolveVaultEnv(config.env, desired.owner) }
      } catch (error) {
        const reason = error instanceof Error ? error.message : String(error)
        emitNervesEvent({
          level: "error", event: "mcp.vault_resolve_error", component: "repertoire",
          message: `skipping MCP server "${desired.name}": ${reason}`, meta: { server: desired.name, reason },
        })
        this.desiredGenerations.delete(key)
        this.leftOut.set(key, {
          owner: desired.owner,
          view: Object.freeze({
            server: desired.name, source: desired.source, pluginId: desired.pluginId,
            configDigest: desired.configDigest, generation: desired.generation, tools: Object.freeze([]),
            missing: Object.freeze({ state: "failed" as const, reason: "one of its secrets couldn't be read" }),
          }),
        })
        return
      }
    }
    if (this.shutdownPromise || this.desiredGenerations.get(key) !== desired.generation) return
    const client = new McpClient(config)
    const entry: ServerEntry = { ...desired, client, cachedTools: [] }
    this.servers.set(key, entry)
    client.onClose(() => { this.enqueueBackground(() => this.handleServerCrash(entry)) })
    try {
      await client.connect()
      if (!this.isCurrentEntry(entry)) {
        client.shutdown()
        return
      }
      const tools = await client.listTools()
      if (!this.isCurrentEntry(entry)) {
        client.shutdown()
        return
      }
      entry.cachedTools = structuredClone(tools)
      entry.started = true
    } catch (error) {
      const reason = error instanceof Error ? error.message : String(error)
      emitNervesEvent({
        level: "error", event: "mcp.connect_error", component: "repertoire",
        message: `failed to connect MCP server "${desired.name}"`,
        meta: { server: desired.name, reason },
      })
      entry.startFailure = startFailureReason(reason)
      // Not left to the process closing: one that answered `initialize` and then never listed its tools is still running.
      this.handleServerCrash(entry)
    }
  }

  private handleServerCrash(entry: ServerEntry): void {
    if (!this.isCurrentEntry(entry) || entry.restartTimer || entry.gaveUp) return
    entry.consecutiveFailures++
    if (entry.consecutiveFailures > MAX_RESTART_RETRIES) {
      entry.gaveUp = true
      entry.client.shutdown()
      emitNervesEvent({
        level: "error", event: "mcp.connect_error", component: "repertoire",
        message: `MCP server "${entry.name}" exceeded max restart retries`,
        meta: { server: entry.name, failures: entry.consecutiveFailures },
      })
      return
    }
    emitNervesEvent({
      level: "warn", event: "mcp.server_restart", component: "repertoire",
      message: `restarting crashed MCP server: ${entry.name}`,
      meta: { server: entry.name, attempt: entry.consecutiveFailures },
    })
    entry.restartTimer = setTimeout(() => {
      this.enqueueBackground(async () => {
        if (!this.isCurrentEntry(entry)) return
        delete entry.restartTimer
        await this.restartServer(entry)
      })
    }, RESTART_DELAY_MS)
  }

  private async restartServer(entry: ServerEntry): Promise<void> {
    try {
      this.dropEntry(entry)
    } catch (error) {
      this.startFinished(serverKey(entry.owner, entry.name))
      throw error
    }
    await this.connectServer({
      owner: entry.owner, name: entry.name, config: entry.config,
      source: entry.source, pluginId: entry.pluginId,
      configDigest: entry.configDigest, generation: entry.generation,
      consecutiveFailures: entry.consecutiveFailures, startFailure: entry.startFailure,
    })
  }

  private async recoverStaleTransport(entry: ServerEntry, reason: string): Promise<void> {
    emitNervesEvent({
      level: "warn", event: "mcp.transport_recovery", component: "repertoire",
      message: `recovering stale MCP transport: ${entry.name}`, meta: { server: entry.name, reason },
    })
    await this.restartServer(entry)
  }
}

let _sharedManager: McpManager | null = null

/** Every caller applies its own desired state and freezes its own view in the shared manager's lifecycle tail. */
export async function getSharedMcpManager(
  options: McpOwner & { runtimeServers?: RuntimeMcpServers },
): Promise<McpTurnView | null> {
  if (!isOwner(options)) {
    emitNervesEvent({
      level: "warn", event: "mcp.owner_invalid", component: "repertoire",
      message: "MCP requires an explicit owner", meta: { reason: "agent name and absolute root are required" },
    })
    return null
  }
  const manager = _sharedManager ??= new McpManager()
  return manager.reconcile(options, options.runtimeServers)
}

export async function releaseRuntimeMcpServers(owner: McpOwner): Promise<void> {
  if (_sharedManager) await _sharedManager.reconcile(owner)
}

export async function shutdownSharedMcpManager(): Promise<void> {
  const manager = _sharedManager
  if (!manager) return
  await manager.shutdown()
  if (_sharedManager === manager) _sharedManager = null
}

/** Reset for testing only. */
export async function resetSharedMcpManager(): Promise<void> {
  await shutdownSharedMcpManager()
}
