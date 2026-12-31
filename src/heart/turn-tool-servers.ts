import type { McpServerView, McpTurnView } from "../repertoire/mcp-manager"
import { emitNervesEvent } from "../nerves/runtime"

/** The turn's own tools by name, each with the server it came from. */
type OfferedTools = ReadonlyMap<string, { readonly mcpServer?: string }>

/** What the names of this server's tools begin with, as `mcpToolSchema` gives them. */
function toolNamePrefix(entry: McpServerView): string {
  return entry.pluginId ? `mcp__${entry.server}__` : `${entry.server}_`
}

/** Only the tools the turn was given: a server can serve ones this turn may not use. */
function joinedTools(entry: McpServerView, offered: OfferedTools): string {
  const names = [...offered].filter(([, tool]) => tool.mcpServer === entry.server).map(([name]) => name)
  return names.length > 0 ? `its tools are here: ${names.join(", ")}` : "it has no tools for this turn"
}

/**
 * The tool servers a turn began without. A server can take longer to start than the turn waits for it, so the turn
 * looks again before each step: the agent is told which server is missing, and has its tools once it's up.
 */
export class TurnToolServers {
  private joined: McpServerView[] = []
  private readonly everJoined = new Set<string>()
  private readonly firstCallTaken = new Set<string | undefined>()

  /**
   * `admits` says whether the turn may be offered a tool whose name fits. A server none of whose tools it may use is
   * never mentioned, and a call to a tool it may not use never waits.
   */
  constructor(private current: McpTurnView | undefined, private readonly admits: (fits: (name: string) => boolean) => boolean) {
    for (const entry of this.missing()) {
      emitNervesEvent({
        level: "warn", component: "engine", event: "engine.tool_server_missing",
        message: "the turn began without a tool server", meta: { server: entry.server, ...entry.missing },
      })
    }
  }

  get view(): McpTurnView | undefined {
    return this.current
  }

  private missing(): McpServerView[] {
    return (this.current?.entries ?? []).filter((entry) => entry.missing && this.admits((name) => name.startsWith(toolNamePrefix(entry))))
  }

  /** Looks again at the servers this turn is missing; true when one of them has come up. */
  refresh(): boolean {
    const before = this.missing()
    if (before.length === 0) return false
    this.current = this.current!.manager.refreshMissing(this.current!)
    const up = this.current.entries.filter((entry) => !entry.missing && before.some((was) => was.server === entry.server))
    for (const entry of up) {
      emitNervesEvent({
        component: "engine", event: "engine.tool_server_joined",
        message: "a tool server came up and joined the turn", meta: { server: entry.server, tools: entry.tools.length },
      })
    }
    this.joined.push(...up)
    for (const entry of up) this.everJoined.add(entry.server)
    return up.length > 0
  }

  /** Whether this server came up after the turn began. */
  joinedLate(server: string | undefined): boolean {
    return server !== undefined && this.everJoined.has(server)
  }

  /** True the first time only: once a server's first call has run, or has been given steps to run in, it has no more claim on the budget. */
  takeFirstCall(server: string | undefined): boolean {
    const first = !this.firstCallTaken.has(server)
    this.firstCallTaken.add(server)
    return first
  }

  /** The missing server that a tool of this name would come from, when the turn may use that tool. */
  serverFor(toolName: string): McpServerView | undefined {
    if (!this.admits((name) => name === toolName)) return undefined
    return this.missing()
      .filter((entry) => toolName.startsWith(toolNamePrefix(entry)))
      .sort((left, right) => right.server.length - left.server.length)[0]
  }

  /** Waits for the next start of every missing server these tools would come from; true when one has come up. */
  async waitFor(names: readonly string[], signal?: AbortSignal): Promise<boolean> {
    const servers = new Set(names.flatMap((name) => this.serverFor(name)?.server ?? []))
    if (servers.size === 0) return false
    const { manager } = this.current!
    await Promise.all([...servers].map((server) => manager.waitForStart(this.current!, server, signal)))
    return this.refresh()
  }

  /** Why a call to a missing server's tool didn't run. */
  refusal(entry: McpServerView): string {
    return entry.missing!.state === "starting"
      ? `not run: this tool is on the tool server "${entry.server}", which still isn't up (${entry.missing!.reason}). It's being started again: call the tool again to wait for that, or say what you couldn't do.`
      : `not run: this tool is on the tool server "${entry.server}", which didn't start (${entry.missing!.reason}) and won't be back in this turn. Say what you couldn't do without it.`
  }

  /** The servers that came up since the agent last read about them have been read about. */
  told(): void {
    this.joined = []
  }

  /** What the agent needs to know about this turn's tool servers now, or null when nothing is missing or new. `offered` is every tool the turn has. In the last report nothing but the report runs, so no server's tools are promised then. */
  note(offered: OfferedTools, lastReport = false): string | null {
    const lines = lastReport ? [
      ...this.joined.map((entry) => `The tool server "${entry.server}" came up too late: its tools (${toolNamePrefix(entry)}...) can't be called in what is left of this turn.`),
      ...this.missing().map((entry) => `The tool server "${entry.server}" isn't up, so its tools (${toolNamePrefix(entry)}...) can't be called in what is left of this turn: ${entry.missing!.reason}.`),
    ] : [
      ...this.joined.map((entry) => `The tool server "${entry.server}" is up now, and ${joinedTools(entry, offered)}.`),
      ...this.missing().map((entry) => entry.missing!.state === "starting"
        ? `The tool server "${entry.server}" isn't up yet, so its tools (${toolNamePrefix(entry)}...) aren't in your list: ${entry.missing!.reason}. It's being started again, and its tools join this turn once it's up. Do what you can without them first. A call to one of them by name waits for that start.`
        : `The tool server "${entry.server}" didn't start, so its tools (${toolNamePrefix(entry)}...) won't be in this turn: ${entry.missing!.reason}.`),
    ]
    if (lines.length === 0) return null
    if (lastReport || this.missing().length > 0) lines.push("If this request needs a missing tool, say plainly what you couldn't do, and never report it as done. If it doesn't, don't mention this.")
    return `[runtime] ${lines.join("\n")}`
  }
}
