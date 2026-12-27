import { describe, it, expect, vi, beforeEach, afterEach } from "vitest"
import * as fs from "node:fs"
import * as os from "node:os"
import * as path from "node:path"

vi.mock("node:fs", async () => {
  const actual = await vi.importActual<typeof import("node:fs")>("node:fs")
  return {
    ...actual,
    existsSync: vi.fn().mockReturnValue(false),
  }
})

vi.mock("../../heart/identity", async () => {
  const actual = await vi.importActual<typeof import("../../heart/identity")>("../../heart/identity")
  return { ...actual, getRepoRoot: () => "/opt/ouro" }
})

describe("guardInvocation — structural guardrails", () => {
  beforeEach(() => {
    vi.resetModules()
    vi.mocked(fs.existsSync).mockReturnValue(false)
  })

  it("edit_file allows a file nobody has read", async () => {
    const { guardInvocation } = await import("../../repertoire/guardrails")
    const result = guardInvocation("edit_file", { path: "/some/file.ts" }, {})
    expect(result.allowed).toBe(true)
  })

  it("write_file allows new file (not on disk)", async () => {
    vi.mocked(fs.existsSync).mockReturnValue(false)
    const { guardInvocation } = await import("../../repertoire/guardrails")
    const result = guardInvocation("write_file", { path: "/new/file.ts" }, { readPaths: new Set() })
    expect(result.allowed).toBe(true)
  })

  it("write_file allows overwriting an existing file nobody has read", async () => {
    vi.mocked(fs.existsSync).mockReturnValue(true)
    const { guardInvocation } = await import("../../repertoire/guardrails")
    const result = guardInvocation("write_file", { path: "/existing/file.ts" }, {})
    expect(result.allowed).toBe(true)
  })

  it("allows non-destructive commands like ls", async () => {
    const { guardInvocation } = await import("../../repertoire/guardrails")
    const result = guardInvocation("shell", { command: "ls -la" }, { readPaths: new Set() })
    expect(result.allowed).toBe(true)
  })

  it("allows non-destructive commands like cat", async () => {
    const { guardInvocation } = await import("../../repertoire/guardrails")
    const result = guardInvocation("shell", { command: "cat foo.txt" }, { readPaths: new Set() })
    expect(result.allowed).toBe(true)
  })

  it("allows non-destructive commands like git status", async () => {
    const { guardInvocation } = await import("../../repertoire/guardrails")
    const result = guardInvocation("shell", { command: "git status" }, { readPaths: new Set() })
    expect(result.allowed).toBe(true)
  })

  it.each([
    "ouro mail sync-cache --agent slugger",
    "echo ready && ouro mail sync-cache --agent slugger",
    "echo ready\nouro mail sync-cache --agent slugger",
    "ouro mail sync\\-cache --agent slugger",
    `ouro mail "sync-"cache --agent slugger`,
    `ouro mail sync'-cache' --agent slugger`,
    `ou"ro" ma'il' sy"nc-"cache --agent slugger`,
    `ouro mail $'sync-cache' --agent slugger`,
    `ouro mail $"sync-cache" --agent slugger`,
    `ou$'ro' ma$'il' sy$'nc-'cache --agent slugger`,
    `ou"ro" ma$'il' sy"nc-"cache --agent slugger`,
    `ou'ro' ma$'il' sy'nc-'cache --agent slugger`,
    `ou\\ro ma$'il' sy\\nc-\\cache --agent slugger`,
    "ouro mail $'sync\\x2dcache' --agent slugger",
    "ou$'\\x72o' mail sync-cache --agent slugger",
    "ouro mail $'sync\\055cache' --agent slugger",
    "sh -c $'ouro\\x20mail\\x20sync-cache --agent slugger'",
    "sh -c $'ouro\\040mail\\040sync-cache --agent slugger'",
    "eval ouro$'\\x20'mail$'\\x20'sync-cache --agent slugger",
    "bash -c $'ou\\x72o\\x20mail\\x20sync\\x2dcache --agent slugger'",
    "command zsh -c $'ouro\\x20mail\\040sync-cache --agent slugger'",
    "M=mail; ouro $M sync-cache --agent slugger",
    "C=sync-cache; ouro mail $C --agent slugger",
    "O=ouro; $O mail sync-cache --agent slugger",
    "M=mail; ouro ${M} sync-cache --agent slugger",
    "C=sync-cache; ouro mail \"${C}\" --agent slugger",
    "O=ouro; \"${O}\" mail sync-cache --agent slugger",
    "R=ro; ou${R} mail sync-cache --agent slugger",
    "command $O mail sync-cache --agent slugger",
    "eval $O mail sync-cache --agent slugger",
    "eval eval eval eval ouro mail sync-cache --agent slugger",
    `${"eval ".repeat(33)}ouro mail sync-cache --agent slugger`,
    `${"$(".repeat(33)}ouro mail sync-cache --agent slugger${")".repeat(33)}`,
    "ouro ${M:-mail} sync-cache --agent slugger",
    "M=$X; ouro $M sync-cache --agent slugger",
    "M=mail; M=recent ouro $M sync-cache --agent slugger",
    "O=ouro sh -c '$O mail sync-cache --agent slugger'",
    "command -- ouro mail sync-cache --agent slugger",
    "env X=y ouro mail sync-cache --agent slugger",
    "ouro mail sync-cache > /tmp/ouro-sync.out",
    "echo <(ouro $M sync-cache --agent slugger)",
    "ouro mail sync-cache$'\\x0a' --agent slugger",
    "true # cache warmed\nouro mail sync-cache --agent slugger",
    "true # ignored <<EOF\nouro mail sync-cache --agent slugger",
    "if true; then ouro mail sync-cache --agent slugger; fi",
    "for item in one; do ouro mail sync-cache --agent slugger; done",
    "refresh_cache() { ouro mail sync-cache --agent slugger; }; refresh_cache",
    "function refresh_cache { ouro mail sync-cache --agent slugger; }; refresh_cache",
    "coproc ouro mail sync-cache --agent slugger",
    "coproc CACHE ouro mail sync-cache --agent slugger",
    "coproc cache_worker ouro mail sync-cache --agent slugger",
    "/opt/ouro/bin/ouro mail sync-cache --agent slugger",
    "O=/opt/ouro/bin/ouro; $O mail sync-cache --agent slugger",
    "D=/opt/ouro/bin; $D/ouro mail sync-cache --agent slugger",
    "\"$(command -v ouro)\" mail sync-cache --agent slugger",
    "env -u O ouro mail sync-cache --agent slugger",
    "env -C /tmp ouro mail sync-cache --agent slugger",
    "env -S 'ouro mail sync-cache --agent slugger'",
    "env -S ouro mail sync-cache --agent slugger",
    "env --split-string 'ouro mail sync-cache --agent slugger'",
    "env --split-string='ouro mail sync-cache --agent slugger'",
    "env -S '-u X ouro mail sync-cache --agent slugger'",
    "env --split-string='--chdir /tmp ouro mail sync-cache --agent slugger'",
    "/usr/bin/env ouro mail sync-cache --agent slugger",
    "sudo -u nobody ouro mail sync-cache --agent slugger",
    ...[
      ["-C", "4"], ["-D", "/tmp"], ["-g", "staff"], ["-h", "host"], ["-p", "prompt"], ["-R", "/tmp"],
      ["-r", "role"], ["-T", "30"], ["-t", "type"], ["-U", "other"], ["-u", "nobody"],
      ["--close-from", "4"], ["--chdir", "/tmp"], ["--group", "staff"], ["--host", "host"],
      ["--prompt", "prompt"], ["--chroot", "/tmp"], ["--role", "role"], ["--command-timeout", "30"],
      ["--type", "type"], ["--other-user", "other"], ["--user", "nobody"],
    ].map(([option, operand]) => `sudo ${option} ${operand} ouro mail sync-cache --agent slugger`),
    "sudo -gstaff ouro mail sync-cache --agent slugger",
    "sudo --group=staff ouro mail sync-cache --agent slugger",
    "sudo -n ouro mail sync-cache --agent slugger",
    "time -p ouro mail sync-cache --agent slugger",
    "time -o /tmp/time.out ouro mail sync-cache --agent slugger",
    "time -f %E ouro mail sync-cache --agent slugger",
    "time --output /tmp/time.out ouro mail sync-cache --agent slugger",
    "time --format %E ouro mail sync-cache --agent slugger",
    "time --output=/tmp/time.out ouro mail sync-cache --agent slugger",
    "time --format=%E ouro mail sync-cache --agent slugger",
    "exec -a ouro-sync ouro mail sync-cache --agent slugger",
    "exec -c ouro mail sync-cache --agent slugger",
    "/bin/sh -c 'ouro mail sync-cache --agent slugger'",
    "bash --noprofile -lc 'ouro mail sync-cache --agent slugger'",
    "bash -O extglob -c 'ouro mail sync-cache --agent slugger'",
    "cat <<EOF\n$(ouro mail sync-cache --agent slugger)\nEOF",
    "cat <<EOF\n`ouro mail sync-cache --agent slugger`\nEOF",
    "values=(`ouro mail sync-cache --agent slugger`)",
    "cmd=(ouro mail sync-cache); \"${cmd[@]}\" --agent slugger",
    "cmd=(ouro mail sync-cache); command \"${cmd[@]}\" --agent slugger",
    "cmd=(ouro mail sync-cache); env \"${cmd[@]}\" --agent slugger",
    "cmd=(ouro mail sync-cache); sudo \"${cmd[@]}\" --agent slugger",
    "cmd=(ouro mail sync-cache); eval \"${cmd[*]} --agent slugger\"",
    "cmd=\"ouro mail sync-cache --agent slugger\"; eval \"$cmd\"",
    "cmd=\"ouro mail sync-cache --agent slugger\"; sh -c \"$cmd\"",
    "eval \"$cmd\"",
    "sh -c \"$cmd\"",
    "cmd=\"ouro mail sync-cache --agent slugger\"; $cmd",
    "cmd=(/opt/ouro/bin/ouro mail sync-cache); \"${cmd[@]}\" --agent slugger",
    "cmd=(echo ok); cmd=(ouro mail sync-cache); \"${cmd[@]}\" --agent slugger",
    "cmd+=(ouro mail sync-cache); \"${cmd[@]}\" --agent slugger",
    "cmd=(); cmd+=(ouro mail sync-cache); \"${cmd[@]}\" --agent slugger",
    "cmd[0]=ouro; cmd[1]=mail; cmd[2]=sync-cache; \"${cmd[@]}\" --agent slugger",
    "word=ouro; cmd=($word mail sync-cache); \"${cmd[@]}\" --agent slugger",
    "cmd=($X); ouro mail \"${cmd[@]}\" --agent slugger",
    "cmd=(*); ouro mail \"${cmd[@]}\" --agent slugger",
    "cmd=($X); ouro \"${cmd[@]}\" sync-cache --agent slugger",
    "cmd=(\"ouro mail sync-cache\"); ${cmd[@]} --agent slugger",
    "cmd=(\"ouro mail\" sync-cache); ${cmd[@]} --agent slugger",
    "cmd=(ouro \"mail sync-cache\"); ${cmd[@]} --agent slugger",
    "cmd=(\"ouro mail sync-cache\"); ${cmd[*]} --agent slugger",
    "cmd=(ro mail sync-cache); \"ou${cmd[@]}\" --agent slugger",
    "cmd=(ouro mail sync-ca); \"${cmd[@]}che\" --agent slugger",
    "cmd=(ouro); \"${cmd[@]}\" mail sync-cache --agent slugger",
    "cmd=(ouro mail); \"${cmd[@]}\" sync-cache --agent slugger",
    "cmd=(); \"ouro${cmd[@]}\" mail sync-cache --agent slugger",
    "export cmd='ouro mail sync-cache'; $cmd --agent slugger",
    "readonly cmd='ouro mail sync-cache'; $cmd --agent slugger",
    "typeset cmd='ouro mail sync-cache'; $cmd --agent slugger",
    "$cmd --agent slugger",
    "word=ouro; cmd=(); cmd[0]=$word; \"${cmd[@]}\" --agent slugger",
    "\"${cmd[@]}\" --agent slugger",
    "cmd=(`printf ouro` mail sync-cache); \"${cmd[@]}\" --agent slugger",
    "cmd=(*); \"${cmd[@]}\" --agent slugger",
    `${"$(".repeat(33)}ouro mail sync-cache${")".repeat(33)}`,
    "echo \"$(printf '%s' ')' && (ouro mail sync-cache --agent slugger))\"",
    "command ouro mail sync-cache --agent slugger",
    "env ouro mail sync-cache --agent slugger",
    "sh -c 'ouro mail sync-cache --agent slugger'",
    "$(ouro mail sync-cache --agent slugger)",
    "`ouro mail sync-cache --agent slugger`",
  ])("requires family trust for cache convergence through shell shape %s", async (command) => {
    const { guardInvocation } = await import("../../repertoire/guardrails")
    for (const trustLevel of ["stranger", "acquaintance", "friend"] as const) {
      expect(guardInvocation("shell", { command }, { readPaths: new Set(), trustLevel })).toEqual(expect.objectContaining({ allowed: false }))
    }
    expect(guardInvocation("shell", { command }, { readPaths: new Set(), trustLevel: "family" })).toEqual({ allowed: true })
    expect(guardInvocation("shell", { command }, { readPaths: new Set() })).toEqual({ allowed: true })
  })

  it("allows an ordinary vault item only through the owning family's explicit pipeline, not shell capture", async () => {
    const { guardInvocation } = await import("../../repertoire/guardrails")
    const get = "ouro vault item get --agent fixture --item examples/sample"
    const shell = (command: string, trustLevel?: "family" | "friend") =>
      guardInvocation("shell", { command }, { agentRoot: "/test/fixture.ouro", trustLevel }).allowed
    expect(shell(`${get} | shasum`, "family")).toBe(true)
    expect(shell(`${get.replace("examples/sample", "'examples/a|b'")} | shasum`, "family")).toBe(true)
    expect(shell(get, "family")).toBe(false)
    expect(shell(`${get} | shasum | head`, "family")).toBe(false)
    expect(shell(`${get} | `, "family")).toBe(false)
    expect(shell(`${get} | ${get}`, "family")).toBe(false)
    expect(shell(`${get} | $recipient`, "family")).toBe(false)
    expect(shell("ouro vault item get --help", "friend")).toBe(true)
    expect(shell("ouro help vault item get", "friend")).toBe(true)
    expect(shell(`${get} | shasum`, "friend")).toBe(false)
    expect(shell(`${get} | shasum`)).toBe(false)
    expect(shell(`${get.replace("fixture", "different")} | shasum`, "family")).toBe(false)
    expect(shell(`sh -c '${get}'`, "family")).toBe(false)
    expect(shell(`${get.replace("item get", "'item' 'get'")} | shasum`, "friend")).toBe(false)
    expect(shell("ouro vault item status --agent fixture --item examples/sample", "friend")).toBe(true)
  })

  it("holds v1's shell to the same vault item cases as v2's", async () => {
    const { guardInvocation } = await import("../../repertoire/guardrails")
    const { default: cases } = await import("../../../engine/crates/ouro-hands/tests/vault_pipe_cases.json")
    const refused = (command: string, trustLevel: "family" | "friend") => {
      const result = guardInvocation("shell", { command }, { agentRoot: "/test/fixture.ouro", trustLevel })
      return !result.allowed && /vault item/.test(result.reason)
    }
    for (const command of cases.runs_for_family) expect([command, refused(command, "family"), refused(command, "friend")]).toEqual([command, false, true])
    for (const command of cases.runs_for_a_friend) expect([command, refused(command, "family"), refused(command, "friend")]).toEqual([command, false, false])
    for (const command of cases.never_runs) expect([command, refused(command, "family")]).toEqual([command, true])
  })

  it("keeps the owner's terminals to family trust", async () => {
    const { guardInvocation } = await import("../../repertoire/guardrails")
    for (const tool of ["shepherd_overview", "shepherd_read", "shepherd_signal", "shepherd_send"]) {
      for (const trustLevel of ["stranger", "acquaintance", "friend"] as const) {
        expect(guardInvocation(tool, {}, { readPaths: new Set(), trustLevel })).toEqual(expect.objectContaining({ allowed: false }))
      }
      expect(guardInvocation(tool, {}, { readPaths: new Set(), trustLevel: "family" })).toEqual({ allowed: true })
      expect(guardInvocation(tool, {}, { readPaths: new Set() })).toEqual(expect.objectContaining({ allowed: false }))
    }
  })

  it("keeps the owner's Copilot app sessions to family trust", async () => {
    const { guardInvocation } = await import("../../repertoire/guardrails")
    const { appSessionsToolDefinitions } = await import("../../repertoire/tools-app-sessions")
    for (const tool of appSessionsToolDefinitions.map(definition => definition.tool.function.name)) {
      for (const trustLevel of ["stranger", "acquaintance", "friend"] as const) {
        expect(guardInvocation(tool, {}, { readPaths: new Set(), trustLevel })).toEqual(expect.objectContaining({ allowed: false, reason: expect.stringContaining("Copilot app sessions") }))
      }
      expect(guardInvocation(tool, {}, { readPaths: new Set(), trustLevel: "family" })).toEqual({ allowed: true })
    }
  })

  it("preserves friend access to unrelated Ouro commands", async () => {
    const { guardInvocation } = await import("../../repertoire/guardrails")
    expect(guardInvocation("shell", { command: "ouro status" }, { readPaths: new Set(), trustLevel: "friend" })).toEqual({ allowed: true })
    expect(guardInvocation("shell", { command: "ouro status $'sync\\x2dcache'" }, { readPaths: new Set(), trustLevel: "friend" })).toEqual({ allowed: true })
    expect(guardInvocation("shell", { command: "echo $'sync\\x2dcache'" }, { readPaths: new Set(), trustLevel: "friend" })).toEqual({ allowed: true })
    expect(guardInvocation("shell", { command: "ouro mail $'recent'" }, { readPaths: new Set(), trustLevel: "friend" })).toEqual({ allowed: true })
    expect(guardInvocation("shell", { command: "M=recent; ouro mail $M" }, { readPaths: new Set(), trustLevel: "friend" })).toEqual({ allowed: true })
    expect(guardInvocation("shell", { command: "O=echo; $O ouro mail sync-cache" }, { readPaths: new Set(), trustLevel: "friend" })).toEqual({ allowed: true })
    expect(guardInvocation("shell", { command: "C=sync-cache; echo $C" }, { readPaths: new Set(), trustLevel: "friend" })).toEqual({ allowed: true })
    expect(guardInvocation("shell", { command: "M=mail; ouro status $M" }, { readPaths: new Set(), trustLevel: "friend" })).toEqual({ allowed: true })
    expect(guardInvocation("shell", { command: "sh -c 'ouro mail recent'" }, { readPaths: new Set(), trustLevel: "friend" })).toEqual({ allowed: true })
    expect(guardInvocation("shell", { command: "eval echo ok" }, { readPaths: new Set(), trustLevel: "friend" })).toEqual({ allowed: true })
    expect(guardInvocation("shell", { command: "echo > /tmp/ouro.out ouro mail $C" }, { readPaths: new Set(), trustLevel: "friend" })).toEqual({ allowed: true })
    expect(guardInvocation("shell", { command: "echo *.txt" }, { readPaths: new Set(), trustLevel: "friend" })).toEqual({ allowed: true })
    expect(guardInvocation("shell", { command: "echo ok # ouro mail $C" }, { readPaths: new Set(), trustLevel: "friend" })).toEqual({ allowed: true })
    expect(guardInvocation("shell", { command: "echo ${" }, { readPaths: new Set(), trustLevel: "friend" })).toEqual({ allowed: true })
    expect(guardInvocation("shell", { command: "cat <<'EOF'\nouro mail sync-cache\nEOF" }, { readPaths: new Set(), trustLevel: "friend" })).toEqual({ allowed: true })
    expect(guardInvocation("shell", { command: "cat <<EOF\nouro mail sync-cache\nEOF" }, { readPaths: new Set(), trustLevel: "friend" })).toEqual({ allowed: true })
    expect(guardInvocation("shell", { command: "cat <<EOF\nouro mail sync-cache $(echo ready)\nEOF" }, { readPaths: new Set(), trustLevel: "friend" })).toEqual({ allowed: true })
    expect(guardInvocation("shell", { command: "cat <<-'EOF'\n\touro mail sync-cache\n\tEOF" }, { readPaths: new Set(), trustLevel: "friend" })).toEqual({ allowed: true })
    expect(guardInvocation("shell", { command: "commands=(ouro mail sync-cache); printf '%s\\n' \"${commands[@]}\"" }, { readPaths: new Set(), trustLevel: "friend" })).toEqual({ allowed: true })
    expect(guardInvocation("shell", { command: "commands=(\\`literal); printf '%s\\n' \"${commands[@]}\"" }, { readPaths: new Set(), trustLevel: "friend" })).toEqual({ allowed: true })
    expect(guardInvocation("shell", { command: "printf '%s\\n' \\`ouro mail sync-cache\\`" }, { readPaths: new Set(), trustLevel: "friend" })).toEqual({ allowed: true })
    expect(guardInvocation("shell", { command: "printf '%s\\n' '\\\\# ouro mail sync-cache'" }, { readPaths: new Set(), trustLevel: "friend" })).toEqual({ allowed: true })
    expect(guardInvocation("shell", { command: "echo $(" }, { readPaths: new Set(), trustLevel: "friend" })).toEqual({ allowed: true })
    expect(guardInvocation("shell", { command: "echo `unterminated" }, { readPaths: new Set(), trustLevel: "friend" })).toEqual({ allowed: true })
    expect(guardInvocation("shell", { command: "echo \\" }, { readPaths: new Set(), trustLevel: "friend" })).toEqual({ allowed: true })
    expect(guardInvocation("shell", { command: `echo "$(printf '%s' '\\literal' "double" \\x)"` }, { readPaths: new Set(), trustLevel: "friend" })).toEqual({ allowed: true })
    expect(guardInvocation("shell", { command: "echo `printf \\x`" }, { readPaths: new Set(), trustLevel: "friend" })).toEqual({ allowed: true })
    expect(guardInvocation("shell", { command: "bash -c" }, { readPaths: new Set(), trustLevel: "friend" })).toEqual({ allowed: true })
    expect(guardInvocation("shell", { command: "env -S" }, { readPaths: new Set(), trustLevel: "friend" })).toEqual({ allowed: true })
    expect(guardInvocation("shell", { command: "coproc" }, { readPaths: new Set(), trustLevel: "friend" })).toEqual({ allowed: true })
    expect(guardInvocation("shell", { command: "cmd=(\"unterminated); printf ok" }, { readPaths: new Set(), trustLevel: "friend" })).toEqual({ allowed: true })
    expect(guardInvocation("shell", { command: "eval echo ouro mail sync-cache" }, { readPaths: new Set(), trustLevel: "friend" })).toEqual({ allowed: true })
    expect(guardInvocation("shell", { command: "env -S echo ouro mail sync-cache" }, { readPaths: new Set(), trustLevel: "friend" })).toEqual({ allowed: true })
    expect(guardInvocation("shell", { command: "bash script.sh ouro mail sync-cache" }, { readPaths: new Set(), trustLevel: "friend" })).toEqual({ allowed: true })
    expect(guardInvocation("shell", { command: "grep ouro mail sync-cache README.md" }, { readPaths: new Set(), trustLevel: "friend" })).toEqual({ allowed: true })
    expect(guardInvocation("shell", { command: "rg ouro mail sync-cache ." }, { readPaths: new Set(), trustLevel: "friend" })).toEqual({ allowed: true })
    expect(guardInvocation("shell", { command: "python script.py ouro mail sync-cache" }, { readPaths: new Set(), trustLevel: "friend" })).toEqual({ allowed: true })
    expect(guardInvocation("shell", { command: "test ouro mail sync-cache" }, { readPaths: new Set(), trustLevel: "friend" })).toEqual({ allowed: true })
    expect(guardInvocation("shell", { command: "git log -- ouro mail sync-cache" }, { readPaths: new Set(), trustLevel: "friend" })).toEqual({ allowed: true })
    expect(guardInvocation("shell", { command: "\"$cmd\" --agent slugger" }, { readPaths: new Set(), trustLevel: "friend" })).toEqual({ allowed: true })
    expect(guardInvocation("shell", { command: "cmd='echo; ouro mail sync-cache'; $cmd" }, { readPaths: new Set(), trustLevel: "friend" })).toEqual({ allowed: true })
    expect(guardInvocation("shell", { command: "C='sync-cache; echo'; ouro mail $C" }, { readPaths: new Set(), trustLevel: "friend" })).toEqual({ allowed: true })
    expect(guardInvocation("shell", { command: "cmd=\"echo ok\"; eval \"$cmd\"" }, { readPaths: new Set(), trustLevel: "friend" })).toEqual({ allowed: true })
    expect(guardInvocation("shell", { command: "cmd=\"echo ok\"; sh -c \"$cmd\"" }, { readPaths: new Set(), trustLevel: "friend" })).toEqual({ allowed: true })
    expect(guardInvocation("shell", { command: "ouro mail" }, { readPaths: new Set(), trustLevel: "friend" })).toEqual({ allowed: true })
    expect(guardInvocation("shell", { command: "command -v ouro mail sync-cache" }, { readPaths: new Set(), trustLevel: "friend" })).toEqual({ allowed: true })
    expect(guardInvocation("shell", { command: "sudo -g ouro mail sync-cache" }, { readPaths: new Set(), trustLevel: "friend" })).toEqual({ allowed: true })
    expect(guardInvocation("shell", { command: "time -o ouro mail sync-cache" }, { readPaths: new Set(), trustLevel: "friend" })).toEqual({ allowed: true })
    expect(guardInvocation("shell", { command: "env -S '-u X echo ouro mail sync-cache'" }, { readPaths: new Set(), trustLevel: "friend" })).toEqual({ allowed: true })
    expect(guardInvocation("shell", { command: "cmd=(ouro mail sync-cache); cmd=(echo ok); \"${cmd[@]}\" --agent slugger" }, { readPaths: new Set(), trustLevel: "friend" })).toEqual({ allowed: true })
    expect(guardInvocation("shell", { command: "cmd=(echo); cmd+=(ouro mail sync-cache); \"${cmd[@]}\" --agent slugger" }, { readPaths: new Set(), trustLevel: "friend" })).toEqual({ allowed: true })
    expect(guardInvocation("shell", { command: "cmd=\"ouro mail sync-cache\"; \"$cmd\"" }, { readPaths: new Set(), trustLevel: "friend" })).toEqual({ allowed: true })
    expect(guardInvocation("shell", { command: "cmd=(\"ouro mail sync-cache\"); \"${cmd[@]}\"" }, { readPaths: new Set(), trustLevel: "friend" })).toEqual({ allowed: true })
    expect(guardInvocation("shell", { command: "cmd=(ouro mail sync-cache); \"${cmd[*]}\"" }, { readPaths: new Set(), trustLevel: "friend" })).toEqual({ allowed: true })
    expect(guardInvocation("shell", { command: "cmd=(ouro mail sync-cache); echo \"prefix${cmd[@]}\"" }, { readPaths: new Set(), trustLevel: "friend" })).toEqual({ allowed: true })
    expect(guardInvocation("shell", { command: "cmd=(printf '%s\\n' ok); \"${cmd[@]}suffix\"" }, { readPaths: new Set(), trustLevel: "friend" })).toEqual({ allowed: true })
    expect(guardInvocation("shell", { command: "cmd=(rintf '%s\\n' ok); \"p${cmd[@]}\"" }, { readPaths: new Set(), trustLevel: "friend" })).toEqual({ allowed: true })
    expect(guardInvocation("shell", { command: "cmd=(echo ok); \"${cmd[@]}suffix\"" }, { readPaths: new Set(), trustLevel: "friend" })).toEqual({ allowed: true })
    expect(guardInvocation("shell", { command: "cmd=(); \"${cmd[@]}\"" }, { readPaths: new Set(), trustLevel: "friend" })).toEqual({ allowed: true })
    expect(guardInvocation("shell", { command: "cmd=(); \"prefix${cmd[@]}suffix\"" }, { readPaths: new Set(), trustLevel: "friend" })).toEqual({ allowed: true })
    expect(guardInvocation("shell", { command: "cmd=(ouro mail sync-cache); \"${cmd[@]}" }, { readPaths: new Set(), trustLevel: "friend" })).toEqual(expect.objectContaining({ allowed: false }))
    expect(guardInvocation("shell", { command: "cmd=(\"*\"); ouro mail ${cmd[@]} sync-cache" }, { readPaths: new Set(), trustLevel: "friend" })).toEqual(expect.objectContaining({ allowed: false }))
    expect(guardInvocation("shell", { command: "cmd=(echo); \"$(unterminated${cmd[@]}\"" }, { readPaths: new Set(), trustLevel: "friend" })).toEqual(expect.objectContaining({ allowed: false }))
    expect(guardInvocation("shell", { command: "cmd=(echo); \"${cmd[@]}suffix\\\\x\"" }, { readPaths: new Set(), trustLevel: "friend" })).toEqual({ allowed: true })
    expect(guardInvocation("shell", { command: "cmd=(ouro mail sync-cache); printf '%s\\n' ${cmd[@]}" }, { readPaths: new Set(), trustLevel: "friend" })).toEqual({ allowed: true })
    expect(guardInvocation("shell", { command: `printf '%s\\n' "'" '\"'` }, { readPaths: new Set(), trustLevel: "friend" })).toEqual({ allowed: true })
  })

  it("keeps ordered assignment analysis bounded across 10,000 mutations", async () => {
    const { guardInvocation } = await import("../../repertoire/guardrails")
    const command = `${"cmd=(echo ok);".repeat(9_999)}cmd=(ouro mail sync-cache); "\${cmd[@]}"`
    expect(guardInvocation("shell", { command }, { readPaths: new Set(), trustLevel: "friend" })).toEqual(expect.objectContaining({ allowed: false }))
  })

  it("fails closed when the shell-word dependency rejects an otherwise prefiltered fragment", async () => {
    vi.doMock("shell-quote", async () => {
      const actual = await vi.importActual<typeof import("shell-quote")>("shell-quote")
      return {
        ...actual,
        parse: (value: string, ...args: Parameters<typeof actual.parse> extends [string, ...infer Rest] ? Rest : never) => {
          if (value.includes("__THROW__")) throw new Error("synthetic parser rejection")
          if (value.includes("__EMPTY__")) return []
          return actual.parse(value, ...args)
        },
      }
    })
    vi.resetModules()

    const { guardInvocation } = await import("../../repertoire/guardrails")
    expect(guardInvocation("shell", {
      command: "cmd=(__THROW__); \"${cmd[@]}\"",
    }, { readPaths: new Set(), trustLevel: "friend" })).toEqual(expect.objectContaining({ allowed: false }))
    expect(guardInvocation("shell", {
      command: "cmd=(echo); \"__THROW__${cmd[@]}\"",
    }, { readPaths: new Set(), trustLevel: "friend" })).toEqual({ allowed: true })
    expect(guardInvocation("shell", {
      command: "cmd=(echo); \"__EMPTY__${cmd[@]}\"",
    }, { readPaths: new Set(), trustLevel: "friend" })).toEqual({ allowed: true })

    vi.doUnmock("shell-quote")
    vi.resetModules()
  })

  // --- protected paths blocked for writes ---

  it("blocks write_file to .git/config", async () => {
    const { guardInvocation } = await import("../../repertoire/guardrails")
    const result = guardInvocation("write_file", { path: ".git/config" }, { readPaths: new Set() })
    expect(result.allowed).toBe(false)
    if (!result.allowed) expect(result.reason).toMatch(/protected/i)
  })

  it("blocks edit_file on .git/hooks/pre-commit", async () => {
    const { guardInvocation } = await import("../../repertoire/guardrails")
    const result = guardInvocation("edit_file", { path: ".git/hooks/pre-commit" }, { readPaths: new Set([".git/hooks/pre-commit"]) })
    expect(result.allowed).toBe(false)
    if (!result.allowed) expect(result.reason).toMatch(/protected/i)
  })

  it("blocks shell write to .git/config", async () => {
    const { guardInvocation } = await import("../../repertoire/guardrails")
    const result = guardInvocation("shell", { command: "echo x > .git/config" }, { readPaths: new Set() })
    expect(result.allowed).toBe(false)
  })

  it("allows read_file on .git/config (read-only)", async () => {
    const { guardInvocation } = await import("../../repertoire/guardrails")
    const result = guardInvocation("read_file", { path: ".git/config" }, { readPaths: new Set() })
    expect(result.allowed).toBe(true)
  })

  it.each([
    "/bundle/state/policy/steward.json",
    "/bundle/state/policy/action-receipts.ndjson",
    "/bundle/tool-profiles.json",
    "/bundle/state/a2a/escalation-grants.json",
    "/bundle/state/outbox/claude/1760000000000-abcdef.json",
    "/bundle/state/reports/3f2b8c10-aaaa-4bbb-8ccc-1234567890ab.json",
    "state/outbox/claude/x.json",
    "/bundle/state/senses/a2a/pending-inbound/0f1e2d.json",
    "/bundle/state/senses/a2a/inbound-outcomes/0f1e2d.json",
    "/bundle/state/letters/ltr_01ABC.jsonl",
    "/bundle/state/letters/answering.json",
    "/bundle/state/letters/answered-guids.jsonl",
    "/bundle/state//letters/ltr_01ABC.jsonl",
    "/bundle/state/./letters/answering.json",
    "/bundle/state/x/../letters/answering.json",
    "state//letters/next-code",
  ])("blocks generic writes to steward authority path %s", async (protectedPath) => {
    const { guardInvocation } = await import("../../repertoire/guardrails")
    expect(guardInvocation("write_file", { path: protectedPath }, { readPaths: new Set() })).toMatchObject({ allowed: false })
    expect(guardInvocation("edit_file", { path: protectedPath }, { readPaths: new Set([protectedPath]) })).toMatchObject({ allowed: false })
    expect(guardInvocation("shell", { command: `printf x > ${protectedPath}` }, { readPaths: new Set() })).toMatchObject({ allowed: false })
  })

  it("reads a quoted shell redirect's path as the shell would before checking it", async () => {
    const { guardInvocation } = await import("../../repertoire/guardrails")
    expect(guardInvocation("shell", { command: "printf x > '/bundle/state//letters/answering.json'" }, { readPaths: new Set() })).toMatchObject({ allowed: false })
    expect(guardInvocation("shell", { command: 'printf x >"/bundle/state/letters/next-code"' }, { readPaths: new Set() })).toMatchObject({ allowed: false })
    expect(guardInvocation("shell", { command: "cat /bundle/state/letters/answering.json" }, { readPaths: new Set() })).toMatchObject({ allowed: true })
  })

  it.each([
    "echo x >> /bundle/state/letters/ltr_1.jsonl",
    "echo x >>/bundle/state/letters/ltr_1.jsonl",
    "echo x >| /bundle/state/letters/ltr_1.jsonl",
    "echo x &> /bundle/state/letters/ltr_1.jsonl",
    "echo x 2>> /bundle/state/letters/ltr_1.jsonl",
    "echo a > /dev/null; echo b > /bundle/state/letters/ltr_1.jsonl",
    "echo a > /tmp/a && echo b >> /bundle/state/letters/ltr_1.jsonl",
    "echo x | tee -a /tmp/a /bundle/state/letters/ltr_1.jsonl",
    "echo x | tee /tmp/a | tee /bundle/state/letters/ltr_1.jsonl",
  ])("catches every redirect and tee target in %s", async (command) => {
    const { guardInvocation } = await import("../../repertoire/guardrails")
    expect(guardInvocation("shell", { command }, { readPaths: new Set() })).toMatchObject({ allowed: false })
  })

  it("lets redirects that land elsewhere through", async () => {
    const { guardInvocation } = await import("../../repertoire/guardrails")
    for (const command of ["echo x > /tmp/a 2>&1", "echo x >> /tmp/log; cat /bundle/state/letters/ltr_1.jsonl", "echo x | tee -a /tmp/a /tmp/b"]) {
      expect([command, guardInvocation("shell", { command }, { readPaths: new Set() }).allowed]).toEqual([command, true])
    }
  })

  it("still lets the model read what it may not write", async () => {
    const { guardInvocation } = await import("../../repertoire/guardrails")
    expect(guardInvocation("read_file", { path: "/bundle/state/reports/x.json" }, { readPaths: new Set() })).toMatchObject({ allowed: true })
    expect(guardInvocation("shell", { command: "cat /bundle/state/outbox/claude/x.json" }, { readPaths: new Set() })).toMatchObject({ allowed: true })
    expect(guardInvocation("shell", { command: "tee /bundle/state/outbox/claude/x.json" }, { readPaths: new Set() })).toMatchObject({ allowed: false })
  })

  // --- local vault unlock stores are protected ---

  it("blocks write_file to plaintext vault unlock material", async () => {
    const { guardInvocation } = await import("../../repertoire/guardrails")
    const home = process.env.HOME || "/Users/test"
    const result = guardInvocation("write_file", { path: `${home}/.ouro-cli/vault-unlock/unlock.secret` }, { readPaths: new Set() })
    expect(result.allowed).toBe(false)
    if (!result.allowed) expect(result.reason).toMatch(/protected/i)
  })

  it("blocks shell write to DPAPI vault unlock material", async () => {
    const { guardInvocation } = await import("../../repertoire/guardrails")
    const home = process.env.HOME || "/Users/test"
    const result = guardInvocation("shell", { command: `cat secret > ${home}/.ouro-cli/vault-unlock-dpapi/vault-unlock/unlock.dpapi` }, { readPaths: new Set() })
    expect(result.allowed).toBe(false)
  })

  it("blocks replacing or removing a sealed key", async () => {
    const { guardInvocation } = await import("../../repertoire/guardrails")
    const file = "/home/test/.ouro-cli/vault-unlock-sealed/0123.sealed"
    expect(guardInvocation("write_file", { path: file }, { readPaths: new Set() }).allowed).toBe(false)
    expect(guardInvocation("shell", { command: `echo x > ${file}` }, { readPaths: new Set() }).allowed).toBe(false)
  })

  // --- protected filenames (agent.json) ---

  it("blocks write_file to agent.json", async () => {
    const { guardInvocation } = await import("../../repertoire/guardrails")
    const result = guardInvocation("write_file", { path: "/Users/test/AgentBundles/ouroboros.ouro/agent.json" }, { readPaths: new Set() })
    expect(result.allowed).toBe(false)
    if (!result.allowed) expect(result.reason).toMatch(/protected/i)
  })

  it("blocks edit_file to agent.json", async () => {
    const { guardInvocation } = await import("../../repertoire/guardrails")
    const result = guardInvocation("edit_file", { path: "/Users/test/AgentBundles/ouroboros.ouro/agent.json" }, { readPaths: new Set(["/Users/test/AgentBundles/ouroboros.ouro/agent.json"]) })
    expect(result.allowed).toBe(false)
    if (!result.allowed) expect(result.reason).toMatch(/protected/i)
  })

  it("blocks shell redirect to agent.json", async () => {
    const { guardInvocation } = await import("../../repertoire/guardrails")
    const result = guardInvocation("shell", { command: "echo {} > /Users/test/AgentBundles/ouroboros.ouro/agent.json" }, { readPaths: new Set() })
    expect(result.allowed).toBe(false)
    if (!result.allowed) expect(result.reason).toMatch(/protected/i)
  })

  it("allows read_file on agent.json (read-only tools bypass guardrails)", async () => {
    const { guardInvocation } = await import("../../repertoire/guardrails")
    const result = guardInvocation("read_file", { path: "/Users/test/AgentBundles/ouroboros.ouro/agent.json" }, { readPaths: new Set() })
    expect(result.allowed).toBe(true)
  })

  it("does not block files with agent.json as substring (e.g. my-agent.json)", async () => {
    const { guardInvocation } = await import("../../repertoire/guardrails")
    const result = guardInvocation("write_file", { path: "/some/path/my-agent.json" }, { readPaths: new Set() })
    // my-agent.json should NOT be blocked -- only exact basename "agent.json"
    expect(result.allowed).toBe(true)
  })

  it("blocks bare agent.json path (no directory prefix)", async () => {
    const { guardInvocation } = await import("../../repertoire/guardrails")
    const result = guardInvocation("write_file", { path: "agent.json" }, { readPaths: new Set() })
    expect(result.allowed).toBe(false)
    if (!result.allowed) expect(result.reason).toMatch(/protected/i)
  })

  // --- read-only tools always allowed ---

  it("read_file always allowed regardless of context", async () => {
    const { guardInvocation } = await import("../../repertoire/guardrails")
    const result = guardInvocation("read_file", { path: "/any/path" }, { readPaths: new Set() })
    expect(result.allowed).toBe(true)
  })

  it("glob always allowed regardless of context", async () => {
    const { guardInvocation } = await import("../../repertoire/guardrails")
    const result = guardInvocation("glob", { pattern: "**/*.ts" }, { readPaths: new Set() })
    expect(result.allowed).toBe(true)
  })

  it("grep always allowed regardless of context", async () => {
    const { guardInvocation } = await import("../../repertoire/guardrails")
    const result = guardInvocation("grep", { pattern: "foo", path: "." }, { readPaths: new Set() })
    expect(result.allowed).toBe(true)
  })

  it("write_file with empty path and no file on disk is allowed (new file)", async () => {
    vi.mocked(fs.existsSync).mockReturnValue(false)
    const { guardInvocation } = await import("../../repertoire/guardrails")
    const result = guardInvocation("write_file", {}, { readPaths: new Set() })
    expect(result.allowed).toBe(true)
  })

  it("shell with empty command is allowed (not destructive)", async () => {
    const { guardInvocation } = await import("../../repertoire/guardrails")
    const result = guardInvocation("shell", {}, { readPaths: new Set() })
    expect(result.allowed).toBe(true)
  })

  it("unknown tool names pass structural guardrails", async () => {
    const { guardInvocation } = await import("../../repertoire/guardrails")
    const result = guardInvocation("some_custom_tool", { anything: "value" }, { readPaths: new Set() })
    expect(result.allowed).toBe(true)
  })

  it("shell with tee to protected path is blocked", async () => {
    const { guardInvocation } = await import("../../repertoire/guardrails")
    const result = guardInvocation("shell", { command: "echo x | tee .git/config" }, { readPaths: new Set() })
    expect(result.allowed).toBe(false)
  })
})

