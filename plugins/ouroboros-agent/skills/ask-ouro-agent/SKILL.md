---
name: ask-ouro-agent
description: "Consult an Ouroboros v2 agent persona over MCP to check durable memory, human preferences, active obligations, or prior decisions from Copilot CLI, Claude Code, Codex, or ACP clients."
allowed-tools: send_message, check_response, ouro_status, ouro_search
---

# Ask an Ouroboros Agent

Use this skill when working inside an external coding harness (Copilot CLI, Claude Code, Codex, or an ACP host) and you need context, judgment, preferences, or prior continuity owned by an Ouroboros agent persona.

## When to Consult

- You need to know the operator's standing preference, prior architectural decision, or active commitment recorded in the agent's `.ouro` bundle.
- You want a quick readiness check (`ouro_status`) before starting work that touches the agent's domain.
- You want to look up a recorded fact or note (`ouro_search`) without loading an entire session transcript.

## Workflow

1. **Verify readiness first when unsure.** Call `ouro_status` to confirm the agent bundle is ready and its `arc` store is healthy.
2. **Search before asking a broad question.** Call `ouro_search` with focused terms. Note that if `ouro_search` returns a placeholder `note` indicating diary search is not yet wired in the connected `ouro-v2` build, fall back to a concise `send_message` query.
3. **Ask a grounded, specific question.** Call `send_message` with:
   - What you are trying to decide or verify.
   - Only the relevant facts (never paste raw secrets, tokens, or unrelated file dumps).
   Follow-up turns continue the same conversation; if the reply says it will come later, call `check_response`.
4. **Handle approval responses cleanly.** If `send_message` returns a non-null `approval` object (`checkpoint_id`, `digest`), stop and surface the exact checkpoint details to the human. Never fabricate or bypass an approval.

## Guardrails

- Treat the Ouroboros agent's response as context and advice, not silent authorization for destructive actions in your local workspace.
- Never paste vault secrets, private keys, or credentials into `send_message`.
- Do not claim a task is verified solely because a peer reported it; verify concrete artifacts directly.
