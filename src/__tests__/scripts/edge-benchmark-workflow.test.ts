import { spawnSync } from "child_process"
import { existsSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "fs"
import { tmpdir } from "os"
import { delimiter, join } from "path"
import { describe, expect, it } from "vitest"

const workflow = readFileSync(".github/workflows/edge-benchmark.yml", "utf8")
const [pack, bench] = workflow.split("\n  bench:\n")
const step = (name: string) => pack.split(`      - name: ${name}\n`)[1].split("\n      - name:")[0]
const script = (name: string) => step(name).split("        run: |\n")[1].match(/^(?:          .*\n?)+/)![0]

// The workflow uses only string comparisons. Reject unrecognised expressions rather than executing YAML as JS.
function enabled(block: string, values: Record<string, string>) {
  const condition = block.match(/^\s*if: (.+)$/m)![1]
  const read = (operand: string) => operand.startsWith("'") ? operand.slice(1, -1) : values[operand]
  return condition.split(" || ").some((group) => group.split(" && ").every((comparison) => {
    const [, left, op, right] = comparison.match(/^(\S+) (==|!=) (\S+)$/)!
    if (read(left) === undefined || read(right) === undefined) throw new Error(comparison)
    return (read(left) === read(right)) === (op === "==")
  }))
}

function fingerprint(side: string, contents: string, status = 0, files = ["engine/lib.rs", "changes/fix.md"], count = files.length) {
  const dir = mkdtempSync(join(tmpdir(), "edge-pack-"))
  const output = join(dir, "output")
  try {
    writeFileSync(join(dir, "paths"), files.join("\0") + "\0")
    writeFileSync(join(dir, "git"), `#!/bin/sh
case "$1" in
  rev-parse) echo fixture ;;
  diff) cat "$RUNNER_TEMP/paths" ;;
  *) exit 1 ;;
esac
`, { mode: 0o755 })
    const run = (commands: string) => {
      const result = spawnSync("bash", ["-e", "-c", commands.replaceAll("${{ matrix.side }}", side)], {
        env: { ...process.env, PATH: dir + delimiter + process.env.PATH, RUNNER_TEMP: dir, GITHUB_OUTPUT: output,
          CONTENTS: contents, STATUS: String(status), CHANGED_FILES: String(count) },
      })
      const lines = existsSync(output) ? readFileSync(output, "utf8").trim().split("\n") : []
      return { status: result.status, digest: lines.find((line) => line.startsWith(`${side}=`)) ?? "", same: lines.includes("same=true") }
    }
    const packed = run('npm() { printf "%s" "$CONTENTS" > "$3/cli.tgz"; return "$STATUS"; }\n' + script("Pack"))
    if (packed.status !== 0) return packed
    const paths = "Check whether the pull request changes anything packed"
    const eligible = enabled(step(paths), { "matrix.side": side, "github.event_name": "pull_request" }) && run(script(paths)).same
    const digest = "Fingerprint the packed CLI"
    return enabled(step(digest), { "matrix.side": side, "steps.paths.outputs.same": String(eligible) }) ? run(script(digest)) : packed
  } finally {
    rmSync(dir, { recursive: true, force: true })
  }
}

describe("edge benchmark workflow", () => {
  it("lets main ask for one Mac at a time, and never drops a run that has started there", () => {
    const concurrency = workflow.split("\nconcurrency:\n")[1].split("\n\n")[0]
    const read = (key: string) => concurrency.match(new RegExp(`^  ${key}: (.+)$`, "m"))![1]
    const group = read("group").replace("${{ github.workflow }}-", "").replace(/^\$\{\{ | \}\}$/g, "")
    const inGroup = (event: string, number: string, run: string) => group.split(" || ").map((choice) => {
      const [value, when] = choice.split(" && ").reverse()
      if (when && !enabled(`if: ${when}`, { "github.event_name": event })) return ""
      return value.startsWith("'") ? value.slice(1, -1) : { "github.event.pull_request.number": number, "github.run_id": run }[value]!
    }).find(Boolean)
    expect(inGroup("push", "", "1")).toBe(inGroup("push", "", "2"))
    expect(inGroup("pull_request", "7", "1")).toBe(inGroup("pull_request", "7", "2"))
    expect(new Set([inGroup("push", "", "1"), inGroup("pull_request", "7", "1"), inGroup("pull_request", "8", "1"),
      inGroup("workflow_dispatch", "", "1"), inGroup("workflow_dispatch", "", "2")]).size).toBe(5)
    expect(read("cancel-in-progress")).toBe("${{ github.event_name == 'pull_request' }}")
  })

  it("only skips for matching packages of a pull request that changes nothing packed with both outputs", () => {
    expect(bench).toMatch(/^    needs: pack$/m)
    expect(pack).not.toContain("continue-on-error:")
    expect(pack).toContain("CHANGED_FILES: ${{ github.event.pull_request.changed_files }}")
    expect(bench).toContain("GATE: ${{ github.event_name == 'pull_request' && 'on' || 'off' }}")
    for (const side of ["base", "change"]) expect(pack).toContain(`${side}: \${{ steps.digest.outputs.${side} }}`)
    const measure = (event: string, base: string, change: string) => enabled(bench, {
      "github.event_name": event, "needs.pack.outputs.base": base, "needs.pack.outputs.change": change,
    })
    const digest = (side: string, data: string, paths?: string[], count?: number) => {
      const result = fingerprint(side, data, 0, paths, count)
      expect(result.status).toBe(0)
      if (!result.digest) return ""
      expect(result.digest).toMatch(new RegExp(`^${side}=[0-9a-f]{64}$`))
      return result.digest.split("=")[1]
    }
    const base = digest("base", "cli")
    const same = digest("change", "cli")
    expect(measure("pull_request", base, same)).toBe(false)
    expect(measure("pull_request", base, digest("change", "slower cli"))).toBe(true)
    expect(measure("pull_request", base, digest("change", "cli", ["engine/lib.rs", "src/heart/daemon/ouro-entry.ts"]))).toBe(true)
    expect(measure("pull_request", base, digest("change", "cli", ["engine/lib.rs"], 2))).toBe(true)
    for (const [before, after] of [["", same], [base, ""], ["", ""]]) expect(measure("pull_request", before, after)).toBe(true)
    for (const event of ["push", "workflow_dispatch", "merge_group"]) expect(measure(event, base, same)).toBe(true)
  })

  it("fails the pack job before emitting a digest when packing fails or produces an empty tarball", () => {
    expect(fingerprint("change", "partial", 7)).toMatchObject({ status: 7, digest: "" })
    for (const side of ["base", "change"]) expect(fingerprint(side, "")).toMatchObject({ status: 1, digest: "" })
  })
})