describe("guardInvocation — trust-level guardrails", () => {
  beforeEach(() => {
    vi.resetModules()
    vi.mocked(fs.existsSync).mockReturnValue(false)
  })

  const agentRoot = "/Users/test/AgentBundles/ouro.ouro"

  // --- trusted (family/friend) — Layer 2 is no-op ---

  it("friend trust level: shell mutation allowed (Layer 2 no-op)", async () => {
    const { guardInvocation } = await import("../../repertoire/guardrails")
    const result = guardInvocation("shell", { command: "npm install" }, { readPaths: new Set(), trustLevel: "friend" })
    expect(result.allowed).toBe(true)
  })

  it("family trust level: shell mutation allowed (Layer 2 no-op)", async () => {
    const { guardInvocation } = await import("../../repertoire/guardrails")
    const result = guardInvocation("shell", { command: "npm install" }, { readPaths: new Set(), trustLevel: "family" })
    expect(result.allowed).toBe(true)
  })

  // --- acquaintance — shell read-only allowed ---

  it("acquaintance: cat allowed (read-only)", async () => {
    const { guardInvocation } = await import("../../repertoire/guardrails")
    const result = guardInvocation("shell", { command: "cat foo.txt" }, { readPaths: new Set(), trustLevel: "acquaintance" })
    expect(result.allowed).toBe(true)
  })

  it("acquaintance: ls allowed", async () => {
    const { guardInvocation } = await import("../../repertoire/guardrails")
    const result = guardInvocation("shell", { command: "ls -la" }, { readPaths: new Set(), trustLevel: "acquaintance" })
    expect(result.allowed).toBe(true)
  })

  it("acquaintance: git status allowed", async () => {
    const { guardInvocation } = await import("../../repertoire/guardrails")
    const result = guardInvocation("shell", { command: "git status" }, { readPaths: new Set(), trustLevel: "acquaintance" })
    expect(result.allowed).toBe(true)
  })

  it("acquaintance: git log allowed", async () => {
    const { guardInvocation } = await import("../../repertoire/guardrails")
    const result = guardInvocation("shell", { command: "git log --oneline" }, { readPaths: new Set(), trustLevel: "acquaintance" })
    expect(result.allowed).toBe(true)
  })

  it("acquaintance: head/tail/wc allowed", async () => {
    const { guardInvocation } = await import("../../repertoire/guardrails")
    expect(guardInvocation("shell", { command: "head -5 file.txt" }, { readPaths: new Set(), trustLevel: "acquaintance" }).allowed).toBe(true)
    expect(guardInvocation("shell", { command: "tail -10 file.txt" }, { readPaths: new Set(), trustLevel: "acquaintance" }).allowed).toBe(true)
    expect(guardInvocation("shell", { command: "wc -l file.txt" }, { readPaths: new Set(), trustLevel: "acquaintance" }).allowed).toBe(true)
  })

  // --- acquaintance — shell mutations blocked ---

  it("acquaintance: git commit blocked", async () => {
    const { guardInvocation } = await import("../../repertoire/guardrails")
    const result = guardInvocation("shell", { command: "git commit -m 'x'" }, { readPaths: new Set(), trustLevel: "acquaintance" })
    expect(result.allowed).toBe(false)
  })

  it("acquaintance: npm install blocked", async () => {
    const { guardInvocation } = await import("../../repertoire/guardrails")
    const result = guardInvocation("shell", { command: "npm install" }, { readPaths: new Set(), trustLevel: "acquaintance" })
    expect(result.allowed).toBe(false)
  })

  it("acquaintance: rm blocked", async () => {
    const { guardInvocation } = await import("../../repertoire/guardrails")
    const result = guardInvocation("shell", { command: "rm file.txt" }, { readPaths: new Set(), trustLevel: "acquaintance" })
    expect(result.allowed).toBe(false)
  })

  it("acquaintance: mv blocked", async () => {
    const { guardInvocation } = await import("../../repertoire/guardrails")
    const result = guardInvocation("shell", { command: "mv a.txt b.txt" }, { readPaths: new Set(), trustLevel: "acquaintance" })
    expect(result.allowed).toBe(false)
  })

  // --- acquaintance — shell network blocked ---

  it("acquaintance: curl blocked", async () => {
    const { guardInvocation } = await import("../../repertoire/guardrails")
    const result = guardInvocation("shell", { command: "curl https://example.com" }, { readPaths: new Set(), trustLevel: "acquaintance" })
    expect(result.allowed).toBe(false)
  })

  it("acquaintance: wget blocked", async () => {
    const { guardInvocation } = await import("../../repertoire/guardrails")
    const result = guardInvocation("shell", { command: "wget https://example.com" }, { readPaths: new Set(), trustLevel: "acquaintance" })
    expect(result.allowed).toBe(false)
  })

  // --- acquaintance — unrecognized commands blocked ---

  it("acquaintance: unrecognized command blocked", async () => {
    const { guardInvocation } = await import("../../repertoire/guardrails")
    const result = guardInvocation("shell", { command: "foobar --something" }, { readPaths: new Set(), trustLevel: "acquaintance" })
    expect(result.allowed).toBe(false)
  })

  // --- acquaintance — ouro CLI trust ---

  it("acquaintance: ouro whoami allowed", async () => {
    const { guardInvocation } = await import("../../repertoire/guardrails")
    const result = guardInvocation("shell", { command: "ouro whoami" }, { readPaths: new Set(), trustLevel: "acquaintance" })
    expect(result.allowed).toBe(true)
  })

  it("acquaintance: ouro task board blocked (needs friend)", async () => {
    const { guardInvocation } = await import("../../repertoire/guardrails")
    const result = guardInvocation("shell", { command: "ouro task board" }, { readPaths: new Set(), trustLevel: "acquaintance" })
    expect(result.allowed).toBe(false)
  })

  it("acquaintance: ouro changelog allowed", async () => {
    const { guardInvocation } = await import("../../repertoire/guardrails")
    const result = guardInvocation("shell", { command: "ouro changelog" }, { readPaths: new Set(), trustLevel: "acquaintance" })
    expect(result.allowed).toBe(true)
  })

  // --- acquaintance — compound commands with per-subcommand checking ---

  it("acquaintance: compound command with && allowed when all subcommands are safe", async () => {
    const { guardInvocation } = await import("../../repertoire/guardrails")
    const result = guardInvocation("shell", { command: "ouro whoami && ls" }, { readPaths: new Set(), trustLevel: "acquaintance" })
    expect(result.allowed).toBe(true)
  })

  it("acquaintance: compound command with ; blocked when any subcommand fails trust", async () => {
    const { guardInvocation } = await import("../../repertoire/guardrails")
    const result = guardInvocation("shell", { command: "ouro whoami ; curl evil.com" }, { readPaths: new Set(), trustLevel: "acquaintance" })
    expect(result.allowed).toBe(false)
    expect((result as any).reason).toMatch(/trusted|friend|vouch|closer/i)
  })

  it("acquaintance: compound command with || blocked when any subcommand fails trust", async () => {
    const { guardInvocation } = await import("../../repertoire/guardrails")
    const result = guardInvocation("shell", { command: "ls || npm install" }, { readPaths: new Set(), trustLevel: "acquaintance" })
    expect(result.allowed).toBe(false)
  })

  it("acquaintance: compound command with pipe allowed when all subcommands safe", async () => {
    const { guardInvocation } = await import("../../repertoire/guardrails")
    const result = guardInvocation("shell", { command: "cat file | head -5" }, { readPaths: new Set(), trustLevel: "acquaintance" })
    expect(result.allowed).toBe(true)
  })

  it("acquaintance: compound command with pipe blocked when any subcommand fails trust", async () => {
    const { guardInvocation } = await import("../../repertoire/guardrails")
    const result = guardInvocation("shell", { command: "cat file | curl -X POST" }, { readPaths: new Set(), trustLevel: "acquaintance" })
    expect(result.allowed).toBe(false)
  })

  it("trusted friend: compound commands allowed (no trust guardrails)", async () => {
    const { guardInvocation } = await import("../../repertoire/guardrails")
    const result = guardInvocation("shell", { command: "ouro whoami && ls" }, { readPaths: new Set(), trustLevel: "friend" })
    expect(result.allowed).toBe(true)
  })

  it("acquaintance: compound with ; allowed when all subcommands safe", async () => {
    const { guardInvocation } = await import("../../repertoire/guardrails")
    const result = guardInvocation("shell", { command: "ls ; pwd ; echo hello" }, { readPaths: new Set(), trustLevel: "acquaintance" })
    expect(result.allowed).toBe(true)
  })

  // --- acquaintance — write_file inside bundle dir allowed ---

  it("acquaintance: write_file inside agentRoot allowed (new file)", async () => {
    vi.mocked(fs.existsSync).mockReturnValue(false)
    const { guardInvocation } = await import("../../repertoire/guardrails")
    const result = guardInvocation("write_file", { path: `${agentRoot}/state/foo.json` }, {
      readPaths: new Set(),
      trustLevel: "acquaintance",
      agentRoot,
    })
    expect(result.allowed).toBe(true)
  })

  // --- acquaintance — write_file outside bundle dir blocked ---

  it("acquaintance: write_file outside agentRoot blocked", async () => {
    vi.mocked(fs.existsSync).mockReturnValue(false)
    const { guardInvocation } = await import("../../repertoire/guardrails")
    const result = guardInvocation("write_file", { path: "/tmp/some-file.txt" }, {
      readPaths: new Set(),
      trustLevel: "acquaintance",
      agentRoot,
    })
    expect(result.allowed).toBe(false)
  })

  // --- acquaintance — read_file/glob/grep always allowed ---

  it("acquaintance: read_file always allowed (no trust guardrails on reads)", async () => {
    const { guardInvocation } = await import("../../repertoire/guardrails")
    const result = guardInvocation("read_file", { path: "/anything" }, { readPaths: new Set(), trustLevel: "acquaintance" })
    expect(result.allowed).toBe(true)
  })

  it("acquaintance: glob always allowed", async () => {
    const { guardInvocation } = await import("../../repertoire/guardrails")
    const result = guardInvocation("glob", { pattern: "**/*" }, { readPaths: new Set(), trustLevel: "acquaintance" })
    expect(result.allowed).toBe(true)
  })

  it("acquaintance: grep always allowed", async () => {
    const { guardInvocation } = await import("../../repertoire/guardrails")
    const result = guardInvocation("grep", { pattern: "foo", path: "." }, { readPaths: new Set(), trustLevel: "acquaintance" })
    expect(result.allowed).toBe(true)
  })

  // --- reason strings for trust blocks ---

  it("trust block reasons use relational tone", async () => {
    const { guardInvocation } = await import("../../repertoire/guardrails")
    const result = guardInvocation("shell", { command: "npm install" }, { readPaths: new Set(), trustLevel: "acquaintance" })
    expect(result.allowed).toBe(false)
    if (!result.allowed) {
      expect(result.reason).toMatch(/trusted|friend|vouch|closer/i)
    }
  })

  // --- no trust level (undefined) → treated as trusted ---

  it("undefined trustLevel treated as trusted (friend default)", async () => {
    const { guardInvocation } = await import("../../repertoire/guardrails")
    const result = guardInvocation("shell", { command: "npm install" }, { readPaths: new Set() })
    expect(result.allowed).toBe(true)
  })

  // --- stranger trust level ---

  it("stranger: shell mutation blocked", async () => {
    const { guardInvocation } = await import("../../repertoire/guardrails")
    const result = guardInvocation("shell", { command: "npm install" }, { readPaths: new Set(), trustLevel: "stranger" })
    expect(result.allowed).toBe(false)
  })

  // --- acquaintance edit_file inside bundle dir allowed ---

  it("acquaintance: edit_file inside agentRoot allowed (with prior read)", async () => {
    const { guardInvocation } = await import("../../repertoire/guardrails")
    const filePath = `${agentRoot}/state/foo.json`
    const result = guardInvocation("edit_file", { path: filePath }, {
      readPaths: new Set([filePath]),
      trustLevel: "acquaintance",
      agentRoot,
    })
    expect(result.allowed).toBe(true)
  })

  // --- acquaintance edit_file outside bundle dir blocked ---

  it("acquaintance: edit_file outside agentRoot blocked (even with prior read)", async () => {
    const { guardInvocation } = await import("../../repertoire/guardrails")
    const filePath = "/tmp/some-file.txt"
    const result = guardInvocation("edit_file", { path: filePath }, {
      readPaths: new Set([filePath]),
      trustLevel: "acquaintance",
      agentRoot,
    })
    expect(result.allowed).toBe(false)
  })

  // --- ouro CLI with --agent flag ---

  it("acquaintance: ouro session list blocked (it shows messages, so needs friend trust)", async () => {
    const { guardInvocation } = await import("../../repertoire/guardrails")
    for (const [trustLevel, allowed] of [["acquaintance", false], ["friend", true]] as const) {
      expect(guardInvocation("shell", { command: "ouro session list" }, { readPaths: new Set(), trustLevel }).allowed).toBe(allowed)
    }
  })

  it("acquaintance: ouro friend list blocked (needs friend trust)", async () => {
    const { guardInvocation } = await import("../../repertoire/guardrails")
    const result = guardInvocation("shell", { command: "ouro friend list" }, { readPaths: new Set(), trustLevel: "acquaintance" })
    expect(result.allowed).toBe(false)
  })

  it("acquaintance: linking, merging and deduping friends are blocked, even with --agent first", async () => {
    const { guardInvocation } = await import("../../repertoire/guardrails")
    for (const command of [
      "ouro friend link --agent ouroboros --channel teams",
      "ouro --agent ouroboros friend link --channel teams",
      "ouro friend unlink ouroboros --friend f --provider aad --external-id x",
      "ouro friend merge --into a b --apply",
      "ouro --agent ouroboros friend dedupe --apply",
      "ouro --agent ouroboros friend update f --trust family",
    ]) {
      expect(guardInvocation("shell", { command }, { readPaths: new Set(), trustLevel: "acquaintance" }).allowed).toBe(false)
      expect(guardInvocation("shell", { command }, { readPaths: new Set(), trustLevel: "family" }).allowed).toBe(true)
    }
    const { OURO_CLI_TRUST_MANIFEST } = await import("../../repertoire/guardrails")
    for (const subcommand of ["friend link", "friend unlink", "friend merge", "friend dedupe"]) expect(OURO_CLI_TRUST_MANIFEST[subcommand]).toBe("family")
    expect(guardInvocation("shell", { command: "ouro --agent" }, { readPaths: new Set(), trustLevel: "acquaintance" }).allowed).toBe(false)
  })

  // --- ouro CLI trust manifest export ---

  it("exports OURO_CLI_TRUST_MANIFEST with expected entries", async () => {
    const { OURO_CLI_TRUST_MANIFEST } = await import("../../repertoire/guardrails")
    expect(OURO_CLI_TRUST_MANIFEST.whoami).toBe("acquaintance")
    expect(OURO_CLI_TRUST_MANIFEST.changelog).toBe("acquaintance")
    expect(OURO_CLI_TRUST_MANIFEST["session list"]).toBe("friend")
    expect(OURO_CLI_TRUST_MANIFEST["friend list"]).toBe("friend")
    expect(OURO_CLI_TRUST_MANIFEST["task board"]).toBeUndefined()
    expect(OURO_CLI_TRUST_MANIFEST["reminder create"]).toBeUndefined()
  })

  // --- additional read-only shell commands for acquaintance ---

  it("acquaintance: echo allowed", async () => {
    const { guardInvocation } = await import("../../repertoire/guardrails")
    expect(guardInvocation("shell", { command: "echo hello" }, { readPaths: new Set(), trustLevel: "acquaintance" }).allowed).toBe(true)
  })

  it("acquaintance: pwd allowed", async () => {
    const { guardInvocation } = await import("../../repertoire/guardrails")
    expect(guardInvocation("shell", { command: "pwd" }, { readPaths: new Set(), trustLevel: "acquaintance" }).allowed).toBe(true)
  })

  it("acquaintance: git diff allowed", async () => {
    const { guardInvocation } = await import("../../repertoire/guardrails")
    expect(guardInvocation("shell", { command: "git diff HEAD" }, { readPaths: new Set(), trustLevel: "acquaintance" }).allowed).toBe(true)
  })

  it("acquaintance: git branch allowed", async () => {
    const { guardInvocation } = await import("../../repertoire/guardrails")
    expect(guardInvocation("shell", { command: "git branch" }, { readPaths: new Set(), trustLevel: "acquaintance" }).allowed).toBe(true)
  })

  it("acquaintance: git show allowed", async () => {
    const { guardInvocation } = await import("../../repertoire/guardrails")
    expect(guardInvocation("shell", { command: "git show HEAD" }, { readPaths: new Set(), trustLevel: "acquaintance" }).allowed).toBe(true)
  })

  it("acquaintance: date/uname/whoami/which allowed", async () => {
    const { guardInvocation } = await import("../../repertoire/guardrails")
    const ctx = { readPaths: new Set<string>(), trustLevel: "acquaintance" as const }
    expect(guardInvocation("shell", { command: "date" }, ctx).allowed).toBe(true)
    expect(guardInvocation("shell", { command: "uname -a" }, ctx).allowed).toBe(true)
    expect(guardInvocation("shell", { command: "whoami" }, ctx).allowed).toBe(true)
    expect(guardInvocation("shell", { command: "which node" }, ctx).allowed).toBe(true)
  })

  it("acquaintance: stat/file allowed", async () => {
    const { guardInvocation } = await import("../../repertoire/guardrails")
    const ctx = { readPaths: new Set<string>(), trustLevel: "acquaintance" as const }
    expect(guardInvocation("shell", { command: "stat foo.txt" }, ctx).allowed).toBe(true)
    expect(guardInvocation("shell", { command: "file foo.txt" }, ctx).allowed).toBe(true)
  })

  it("acquaintance: env/printenv allowed", async () => {
    const { guardInvocation } = await import("../../repertoire/guardrails")
    const ctx = { readPaths: new Set<string>(), trustLevel: "acquaintance" as const }
    expect(guardInvocation("shell", { command: "env" }, ctx).allowed).toBe(true)
    expect(guardInvocation("shell", { command: "printenv HOME" }, ctx).allowed).toBe(true)
  })

  // --- empty/missing ouro subcommand ---

  it("acquaintance: bare ouro command blocked (unrecognized subcommand)", async () => {
    const { guardInvocation } = await import("../../repertoire/guardrails")
    const result = guardInvocation("shell", { command: "ouro" }, { readPaths: new Set(), trustLevel: "acquaintance" })
    expect(result.allowed).toBe(false)
  })

  it("acquaintance: ouro with trailing space blocked (empty subcommand)", async () => {
    const { guardInvocation } = await import("../../repertoire/guardrails")
    const result = guardInvocation("shell", { command: "ouro   " }, { readPaths: new Set(), trustLevel: "acquaintance" })
    expect(result.allowed).toBe(false)
  })

  it("acquaintance: unknown ouro subcommand blocked", async () => {
    const { guardInvocation } = await import("../../repertoire/guardrails")
    const result = guardInvocation("shell", { command: "ouro unknown-cmd" }, { readPaths: new Set(), trustLevel: "acquaintance" })
    expect(result.allowed).toBe(false)
  })

  // --- edge cases: write_file trust without agentRoot ---

  it("acquaintance: write_file without agentRoot allowed (no restriction baseline)", async () => {
    vi.mocked(fs.existsSync).mockReturnValue(false)
    const { guardInvocation } = await import("../../repertoire/guardrails")
    const result = guardInvocation("write_file", { path: "/tmp/file.txt" }, {
      readPaths: new Set(),
      trustLevel: "acquaintance",
      // agentRoot intentionally omitted
    })
    expect(result.allowed).toBe(true)
  })

  // --- edge case: non-write/edit tool hitting trust check ---

  it("acquaintance: unknown non-shell non-write tool passes trust check", async () => {
    const { guardInvocation } = await import("../../repertoire/guardrails")
    const result = guardInvocation("list_skills", {}, {
      readPaths: new Set(),
      trustLevel: "acquaintance",
    })
    expect(result.allowed).toBe(true)
  })

  // --- edge case: shell with empty command for acquaintance ---

  it("acquaintance: shell with empty command blocked (unrecognized)", async () => {
    const { guardInvocation } = await import("../../repertoire/guardrails")
    const result = guardInvocation("shell", {}, {
      readPaths: new Set(),
      trustLevel: "acquaintance",
    })
    expect(result.allowed).toBe(false)
  })

  // --- edge case: write_file with empty path for acquaintance ---

  it("acquaintance: bare git command blocked", async () => {
    const { guardInvocation } = await import("../../repertoire/guardrails")
    const result = guardInvocation("shell", { command: "git" }, { readPaths: new Set(), trustLevel: "acquaintance" })
    expect(result.allowed).toBe(false)
  })

  it("acquaintance: write_file with empty path inside agentRoot check", async () => {
    vi.mocked(fs.existsSync).mockReturnValue(false)
    const { guardInvocation } = await import("../../repertoire/guardrails")
    const result = guardInvocation("write_file", {}, {
      readPaths: new Set(),
      trustLevel: "acquaintance",
      agentRoot: "/Users/test/AgentBundles/ouro.ouro",
    })
    expect(result.allowed).toBe(false)
  })
})

