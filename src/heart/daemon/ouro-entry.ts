#!/usr/bin/env node
// First, so every later module can come from the compile cache.
import "./compile-cache"
import type { parseOuroCommand } from "./cli-parse"

// Claude Code runs `ouro hook post-tool-use --agent <agent>` after every tool call in every session, so exactly that
// skips loading the CLI (hook-post-tool-use.ts). Every other command loads it.
const argv: Parameters<typeof parseOuroCommand>[0] = process.argv.slice(2)
if (argv.length === 4 && argv[0] === "hook" && argv[1] === "post-tool-use" && argv[2] === "--agent" && /^[A-Za-z0-9._-]+$/.test(argv[3])) {
  void import("./hook-post-tool-use").then(({ defaultPostToolUseDeps, runPostToolUseHook }) => runPostToolUseHook(argv[3], defaultPostToolUseDeps()))
} else void import("./ouro-cli-main").then(({ runOuroEntry }) => runOuroEntry(argv))
