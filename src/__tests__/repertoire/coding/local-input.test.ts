import { spawn } from "node:child_process"
import { afterEach, describe, expect, it } from "vitest"

import { CodingSessionManager } from "../../../repertoire/coding/manager"
import { spawnCodingProcess, type CodingProcess } from "../../../repertoire/coding/spawner"

/** Stands in for `claude` and `codex`: says what it was given once its input closes, then asks and waits. */
const STAND_IN = `
let given = ""
process.stdin.on("data", (chunk) => { given += chunk })
process.stdin.on("end", () => console.log("given " + given.length + "\\nstatus: NEEDS_REVIEW"))
setInterval(() => {}, 1000)
`

describe("input for a local coding worker", () => {
  let manager: CodingSessionManager | undefined
  afterEach(() => { manager?.shutdown() })

  it.each(["claude", "codex"] as const)("says %s can't be given an answer, and what to do instead", async (runner) => {
    manager = new CodingSessionManager({
      agentName: "tester",
      stateFilePath: "/nowhere/sessions.json",
      existsSync: () => false,
      writeFileSync: () => undefined,
      mkdirSync: () => undefined,
      spawnProcess: (request) => spawnCodingProcess(request, {
        spawnFn: () => spawn(process.execPath, ["-e", STAND_IN], { stdio: ["pipe", "pipe", "pipe"] }) as CodingProcess,
      }),
    })
    const { id } = await manager.spawnSession({ runner, workdir: process.cwd(), prompt: "Ask which colour to use." })
    const asked = new Promise<void>((resolve) => {
      manager!.subscribe(id, (update) => { if (update.kind === "waiting_input") resolve() })
    })
    await asked

    expect(manager.sendInput(id, "blue", () => null)).toEqual({
      ok: false,
      code: "input-closed",
      message: expect.stringMatching(/^Nothing was sent\. .*coding_tail.*coding_kill.*coding_spawn/),
    })
    expect(manager.getSession(id)?.status).toBe("waiting_input")
  })
})
