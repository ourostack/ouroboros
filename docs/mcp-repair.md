# MCP Bridge Repair

This runbook is for Ouro agent MCP bridges registered into dev tools such as Codex and Claude Code.

## Symptoms

- The dev tool does not expose the expected `ouro-<agent>` MCP tools.
- The `status` tool reports `versionMismatch=mcp:<old>,daemon:<new>`.
- `ouro setup --tool ... --agent <agent>` says setup completed, but an already-open dev-tool session still reports the old MCP bridge.

## Diagnose

Run the direct bridge doctor for the affected agent:

```bash
ouro mcp doctor --agent <agent>
```

This launches `ouro mcp-serve` directly, calls the MCP `status` tool, and reports daemon health, sense health, MCP/daemon version alignment, and the repair commands.
The doctor focuses on bridge health, so it ignores aggregate daemon warnings and non-required sense health while still printing the sense statuses it observed.

If `ouro mcp doctor` passes but the output lists unhealthy senses, the MCP bridge is working. Repair the affected agent or machine attachments separately:

```bash
ouro status --agent <agent>
ouro repair --agent <agent>
```

For an agent on ouro-v2, `ouro repair` makes the safe repairs, tries each model and sense, and prints the command for each thing left.

Without a terminal, `ouro repair` prints the commands for any v1 agent that needs an answer and continues with the ouro-v2 agents. It exits 3 when work remains, unless a repair failed to run, in which case it returns that failure instead.

For CI-style checks, use:

```bash
ouro mcp canary --agent <agent> --require-sense <sense>
```

## Repair

For Codex:

```bash
ouro setup --tool codex --agent <agent>
```

For Claude Code:

```bash
ouro setup --tool claude-code --agent <agent>
```

These setup commands are idempotent. If the dev tool already has an `ouro-<agent>` MCP server, setup replaces that stale registration with the current `ouro mcp-serve --agent <agent>` command.

Then open a fresh dev-tool session. Existing MCP stdio processes keep the runtime they were launched with, so registration updates cannot hot-reload an already-running MCP child process.

If the doctor reports `daemon=unreachable`, or `daemon=not-running` for an agent on ouro-v2, start the daemon first:

```bash
ouro up --agent <agent>
ouro mcp doctor --agent <agent>
```

## Any-Agent Rule

Do not special-case any personal bundle. Replace `<agent>` with the bundle name and use the same commands for every Ouro agent.
