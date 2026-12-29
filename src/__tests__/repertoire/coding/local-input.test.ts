import { spawn } from "node:child_process"
import { afterEach, describe, expect, it } from "vitest"

import { CodingSessionManager } from "../../../repertoire/coding/manager"
import { spawnCodingProcess, type CodingProcess } from "../../../repertoire/coding/spawner"

/** Stands in for `claude` and `codex`: says what it was given once its input closes, asks, then waits or exits. */
const standIn = (stays: boolean): string => `
let given = ""
process.stdin.on("data", (chunk) => { given += chunk })
process.stdin.on("end", () => console.log("given " + given.length + "\\nstatus: NEEDS_REVIEW"))
${stays ? "setInterval(() => {}, 1000)" : ""}
`

describe("input for a local coding worker", () => {
  let manager: CodingSessionManager | undefined
  afterEach(() => { manager?.shutdown() })

  it.each([
    ["claude", true],
    ["codex", true],
    ["claude", false],
    ["codex", false],
  ] as const)("says %s can't be given an answer, and what to do instead (still running: %s)", async (runner, stays) => {
    manager = new CodingSessionManager({
      agentName: "tester",
      stateFilePath: "/nowhere/sessions.json",
      existsSync: () => false,
      writeFileSync: () => undefined,
      mkdirSync: () => undefined,
      spawnProcess: (request) => spawnCodingProcess(request, {
        spawnFn: () => spawn(process.execPath, ["-e", standIn(stays)], { stdio: ["pipe", "pipe", "pipe"] }) as CodingProcess,
      }),
    })
    const { id } = await manager.spawnSession({ runner, workdir: process.cwd(), prompt: "Ask which colour to use." })
    const asked = new Promise<void>((resolve) => {
      manager!.subscribe(id, (update) => { if (update.kind === (stays ? "waiting_input" : "completed")) resolve() })
    })
    await asked

    expect(manager.sendInput(id, "blue", () => null)).toEqual({
      ok: false,
      code: "input-closed",
      message: expect.stringMatching(/^Nothing was sent\. .*coding_tail.*coding_kill.*coding_spawn/),
    })
    expect(manager.getSession(id)?.status).toBe(stays ? "waiting_input" : "completed")
  })
})