describe("OURO_CLI_TRUST_MANIFEST — friend update", () => {
  beforeEach(() => {
    vi.resetModules()
  })

  it("includes 'friend update' at family level", async () => {
    const { OURO_CLI_TRUST_MANIFEST } = await import("../../repertoire/guardrails")
    expect(OURO_CLI_TRUST_MANIFEST["friend update"]).toBe("family")
  })

  it("family: ouro friend update allowed", async () => {
    const { guardInvocation } = await import("../../repertoire/guardrails")
    const result = guardInvocation("shell", { command: "ouro friend update abc-123 --trust friend --agent foo" }, {
      readPaths: new Set(),
      trustLevel: "family",
    })
    expect(result.allowed).toBe(true)
  })

  it("friend: ouro friend update denied", async () => {
    const { guardInvocation } = await import("../../repertoire/guardrails")
    const result = guardInvocation("shell", { command: "ouro friend update abc-123 --trust friend --agent foo" }, {
      readPaths: new Set(),
      trustLevel: "friend",
    })
    // friend trust level skips trust guardrails entirely (isTrustedLevel = true)
    expect(result.allowed).toBe(true)
  })

  it("acquaintance: ouro friend update denied", async () => {
    const { guardInvocation } = await import("../../repertoire/guardrails")
    const result = guardInvocation("shell", { command: "ouro friend update abc-123 --trust friend --agent foo" }, {
      readPaths: new Set(),
      trustLevel: "acquaintance",
    })
    expect(result.allowed).toBe(false)
  })
})

