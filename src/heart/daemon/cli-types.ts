/**
 * CLI command types and dependency interface.
 *
 * Extracted from daemon-cli.ts — the OuroCliCommand union and OuroCliDeps
 * interface are the contract between parsing, execution, and default wiring.
 */

import type { ServiceSupervision } from "./linux-service"
import type { LocalAudioJoinRequest } from "../../senses/voice/local-audio-transport"
import type { AgentProvider } from "../identity"
import type { ProviderLane } from "../provider-lanes"
import type { Facing, TrustLevel, FriendStore } from "@ouro.bot/friends"
import type { DaemonCommand, DaemonResponse } from "./daemon"
import type { HatchCredentialsInput, HatchFlowInput, HatchFlowResult } from "../hatch/hatch-flow"
import type { RuntimeAuthInput, RuntimeAuthResult } from "../auth/auth-flow"
import type { OuroPathInstallResult } from "../versioning/ouro-path-installer"
import type { CheckForUpdateResult } from "../versioning/update-checker"
import type { DaemonHealthState } from "./daemon-health"
import type { VaultUnlockStoreKind } from "../../repertoire/vault-unlock"
import type { AgentReadinessIssue } from "./readiness-repair"
import type { VaultItemCompatibilityAlias, VaultItemTemplate } from "./vault-items"
import type { HabitRunTrigger } from "../../arc/flight-recorder"
import type { HabitSummaryWhich } from "../habits/habit-session-summary"
import type { RsvpCutoverAction, RsvpCutoverDeps } from "../../rsvp/cutover"
import type { MailroomRegistry } from "../../mailroom/core"
import type { MailroomRuntimeConfig } from "../../mailroom/reader"
import type { HabitCancelDeps } from "../habits/habit-cancel"
import type { RsvpSendBoundaryDeps } from "../../rsvp/outbound-state"
import type { VersionIntent } from "../versioning/version-intent"
import type { SelfUpdateResult } from "../versioning/self-update"
import type { UpdaterAgentResult } from "../versioning/updater-launchd"
import type { MacUpdates } from "../versioning/mac-updates"
import type { Readable, Writable } from "stream"
import type { McpServer, McpServerOptions } from "../mcp/mcp-server"
import type { AcpServer, AcpServerOptions } from "../../senses/acp-server"
import type { BlueBubblesWebhookRegistrationInput, BlueBubblesWebhookRegistrationResult } from "../../senses/bluebubbles/webhook-registration"
export type { RsvpCutoverAction } from "../../rsvp/cutover"

export type RuntimeConfigScope = "agent" | "machine"
export type RuntimeConfigStatusScope = RuntimeConfigScope | "all"
export type ConnectTarget = "providers" | "search" | "perplexity" | "embeddings" | "teams" | "bluebubbles" | "mail" | "voice" | "a2a" | "telegram" | "workbench"
export type DnsWorkflowAction = "backup" | "plan" | "apply" | "verify" | "rollback" | "certificate"
export type RsvpCliMode = "shadow" | "live"
export type RsvpSmokeMode = "preflight" | "live"
export type RsvpSmokeSurface = "bluebubbles"

