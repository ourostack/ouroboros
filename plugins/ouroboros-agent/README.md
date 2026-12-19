# Ouroboros Agent Plugin (Agent Plugins 1.0)

Portable Agent Plugins 1.0 package exposing any Ouroboros v2 agent persona to Copilot CLI, Claude Code, Codex, and ACP hosts over MCP `2025-11-25`.

## What This Plugin Provides

- **MCP server (`mcp.json`)**: Launches `ouro-v2 mcp-serve --agent <name>` over stdio and exposes `send_message`, which runs a turn in the agent's running daemon (say what it is in your words: a question, a hand-off, a decision, progress, a blocker or a finished job), `check_response` for later replies, and `status`; the read tools `catchup`, `get_context`, `search_facts` and `get_task`; and the `ouro_*` tools (`ouro_status` with the `ui://ouro/status` MCP App View, `ouro_search`, `ouro_delegate`, `ouro_approvals`, `ouro_obligations`, `ouro_senses`). v1's `ask`, `delegate`, `request_decision`, `check_scope`, `check_guidance`, `report_*`, `mailbox_*` and `shepherd_feedback*` tools are not served. `--friend <id|name>` binds the conversation to a friend record, at its trust level unless `--trust` is given.
- **Skills (`skills/`)**:
  - `ask-ouro-agent` — consult an Ouroboros persona for durable memory, preferences, and continuity.
  - `delegate-to-ouro-agent` — hand off bounded work with explicit verification and approval handling.
- **Declarative contract (`contracts/mcp-tools.json`)**: Machine-readable Ouro Actions consent classes, schemas, and error cards, including the `person-only` refusal for digest-bound approval checkpoints.

## Client Setup

1. Install the `ouro-v2` binary on `PATH` and verify the target bundle with `ouro-v2 doctor --bundle ~/AgentBundles/<name>.ouro --json`.
2. Configure the plugin's MCP command for your target persona:
   - Named-agent invocation (target UX): `ouro-v2 mcp-serve --agent <name>`
   - Explicit bundle invocation (current `ouro-cli` flags): `ouro-v2 mcp-serve --bundle ~/AgentBundles/<name>.ouro --credential-file <path>` (or `--synthetic` for offline verification).
   - Turns go to the bundle's running daemon (`state/daemon.json`). Without `--synthetic`, `--credential-file` or `--allow-env`, the server never runs a turn itself: while the daemon is down, turns answer `daemon-not-running` and `status` says so.
3. For ACP hosts (editors and agent panes), invoke `ouro-v2 acp-serve --bundle ~/AgentBundles/<name>.ouro` instead of `mcp-serve`.

## Current Runtime Notes

- `ouro_status` renders the `ui://ouro/status` MCP App View on compatible hosts and degrades to JSON text everywhere else.
- `ouro_search` returns a structured empty placeholder in the current `ouro-v2` milestone until diary/journal search is wired into `DaemonDriver::search`.
- `ouro_delegate` currently runs synchronously in a dedicated `delegate-N` session until async background orchestration is enabled in `ouro-daemon`.
- Digest-bound approvals (`approval` in a turn result) must always be resolved by the authorized person (`ouro-v2 approve` or the person's Ouroboros approval surface).
