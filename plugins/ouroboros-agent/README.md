# Ouroboros Agent Plugin (Agent Plugins 1.0)

Portable Agent Plugins 1.0 package exposing any Ouroboros v2 agent persona to Copilot CLI, Claude Code, Codex, and ACP hosts over MCP `2025-11-25`.

## What This Plugin Provides

- **MCP server (`mcp.json`)**: Launches `ouro-v2 mcp-serve --agent <name>` over stdio and exposes the `ouro_*` tools (`ouro_send_message`, `ouro_status` with the `ui://ouro/status` MCP App View, `ouro_search`, `ouro_delegate`, `ouro_approvals`, `ouro_obligations`, `ouro_senses`) beside v1's tool names, with v1's arguments and meaning: `send_message`, `ask`, `delegate`, `request_decision`, `check_scope`, `check_guidance`, `report_progress`, `report_blocker` and `report_complete` each run a turn in the agent's running daemon; `status`, `catchup`, `get_context`, `search_facts`, `get_task` and `check_response` read. v1's `mailbox_*` and `shepherd_feedback*` tools stay listed and answer `[not-in-v2]` with the tool to call instead. `--friend <id|name>` binds the conversation to a friend record, at its trust level unless `--trust` is given.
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
