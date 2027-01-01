---
name: delegate-to-ouro-agent
description: "Delegate a bounded, self-contained task to an Ouroboros v2 agent persona over MCP, track execution status, and verify returned artifacts and approvals safely."
allowed-tools: ouro_delegate, ouro_status, send_message
---

# Delegate to an Ouroboros Agent

Use this skill when you want an Ouroboros agent persona to carry out a bounded job using its own `.ouro` bundle, continuity records, senses, or configured tools.

## Before Delegating

1. Confirm the agent is healthy with `ouro_status`.
2. Make sure the task actually belongs to the Ouroboros agent (cross-channel coordination, bundle memory work, personal/executive-assistant workflows, or domain tools hosted on that agent) rather than a quick local edit you can do directly.

## Delegation Prompt Shape

Call `ouro_delegate` with a complete, standalone `task` string containing:

- **Objective:** One concrete outcome to produce.
- **Inputs & boundaries:** Relevant paths, identifiers, and what the agent must NOT touch.
- **Verification required:** Exact evidence the agent must report back (IDs, receipts, command results, or file paths).
- **Approval rule:** Instruct the agent to pause and return a digest-bound checkpoint if any consequential external action needs human sign-off.

## Checking & Verifying Results

- Inspect the returned `session`, `status`, `text`, and `approval` fields.
- If `approval` is non-null, surface the `checkpoint_id` and `digest` to the human operator so they can approve or deny it on their Ouroboros approval surface (`ouro approvals decide`). Never self-approve.
- For follow-up questions about a delegated run, call `send_message` and name the returned `session` id.
- Never relay an unverified completion claim to the user as verified fact: distinguish between what the agent reported and what you directly verified.
