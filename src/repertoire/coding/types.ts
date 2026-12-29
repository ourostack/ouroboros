import type { AgentConfig } from "../../heart/identity"

export type CodingRunner = "claude" | "codex"

/**
 * Where a coding session runs. `orca` opens it in an Orca worktree and terminal a person can watch;
 * `local` runs the runner as a headless child process; `workbench` hands it to Ouro Workbench.
 */
export type CodingBackend = NonNullable<NonNullable<AgentConfig["coding"]>["backend"]>

/** Where an Orca-backed session lives in Orca, so a person can find it and tools can reach it. */
export interface CodingOrcaPlacement {
  /** The workdir the spawn asked for (a repo checkout, or the worktree itself). */
  requestedWorkdir: string
  worktreeId: string
  worktreePath: string
  branch?: string
  terminalHandle: string
  /** Orca's `<tabId>:<leafId>` for the agent's pane; it outlives terminal handles across Orca restarts. */
  paneKey?: string
}

export interface CodingSessionOrigin {
  friendId: string
  channel: string
  key: string
}

export type CodingSessionStatus =
  | "spawning"
  | "running"
  | "waiting_input"
  | "completed"
  | "failed"
  | "stalled"
  | "killed"

export interface CodingSessionRequest {
  runner: CodingRunner
  backend?: CodingBackend
  workdir: string
  prompt: string
  taskRef?: string
  originSession?: CodingSessionOrigin
  /** The OURO_TURN of the turn that started the session: `ouro mcp call` from the session has that turn's trust. */
  turn?: string
  obligationId?: string
  evolutionCaseId?: string
  sessionId?: string
  parentAgent?: string
  scopeFile?: string
  stateFile?: string
  autoRestartOnCrash?: boolean
  autoRestartOnStall?: boolean
  stallThresholdMs?: number
  verificationCommands?: string[]
}

export interface CodingFailureDiagnostics {
  command: string
  args: string[]
  code: number | null
  signal: NodeJS.Signals | null
  stdoutTail: string
  stderrTail: string
}

export type CodingVerificationStatus = "not-verified" | "verified-pass" | "verified-fail"

export interface CodingIdentityPacket {
  repoPath: string | null
  worktreePath: string | null
  branch: string | null
  commit: string | null
  dirty: boolean
  dirtyFiles: string[]
  taskRef: string | null
  verificationCommands: string[]
  verificationStatus: CodingVerificationStatus
}

export interface CodingSession {
  id: string
  runner: CodingRunner
  backend?: CodingBackend
  orca?: CodingOrcaPlacement
  workdir: string
  taskRef?: string
  originSession?: CodingSessionOrigin
  obligationId?: string
  evolutionCaseId?: string
  scopeFile?: string
  stateFile?: string
  checkpoint?: string | null
  artifactPath?: string
  codingIdentity?: CodingIdentityPacket
  status: CodingSessionStatus
  stdoutTail: string
  stderrTail: string
  pid: number | null
  startedAt: string
  lastActivityAt: string
  endedAt: string | null
  restartCount: number
  lastExitCode: number | null
  lastSignal: NodeJS.Signals | null
  failure: CodingFailureDiagnostics | null
}

export type CodingSessionUpdateKind =
  | "spawned"
  | "progress"
  | "waiting_input"
  | "stalled"
  | "completed"
  | "failed"
  | "killed"

export interface CodingSessionUpdate {
  kind: CodingSessionUpdateKind
  session: CodingSession
  stream?: "stdout" | "stderr"
  text?: string
}

export interface CodingActionResult {
  ok: boolean
  message: string
  code?: "input-not-allowed"
  /** The worker's input has ended, so no answer can reach it. */
  inputClosed?: true
}

/** Check the private launch request at delivery, without putting its turn in coding_status. */
export type CodingInputGuard = (turn: string | undefined) => CodingActionResult | null

export interface CodingSessionManagerApi {
  spawnSession(request: CodingSessionRequest): Promise<CodingSession>
  listSessions(): CodingSession[]
  getSession(sessionId: string): CodingSession | null
  subscribe(sessionId: string, listener: (update: CodingSessionUpdate) => void | Promise<void>): () => void
  sendInput(sessionId: string, input: string, guard: CodingInputGuard): CodingActionResult | Promise<CodingActionResult>
  killSession(sessionId: string): CodingActionResult | Promise<CodingActionResult>
  checkStalls(nowMs?: number): number | Promise<number>
  shutdown(): void | Promise<void>
}

export interface RefreshableCodingSessionManagerApi extends CodingSessionManagerApi {
  refreshSessions(): Promise<CodingSession[]>
  refreshSession(sessionId: string): Promise<CodingSession | null>
}