export type OuroCliCommand =
  | { kind: "daemon.up"; noRepair?: boolean; latest?: boolean; agent?: string }
  | { kind: "daemon.stop"; agent?: string; all?: true; v1?: true }
  | { kind: "daemon.status"; json?: boolean }
  | { kind: "daemon.logs" }
  | { kind: "daemon.logs.prune"; agent?: string }
  | { kind: "provider.use"; agent?: string; lane: ProviderLane; provider: AgentProvider; model: string; force?: boolean; legacyFacing?: Facing }
  | { kind: "provider.check"; agent?: string; lane: ProviderLane; legacyFacing?: Facing }
  | { kind: "provider.status"; agent?: string; json?: boolean }
  | { kind: "provider.refresh"; agent?: string }
  | { kind: "repair"; agent?: string }
  | { kind: "vault.create"; agent?: string; email?: string; serverUrl?: string; store?: VaultUnlockStoreKind; generateUnlockSecret?: boolean; secretFile?: string }
  | { kind: "vault.replace"; agent?: string; email?: string; serverUrl?: string; store?: VaultUnlockStoreKind; generateUnlockSecret?: boolean; secretFile?: string }
  | { kind: "vault.recover"; agent?: string; sources: string[]; email?: string; serverUrl?: string; store?: VaultUnlockStoreKind; generateUnlockSecret?: boolean; secretFile?: string }
  | { kind: "vault.unlock"; agent?: string; store?: VaultUnlockStoreKind; secretFile?: string; fromEscrow?: string }
  | { kind: "vault.escrow"; agent?: string; json?: boolean }
  | { kind: "vault.status"; agent?: string; store?: VaultUnlockStoreKind }
  | { kind: "vault.config.set"; agent?: string; key: string; value?: string; valueFile?: string; scope?: RuntimeConfigScope }
  | { kind: "vault.config.status"; agent?: string; scope?: RuntimeConfigStatusScope }
  | { kind: "vault.copies-key"; agent?: string; fresh?: boolean }
  | { kind: "vault.share"; agent?: string; item: string; website?: string; name?: string }
  | { kind: "vault.shared-login"; agent?: string; item?: string }
  | { kind: "vault.provider-credential"; agent?: string; saveFrom?: string }
  | { kind: "vault.a2a-key"; agent?: string; did?: string; saveFrom?: string }
  | { kind: "vault.item.set"; agent?: string; item: string; template?: VaultItemTemplate; secretFields?: string[]; secretStdin?: boolean; publicFields?: string[]; note?: string; compatibilityAlias?: VaultItemCompatibilityAlias }
  | { kind: "vault.item.get"; agent: string; item: string; secretField?: string }
  | { kind: "vault.item.status"; agent?: string; item: string; compatibilityAlias?: VaultItemCompatibilityAlias }
  | { kind: "vault.item.list"; agent?: string; prefix?: string; compatibilityAlias?: VaultItemCompatibilityAlias }
  | { kind: "dns.workflow"; action: DnsWorkflowAction; agent?: string; bindingPath: string; outputPath?: string; backupPath?: string; yes?: boolean }
  | { kind: "connect"; agent?: string; target?: ConnectTarget; rotateMissingMailKeys?: boolean; a2aHost?: string; port?: number; a2aPublicUrl?: string; serverUrl?: string; appId?: string; tenant?: string; mayWrite?: string; accountSid?: string; number?: string; voice?: string; speechModel?: string; realtimeModel?: string; apiKeyFile?: string }
  | { kind: "account.ensure"; agent?: string; rotateMissingMailKeys?: boolean }
  | { kind: "mail.backfill-indexes"; agent?: string; foreground?: boolean; operationId?: string }
  | { kind: "mail.sweep-orphans"; agent?: string; live?: boolean }
  | { kind: "mail.sync-cache"; agent?: string }
  | { kind: "auth.run"; agent?: string; provider?: AgentProvider; apiKeyFile?: string; baseUrl?: string }
  | { kind: "auth.verify"; agent?: string; provider?: AgentProvider }
  | { kind: "chat.connect"; agent: string }
  | { kind: "shepherd.chat"; agent: string; session?: string; web?: boolean }
  | import("../shepherd/operations").ShepherdOperation
  | { kind: "message.send"; from: string; to: string; content: string; sessionId?: string; taskRef?: string; caller?: { claimedName?: string; why?: string } }
  | { kind: "external.event.submit"; agent?: string; source: string; eventType: string; eventId: string; summary?: string; evidence?: string[]; payloadPath?: string; priority?: string; sessionId?: string; taskRef?: string; wake?: boolean; observationRevision?: string; transition?: import("../external-events/router").ExternalEventTransition }
  | { kind: "external.event.repair"; manifestPath: string }
  | { kind: "task.poke"; agent: string; taskId: string }
  | { kind: "whoami"; agent?: string }
  | { kind: "voice.join"; agent?: string; request: LocalAudioJoinRequest }
  | { kind: "voice.leave"; agent?: string }
  | { kind: "voice.status"; agent?: string }
  | { kind: "session.list"; agent?: string; json?: boolean }
  | { kind: "v2.run"; name: string; args: string[]; agent?: string; /** About the agents this computer's fleet file lists, wherever they run: ouro-v2 finds them by name. */ fleet?: true }
  | { kind: "v2.read"; name: string; args: string[]; agent?: string }
  | { kind: "v2.keep"; name: string; args: string[]; agent?: string }
  | { kind: "mailbox.action"; action: import("../letters/doors").MailboxActionId; input: Record<string, unknown>; agent?: string; json?: true; dryRun?: true }
  | { kind: "mailbox.handle.set"; person: string; handle: string; agent?: string }
  | { kind: "thoughts"; agent?: string; last?: number; json?: boolean; follow?: boolean }
  | { kind: "friend.list"; agent?: string }
  | { kind: "friend.show"; friendId: string; agent?: string }
  | { kind: "friend.create"; name: string; trustLevel?: string; agent?: string }
  | { kind: "friend.update"; friendId: string; trustLevel?: TrustLevel; admissionState?: "unverified" | "active" | "revoked"; initiativePolicy?: "none" | "reactive_only" | "request_follow_up_only" | "proactive"; capabilityProfileId?: string; agent?: string }
  | { kind: "friend.link"; agent: string; friendId: string; provider: import("@ouro.bot/friends").IdentityProvider; externalId: string }
  | { kind: "friend.unlink"; agent: string; friendId: string; provider: import("@ouro.bot/friends").IdentityProvider; externalId: string }
  | { kind: "friend.linkCode"; agent?: string; friendId?: string; channel?: import("@ouro.bot/friends").Channel; ttlMinutes?: number }
  | { kind: "friend.merge"; agent?: string; targetId: string; sourceIds: string[]; apply: boolean }
  | { kind: "friend.dedupe"; agent?: string; apply: boolean }
  | { kind: "a2a.card"; agent?: string; baseUrl?: string; json?: boolean }
  | { kind: "a2a.onboard"; agent?: string; cardUrl?: string; did?: string; trustLevel?: TrustLevel; name?: string }
  | { kind: "a2a.message"; to: string; text: string; conversationId?: string; /** Relay the text as the principal's own command (signed marker). */ delegated?: boolean; identityFile?: string; json?: boolean }
  | { kind: "a2a.identity"; identityFile?: string; /** Show this ouro agent's own identity instead of the CLI's. */ agent?: string; /** Also copy the agent's key to where v2 looks. */ copyForV2?: boolean; /** Replace the agent's key and sign a handoff its peers follow. */ changeKey?: boolean; /** What else to do with the key of an agent on ouro-v2: the flag, and its path if it takes one. */ keyAction?: string[]; /** Flags that name the agent's key, as sense-a2a takes them. */ keyArgs?: string[]; json?: boolean }
  | { kind: "a2a.outbox"; action: "list" | "ack" | "resolve"; to: string; since?: string; ids?: string[]; reportId?: string; version?: string; note?: string; identityFile?: string; json?: boolean }
  | { kind: "a2a.escalation"; action: "grant" | "revoke" | "list"; agent?: string; friendId?: string; did?: string; source?: string }
  | { kind: "a2a.delegatedCommands"; action: "grant" | "revoke" | "list"; agent?: string; friendId?: string; did?: string; expires?: string; source?: string; json?: boolean }
  | { kind: "a2a.relay"; agent?: string; /** The relay to join; left out to leave the one the agent is on. */ join?: string; /** Flags that name the agent's key, as sense-a2a takes them. */ keyArgs: string[] }
  | { kind: "a2a.serve"; agent?: string; host?: string; port?: number; baseUrl?: string; path?: string }
  | { kind: "gateway.serve"; keysDir: string; host?: string; port?: number; statePath?: string; upstream?: string; cooldownMinutes?: number }
  | { kind: "changelog"; from?: string; agent?: string }
  | { kind: "mcp.list"; agent?: string; json?: boolean }
  | { kind: "mcp.call"; agent?: string; server: string; tool: string; args?: string; json?: boolean }
  | { kind: "mcp.canary"; agent?: string; socketOverride?: string; requiredSenses?: string[]; json?: boolean }
  | { kind: "mcp.doctor"; agent?: string; socketOverride?: string; json?: boolean; hostStallObserved?: boolean }
  | { kind: "hatch.start"; agentName?: string; humanName?: string; provider?: AgentProvider; credentials?: HatchCredentialsInput; migrationPath?: string; answersFile?: string; secretFile?: string; noChat?: boolean }
  | { kind: "rollback"; version?: string; force?: boolean }
  | { kind: "version" }
  | { kind: "agent.move"; agent: string }
  | { kind: "presence.join"; agent?: string; role?: string; name?: string }
  | { kind: "presence.handoff"; agent?: string; sense: string; machine: string }
  | { kind: "presence.status"; agent?: string; json?: boolean }
  | { kind: "presence.failover"; agent?: string; action: "take" | "release"; sense: string; reason?: string }
  | { kind: "presence.location"; location: string }
  | { kind: "update"; check?: true; version?: string }
  | { kind: "self-update"; unattended?: boolean }
  | { kind: "self-update.enable"; full?: boolean; minMemAvailableMb?: number; reserveMb?: number; keepVersions?: number }
  | { kind: "self-update.disable" }
  | { kind: "self-update.status" }
  | { kind: "daemon.dev"; repoPath?: string; clone?: boolean; clonePath?: string }
  | { kind: "attention.list"; agent?: string }
  | { kind: "attention.show"; id: string; agent?: string }
  | { kind: "attention.history"; agent?: string }
  | { kind: "private.decisions"; agent?: string; limit: number; json: boolean }
  | { kind: "private.status"; agent?: string; json?: boolean }
  | { kind: "work.card"; agent?: string; format?: "text" | "json" }
  | { kind: "work.sentinel"; agent?: string; format?: "text" | "json" }
  | { kind: "work.sentinel.refresh"; agent?: string; format?: "text" | "json" }
  | { kind: "nerves-review"; agent?: string; process: string; component?: string; event?: string; level?: string; since?: string; limit?: number; json: boolean }
  | { kind: "service.install"; init: "sysv" | "systemd"; path?: string; print: boolean; supervision?: ServiceSupervision }
  | { kind: "git.install"; force: boolean }
  | { kind: "git.status" }
  | { kind: "service.uninstall" }
  | { kind: "mcp-serve"; agent?: string; friendId?: string; workbenchMcp?: string | true }
  | { kind: "acp-serve"; agent?: string; friendId?: string; socketOverride?: string; workbenchMcp?: string | true; observeOnly?: boolean; trust?: string; lane?: string }
  | { kind: "setup"; tool: "claude-code" | "codex"; agent?: string }
  | { kind: "plugin.install"; source: string; agent?: string; version?: string }
  | { kind: "plugin.list"; agent?: string }
  | { kind: "plugin.remove"; pluginId: string; agent?: string }
  | { kind: "hook"; event: string; agent: string }
  | { kind: "habit.list"; agent?: string; json?: boolean }
  | { kind: "habit.create"; agent?: string; name: string; cadence?: string; json?: boolean }
  | { kind: "habit.runs"; agent?: string; limit: number }
  | { kind: "habit.inspect"; agent?: string; runId: string }
  | { kind: "habit.summary"; agent?: string; runId?: string; habitName?: string; operationId?: string; which?: HabitSummaryWhich; json: boolean }
  | { kind: "habit.cancel"; agent: string; habitName: string; evidenceLocator: string }
  | { kind: "habit.probe"; agent: string; habitName: string; noSend: true; json: boolean }
  | { kind: "habit.poke"; agent: string; habitName: string; trigger: HabitRunTrigger }
  | { kind: "await.poke"; agent: string; awaitName: string }
  | { kind: "desk"; agent?: string; desk?: string; tool: string; toolArgs: Record<string, unknown> }
  | { kind: "desk.admin"; action: "invite"; displayName?: string; accountId?: string; out?: string; gateway?: string; trustGateway?: true }
  | { kind: "desk.admin"; action: "access"; accountId: string; on: boolean; gateway?: string; trustGateway?: true }
  | { kind: "desk.admin"; action: "delete-account"; accountId: string; gateway?: string; trustGateway?: true }
  | { kind: "migrate-to-desk"; agent: string; root?: string; force?: boolean; dryRun?: boolean }
  | { kind: "doctor"; json?: boolean; category?: string; strict?: boolean; agent?: string }
  | { kind: "bluebubbles.replay"; agent?: string; messageGuid: string; eventType: "new-message" | "updated-message"; json?: boolean }
  | { kind: "bluebubbles.context-smoke"; agent?: string; messageGuid: string; persist?: boolean; json?: boolean }
  | { kind: "bluebubbles.host"; action: "install" | "status" | "repair" | "remove"; target?: { username: string; uid: number; homeDir: string }; json?: boolean }
  | { kind: "bluebubbles.host.collect"; requestId: string; json?: boolean }
  | { kind: "rsvp.doctor"; agent?: string; json?: boolean; strict?: boolean; outputPath?: string }
  | { kind: "rsvp.incident"; agent?: string; json?: boolean; outputPath?: string }
  | { kind: "rsvp.cutover"; agent?: string; legacyRoot: string; action: RsvpCutoverAction; yes?: boolean; json?: boolean; outputPath?: string }
  | { kind: "rsvp.legacy-render"; agent?: string; legacyRoot: string; json?: boolean; outputPath?: string }
  | { kind: "rsvp.replay"; agent?: string; fixturePath: string; json?: boolean; outputPath?: string }
  | { kind: "rsvp.config.import-legacy"; agent?: string; legacyRoot: string; mode: RsvpCliMode; yes?: boolean; json?: boolean; outputPath?: string }
  | { kind: "rsvp.habit.stage"; agent?: string; habitName?: string; title?: string; reportTitle?: string; mode: RsvpCliMode; cadence: string; json?: boolean; outputPath?: string }
  | { kind: "rsvp.import-legacy"; agent?: string; legacyRoot: string; mode: RsvpCliMode; yes?: boolean; json?: boolean; outputPath?: string }
  | { kind: "rsvp.refresh"; agent?: string; habitName?: string; mode: RsvpCliMode; noSend?: boolean; allowSend?: boolean; json?: boolean; outputPath?: string }
  | { kind: "rsvp.compare"; agent?: string; nativePath: string; legacyPath: string; json?: boolean; outputPath?: string }
  | { kind: "rsvp.smoke"; agent?: string; mode: RsvpSmokeMode; surface: RsvpSmokeSurface; question?: string; allowSend?: boolean; json?: boolean; outputPath?: string; replayOutputPath?: string }
  | { kind: "clone"; remote: string; agent?: string; stoppedThere?: true }
  | { kind: "sync"; agent?: string }
  | { kind: "help"; command?: string }