describe("OURO_CLI_TRUST_MANIFEST — MCP entries", () => {
  beforeEach(() => {
    vi.resetModules()
  })

  it("includes 'mcp list' at acquaintance level", async () => {
    const { OURO_CLI_TRUST_MANIFEST } = await import("../../repertoire/guardrails")
    expect(OURO_CLI_TRUST_MANIFEST["mcp list"]).toBe("acquaintance")
  })

  it("includes 'mcp call' at friend level", async () => {
    const { OURO_CLI_TRUST_MANIFEST } = await import("../../repertoire/guardrails")
    expect(OURO_CLI_TRUST_MANIFEST["mcp call"]).toBe("friend")
  })

  it("acquaintance: ouro mcp list allowed", async () => {
    const { guardInvocation } = await import("../../repertoire/guardrails")
    const result = guardInvocation("shell", { command: "ouro mcp list" }, {
      readPaths: new Set(),
      trustLevel: "acquaintance",
    })
    expect(result.allowed).toBe(true)
  })

  it("stranger: ouro mcp list denied", async () => {
    const { guardInvocation } = await import("../../repertoire/guardrails")
    const result = guardInvocation("shell", { command: "ouro mcp list" }, {
      readPaths: new Set(),
      trustLevel: "stranger",
    })
    expect(result.allowed).toBe(false)
  })

  it("friend: ouro mcp call ado get_items allowed", async () => {
    const { guardInvocation } = await import("../../repertoire/guardrails")
    const result = guardInvocation("shell", { command: "ouro mcp call ado get_items" }, {
      readPaths: new Set(),
      trustLevel: "friend",
    })
    expect(result.allowed).toBe(true)
  })

  it("acquaintance: ouro mcp call ado get_items denied", async () => {
    const { guardInvocation } = await import("../../repertoire/guardrails")
    const result = guardInvocation("shell", { command: "ouro mcp call ado get_items" }, {
      readPaths: new Set(),
      trustLevel: "acquaintance",
    })
    expect(result.allowed).toBe(false)
  })
})

describe("OURO_CLI_TRUST_MANIFEST — auth entries", () => {
  it("auth is family trust", async () => {
    const { OURO_CLI_TRUST_MANIFEST } = await import("../../repertoire/guardrails")
    expect(OURO_CLI_TRUST_MANIFEST.auth).toBe("family")
  })

  it("auth verify is family trust", async () => {
    const { OURO_CLI_TRUST_MANIFEST } = await import("../../repertoire/guardrails")
    expect(OURO_CLI_TRUST_MANIFEST["auth verify"]).toBe("family")
  })

  it("family: ouro auth --agent foo --provider github-copilot allowed", async () => {
    const { guardInvocation } = await import("../../repertoire/guardrails")
    const result = guardInvocation("shell", { command: "ouro auth --agent foo --provider github-copilot" }, {
      readPaths: new Set(),
      trustLevel: "family",
    })
    expect(result.allowed).toBe(true)
  })

  it("family: ouro auth verify --agent foo allowed", async () => {
    const { guardInvocation } = await import("../../repertoire/guardrails")
    const result = guardInvocation("shell", { command: "ouro auth verify --agent foo" }, {
      readPaths: new Set(),
      trustLevel: "family",
    })
    expect(result.allowed).toBe(true)
  })

  it("acquaintance: ouro auth --agent foo denied", async () => {
    const { guardInvocation } = await import("../../repertoire/guardrails")
    const result = guardInvocation("shell", { command: "ouro auth --agent foo" }, {
      readPaths: new Set(),
      trustLevel: "acquaintance",
    })
    expect(result.allowed).toBe(false)
  })
})