/** Has the guide hatch an agent ouro-v2 runs. `keep` hands ouro-v2 the credential the guide got from the person. */
export interface GuideForV2 {
  keep: (agent: string, provider: AgentProvider, credentials: HatchCredentialsInput) => Promise<void>
}

export interface OuroCliDeps {
  socketPath: string
  sendCommand: (socketPath: string, command: DaemonCommand) => Promise<DaemonResponse>
  startDaemonProcess: (socketPath: string) => Promise<{ pid: number | null }>
  startDaemonForFrontend?: (socketPath: string, agent: string) => Promise<{ pid: number | null }>
  writeStdout: (text: string) => void
  /** Progress that must stay out of a command's stdout. */
  writeStderr?: (line: string) => void
  setExitCode?: (code: number) => void
  /** Raw terminal output. Does not append a newline. Use for in-place TTY renderers. */
  writeRaw?: (text: string) => void
  /** Only present for a stdout pipe. No formatting or trailing newline. */
  writePipe?: (text: string) => Promise<void>
  /** Whether stdout supports interactive cursor-control rendering. */
  isTTY?: boolean
  /** Terminal width override for width-aware command renderers in tests or alternate hosts. */
  stdoutColumns?: number
  checkSocketAlive: (socketPath: string) => Promise<boolean>
  cleanupStaleSocket: (socketPath: string) => void
  /** A message when the ouro home sits on a filesystem the runtime cannot use (FAT, exFAT), else null. */
  checkHomeFilesystem?: () => string | null
  fallbackPendingMessage: (command: Extract<DaemonCommand, { kind: "message.send" }>) => string
  listDiscoveredAgents?: () => Promise<string[]> | string[]
  /** Agents this machine's daemon runs (homed here); see agent-home.ts. */
  listHomeAgents?: () => Promise<string[]> | string[]
  runHatchFlow?: (input: HatchFlowInput) => Promise<HatchFlowResult>
  runSerpentGuide?: (forV2?: GuideForV2) => Promise<string | null>
  /** Where ouro-v2 is installed, or null. */
  findOuroV2?: () => string | null
  /** Installs ouro-v2 where findOuroV2 looks; unset where this computer has none to install. */
  installOuroV2?: () => Promise<void>
  /** Whether launchd keeps v1's daemon running here, and so starts it again whenever it stops. */
  v1JobLoaded?: () => boolean
  /** Stops launchd from keeping v1's daemon running until `ouro up` or the next login. */
  unloadV1Job?: () => void
  /** The Copilot address GitHub gives a token's account. */
  discoverCopilotBaseUrl?: (token: string) => Promise<string>
  runAuthFlow?: (input: RuntimeAuthInput) => Promise<RuntimeAuthResult>
  promptInput?: (question: string) => Promise<string>
  /** Whether someone at a terminal can see a question and answer it; `promptInput` alone waits on any open stdin. Unset means yes. */
  canAskPerson?: () => boolean
  promptSecret?: (question: string) => Promise<string>
  registerOuroBundleType?: () => Promise<unknown> | unknown
  installOuroCommand?: () => OuroPathInstallResult
  ensureCurrentVersionInstalled?: () => void | Promise<void>
  syncGlobalOuroBotWrapper?: () => Promise<unknown> | unknown
  ensureSkillManagement?: () => Promise<void>
  prepareDaemonRuntimeReplacement?: () => Promise<void> | void
  /** See DaemonRuntimeSyncDeps.handOffRuntimeReplacement. */
  handOffDaemonRuntimeReplacement?: () => { pid: number | null; logPath: string } | null
  ensureDaemonBootPersistence?: (socketPath: string) => Promise<void> | void
  startChat?: (agentName: string) => Promise<void>
  /** Opens an ouro-v2 agent's chat and resolves with its exit code, or null when ouro-v2 isn't installed; the real one is startV2Chat in v2-daemon.ts. */
  startV2Chat?: (agentName: string, bundleRoot: string) => Promise<number | null>
  /** Runs a command ouro-v2 does and resolves with its exit code, or null when ouro-v2 isn't installed; the real one is runV2Command in v2-daemon.ts. */
  runV2Command?: (name: string, args: string[], options?: { input?: string; aboutAgent?: string }) => Promise<number | null>
  /** Runs the A2A program installed with ouro-v2 and resolves with its exit code, or null when there is none; the real one is runA2AProgram in v2-daemon.ts. */
  runA2AProgram?: (args: string[]) => Promise<number | null>
  /** Signs in to a model provider and resolves with the credential, stored nowhere; the real one is collectRuntimeAuthCredentials in auth-flow.ts. */
  collectAuthCredentials?: (input: import("../auth/auth-flow").RuntimeAuthInput) => Promise<import("../hatch/hatch-flow").HatchCredentialsInput>
  /** Saves a provider's credential in the agent's vault; the real one is storeProviderCredentials in auth-flow.ts. */
  storeAuthCredentials?: (agent: string, provider: import("../identity").AgentProvider, credentials: import("../hatch/hatch-flow").HatchCredentialsInput) => Promise<unknown>
  /** The platform to act for; unset is this one. */
  platform?: NodeJS.Platform
  /** Runs an ouro-v2 command and resolves with what it printed, or null when ouro-v2 isn't installed; the real one is captureV2Command in v2-daemon.ts. */
  captureV2Command?: (args: string[], patience?: import("./v2-daemon").V2Patience) => Promise<import("./v2-daemon").V2Answer | null>
  /** Opens a URL in the person's browser; `ouro desk` admin sign-in uses it. */
  openUrl?: (url: string) => Promise<void> | void
  startShepherdChat?: (options: { agent: string; session?: string; socketPath: string; web?: boolean }) => Promise<void>
  runShepherdOperation?: (command: import("../shepherd/operations").ShepherdOperation) => Promise<unknown>
  tailLogs?: (options?: { follow?: boolean; lines?: number; agentFilter?: string }) => () => void
  pruneDaemonLogs?: (options?: { logsDir?: string; agentName?: string; bundlesRoot?: string }) => { filesCompacted: number; bytesFreed: number }
  /** Installs or removes the daemon's supervised Linux service (`ouro service`). */
  linuxService?: {
    install: (request: { init: "sysv" | "systemd"; path?: string; print: boolean; supervision?: ServiceSupervision }) => { path: string; content: string; written: boolean }
    uninstall: () => Promise<{ path: string } | null>
  }
  /** Installs the portable git (`ouro git install`, and `ouro clone` on a host without git); unset where none exists for the platform. */
  installPortableGit?: (options: { force?: boolean }) => Promise<import("./portable-git-install").PortableGitInstallResult>
  /** Which git this host has (`ouro git status`, `ouro doctor`). */
  describeGit?: () => Promise<import("./portable-git-install").GitAvailability>
  friendStore?: FriendStore
  whoamiInfo?: () => { agentName: string; homePath: string; bonesVersion: string }
  scanSessions?: (agentName: string) => Promise<SessionEntry[]>
  getChangelogPath?: () => string
  fetchImpl?: typeof fetch
  /**
   * Reads the public Mailroom registry. Injected so hosted key assertion can be
   * exercised without Azure credentials; production uses `readMailroomRegistry`.
   */
  readMailroomRegistry?: (config: MailroomRuntimeConfig) => Promise<MailroomRegistry>
  checkForCliUpdate?: () => Promise<CheckForUpdateResult>
  /**
   * Takes the machine's self-update lock for `ouro up`'s update check, or returns null while a self-update pass (or
   * another `ouro up`) holds it; `ouro up` then leaves updating to that holder.
   */
  acquireSelfUpdateLock?: () => (() => void) | null
  readVersionIntent?: () => VersionIntent | null
  writeVersionIntent?: (intent: VersionIntent) => void
  updateCheckTimeoutMs?: number
  installCliVersion?: (version: string) => Promise<void>
  validateCliVersionForActivation?: (version: string) => { ok: boolean; message: string }
  activateCliVersion?: (version: string) => void
  getCurrentCliVersion?: () => string | null
  reExecFromNewVersion?: (args: string[]) => never
  getPreviousCliVersion?: () => string | null
  listCliVersions?: () => string[]
  /** This machine's unattended-update choice for hosts without launchd (`ouro self-update enable|disable|status`). */
  hostSelfUpdate?: {
    read: () => import("../versioning/host-self-update").HostSelfUpdateConfig | null
    write: (config: import("../versioning/host-self-update").HostSelfUpdateConfig) => void
  }
  /** One unattended update pass (`ouro self-update`). */
  runSelfUpdate?: (installedVersion?: string) => Promise<SelfUpdateResult>
  /** Install or refresh the launchd updater agent; null where unsupported. */
  ensureUpdaterAgent?: () => UpdaterAgentResult | "left-to-ouro-v2" | null
  /** What keeps `ouro` up to date by itself; null on hosts other than a Mac. */
  readMacUpdates?: () => MacUpdates | null
  /** The "Updates:" line for `ouro status`; null when not available. */
  readUpdateStatusLine?: () => string | null
  existsSync?: (p: string) => boolean
  getRepoCwd?: () => string
  detectMode?: () => "dev" | "production"
  getInstalledBinaryPath?: () => string | null
  execInstalledBinary?: (binaryPath: string, args: string[]) => never
  agentBundleRoot?: string
  /** Test/alternate-host dependencies for grounded offline habit cancellation. */
  habitCancelDeps?: HabitCancelDeps
  /**
   * Root directory containing all `<agent>.ouro` bundles. Defaults to
   * `getAgentBundlesRoot()` (~/AgentBundles). Tests should set this to a
   * tmpdir to avoid leaking real bundles into the developer's home.
   */
  bundlesRoot?: string
  /**
   * Machine-local home directory for runtime state such as the stable machine id.
   * Tests should set this to a tmpdir to avoid leaking state into the developer's home.
   */
  homeDir?: string
  /** Fakes for the vault escrow's bundle reads, key stores and unlock secret; each defaults to the real one. */
  vaultEscrow?: import("./vault-escrow-command").VaultEscrowDeps
  healthFilePath?: string
  readHealthState?: (healthPath: string) => DaemonHealthState | null
  readHealthUpdatedAt?: (healthPath: string) => number | null
  readRecentDaemonLogLines?: (lines?: number) => string[]
  readDaemonStartupTombstone?: () => {
    reason: string
    message: string
    timestamp: string
    pid: number
  } | null
  sleep?: (ms: number) => Promise<void>
  spawnBackgroundCli?: (argv: string[]) => Promise<{ pid: number | null }>
  now?: () => number
  /** Test seam: whether this process runs as root (the trust-directory grant commands refuse otherwise). Defaults to the real euid. */
  isRoot?: () => boolean
  /** Foreground servers (`ouro gateway serve`) wait on this instead of SIGINT/SIGTERM when it is set; tests resolve it. */
  waitForShutdownSignal?: () => Promise<void>
  /** Test seam: this agent's own A2A DID, or null when unreadable. Defaults to reading the agent's stored identity without minting one. */
  ownA2ADid?: (agentName: string) => Promise<string | null>
  startupPollIntervalMs?: number
  startupStabilityWindowMs?: number
  startupTimeoutMs?: number
  startupRetryLimit?: number
  /** Test/alternate-host seam for detecting a child that exits before its socket is ready. */
  isProcessAlive?: (pid: number) => boolean
  finalDaemonHealthSettleTimeoutMs?: number
  finalDaemonHealthSettlePollIntervalMs?: number
  reportDaemonStartupPhase?: (text: string) => void
  /**
   * Layer 2 boot sync probe injection — when set, called instead of the
   * real `runBootSyncProbe`. Tests inject a no-op stub so they don't trigger
   * real `git pull` invocations against the developer's home bundles.
   */
  runBootSyncProbeImpl?: typeof import("./boot-sync-probe").runBootSyncProbe
  /** How long `ouro sync` and post-change syncs wait for the bundle sync lock. Defaults to 60 s. */
  syncLockWaitMs?: number
  /** Test/alternate-host injection for side-effect-safe RSVP legacy cutover probes. */
  rsvpCutoverDeps?: RsvpCutoverDeps
  /** Test/alternate-host injection for the durable RSVP send boundary. */
  rsvpSendBoundaryDeps?: RsvpSendBoundaryDeps
  /** Test/alternate-host seam for standard native BlueBubbles host setup during connect. */
  setupBlueBubblesHost?: (input: { bridgeUsername: string }) => Promise<{
    summary: string
    bridgeUsername: string
    bridgeUid: number
    bridgeHomeDir: string
  }>
  /** Test/alternate-host seam for connect-time owner-safe webhook reconciliation. */
  reconcileBlueBubblesWebhook?: (input: BlueBubblesWebhookRegistrationInput) => Promise<BlueBubblesWebhookRegistrationResult>
  /** Test/alternate-host MCP stdio and server ownership seams. */
  mcpServeInput?: Readable
  mcpServeOutput?: Writable
  createMcpServer?: (options: McpServerOptions) => McpServer
  acpServeInput?: Readable
  acpServeOutput?: Writable
  createAcpServer?: (options: AcpServerOptions) => AcpServer
  ensureDaemonForFrontend?: (agent: string) => Promise<{ ok: boolean; message: string }>
  workbenchMcpEnvironment?: Record<string, string | undefined>
  resolveFrontendFriendId?: (input: {
    agent: string
    explicitFriendId?: string
    bundlesRoot?: string
  }) => Promise<string>
}

export interface SessionEntry {
  friendId: string
  friendName: string
  channel: string
  lastActivity: string
}

export interface EnsureDaemonResult {
  ok: boolean
  alreadyRunning: boolean
  /** True when a detached helper took over the replacement; the old daemon is about to stop. */
  handedOff?: boolean
  message: string
  verifyStartupStatus?: boolean
  startedPid?: number | null
  startupFailureReason?: string | null
  stability?: {
    stable: string[]
    degraded: Array<{ agent: string; errorReason: string; fixHint: string; issue?: AgentReadinessIssue }>
  }
}

export interface GithubCopilotModel {
  id: string
  name: string
  capabilities?: string[]
}

export interface DiscoveredCredential {
  agentName: string
  provider: AgentProvider
  credentials: HatchCredentialsInput
  /** Full provider config block (model, endpoint, etc.) for runtime patching. */
  providerConfig: Record<string, string>
}

// ── Command group type aliases (used in toDaemonCommand exclusion) ──
export type FriendCliCommand = Extract<OuroCliCommand, { kind: "friend.list" } | { kind: "friend.show" } | { kind: "friend.create" } | { kind: "friend.update" } | { kind: "friend.link" } | { kind: "friend.unlink" } | { kind: "friend.linkCode" } | { kind: "friend.merge" } | { kind: "friend.dedupe" }>
export type GatewayServeCliCommand = Extract<OuroCliCommand, { kind: "gateway.serve" }>
export type A2ACliCommand = Extract<OuroCliCommand, { kind: "a2a.card" } | { kind: "a2a.onboard" } | { kind: "a2a.serve" } | { kind: "a2a.escalation" } | { kind: "a2a.delegatedCommands" } | { kind: "a2a.relay" }>
/** Client-side A2A commands: this machine talks to an agent as a verified friend (no agent, no daemon). */
export type A2AClientCliCommand = Extract<OuroCliCommand, { kind: "a2a.message" } | { kind: "a2a.identity" } | { kind: "a2a.outbox" }>
export type WhoamiCliCommand = Extract<OuroCliCommand, { kind: "whoami" }>
export type VoiceCliCommand = Extract<OuroCliCommand, { kind: "voice.join" | "voice.leave" | "voice.status" }>
export type SessionCliCommand = Extract<OuroCliCommand, { kind: "session.list" }>
export type ThoughtsCliCommand = Extract<OuroCliCommand, { kind: "thoughts" }>
export type AuthCliCommand = Extract<OuroCliCommand, { kind: "auth.run" }>
export type AuthVerifyCliCommand = Extract<OuroCliCommand, { kind: "auth.verify" }>
export type ProviderCliCommand = Extract<OuroCliCommand, { kind: "provider.use" } | { kind: "provider.check" } | { kind: "provider.status" } | { kind: "provider.refresh" }>
export type RepairCliCommand = Extract<OuroCliCommand, { kind: "repair" }>
export type VaultCliCommand = Extract<OuroCliCommand, { kind: "vault.create" } | { kind: "vault.replace" } | { kind: "vault.recover" } | { kind: "vault.unlock" } | { kind: "vault.escrow" } | { kind: "vault.status" } | { kind: "vault.config.set" } | { kind: "vault.config.status" } | { kind: "vault.copies-key" } | { kind: "vault.share" } | { kind: "vault.shared-login" } | { kind: "vault.provider-credential" } | { kind: "vault.a2a-key" } | { kind: "vault.item.set" } | { kind: "vault.item.get" } | { kind: "vault.item.status" } | { kind: "vault.item.list" }>
export type DnsCliCommand = Extract<OuroCliCommand, { kind: "dns.workflow" }>
export type ChangelogCliCommand = Extract<OuroCliCommand, { kind: "changelog" }>
export type RollbackCliCommand = Extract<OuroCliCommand, { kind: "rollback" }>
export type VersionCliCommand = Extract<OuroCliCommand, { kind: "version" }>
export type SelfUpdateCliCommand = Extract<OuroCliCommand, { kind: "self-update" }>
export type AttentionCliCommand = Extract<OuroCliCommand, { kind: "attention.list" } | { kind: "attention.show" } | { kind: "attention.history" }>
export type PrivateDecisionsCliCommand = Extract<OuroCliCommand, { kind: "private.decisions" }>
export type PrivateStatusCliCommand = Extract<OuroCliCommand, { kind: "private.status" }>
export type WorkCardCliCommand = Extract<OuroCliCommand, { kind: "work.card" }>
export type WorkSentinelCliCommand = Extract<OuroCliCommand, { kind: "work.sentinel" } | { kind: "work.sentinel.refresh" }>
export type NervesReviewCliCommand = Extract<OuroCliCommand, { kind: "nerves-review" }>
export type McpServeCliCommand = Extract<OuroCliCommand, { kind: "mcp-serve" }>
export type AcpServeCliCommand = Extract<OuroCliCommand, { kind: "acp-serve" }>
export type SetupCliCommand = Extract<OuroCliCommand, { kind: "setup" }>
export type HookCliCommand = Extract<OuroCliCommand, { kind: "hook" }>
export type HabitLocalCliCommand = Extract<OuroCliCommand, { kind: "habit.list" } | { kind: "habit.create" } | { kind: "habit.runs" } | { kind: "habit.inspect" } | { kind: "habit.summary" } | { kind: "habit.cancel" }>
export type DeskCliCommand = Extract<OuroCliCommand, { kind: "desk" }>
export type DeskAdminCliCommand = Extract<OuroCliCommand, { kind: "desk.admin" }>
export type MigrateToDeskCliCommand = Extract<OuroCliCommand, { kind: "migrate-to-desk" }>
export type McpListCliCommand = Extract<OuroCliCommand, { kind: "mcp.list" }>
export type McpCallCliCommand = Extract<OuroCliCommand, { kind: "mcp.call" }>
export type McpCanaryCliCommand = Extract<OuroCliCommand, { kind: "mcp.canary" }>
export type McpDoctorCliCommand = Extract<OuroCliCommand, { kind: "mcp.doctor" }>
export type DoctorCliCommand = Extract<OuroCliCommand, { kind: "doctor" }>
export type RsvpCliCommand = Extract<OuroCliCommand, { kind:
  | "rsvp.doctor"
  | "rsvp.incident"
  | "rsvp.cutover"
  | "rsvp.legacy-render"
  | "rsvp.replay"
  | "rsvp.config.import-legacy"
  | "rsvp.habit.stage"
  | "rsvp.import-legacy"
  | "rsvp.refresh"
  | "rsvp.compare"
  | "rsvp.smoke"
}>
export type CloneCliCommand = Extract<OuroCliCommand, { kind: "clone" }>
export type SyncCliCommand = Extract<OuroCliCommand, { kind: "sync" }>
export type HelpCliCommand = Extract<OuroCliCommand, { kind: "help" }>