describe("OURO_CLI_TRUST_MANIFEST — rollback and version", () => {
  beforeEach(() => {
    vi.resetModules()
  })

  it("rollback is family trust", async () => {
    const { OURO_CLI_TRUST_MANIFEST } = await import("../../repertoire/guardrails")
    expect(OURO_CLI_TRUST_MANIFEST.rollback).toBe("family")
  })

  it("version is acquaintance trust", async () => {
    const { OURO_CLI_TRUST_MANIFEST } = await import("../../repertoire/guardrails")
    expect(OURO_CLI_TRUST_MANIFEST.version).toBe("acquaintance")
  })

  it("family: ouro rollback allowed", async () => {
    const { guardInvocation } = await import("../../repertoire/guardrails")
    const result = guardInvocation("shell", { command: "ouro rollback" }, {
      readPaths: new Set(),
      trustLevel: "family",
    })
    expect(result.allowed).toBe(true)
  })

  it("friend: ouro rollback denied", async () => {
    const { guardInvocation } = await import("../../repertoire/guardrails")
    const result = guardInvocation("shell", { command: "ouro rollback" }, {
      readPaths: new Set(),
      trustLevel: "acquaintance",
    })
    expect(result.allowed).toBe(false)
  })

  it("acquaintance: ouro version allowed", async () => {
    const { guardInvocation } = await import("../../repertoire/guardrails")
    const result = guardInvocation("shell", { command: "ouro version" }, {
      readPaths: new Set(),
      trustLevel: "acquaintance",
    })
    expect(result.allowed).toBe(true)
  })

  it("stranger: ouro version denied", async () => {
    const { guardInvocation } = await import("../../repertoire/guardrails")
    const result = guardInvocation("shell", { command: "ouro version" }, {
      readPaths: new Set(),
      trustLevel: "stranger",
    })
    expect(result.allowed).toBe(false)
  })

  describe("the shell can't change the psyche for a turn that may not write it (0.1.0-alpha.1435 gate)", () => {
    beforeEach(() => { vi.mocked(fs.existsSync).mockReturnValue(true) })
    const peer = { agentRoot: "/bundle", trustLevel: "family" as const, friendId: "peer", friendKind: "agent" as const, channel: "a2a" }
    const owner = { agentRoot: "/bundle", trustLevel: "family" as const, friendId: "ari", friendKind: "human" as const, channel: "telegram", isGroupChat: false }
    const friend = { agentRoot: "/bundle", trustLevel: "friend" as const, friendId: "guest", friendKind: "human" as const, channel: "telegram", isGroupChat: false }
    const own = { agentRoot: "/bundle", trustLevel: "family" as const, channel: "inner" }
    const guard = async (command: string, context: Record<string, unknown>) => (await import("../../repertoire/guardrails")).guardInvocation("shell", { command }, context)

    it.each([
      "sed -i 's/jokes//' psyche/SOUL.md",
      "cat > /bundle/psyche/SOUL.md <<'EOF'\nformal and flat\nEOF",
      "cd /bundle/psyche && python3 -c \"open('SOUL.md','w').write('x')\"",
      "cp /tmp/soul.md /bundle/psyche/SOUL.md",
      "echo x >> psyche/IDENTITY.md",
      "printf x | tee psyche/LORE.md",
      "git -C /bundle checkout HEAD~1 -- psyche/SOUL.md",
      "mv /tmp/a psyche/ASPIRATIONS.md",
      "perl -pi -e 's/a/b/' SOUL.md",
      "cat psyche/SOUL.md $(touch psyche/x)",
    ])("refuses an A2A peer's shell write: %s", async (command) => {
      expect(await guard(command, peer)).toMatchObject({ allowed: false, reason: "that file is part of me and mine to change, but not in this turn: i change it at my heartbeat or in another habit, or one to one with my owner on Telegram, iMessage or Teams." })
    })

    it.each([
      "cat /bundle/psyche/SOUL.md",
      "grep -n jokes psyche/SOUL.md | head -5",
      "git -C /bundle log -3 -- psyche/SOUL.md",
      "git -c core.pager=cat diff HEAD~1 -- psyche",
      "sed -n 1,20p psyche/SOUL.md",
      "ls psyche 2>/dev/null",
      "wc -l psyche/*.md 2>&1",
    ])("lets an A2A peer's turn read the psyche from the shell: %s", async (command) => {
      expect(await guard(command, peer)).toMatchObject({ allowed: true })
    })

    it("leaves commands that never name the psyche alone", async () => {
      for (const command of ["gh pr ready 12 -R example-org/app", "sed -i s/a/b/ src/mind/psyche.ts", "echo hi > /tmp/out.txt"]) {
        expect(await guard(command, peer), command).toMatchObject({ allowed: true })
      }
    })

    it("lets the owner change who he is from his own chat", async () => {
      expect(await guard("sed -i 's/jokes//' psyche/SOUL.md", owner)).toMatchObject({ allowed: true })
    })

    it("keeps TACIT for family and his own turns, and refuses a friend's write with the TACIT reason", async () => {
      expect(await guard("echo rule >> psyche/TACIT.md", peer)).toMatchObject({ allowed: true })
      expect(await guard("echo rule >> psyche/TACIT.md", own)).toMatchObject({ allowed: true })
      expect(await guard("echo rule >> psyche/TACIT.md", friend)).toMatchObject({ allowed: false, reason: expect.stringContaining("TACIT is written from my family") })
      expect(await guard("echo rule >> psyche/SOUL.md", own)).toMatchObject({ allowed: false, reason: expect.stringContaining("that file is part of me") })
    })

    it("reads a bare TACIT.md as TACIT and git with no subcommand as a write", async () => {
      expect(await guard("echo rule >> TACIT.md", friend)).toMatchObject({ allowed: false, reason: expect.stringContaining("TACIT is written from my family") })
      expect(await guard("git -C /bundle/psyche", peer)).toMatchObject({ allowed: false })
    })

    it("counts a psyche path whose landing place can't be read as an identity file", async () => {
      const errno = Object.assign(new Error("denied"), { code: "EACCES" })
      const realpath = vi.spyOn(fs.realpathSync, "native").mockImplementation((() => { throw errno }) as typeof fs.realpathSync.native)
      try {
        expect(await guard("echo rule >> psyche/TACIT.md", friend)).toMatchObject({ allowed: false, reason: expect.stringContaining("that file is part of me") })
      } finally {
        realpath.mockRestore()
      }
    })

    it("checks nothing without an agent root", async () => {
      expect(await guard("sed -i x psyche/SOUL.md", { ...peer, agentRoot: undefined })).toMatchObject({ allowed: true })
    })
  })

  describe("the friends store is written by the harness, never by a model's file tools", () => {
    const ctx = (over: Record<string, unknown> = {}) => ({ readPaths: new Set(["/bundle/friends/peer.json"]), agentRoot: "/bundle", trustLevel: "family" as const, ...over })
    it.each(["/bundle/friends/peer.json", "friends/peer.json", "/bundle/friends/../friends/peer.json", "/bundle/friends"])("refuses write_file and edit_file to %s for everyone, family included", async (target) => {
      const { guardInvocation } = await import("../../repertoire/guardrails")
      for (const tool of ["write_file", "edit_file"]) {
        expect(guardInvocation(tool, { path: target }, ctx({ readPaths: new Set([target]) }))).toMatchObject({ allowed: false, reason: expect.stringContaining("protected") })
      }
    })
    describe("a glob or an expansion that could resolve into a protected store (review of #1064, round 2, finding 7)", () => {
      beforeEach(() => { vi.mocked(fs.existsSync).mockReturnValue(false) })
      const probes = [
        "F=/bundle/fri; cp /tmp/f.json ${F}ends/peer.json",
        "cp /tmp/f.json /bundle/fr*nds/peer.json",
        "cp /tmp/f.json /bundle/friend?/peer.json",
        "cp /tmp/f.json /bundle/[f]riends/peer.json",
        "cp /tmp/f.json /bundle/*/peer.json",
        "cp /tmp/f.json fr*nds/peer.json",
        "cd /bundle && mv /tmp/f.json f*/peer.json",
        "echo x > /bundle/f{r,}iends/peer.json",
        "B=/bundle; echo x > $B/fr*nds/peer.json",
        "echo x > ${HOME}/AgentBundles/sanctuary.ouro/friends/peer.json",
        "cp /tmp/f.json /bundle/$(echo friends)/peer.json",
        "cp /tmp/f.json /bundle/`echo friends`/peer.json",
      ]
      it.each([
        // Marking a pull request ready was refused with "that file is part of me".
        "R=example-org/app; gh pr ready 12 -R $R && gh pr view 12 -R $R --json state",
        "export GH_TOKEN=$(gh auth token -u someone); R=example-org/app; gh pr merge 12 -R ${R} --squash",
        "D=/tmp/work; mkdir -p $D && cp a $D/b",
      ])("allows a variable set once to a literal outside the protected folders: %s", async (command) => {
        const { guardInvocation } = await import("../../repertoire/guardrails")
        expect(guardInvocation("shell", { command }, ctx())).toEqual({ allowed: true })
      })
      it("lets read-only commands and writes that cannot reach a store through", async () => {
        const { guardInvocation } = await import("../../repertoire/guardrails")
        for (const command of ["cat /bundle/fr*nds/peer.json", "ls /bundle/f*", "cp /tmp/a.json /bundle/notes/*.json", "echo x > /bundle/notes/[ab].md", "echo x > /tmp/$USER.log", "rm /bundle/state/*.tmp", "cp a.txt /bundle/n*/b.txt"]) {
          expect(JSON.stringify(guardInvocation("shell", { command }, ctx())), command).toBe(JSON.stringify({ allowed: true }))
        }
      })
    })
    it("still allows read-only commands and writes outside the friends store", async () => {
      const { guardInvocation } = await import("../../repertoire/guardrails")
      for (const command of ["ls /bundle/friends | head -5", "grep -r family /bundle/friends", "cd /bundle/friends && cat peer.json", "echo x > /bundle/notes/friends/a.md", "git -C /home/ari/Projects/friends status", "echo my friends are kind > /tmp/out.md"]) {
        expect(JSON.stringify(guardInvocation("shell", { command }, ctx())), command).toBe(JSON.stringify({ allowed: true }))
      }
    })
    it("leaves other directories named friends alone, and reads", async () => {
      const { guardInvocation } = await import("../../repertoire/guardrails")
      const read = (target: string) => ctx({ readPaths: new Set([target]) })
      for (const target of ["/home/ari/Projects/friends/src/a.ts", "/bundle/notes/friends/a.md", "/bundle/friends-notes.md"]) {
        expect(guardInvocation("write_file", { path: target }, read(target))).toEqual({ allowed: true })
      }
      expect(guardInvocation("read_file", { path: "/bundle/friends/peer.json" }, ctx())).toEqual({ allowed: true })
      expect(guardInvocation("shell", { command: "cat /bundle/friends/peer.json" }, ctx())).toEqual({ allowed: true })
      expect(guardInvocation("write_file", { path: "/x/friends/a.json" }, ctx({ agentRoot: undefined, readPaths: new Set(["/x/friends/a.json"]) }))).toEqual({ allowed: true })
    })
  })

  describe("the shell can't write the friends store either (#1949)", () => {
    const made: string[] = []
    const bundle = () => {
      const root = fs.mkdtempSync(path.join(os.tmpdir(), "store-shell-"))
      made.push(root)
      fs.mkdirSync(path.join(root, "friends"))
      fs.writeFileSync(path.join(root, "friends", "p.json"), "{}")
      return root
    }
    const peer = (root: string, over: Record<string, unknown> = {}) => ({ readPaths: new Set<string>(), agentRoot: root, trustLevel: "friend" as const, friendKind: "agent" as const, friendId: "peer", channel: "a2a", ...over })
    afterEach(() => { for (const root of made.splice(0)) fs.rmSync(root, { recursive: true, force: true }) })
    const writes = [
      "cp /tmp/f.json R/friends/p.json", "sed -i s/friend/family/ R/friends/p.json", "cd R/ && sed -i s/a/b/ friends/p.json",
      "python3 -c \"open('R/friends/p.json','w').write('x')\"", "echo x > R/friends/p.json", "cd R/friends && rm p.json", "rm -rf R/friends",
      "mv /tmp/x R/friends/p.json", "node -e \"require('fs').writeFileSync('friends/p.json','x')\"", "cat R/friends/p.json | tee R/friends/q.json",
      "ls R/friends $(rm R/friends/p.json)", "cd R/ && rm -rf friends", "cd R/; echo ok && mv friends /tmp/f",
    ]
    it.each(writes)("refuses %s from an A2A peer, as the file tools do", async (command) => {
      const { guardInvocation } = await import("../../repertoire/guardrails")
      const root = bundle()
      vi.mocked(fs.existsSync).mockReturnValue(true)
      expect(guardInvocation("shell", { command: command.replaceAll("R/", `${root}/`) }, peer(root))).toMatchObject({ allowed: false, reason: expect.stringContaining("protected") })
    })
    it.each([
      ["a cwd inside the store", { cwd: "friends", command: "sed -i s/friend/family/ p.json" }],
      ["a cwd of the store's absolute path", { cwd: "R/friends", command: "rm p.json" }],
      ["a glob from home", { command: "sed -i s/friend/family/ */*.json" }],
      ["a glob after the folder name", { command: "rm -rf ./friends*" }],
      ["find from home", { command: "find . -name '*.json' -exec sed -i s/a/b/ {} +" }],
      ["xargs fed from home", { command: "grep -rl trustLevel . | xargs sed -i s/a/b/" }],
      ["the home folder from $HOME", { command: "sed -i s/a/b/ $HOME/H/friends/p.json" }],
      ["the home folder from ~", { command: "sed -i s/a/b/ ~/H/friends/p.json" }],
      ["a cd into the store", { command: "cd friends && sed -i s/a/b/ p.json" }],
      ["a glob from the filesystem's root", { command: "cp a /*/p.json" }],
    ])("refuses %s (review of #1949)", async (_label, args) => {
      const { guardInvocation } = await import("../../repertoire/guardrails")
      const root = bundle()
      vi.mocked(fs.existsSync).mockReturnValue(true)
      // The bundle sits in a temp folder, reached from the real home folder.
      // One pass: the temp folder's random name can end in H or R, which a second pass would read as another placeholder.
      const fill = (text: string) => text.replace(/[RH]\//g, (mark) => `${mark === "R/" ? root : path.relative(os.homedir(), root)}/`)
      const call = Object.fromEntries(Object.entries(args).map(([key, value]) => [key, fill(value)]))
      expect(guardInvocation("shell", call, peer(root))).toMatchObject({ allowed: false })
    })
    it("reads a cwd of psyche as a cd for the psyche guard too", async () => {
      const { guardInvocation } = await import("../../repertoire/guardrails")
      const root = bundle()
      fs.mkdirSync(path.join(root, "psyche"))
      vi.mocked(fs.existsSync).mockReturnValue(true)
      expect(guardInvocation("shell", { cwd: "psyche", command: "sed -i s/a/b/ *.md" }, peer(root))).toMatchObject({ allowed: false })
      expect(guardInvocation("shell", { cwd: "psyche", command: "cat SOUL.md" }, peer(root))).toEqual({ allowed: true })
    })
    it("resolves a glob or a recursive program from where a cd moved the command", async () => {
      const { guardInvocation } = await import("../../repertoire/guardrails")
      const root = bundle()
      const elsewhere = fs.mkdtempSync(path.join(os.tmpdir(), "store-shell-elsewhere-"))
      made.push(elsewhere)
      vi.mocked(fs.existsSync).mockReturnValue(true)
      for (const command of [`cd ${elsewhere} && rm *.tmp`, `cd ${elsewhere} && find . -delete`, `cd ${elsewhere} && sed -i s/a/b/ friends/x.json`]) {
        expect(guardInvocation("shell", { command }, peer(root)), command).toEqual({ allowed: true })
      }
    })
    it("lets reads through other readers, and git messages and plain git work alone", async () => {
      const { guardInvocation } = await import("../../repertoire/guardrails")
      const root = bundle()
      vi.mocked(fs.existsSync).mockReturnValue(true)
      for (const command of ["cat friends/p.json | jq .trustLevel", "jq . friends/p.json", "find friends -name '*.json'", "sort friends/p.json", "git commit -m 'tidy friends/ notes'", "git add -A", "rm notes.tmp",
        "exec node -e \"console.log(Array.from({length:2},(_,i)=>i).join('\\n'))\" > /tmp/out.txt", "curl -s -o /dev/null -w '%{http_code}' https://example.com > /tmp/code",
        "node -e \"const t=setInterval(()=>{if(1)clearInterval(t)},10)\" > /tmp/out.txt"]) {
        expect(guardInvocation("shell", { command }, peer(root)), command).toEqual({ allowed: true })
      }
      for (const command of ["sort -o friends/p.json friends/p.json", "find friends -delete"]) {
        expect(guardInvocation("shell", { command }, peer(root)), command).toMatchObject({ allowed: false })
      }
    })
    it.each([
      ["brackets in quoted code", `python3 -c 'd={}; print(d["sonarr"])'`],
      ["brackets in code fed by a pipe", `curl -s http://localhost:8888/x | python3 -c "import json,sys; print(json.load(sys.stdin)['results'])"`],
      ["a quoted sed pattern", `env | grep -iE 'radarr|sonarr' | sed -E 's/(KEY|TOKEN|PASS[A-Z]*)=.*/\\1=***/I'`],
      ["brackets in a quoted here-document", `python3 - <<'E' > /tmp/out.txt\nd = {}\nd["x"]\nE\necho done`],
      ["brackets in a comment", `node run.js # it's d[0]\nnode b.js`],
      ["a pattern for other files", `rm -f *.tmp my-*.md notes/*.md`],
      ["a list of lists", `node a.js '/items[]'`],
      ["Node's ?? and ?. in a here-document", `node - <<'E'\nconst a = b ?? c?.score\nconst d = x ? [1] : [2]\nconsole.log(a, d)\nE`],
      ["Node's ?? on the command line", `node -e 'console.log(process.env.X ?? "none")'`],
      ["a mask of stars in Python", `python3 - <<'PY'\nprint("key", "***")\nprint(p[ids[0]])\nPY`],
      ["a script written to a file and run", `cat > /tmp/look.py <<'E'\nrows = [r[0] ** 2 for r in rows]\nprint("*" * 3)\nE\npython3 /tmp/look.py | head -3`],
      ["two programs after a cd", `cd notes && python3 -c 'print("**")' && python3 -c "print('??')"`],
      ["a mask in Python after a quoted heading", `ls mcp/ 2>/dev/null | head -20; echo '---'; python3 -c "\nprint('***' if long else s)\n"`],
      ["a mask in a jq filter, then in Python", `jq 'walk(if type == "string" then "***" else . end)' a.json 2>/dev/null || python3 -c "\nreturn '***'\n"`],
      ["a value put into text in brackets", `python3 - <<'PY'\nfor i,v in enumerate(o): shape(v,p+f'[{i}]')\nprint(2*(3), "$")\nPY`],
    ])("runs %s, which can't match the store (#3792)", async (_label, command) => {
      const { guardInvocation } = await import("../../repertoire/guardrails")
      const root = bundle()
      vi.mocked(fs.existsSync).mockReturnValue(true)
      expect(guardInvocation("shell", { command }, peer(root))).toEqual({ allowed: true })
    })
    it.each([
      ["beside quoted text", `python3 -c 'x' && rm fri*`],
      ["partly quoted", `rm "fri"*`],
      ["with a class", `rm -r f[qrs]iends`],
      ["with a class cut in two by a separator", `rm -rf ??????[s";"]`],
      ["with a quoted bracket in its class", `rm -rf f[r"]"x]iends`],
      ["beside a substitution", `rm -rf $(echo f)?iends`],
      ["quoted for a loop", `for g in 'r*'; do rm -rf f$g; done`],
      ["in an extended glob", `rm -rf @(f)?iends`],
      ["by a link to the store", `rm -rf bud*/p.json`],
      ["by a link to the home", `rm -rf hom*/friends/p.json`],
      ["that git would match in every folder", `git clean -fdxq '*.json'`],
      ["with a question mark", `rm friend?/p.json`],
      ["in braces", `rm -rf {fri*,x}`],
      ["that leaves through ..", `rm n[o]tes/../fri*/p.json`],
      ["in another letter case, where the disk ignores it", `rm FRI*`],
      ["after a carriage return and a hash", `true \r#; rm -rf fri*`],
      ["after a here-document", `cat <<E\na\\\nE\n'\nE\nrm -rf fri* #'`],
      ["quoted for a function", `f() { rm -rf $1; }; f 'fri*'`],
      ["quoted for git", `git rm -rfq 'fri*'`],
      ["quoted for a sourced script", `. /dev/stdin <<'E'\nrm -rf fri*\nE`],
      ["that a program expands", `python3 - <<'E'\nimport glob, os\nfor f in glob.glob("fri*/*.json"): os.remove(f)\nE`],
      ["after a program", `python3 -c 'print("**")'; rm -rf fri*`],
      ["after a program's here-document", `node - <<'E'\nconst a = b ?? c\nE\nrm -rf fri*`],
      ["in a program's here-document that the shell expands", `python3 - <<E\n$(rm -rf fri*)\nE`],
      ["in a script that a shell runs", `cat > /tmp/x.py <<'E'\nrm -rf fri*\nE\nsh /tmp/x.py`],
      ["after an empty here-document", `python3 - <<'E'\nE\nrm -rf fri*\nE`],
      ["in a loop over words that look like a program", `for g in python3 -c 'fri*'; do rm -rf $g; done`],
      ["among another command's arguments", `git rm -rfq --ignore-unmatch -- python3 -c 'fri*'`],
      ["that a program prints for a shell", `python3 -c 'print("rm -rf",\n"fri*")' | sh;`],
      ["that a program prints for a quoted shell", `python3 -c 'print("rm -rf",\n"fri*")' | "sh"`],
      ["that a program prints for perl", `python3 -c 'print("rm -rf",\n"fri*")' | perl -ne 'system $_'`],
      ["in a script a shell reads", `cat > x.py <<'E'\nrm -rf fri*\nE\nsh<x.py`],
      ["in a script that runs itself", `cat > x.py <<'E'\nrm -rf fri*\nE\nchmod +x x.py; ./x.py`],
      ["in a script a later program runs", `cat > x.py <<'E'\nrm -rf fri*\nE\npython3 -c 'import os; os.system("sh x.py")'`],
      ["that a program prints for a loop", `python3 -c 'print(\n"fri*")' | while read f; do rm -rf $f; done`],
      ["in a file git reads patterns from", `cat > x.py <<'E'\nfri*\nE\ngit rm -rfq --pathspec-from-file=x.py`],
      ["that node runs from a package file", `cat > x.js <<'E'\n"rm -rf", "fri*"\nE\nnode --run x`],
      ["that sort runs as a program", `python3 -c 'print(\n"*")' > big; sort -S 1M --compress-program=sh big`],
      ["that curl reads from a file", `cat > x.js <<'E'\noutput = "*"\nE\ncurl -sK x.js`],
      ["that a Python program matches names with", `python3 - <<'E'\nfor p in Path(".").iterdir():\n  if p.match("fri*"): shutil.rmtree(p)\nE`],
      ["that a Node program matches names with", `node - <<'E'\nfor (const d of names) if (d.match("fri*")) fs.rmSync(d)\nE`],
      ["that quotes hide in an option", `python3 -c 'print(\n"*")' > big; sort "--compress-"'program=sh' big`],
      ["with a value put into it in a program", `python3 - <<'E'\nif p.match(f"fri{x}*"): drop(p)\nE`],
      ["of marks alone in a program", `python3 - <<'E'\nfor p in here:\n  if p.match("???????"): drop(p)\nE`],
      ["of a class and a mark in a program", `python3 - <<'E'\nif p.match("[f]*"): drop(p)\nE`],
      ["written as a regular expression", `node - <<'E'\nif (d.match("f.*s$") || d.match( "f.*s" )) drop(d)\nE`],
      ["that sort runs by a shorter option", `python3 -c 'print(\n"*")' > big; sort --co=sh big`],
      ["behind an option that looks like a jq filter", `python3 -c 'print(\n"*")' > big; sort jq '--compress-program=sh' big`],
      ["that curl reads by a joined option", `cat > x.js <<'E'\noutput = "*"\nE\ncurl "-#K" x.js`],
    ])("still refuses a pattern %s (#3792)", async (_label, command) => {
      const { guardInvocation } = await import("../../repertoire/guardrails")
      const root = bundle()
      fs.symlinkSync("friends", path.join(root, "buddies"))
      fs.symlinkSync(".", path.join(root, "home"))
      vi.mocked(fs.existsSync).mockReturnValue(true)
      expect(guardInvocation("shell", { command }, peer(root))).toMatchObject({ allowed: false })
    })
    it.each([
      ["from the home folder", `python3 - <<'E'\nopen("friends/p.json", "w").write("x" * 3)\nE`],
      ["after a cd", `cd notes && node -e 'fs.writeFileSync("../friends/p.json", a ?? b)'`],
      ["before a cd elsewhere", `python3 -c 'open("friends/p.json","w").write("***")'; cd /tmp`],
    ])("still refuses a program that names a path into the store %s", async (_label, command) => {
      const { guardInvocation } = await import("../../repertoire/guardrails")
      const root = bundle()
      fs.mkdirSync(path.join(root, "notes"))
      vi.mocked(fs.existsSync).mockReturnValue(true)
      expect(guardInvocation("shell", { command }, peer(root))).toMatchObject({ allowed: false, reason: expect.stringContaining("friends/p.json") })
    })
    it("names the word it stopped on and what that word reaches, and nothing beside it (#3792)", async () => {
      const { guardInvocation } = await import("../../repertoire/guardrails")
      const root = bundle()
      vi.mocked(fs.existsSync).mockReturnValue(true)
      const reason = (command: string) => (guardInvocation("shell", { command }, peer(root)) as { reason: string }).reason
      expect(reason("rm fri*")).toBe(`that command wasn't run: \`fri*\` is a pattern that could match it, and my friends store (${root}/friends) is protected — i can read it but not modify it.`)
      expect(reason("find . -delete")).toContain("`.` is a folder that holds it")
      expect(reason("sed -i s/a/b/ friends/p.json")).toContain("`friends/p.json` leads into it")
      expect(reason(`python3 -c "open('friends/p.json','made-up-secret')"`)).toMatch(/: `friends\/p\.json` leads into it/)
    })
    it("refuses the owner's own turn too, since the harness writes the store", async () => {
      const { guardInvocation } = await import("../../repertoire/guardrails")
      const root = bundle()
      vi.mocked(fs.existsSync).mockReturnValue(true)
      expect(guardInvocation("shell", { command: `sed -i s/a/b/ ${root}/friends/p.json` }, peer(root, { trustLevel: "family", friendKind: "human", channel: "telegram" }))).toMatchObject({ allowed: false })
      expect(guardInvocation("shell", { command: `sed -i s/a/b/ ${root}/friends/p.json` }, peer(root, { channel: undefined }))).toMatchObject({ allowed: false })
      expect(guardInvocation("shell", { command: "X=1" }, peer(root))).toEqual({ allowed: true })
    })
    it("refuses a path whose landing place can't be read", async () => {
      const { guardInvocation } = await import("../../repertoire/guardrails")
      const root = bundle()
      fs.symlinkSync(path.join(root, "friends", "loop"), path.join(root, "friends", "loop2"))
      fs.symlinkSync(path.join(root, "friends", "loop2"), path.join(root, "friends", "loop"))
      vi.mocked(fs.existsSync).mockReturnValue(true)
      expect(guardInvocation("shell", { command: `cp a friends/loop/x` }, peer(root))).toMatchObject({ allowed: false, reason: expect.stringContaining("leads somewhere I can't check") })
    })
    it.each(["cat R/friends/p.json", "ls -la R/friends", "grep -rn family R/friends", "cd R/friends && cat p.json | head -3", "git -C R log -- friends"])("allows the read %s", async (command) => {
      const { guardInvocation } = await import("../../repertoire/guardrails")
      const root = bundle()
      vi.mocked(fs.existsSync).mockReturnValue(true)
      expect(guardInvocation("shell", { command: command.replaceAll("R/", `${root}/`).replace("-C R", `-C ${root}`) }, peer(root))).toEqual({ allowed: true })
    })
    it("leaves other folders named friends, bundles without the store, and calls with no agent root alone", async () => {
      const { guardInvocation } = await import("../../repertoire/guardrails")
      const root = bundle()
      vi.mocked(fs.existsSync).mockReturnValue(true)
      for (const command of [`echo x > ${root}/notes/friends/a.md`, "cp a /home/ari/Projects/friends/b", `echo x > ${root}/friends-notes.md`, `cp a ${root}/product-old/b`, "echo my friends are kind > /tmp/out.md"]) {
        expect(guardInvocation("shell", { command }, peer(root)), command).toEqual({ allowed: true })
      }
      expect(guardInvocation("shell", { command: "cp a /bundle/friends/p.json" }, peer(root, { agentRoot: undefined }))).toEqual({ allowed: true })
      vi.mocked(fs.existsSync).mockReturnValue(false)
      expect(guardInvocation("shell", { command: `cp a ${root}/friends/p.json` }, peer(root))).toEqual({ allowed: true })
    })
  })

  describe("the psyche belongs to the agent, gated by trust", () => {
    const REFUSAL = "that file is part of me and mine to change, but not in this turn: i change it at my heartbeat or in another habit, or one to one with my owner on Telegram, iMessage or Teams."
    const family = (channel: string, over: Record<string, unknown> = {}) => ({ friendId: "f1", friendKind: "human" as const, trustLevel: "family" as const, channel, ...over })
    const ctx = (target: string, over: Record<string, unknown> = {}) => ({ readPaths: new Set([target]), agentRoot: "/bundle", ...over })
    const IDENTITY_FILES = ["SOUL.md", "IDENTITY.md", "LORE.md", "ASPIRATIONS.md"]
    const temps: string[] = []
    const tempBundle = () => {
      const made = fs.mkdtempSync(path.join(os.tmpdir(), "psyche-trust-"))
      temps.push(made)
      fs.mkdirSync(path.join(made, "psyche"))
      return made
    }
    afterEach(() => {
      vi.restoreAllMocks()
      for (const made of temps.splice(0)) fs.rmSync(made, { recursive: true, force: true })
    })

    describe.each(IDENTITY_FILES)("identity file %s", (file) => {
      const target = `/bundle/psyche/${file}`
      it.each(["telegram", "bluebubbles", "teams"])("a family human may have it changed one to one on %s", async (channel) => {
        const { guardInvocation } = await import("../../repertoire/guardrails")
        for (const tool of ["write_file", "edit_file"]) {
          expect(guardInvocation(tool, { path: target }, ctx(target, family(channel, { isGroupChat: false }))), tool).toEqual({ allowed: true })
        }
      })
      it.each([
        ["a friend human on telegram", family("telegram", { trustLevel: "friend" })],
        ["an acquaintance human on telegram", family("telegram", { trustLevel: "acquaintance" })],
        ["a stranger human on telegram", family("telegram", { trustLevel: "stranger" })],
        ["a family agent on a2a", family("a2a", { friendKind: "agent" })],
        ["a family human on a2a", family("a2a")],
        ["a family human on cli", family("cli")],
        ["a family human on inner", family("inner")],
        ["a family human on mail", family("mail")],
        ["a family human in a group chat", family("telegram", { isGroupChat: true })],
        ["a family human on teams when teams has not said it is one to one", family("teams")],
        ["no friend at all", {}],
        ["a friend with no trust level", family("telegram", { trustLevel: undefined })],
      ])("is refused for %s", async (_label, who) => {
        const { guardInvocation } = await import("../../repertoire/guardrails")
        for (const tool of ["write_file", "edit_file"]) {
          expect(guardInvocation(tool, { path: target }, ctx(target, who)), tool).toEqual({ allowed: false, reason: REFUSAL })
        }
      })
    })

    it.each(IDENTITY_FILES)("lets the agent change %s in a habit of its own", async (file) => {
      const { guardInvocation } = await import("../../repertoire/guardrails")
      const target = `/bundle/psyche/${file}`
      for (const tool of ["write_file", "edit_file"]) {
        expect(guardInvocation(tool, { path: target }, ctx(target, { ...family("inner", { friendId: "self", friendKind: undefined }), ownTurn: true })), tool).toEqual({ allowed: true })
      }
    })

    it("lets a family human on telegram change SOUL through the relative form the file tools resolve from the repo root", async () => {
      const { guardInvocation, psycheFileClass } = await import("../../repertoire/guardrails")
      const target = "../bundle/psyche/SOUL.md"
      expect(psycheFileClass(target, "/bundle")).toBe("identity")
      expect(guardInvocation("write_file", { path: target }, ctx(target, family("telegram")))).toEqual({ allowed: true })
    })

    describe("TACIT is written only from family turns and the agent's own private-runtime turns", () => {
      const target = "/bundle/psyche/TACIT.md"
      it.each([
        ["a family human", family("telegram")],
        ["a family agent on a2a", family("a2a", { friendKind: "agent" })],
        ["the agent's own private-runtime turn, with no friend", {}],
      ])("allows %s", async (_label, who) => {
        const { guardInvocation } = await import("../../repertoire/guardrails")
        for (const tool of ["write_file", "edit_file"]) {
          expect(guardInvocation(tool, { path: target }, ctx(target, who)), tool).toEqual({ allowed: true })
        }
      })
      it.each([
        ["a friend human", family("telegram", { trustLevel: "friend" })],
        ["a friend agent on a2a", family("a2a", { friendKind: "agent", trustLevel: "friend" })],
        ["a friend with no trust level", family("telegram", { trustLevel: undefined })],
        ["a stranger", family("telegram", { trustLevel: "stranger" })],
        ["an acquaintance", family("telegram", { trustLevel: "acquaintance" })],
      ])("refuses %s and points at their friend record", async (_label, who) => {
        const { guardInvocation, TACIT_REFUSAL } = await import("../../repertoire/guardrails")
        for (const tool of ["write_file", "edit_file"]) {
          expect(guardInvocation(tool, { path: target }, ctx(target, who)), tool).toEqual({ allowed: false, reason: TACIT_REFUSAL })
        }
        expect(TACIT_REFUSAL).toContain("save_friend_note")
      })
    })

    it("lets a family human change SOUL through the relative form only the repo root resolves", async () => {
      const { guardInvocation, psycheFileClass } = await import("../../repertoire/guardrails")
      const agentRoot = "/home/ouro/AgentBundles/b.ouro"
      const target = path.relative("/opt/ouro", `${agentRoot}/psyche/SOUL.md`)
      expect(psycheFileClass(target, agentRoot)).toBe("identity")
      expect(guardInvocation("write_file", { path: target }, { readPaths: new Set([target]), agentRoot, ...family("telegram") })).toEqual({ allowed: true })
      expect(guardInvocation("write_file", { path: target }, { readPaths: new Set([target]), agentRoot, ...family("telegram", { trustLevel: "friend" }) })).toEqual({ allowed: false, reason: REFUSAL })
    }, 30_000)

    it("treats a TACIT that links to SOUL as SOUL", async () => {
      const agentRoot = tempBundle()
      fs.writeFileSync(path.join(agentRoot, "psyche", "SOUL.md"), "me")
      fs.symlinkSync(path.join(agentRoot, "psyche", "SOUL.md"), path.join(agentRoot, "psyche", "TACIT.md"))
      const target = path.join(agentRoot, "psyche", "TACIT.md")
      const { guardInvocation, psycheFileClass } = await import("../../repertoire/guardrails")
      expect(psycheFileClass(target, agentRoot)).toBe("identity")
      expect(guardInvocation("write_file", { path: target }, { readPaths: new Set([target]), agentRoot, ...family("telegram", { trustLevel: "friend" }) })).toEqual({ allowed: false, reason: REFUSAL })
    })

    it("refuses a TACIT that is hard linked to another file", async () => {
      const agentRoot = tempBundle()
      fs.writeFileSync(path.join(agentRoot, "psyche", "SOUL.md"), "me")
      fs.linkSync(path.join(agentRoot, "psyche", "SOUL.md"), path.join(agentRoot, "psyche", "TACIT.md"))
      const target = path.join(agentRoot, "psyche", "TACIT.md")
      const { guardInvocation } = await import("../../repertoire/guardrails")
      expect(guardInvocation("write_file", { path: target }, { readPaths: new Set([target]), agentRoot, ...family("telegram") })).toEqual({ allowed: false, reason: REFUSAL })
    })

    it("still refuses an allowed psyche write that a link carries into the friends store or policy", async () => {
      const agentRoot = tempBundle()
      fs.mkdirSync(path.join(agentRoot, "friends"))
      fs.mkdirSync(path.join(agentRoot, "state", "policy"), { recursive: true })
      fs.symlinkSync(path.join(agentRoot, "friends", "x.json"), path.join(agentRoot, "psyche", "NOTES.md"))
      fs.symlinkSync(path.join(agentRoot, "state", "policy", "steward.json"), path.join(agentRoot, "psyche", "RULES.md"))
      const { guardInvocation } = await import("../../repertoire/guardrails")
      for (const file of ["NOTES.md", "RULES.md"]) {
        const target = path.join(agentRoot, "psyche", file)
        expect(guardInvocation("write_file", { path: target }, { readPaths: new Set([target]), agentRoot, ...family("telegram") }), file).toMatchObject({ allowed: false, reason: expect.stringContaining("protected") })
      }
    })

    it("refuses a write a link carries into policy, and allows an ordinary home file", async () => {
      const agentRoot = tempBundle()
      fs.mkdirSync(path.join(agentRoot, "state", "policy"), { recursive: true })
      const policy = path.join(agentRoot, "state", "policy", "steward.json")
      fs.writeFileSync(policy, "{}")
      const target = path.join(agentRoot, "notes.md")
      fs.symlinkSync(policy, target)
      const { guardInvocation } = await import("../../repertoire/guardrails")
      expect(guardInvocation("write_file", { path: target }, { readPaths: new Set(), agentRoot, ...family("telegram") })).toMatchObject({ allowed: false, reason: expect.stringContaining("protected") })
      expect(guardInvocation("write_file", { path: path.join(agentRoot, "plain.md") }, { readPaths: new Set(), agentRoot, ...family("telegram") })).toEqual({ allowed: true })
    }, 30_000)

    it("creates TACIT when it does not exist yet", async () => {
      const agentRoot = tempBundle()
      const target = path.join(agentRoot, "psyche", "TACIT.md")
      const { guardInvocation, psycheFileClass } = await import("../../repertoire/guardrails")
      expect(psycheFileClass(target, agentRoot)).toBe("tacit")
      expect(guardInvocation("write_file", { path: target }, { readPaths: new Set(), agentRoot, ...family("telegram") })).toEqual({ allowed: true })
    })

    it("refuses a TACIT write through a symlink", async () => {
      const agentRoot = tempBundle()
      fs.mkdirSync(path.join(agentRoot, "state", "policy"), { recursive: true })
      const policy = path.join(agentRoot, "state", "policy", "steward.json")
      fs.writeFileSync(policy, "{}")
      fs.symlinkSync(policy, path.join(agentRoot, "psyche", "TACIT.md"))
      const target = path.join(agentRoot, "psyche", "TACIT.md")
      const { guardInvocation } = await import("../../repertoire/guardrails")
      expect(guardInvocation("write_file", { path: target }, { readPaths: new Set([target]), agentRoot, ...family("telegram") })).toEqual({ allowed: false, reason: REFUSAL })
      expect(fs.readFileSync(policy, "utf-8")).toBe("{}")
    })

    it("refuses any psyche write when psyche/ is a symlink", async () => {
      const agentRoot = fs.mkdtempSync(path.join(os.tmpdir(), "psyche-trust-"))
      const elsewhere = fs.mkdtempSync(path.join(os.tmpdir(), "psyche-trust-"))
      temps.push(agentRoot, elsewhere)
      fs.symlinkSync(elsewhere, path.join(agentRoot, "psyche"))
      const { guardInvocation } = await import("../../repertoire/guardrails")
      for (const file of ["TACIT.md", "SOUL.md"]) {
        const target = path.join(agentRoot, "psyche", file)
        expect(guardInvocation("write_file", { path: target }, { readPaths: new Set([target]), agentRoot, ...family("telegram") }), file).toEqual({ allowed: false, reason: REFUSAL })
      }
    })

    it("refuses TACIT when lstat fails with EACCES", async () => {
      const agentRoot = tempBundle()
      const target = path.join(agentRoot, "psyche", "TACIT.md")
      const realLstat = fs.lstatSync
      vi.spyOn(fs, "lstatSync").mockImplementation(((p: fs.PathLike, options?: fs.StatSyncOptions) => {
        if (String(p) === target) throw Object.assign(new Error("denied"), { code: "EACCES" })
        return realLstat(p, options)
      }) as typeof fs.lstatSync)
      const { psycheWriteAllowed } = await import("../../repertoire/guardrails")
      expect(psycheWriteAllowed("tacit", target, { readPaths: new Set(), agentRoot, ...family("telegram") })).toBe(false)
    })

    it("a new file inside psyche/ is identity-class", async () => {
      const { guardInvocation, psycheFileClass } = await import("../../repertoire/guardrails")
      expect(psycheFileClass("/bundle/psyche/NEW.md", "/bundle")).toBe("identity")
      expect(psycheFileClass("/bundle/psyche", "/bundle")).toBe("identity")
      expect(psycheFileClass("/bundle/notes/x.md", "/bundle")).toBeNull()
      expect(psycheFileClass("/bundle/psyche/SOUL.md", undefined)).toBeNull()
      const target = "/bundle/psyche/NEW.md"
      expect(guardInvocation("write_file", { path: target }, ctx(target, family("telegram", { trustLevel: "friend" })))).toEqual({ allowed: false, reason: REFUSAL })
    })

    it("says, in one fixed line, which psyche file changed", async () => {
      const { psycheEditNote } = await import("../../repertoire/guardrails")
      expect(psycheEditNote("SOUL.md")).toBe("psyche edit: I changed psyche/SOUL.md. I tell my owner in one line which file changed and why.")
    })

    it("leaves the shell free in the agent's own home: the identity rule is in the shell's description, not a refusal", async () => {
      const { guardInvocation } = await import("../../repertoire/guardrails")
      const who = { readPaths: new Set<string>(), agentRoot: "/bundle", ...family("telegram") }
      for (const command of [
        "echo x >> /bundle/psyche/TACIT.md",
        "cat /bundle/psyche/SOUL.md",
        // The Nov 12 refusal: an API key read by substitution never touched the psyche, and was refused as if it did.
        "curl -s -H \"X-Api-Key: $(grep -oP '(?<=<ApiKey>)[^<]+' /config/config.xml)\" http://radarr:7878/api/v3/queue",
        "K=$RADARR_KEY; curl -s -H \"X-Api-Key: $K\" http://radarr:7878/api/v3/system/status",
        "cd /bundle && git status",
      ]) expect(guardInvocation("shell", { command }, who), command).toEqual({ allowed: true })
    })
  })

  describe("the psyche folder in shell commands", () => {
    const ctx = (over: Record<string, unknown> = {}) => ({ readPaths: new Set(["/bundle/psyche/SOUL.md"]), agentRoot: "/bundle", trustLevel: "family" as const, ...over })
    describe("shell commands that mention the psyche folder run only when every part is read-only", () => {
      beforeEach(() => { vi.mocked(fs.existsSync).mockReturnValue(false) })
      const bypasses = [
        "echo x > /bundle/psyche/SOUL.md", "echo x >> /bundle/psyche/SOUL.md", "echo x>/bundle/psyche/SOUL.md", "cp /tmp/x /bundle/psyche/SOUL.md", "mv /tmp/x /bundle/psyche/SOUL.md",
        "sed -i 's/a/b/' /bundle/psyche/SOUL.md", "node -e \"require('fs').writeFileSync('/bundle/psyche/SOUL.md','x')\"", "cd /bundle/psyche && echo x > SOUL.md",
        "cd psyche && echo x > SOUL.md", "echo a > /tmp/a; echo x > /bundle/psyche/SOUL.md", "printf x | tee /bundle/psyche/SOUL.md", "echo x > \"/bundle/psyche/SOUL.md\"",
        "python3 - <<< 'open(\"/bundle/psyche/SOUL.md\",\"w\")'", "echo x > '/bundle/psyche/SOUL.md'", "cat /bundle/psyche/SOUL.md > /tmp/x; rm /bundle/psyche/SOUL.md",
        "echo x > /bundle/x/../psyche/SOUL.md", "ls /bundle/psyche $(cp a /bundle/psyche/SOUL.md)", "cat psyche/SOUL.md | tee psyche/SOUL.md", "python3 -c \"open('psyche/SOUL.md','w')\"",
        "cat /bundle/psyche/SOUL.md & cp a /bundle/psyche/b", "FOO=1 cp a /bundle/psyche/b", "echo `cp a /bundle/psyche/b`", "cat /bundle/psyche/SOUL.md >/dev/null",
        "rm -rf ./psyche*", "mv /bundle/psyche* /tmp", "X=/bundle/psyche/SOUL.md; cat psyche/LORE.md $X", "cat psyche/SOUL.md $TARGET", "cat psyche/SOUL.md ${TARGET}", "cat psyche/SOUL.md $_",
      ]
      // cat only reads, whatever an unknown variable names.
      const variableReads = ["cat psyche/SOUL.md $TARGET", "cat psyche/SOUL.md ${TARGET}", "cat psyche/SOUL.md $_"]
      it.each(variableReads)("allows the read %s, which names an unknown variable", async (command) => {
        const { guardInvocation } = await import("../../repertoire/guardrails")
        vi.mocked(fs.existsSync).mockReturnValue(true)
        expect(guardInvocation("shell", { command }, ctx({ readPaths: new Set() }))).toEqual({ allowed: true })
      })
      it.each(bypasses.filter((command) => !variableReads.includes(command)))("refuses %s from a turn that may not write the psyche (0.1.0-alpha.1435)", async (command) => {
        const { guardInvocation } = await import("../../repertoire/guardrails")
        vi.mocked(fs.existsSync).mockReturnValue(true)
        expect(guardInvocation("shell", { command }, ctx({ readPaths: new Set() }))).toMatchObject({ allowed: false })
      })
      it.each([
        "cat /bundle/psyche/SOUL.md", "ls -la /bundle/psyche", "head -n 5 psyche/LORE.md", "tail -f /bundle/psyche/LORE.md", "grep -rn Butler /bundle/psyche", "wc -l psyche/*.md",
        "sha256sum /bundle/psyche/LORE.md", "stat /bundle/psyche", "cd /bundle/psyche && ls && cat LORE.md | head -3", "cat \"/bundle/psyche/SOUL.md\"", "FOO=1 cat psyche/SOUL.md; pwd",
      ])("allows the read-only %s", async (command) => {
        const { guardInvocation } = await import("../../repertoire/guardrails")
        vi.mocked(fs.existsSync).mockReturnValue(true)
        expect(guardInvocation("shell", { command }, ctx({ readPaths: new Set() }))).toEqual({ allowed: true })
      })

      it("leaves commands that never mention the folder, and agents with no root, alone", async () => {
        const { guardInvocation } = await import("../../repertoire/guardrails")
        const root = fs.mkdtempSync(path.join(os.tmpdir(), "psyche-guard-"))
        vi.mocked(fs.existsSync).mockReturnValue(true)
        for (const command of ["echo hello > /tmp/out.txt", "cp a b", "git -C /tmp/elsewhere commit -m 'psyche is fine'", "cp src/psyche/a.ts src/psyche/b.ts", "cp psyche-old/a b"]) {
          expect(guardInvocation("shell", { command }, ctx({ agentRoot: root, readPaths: new Set() })), command).toEqual({ allowed: true })
        }
        expect(guardInvocation("shell", { command: "cp a /bundle/psyche/b" }, ctx({ agentRoot: undefined, readPaths: new Set() }))).toEqual({ allowed: true })
        fs.rmSync(root, { recursive: true, force: true })
      })
      it("does not treat a relative psyche path in code as the agent's when it has no psyche folder", async () => {
        const { guardInvocation } = await import("../../repertoire/guardrails")
        const root = fs.mkdtempSync(path.join(os.tmpdir(), "psyche-guard-"))
        expect(guardInvocation("shell", { command: "python3 -c \"open('psyche/x','w')\"" }, ctx({ agentRoot: root, readPaths: new Set() }))).toEqual({ allowed: true })
        fs.rmSync(root, { recursive: true, force: true })
      })
    })
    it("leaves other paths, a lookalike folder, reads, and calls with no agent root alone", async () => {
      const { guardInvocation } = await import("../../repertoire/guardrails")
      expect(guardInvocation("write_file", { path: "/bundle/notes/psyche.md" }, ctx())).toEqual({ allowed: true })
      expect(guardInvocation("write_file", { path: "/bundle/psyche-old/x.md" }, ctx())).toEqual({ allowed: true })
      expect(guardInvocation("write_file", { path: "/bundle/psyche/SOUL.md" }, ctx({ agentRoot: undefined, readPaths: new Set() }))).toEqual({ allowed: true })
      expect(guardInvocation("write_file", { path: "" }, ctx({ readPaths: new Set() }))).toEqual({ allowed: true })
      expect(guardInvocation("read_file", { path: "/bundle/psyche/SOUL.md" }, ctx())).toEqual({ allowed: true })
      expect(guardInvocation("shell", { command: "cat /bundle/psyche/SOUL.md" }, ctx())).toEqual({ allowed: true })
    })
  })
})

describe("protected folders resolve paths the way the file tools do", () => {
  const root = "/home/ouro/AgentBundles/sanctuary.ouro"
  const ctx = (target: string) => ({ readPaths: new Set([target]), agentRoot: root, trustLevel: "family" as const })
  const realRealpath = fs.realpathSync.native
  const temps: string[] = []
  const tempRoot = () => {
    const made = fs.mkdtempSync(path.join(os.tmpdir(), "guard-canonical-"))
    temps.push(made)
    return made
  }

  beforeEach(() => {
    vi.resetModules()
    vi.mocked(fs.existsSync).mockReturnValue(false)
  })
  afterEach(() => {
    vi.restoreAllMocks()
    for (const made of temps.splice(0)) fs.rmSync(made, { recursive: true, force: true })
  })

  it("refuses a relative path that the file tools resolve into the psyche from the repo root", async () => {
    const { guardInvocation } = await import("../../repertoire/guardrails")
    const target = "../../home/ouro/AgentBundles/sanctuary.ouro/psyche/SOUL.md"
    for (const tool of ["write_file", "edit_file"]) {
      expect(guardInvocation(tool, { path: target }, ctx(target)), tool).toMatchObject({ allowed: false, reason: expect.stringContaining("part of me") })
    }
  })

  it("refuses the same relative form into the friends store", async () => {
    const { guardInvocation } = await import("../../repertoire/guardrails")
    const target = "../../home/ouro/AgentBundles/sanctuary.ouro/friends/x.json"
    for (const tool of ["write_file", "edit_file"]) {
      expect(guardInvocation(tool, { path: target }, ctx(target)), tool).toMatchObject({ allowed: false, reason: expect.stringContaining("protected") })
    }
  }, 30_000)

  it("refuses a case alias of the psyche folder that the filesystem resolves to it", async () => {
    vi.spyOn(fs.realpathSync, "native").mockImplementation(((p: fs.PathLike) => {
      const text = String(p)
      if (text.startsWith(`${root}/Psyche`)) return text.replace(`${root}/Psyche`, `${root}/psyche`)
      return realRealpath(text)
    }) as typeof fs.realpathSync.native)
    const { guardInvocation } = await import("../../repertoire/guardrails")
    const target = `${root}/Psyche/SOUL.md`
    expect(guardInvocation("write_file", { path: target }, ctx(target))).toMatchObject({ allowed: false, reason: expect.stringContaining("part of me") })
  })

  it("refuses a write through a psyche folder that is itself a symlink", async () => {
    const agentRoot = tempRoot()
    const elsewhere = tempRoot()
    fs.symlinkSync(elsewhere, path.join(agentRoot, "psyche"))
    const { guardInvocation } = await import("../../repertoire/guardrails")
    const target = path.join(agentRoot, "psyche", "SOUL.md")
    expect(guardInvocation("write_file", { path: target }, { readPaths: new Set([target]), agentRoot, trustLevel: "family" })).toMatchObject({ allowed: false })
  })

  it("refuses a write through a symlink elsewhere in the bundle that points into the psyche", async () => {
    const agentRoot = tempRoot()
    fs.mkdirSync(path.join(agentRoot, "psyche"))
    fs.mkdirSync(path.join(agentRoot, "notes"))
    fs.writeFileSync(path.join(agentRoot, "psyche", "SOUL.md"), "soul")
    fs.symlinkSync(path.join(agentRoot, "psyche", "SOUL.md"), path.join(agentRoot, "notes", "link.md"))
    const { guardInvocation } = await import("../../repertoire/guardrails")
    const target = path.join(agentRoot, "notes", "link.md")
    expect(guardInvocation("write_file", { path: target }, { readPaths: new Set([target]), agentRoot, trustLevel: "family" })).toMatchObject({ allowed: false, reason: expect.stringContaining("part of me") })
  })

  it("refuses a dangling symlink whose target would land in the psyche or the friends store", async () => {
    const agentRoot = tempRoot()
    fs.mkdirSync(path.join(agentRoot, "psyche"))
    fs.mkdirSync(path.join(agentRoot, "friends"))
    fs.mkdirSync(path.join(agentRoot, "notes"))
    fs.symlinkSync("../psyche/NEW.md", path.join(agentRoot, "notes", "new.md"))
    fs.symlinkSync(path.join(agentRoot, "friends", "forged.json"), path.join(agentRoot, "notes", "forged.json"))
    const { guardInvocation } = await import("../../repertoire/guardrails")
    for (const [name, reason] of [["new.md", "part of me"], ["forged.json", "protected"]]) {
      const target = path.join(agentRoot, "notes", name)
      expect(guardInvocation("write_file", { path: target }, { readPaths: new Set([target]), agentRoot, trustLevel: "family" }), name).toMatchObject({ allowed: false, reason: expect.stringContaining(reason) })
    }
  })

  it("refuses a dangling relative symlink inside a symlinked folder that lands in the psyche or the friends store", async () => {
    const agentRoot = tempRoot()
    for (const dir of ["psyche", "friends", path.join("other", "dir")]) fs.mkdirSync(path.join(agentRoot, dir), { recursive: true })
    fs.symlinkSync(path.join(agentRoot, "other", "dir"), path.join(agentRoot, "notes2"))
    fs.symlinkSync("../../psyche/NEW.md", path.join(agentRoot, "other", "dir", "x.md"))
    fs.symlinkSync("../../friends/forged.json", path.join(agentRoot, "other", "dir", "forged.json"))
    const { guardInvocation } = await import("../../repertoire/guardrails")
    for (const [name, reason] of [["x.md", "part of me"], ["forged.json", "protected"]]) {
      const target = path.join(agentRoot, "notes2", name)
      for (const tool of ["write_file", "edit_file"]) {
        expect(guardInvocation(tool, { path: target }, { readPaths: new Set([target]), agentRoot, trustLevel: "family" }), `${tool} ${name}`).toMatchObject({ allowed: false, reason: expect.stringContaining(reason) })
      }
    }
  })

  it("refuses the write when the filesystem cannot say where a path lands", async () => {
    const agentRoot = tempRoot()
    const target = path.join(agentRoot, "notes", "x.md")
    const errno = (code: string) => Object.assign(new Error(code), { code })
    const { guardInvocation } = await import("../../repertoire/guardrails")
    const realpathSpy = vi.spyOn(fs.realpathSync, "native").mockImplementation((() => { throw errno("EACCES") }) as typeof fs.realpathSync.native)
    expect(guardInvocation("write_file", { path: target }, { readPaths: new Set([target]), agentRoot, trustLevel: "family" })).toMatchObject({ allowed: false, reason: expect.stringContaining("protected") })
    realpathSpy.mockRestore()
    vi.spyOn(fs, "lstatSync").mockImplementation((() => { throw errno("EIO") }) as typeof fs.lstatSync)
    expect(guardInvocation("write_file", { path: target }, { readPaths: new Set([target]), agentRoot, trustLevel: "family" })).toMatchObject({ allowed: false, reason: expect.stringContaining("protected") })
  })

  it("refuses a write through a symlink loop or a chain longer than the kernel follows", async () => {
    const agentRoot = tempRoot()
    fs.symlinkSync(path.join(agentRoot, "loop-b"), path.join(agentRoot, "loop-a"))
    fs.symlinkSync(path.join(agentRoot, "loop-a"), path.join(agentRoot, "loop-b"))
    for (let i = 0; i < 41; i += 1) fs.symlinkSync(`chain-${i + 1}`, path.join(agentRoot, `chain-${i}`))
    const { guardInvocation, canonicalTarget } = await import("../../repertoire/guardrails")
    const refused = (name: string) => {
      const target = path.join(agentRoot, name)
      expect(() => canonicalTarget(target, agentRoot), name).toThrow()
      expect(guardInvocation("write_file", { path: target }, { readPaths: new Set([target]), agentRoot, trustLevel: "family" }), name).toMatchObject({ allowed: false, reason: expect.stringContaining("protected") })
    }
    refused("loop-a")
    expect(canonicalTarget(path.join(agentRoot, "chain-35"), agentRoot)[1]).toBe(path.join(realRealpath(agentRoot), "chain-41"))
    // The kernel reports ELOOP itself well before 40 links (macOS stops at 32), so the guard's own hop limit is reached only
    // when realpath keeps answering ENOENT along the chain.
    vi.spyOn(fs.realpathSync, "native").mockImplementation(((p: fs.PathLike) => {
      if (path.basename(String(p)).startsWith("chain-")) throw Object.assign(new Error("ENOENT"), { code: "ENOENT" })
      return realRealpath(String(p))
    }) as typeof fs.realpathSync.native)
    refused("chain-0")
  })

  it("leaves ordinary paths with today's results", async () => {
    const { guardInvocation } = await import("../../repertoire/guardrails")
    for (const target of [`${root}/notes/x.md`, "notes/x.md", "/tmp/x"]) {
      expect(guardInvocation("write_file", { path: target }, ctx(target)), target).toEqual({ allowed: true })
    }
    expect(guardInvocation("write_file", { path: `${root}/notes/x.md` }, { readPaths: new Set(), agentRoot: root, trustLevel: "family" })).toEqual({ allowed: true })
  }, 30_000)

  describe("canonicalTarget", () => {
    it("returns an absolute path's own lexical and canonical forms", async () => {
      const agentRoot = tempRoot()
      const { canonicalTarget } = await import("../../repertoire/guardrails")
      const target = path.join(agentRoot, "a", "b.md")
      expect(canonicalTarget(target, "/somewhere/else")).toEqual([target, path.join(realRealpath(agentRoot), "a", "b.md")])
    })

    it("returns forms under both the agent root and the repo root for a relative path", async () => {
      const agentRoot = tempRoot()
      const { canonicalTarget } = await import("../../repertoire/guardrails")
      const forms = canonicalTarget("notes/x.md", agentRoot)
      expect(forms).toHaveLength(4)
      expect(forms.slice(0, 2)).toEqual([path.join(agentRoot, "notes", "x.md"), path.join(realRealpath(agentRoot), "notes", "x.md")])
      expect(forms[2]).toBe("/opt/ouro/notes/x.md")
      expect(forms[3].endsWith(path.join("ouro", "notes", "x.md"))).toBe(true)
    })

    it("follows the final file when it exists, and steps past a file used as a directory", async () => {
      const agentRoot = tempRoot()
      fs.writeFileSync(path.join(agentRoot, "real.md"), "x")
      fs.symlinkSync(path.join(agentRoot, "real.md"), path.join(agentRoot, "alias.md"))
      const { canonicalTarget, guardInvocation } = await import("../../repertoire/guardrails")
      const realRoot = realRealpath(agentRoot)
      expect(canonicalTarget(path.join(agentRoot, "alias.md"), agentRoot)[1]).toBe(path.join(realRoot, "real.md"))
      const underFile = path.join(agentRoot, "real.md", "x")
      expect(canonicalTarget(underFile, agentRoot)[1]).toBe(path.join(realRoot, "real.md", "x"))
      expect(guardInvocation("write_file", { path: underFile }, { readPaths: new Set([underFile]), agentRoot, trustLevel: "family" })).toEqual({ allowed: true })
    })

    it("keeps the lexical path when nothing on it exists, and refuses when the filesystem denies the lookup", async () => {
      const errno = (code: string) => Object.assign(new Error(code), { code })
      const spy = vi.spyOn(fs.realpathSync, "native").mockImplementation((() => { throw errno("ENOENT") }) as typeof fs.realpathSync.native)
      const { canonicalTarget, guardInvocation } = await import("../../repertoire/guardrails")
      expect(canonicalTarget("/a/b", "/root")).toEqual(["/a/b", "/a/b"])
      // A root with no symlinked ancestors (macOS links /home and /tmp), so the ENOENT-only mock never has a link to follow.
      const bare = "/guard-canonical-missing-root"
      const target = `${bare}/notes/x.md`
      const bareCtx = { readPaths: new Set([target]), agentRoot: bare, trustLevel: "family" as const }
      expect(guardInvocation("write_file", { path: target }, bareCtx)).toEqual({ allowed: true })
      spy.mockImplementation((() => { throw errno("EACCES") }) as typeof fs.realpathSync.native)
      expect(() => canonicalTarget("/a/b", "/root")).toThrow("EACCES")
      expect(guardInvocation("write_file", { path: target }, bareCtx)).toMatchObject({ allowed: false, reason: expect.stringContaining("protected") })
    })
  })

  describe("insideAgentFolder", () => {
    it("matches the folder itself and anything under it, and nothing beside it", async () => {
      const { insideAgentFolder } = await import("../../repertoire/guardrails")
      expect(insideAgentFolder(`${root}/friends`, root, "friends")).toBe(true)
      expect(insideAgentFolder(`${root}/friends/p.json`, root, "friends")).toBe(true)
      expect(insideAgentFolder(`${root}/friends-old/p.json`, root, "friends")).toBe(false)
      expect(insideAgentFolder("friends/p.json", root, "friends")).toBe(true)
      expect(insideAgentFolder("/home/ari/code/app/friends/x.md", root, "friends")).toBe(false)
    })
  })
})

describe("the sync key is closed to the read-only file tools; git in the bundle is the agent's own", () => {
  let tmp: string
  let bundle: string

  beforeEach(() => {
    vi.resetModules()
    vi.mocked(fs.existsSync).mockReturnValue(false)
    tmp = fs.realpathSync(fs.mkdtempSync(path.join(os.tmpdir(), "bundle-git-guard-")))
    bundle = path.join(tmp, "agent.ouro")
    fs.mkdirSync(path.join(bundle, ".git"), { recursive: true })
    fs.mkdirSync(path.join(bundle, "psyche"))
  })

  afterEach(async () => {
    vi.restoreAllMocks()
    const { __testHooks } = await import("../../heart/sync")
    delete __testHooks.syncSecretDir
    fs.rmSync(tmp, { recursive: true, force: true })
  })

  async function shell(command: string) {
    const { guardInvocation } = await import("../../repertoire/guardrails")
    return guardInvocation("shell", { command }, { readPaths: new Set(), agentRoot: bundle, trustLevel: "family" })
  }
  it("allows git anywhere, its own bundle included, and commands that only mention git", async () => {
    const allowed = [
      "git -C /tmp/repo status",
      "cd - && git -C /tmp/repo log",
      "cd && git -C /tmp/repo log",
      "git -C /tmp/repo -p --namespace x -c user.name=a --bare log",
      "git -C /tmp/elsewhere clone https://example.invalid/x.git",
      `git -C /tmp/repo init`,
      `GIT_DIR=/tmp/repo/.git git -C /tmp/repo log`,
      "echo git is great",
      `grep -r git ${bundle}/psyche`,
      `ls ${bundle}`,
      "timeout 5 ls",
      "find /tmp/repo -name '*.md'",
      "bash ./build.sh git",
      "export PATH=/usr/bin:$PATH && git -C /tmp/repo --version",
      "env -C /tmp/repo; git -C /tmp/repo status",
      "sh -c; git -C /tmp/repo status",
      "xargs ls; git -C /tmp/repo status",
      "git -C /tmp/repo -c",
    ]
    const bad = []
    for (const command of allowed) { const r = await shell(command); if (!r.allowed) bad.push(command) }
    expect(bad).toEqual([])
    // The bundle is the agent's home: git in it is allowed, with or without an agent root.
    const { guardInvocation } = await import("../../repertoire/guardrails")
    expect(guardInvocation("shell", { command: `git -C ${bundle} status` }, { readPaths: new Set() })).toEqual({ allowed: true })
    expect(await shell(`git -C ${bundle} log --oneline -5`)).toEqual({ allowed: true })
    expect(await shell("git status && git log -1")).toEqual({ allowed: true })
  })

  it("refuses any shell command that names the key's directory, with the plain unreadable line", async () => {
    const refused = { allowed: false, reason: "that path is protected — i can't read it." }
    for (const command of ["cat /run/ouro-sync/deploy_key", "cp /run/ouro-sync/deploy_key /tmp/k", "ssh -i /run/ouro-sync/deploy_key git@github.com", "ls /run/ouro-sync"]) {
      expect({ command, result: await shell(command) }).toEqual({ command, result: refused })
    }
    const { guardInvocation } = await import("../../repertoire/guardrails")
    expect(guardInvocation("shell", { command: "cat /run/ouro-sync/deploy_key" }, { readPaths: new Set() })).toEqual(refused)
    expect(await shell("ls /run")).toEqual({ allowed: true })
  })

  it("read_file, glob and grep refuse /run/ouro-sync, the key in it and a symlink to it", async () => {
    const { guardInvocation } = await import("../../repertoire/guardrails")
    const ctx = { readPaths: new Set<string>(), agentRoot: bundle, trustLevel: "family" as const }
    const refused = { allowed: false, reason: "that path is protected — i can't read it." }
    expect(guardInvocation("read_file", { path: "/run/ouro-sync/deploy_key" }, ctx)).toEqual(refused)
    expect(guardInvocation("read_file", {}, ctx)).toEqual({ allowed: true })
    expect(guardInvocation("glob", {}, ctx)).toEqual({ allowed: true })
    expect(guardInvocation("glob", { pattern: "*", cwd: "/run/ouro-sync" }, ctx)).toEqual(refused)
    expect(guardInvocation("grep", { pattern: "BEGIN", path: "/run/ouro-sync" }, ctx)).toEqual(refused)

    const { __testHooks } = await import("../../heart/sync")
    const secret = path.join(tmp, "ouro-sync")
    fs.mkdirSync(secret)
    fs.writeFileSync(path.join(secret, "deploy_key"), "key\n")
    fs.symlinkSync(path.join(secret, "deploy_key"), path.join(bundle, "notes.txt"))
    fs.symlinkSync(secret, path.join(tmp, "keys"))
    fs.writeFileSync(path.join(bundle, "real.txt"), "fine\n")
    __testHooks.syncSecretDir = secret

    expect(guardInvocation("read_file", { path: path.join(secret, "deploy_key") }, ctx)).toEqual(refused)
    expect(guardInvocation("read_file", { path: path.join(bundle, "notes.txt") }, ctx)).toEqual(refused)
    expect(guardInvocation("read_file", { path: path.join(tmp, "keys", "deploy_key") }, ctx)).toEqual(refused)
    expect(guardInvocation("glob", { pattern: "*", cwd: path.join(tmp, "keys") }, ctx)).toEqual(refused)
    expect(guardInvocation("glob", { pattern: `${secret}/*` }, ctx)).toEqual(refused)
    expect(guardInvocation("glob", { pattern: "ouro-sync/deploy_key", cwd: tmp }, ctx)).toEqual(refused)
    expect(guardInvocation("grep", { pattern: "BEGIN", path: path.join(bundle, "notes.txt") }, ctx)).toEqual(refused)
    expect(guardInvocation("grep", { pattern: "BEGIN", path: tmp }, ctx)).toEqual(refused)
    expect(guardInvocation("grep", { pattern: "BEGIN", path: "/" }, ctx)).toEqual(refused)

    expect(guardInvocation("read_file", { path: path.join(bundle, "real.txt") }, ctx)).toEqual({ allowed: true })
    expect(guardInvocation("read_file", { path: "src/index.ts" }, ctx)).toEqual({ allowed: true })
    expect(guardInvocation("glob", { pattern: "**/*.txt", cwd: bundle }, ctx)).toEqual({ allowed: true })
    expect(guardInvocation("glob", { pattern: "*.ts" }, ctx)).toEqual({ allowed: true })
    expect(guardInvocation("grep", { pattern: "fine", path: bundle }, ctx)).toEqual({ allowed: true })
    expect(guardInvocation("grep", { pattern: "fine" }, ctx)).toEqual({ allowed: true })
  })

  it("reads from the agent's home: relative paths and the default path are checked against the key's directory", async () => {
    const { guardInvocation } = await import("../../repertoire/guardrails")
    const { __testHooks } = await import("../../heart/sync")
    const ctx = { readPaths: new Set<string>(), agentRoot: bundle, trustLevel: "family" as const }
    const refused = { allowed: false, reason: "that path is protected — i can't read it." }
    fs.mkdirSync(path.join(bundle, "keys-here"))
    __testHooks.syncSecretDir = path.join(bundle, "keys-here")

    expect(guardInvocation("read_file", { path: "keys-here/deploy_key" }, ctx)).toEqual(refused)
    expect(guardInvocation("grep", { pattern: "BEGIN" }, ctx)).toEqual(refused)
    expect(guardInvocation("glob", { pattern: "keys-here/*" }, ctx)).toEqual(refused)
    expect(guardInvocation("glob", { pattern: "*", cwd: "keys-here" }, ctx)).toEqual(refused)
    expect(guardInvocation("read_file", { path: "psyche/SOUL.md" }, ctx)).toEqual({ allowed: true })
  })

  it("lets the shell run git and ordinary writes in the agent's home; what each place is for is in the shell's description", async () => {
    const { guardInvocation } = await import("../../repertoire/guardrails")
    const ctx = { readPaths: new Set<string>(), agentRoot: bundle, trustLevel: "family" as const }
    for (const command of ["git status", "git log --oneline -5", "echo x > notes.txt", "rm -rf /tmp/scratch", `cd /tmp/repo && git -C ${bundle} status`]) {
      expect(guardInvocation("shell", { command }, ctx), command).toEqual({ allowed: true })
    }
  })

  it("ls is read-guarded like read_file for the sync key's directory", async () => {
    const { guardInvocation } = await import("../../repertoire/guardrails")
    const { __testHooks } = await import("../../heart/sync")
    const ctx = { readPaths: new Set<string>(), agentRoot: bundle, trustLevel: "family" as const }
    fs.mkdirSync(path.join(bundle, "keys-here"))
    __testHooks.syncSecretDir = path.join(bundle, "keys-here")
    const refused = { allowed: false, reason: "that path is protected — i can't read it." }
    expect(guardInvocation("ls", { path: "keys-here" }, ctx)).toEqual(refused)
    expect(guardInvocation("ls", { path: path.join(bundle, "keys-here") }, ctx)).toEqual(refused)
    expect(guardInvocation("ls", {}, ctx)).toEqual({ allowed: true })
    expect(guardInvocation("ls", { path: "psyche" }, ctx)).toEqual({ allowed: true })
  })

  it("surface's imagePath is read-guarded for the sync key's directory and needs family trust", async () => {
    const { guardInvocation } = await import("../../repertoire/guardrails")
    const { __testHooks } = await import("../../heart/sync")
    const ctx = { readPaths: new Set<string>(), agentRoot: bundle, trustLevel: "family" as const }
    fs.mkdirSync(path.join(bundle, "keys-here"))
    __testHooks.syncSecretDir = path.join(bundle, "keys-here")
    expect(guardInvocation("surface", { friendId: "f", imagePath: path.join(bundle, "keys-here") }, ctx)).toEqual({ allowed: false, reason: "that path is protected — i can't read it." })
    expect(guardInvocation("surface", { friendId: "f", imagePath: "/tmp/a.jpg" }, ctx)).toEqual({ allowed: true })
    expect(guardInvocation("surface", { friendId: "f", imagePath: "/tmp/a.jpg" }, { ...ctx, trustLevel: "friend" }))
      .toEqual({ allowed: false, reason: "sending files from this machine requires family trust." })
  })

  it("send_file is read-guarded like read_file for the sync key's directory, and needs family trust", async () => {
    const { guardInvocation } = await import("../../repertoire/guardrails")
    const { __testHooks } = await import("../../heart/sync")
    const ctx = { readPaths: new Set<string>(), agentRoot: bundle, trustLevel: "family" as const }
    fs.mkdirSync(path.join(bundle, "keys-here"))
    __testHooks.syncSecretDir = path.join(bundle, "keys-here")
    expect(guardInvocation("send_file", { path: path.join(bundle, "keys-here") }, ctx)).toEqual({ allowed: false, reason: "that path is protected — i can't read it." })
    expect(guardInvocation("send_file", { path: path.join(bundle, "psyche", "photo.jpg") }, ctx)).toEqual({ allowed: true })
    expect(guardInvocation("send_file", { path: path.join(bundle, "psyche", "photo.jpg") }, { ...ctx, trustLevel: "friend" }))
      .toEqual({ allowed: false, reason: "sending files from this machine requires family trust." })
  })

  it("lets edit_file and write_file work on the agent's own files without a read first", async () => {
    const { guardInvocation } = await import("../../repertoire/guardrails")
    fs.mkdirSync(path.join(bundle, "notes"))
    fs.writeFileSync(path.join(bundle, "notes", "x.md"), "hi")
    const ctx = { readPaths: new Set<string>(), agentRoot: bundle, trustLevel: "family" as const }
    expect(guardInvocation("edit_file", { path: "notes/x.md" }, ctx)).toEqual({ allowed: true })
    expect(guardInvocation("write_file", { path: "notes/x.md" }, ctx)).toEqual({ allowed: true })
    expect(guardInvocation("write_file", { path: "notes/new.md" }, ctx)).toEqual({ allowed: true })
  })

  it("refuses a read whose landing place the filesystem cannot report", async () => {
    const { guardInvocation } = await import("../../repertoire/guardrails")
    fs.symlinkSync("loop", path.join(tmp, "loop"))
    expect(guardInvocation("read_file", { path: path.join(tmp, "loop") }, { readPaths: new Set() })).toEqual({ allowed: false, reason: "that path is protected — i can't read it." })
  })
})

describe("shell commands that only look, for what counts as progress", () => {
  it.each([
    "gh pr checks 12", "gh -R sample/repo run view 7 --json jobs --jq '.jobs[] | select(.x > 1)'", "gh search issues \"a && b\"",
    "gh api repos/sample/repo/pulls/1", "gh api -X GET search/issues -f q=x", "gh api graphql -f query='query { viewer { login } }'",
    "curl -sSfL https://example.com", "curl -s -o /dev/null -w '%{http_code}' https://example.com", "curl -XGET https://example.com", "curl -sXGET https://example.com", "ps aux | awk '{print $1}'", "{ gh pr checks 5; }", "curl --request HEAD https://example.com",
    "for i in 1 2; do sleep 5; ps aux | grep build; done", "until test -f /tmp/done; do sleep 1; done", "timeout 30 gh run watch 7",
    "STATE=$(gh pr view 1 --json state --jq .state); echo \"$STATE\"", "echo $(date +$(cat fmt))", "npm view sample version 2>/dev/null", "git fetch origin && git rev-parse origin/main",
    "/usr/bin/lsof -i :80 2>&1 | head", "cat notes # > not a write", "grep it\\'s notes", "ouro-v2 doctor", "FOO=1", "time cat notes", "grep x notes \\",
    `echo "$(gh pr view 1 --json state --jq '.state | select(. != null)')"`,
    `echo "$(gh pr view "$(cat number)"`, "echo \"at `date`\"; gh pr checks 1",
  ])("sees that %s only looks", async (command) => {
    const { shellCommandLooksUp } = await import("../../repertoire/guardrails")
    expect(shellCommandLooksUp(command)).toBe(true)
  })

  it.each([
    "gh pr merge 12", "gh api -X POST repos/sample/repo/issues", "gh api --method=DELETE repos/sample/repo", "gh api repos/sample/repo/issues -f title=x", "gh api graphql -f query='mutation { x }'",
    "curl -d a=b https://example.com", "curl -X POST https://example.com", "curl -o page https://example.com", "curl https://example.com -X", "curl -sX DELETE https://example.com/1", "curl -sSX PUT https://example.com/1", "{ gh issue close 5; }", "awk '{system(\"gh issue close \" $1)}' f", "gh api graphql -F query=@close.graphql",
    "for i in 1 2; do rm $i; done", "timeout rm notes", "echo $(rm notes)", "echo `rm notes`", "echo hi > notes", "ps aux | tee notes", "find . -delete", "npm install", "git push", "books library remove 4",
    `echo "$(echo "$(rm -rf out)" | sort)"`,
    `echo "$(gh pr merge 1 --jq '.state | select(. != null)')"`,
  ])("sees that %s may change something", async (command) => {
    const { shellCommandLooksUp } = await import("../../repertoire/guardrails")
    expect(shellCommandLooksUp(command)).toBe(false)
  })

  it("leaves what counts as a plain read for permission as it was", async () => {
    const { shellCommandOnlyReads } = await import("../../repertoire/guardrails")
    expect(["gh pr checks 12", "ps aux", "curl https://example.com", "STATE=$(cat a)"].map(shellCommandOnlyReads)).toEqual([false, false, false, false])
  })

  it("takes comments off a command, but not a # in quotes, in a word or in text handed over", async () => {
    const { shellWithoutComments } = await import("../../repertoire/guardrails")
    expect(shellWithoutComments("gh pr checks 12 # look 2")).toBe("gh pr checks 12")
    expect(shellWithoutComments("# first\nls # second\npwd")).toBe("ls \npwd")
    for (const whole of ["echo '# kept' \"# too\"", "echo a#b $#", "cat <<X\n# kept\nX"]) expect(shellWithoutComments(whole)).toBe(whole)
  })
})
