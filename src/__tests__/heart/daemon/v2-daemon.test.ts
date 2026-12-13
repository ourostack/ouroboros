import * as fs from "fs"
import * as os from "os"
import * as path from "path"
import { afterEach, describe, expect, it, vi } from "vitest"

import { runOuroCli, type OuroCliDeps } from "../../../heart/daemon/daemon-cli"
import { findLiveV2Daemon } from "../../../heart/daemon/v2-daemon"

// A pid no process can have: Linux caps pids at 2^22 and macOS at 99998, so kill(pid, 0) answers ESRCH.
const EXITED_PID = 2147483647

const roots: string[] = []

function tempRoot(name = "AgentBundles"): string {
  const root = path.join(fs.mkdtempSync(path.join(os.tmpdir(), "ouro-v2-daemon-")), name)
  roots.push(path.dirname(root))
  return root
}

/** The descriptor ouro-v2 writes while it serves a bundle (engine/crates/ouro-daemon/src/control_api.rs). */
function writeDescriptor(bundleRoot: string, contents: unknown): void {
  fs.mkdirSync(path.join(bundleRoot, "state"), { recursive: true })
  fs.writeFileSync(path.join(bundleRoot, "state", "daemon.json"), typeof contents === "string" ? contents : JSON.stringify(contents))
}

function descriptor(pid: unknown): Record<string, unknown> {
  return { pid, addr: "127.0.0.1:18795", token: "token", agent: "slugger", started_at_ms: 1 }
}

function msgDeps(bundlesRoot: string): OuroCliDeps {
  return {
    socketPath: "/tmp/ouro-test.sock",
    bundlesRoot,
    sendCommand: vi.fn(async () => ({ ok: true, message: "queued message msg-1", data: { id: "msg-1" } })),
    startDaemonProcess: vi.fn(async () => ({ pid: 1 })),
    writeStdout: vi.fn(),
    checkSocketAlive: vi.fn(async () => true),
    cleanupStaleSocket: vi.fn(),
    fallbackPendingMessage: vi.fn(() => path.join(bundlesRoot, "slugger.ouro", "inbox", "pending.jsonl")),
  }
}

afterEach(() => {
  for (const root of roots.splice(0)) fs.rmSync(root, { recursive: true, force: true })
})

describe("findLiveV2Daemon", () => {
  it("finds the running process ouro-v2's descriptor names", () => {
    const bundleRoot = path.join(tempRoot(), "slugger.ouro")
    writeDescriptor(bundleRoot, descriptor(process.pid))
    expect(findLiveV2Daemon(bundleRoot)).toEqual({ pid: process.pid })
  })

  it("counts a running process that belongs to another user", () => {
    const bundleRoot = path.join(tempRoot(), "slugger.ouro")
    // pid 1 is the system's init process; signalling it as an ordinary user is refused with EPERM.
    writeDescriptor(bundleRoot, descriptor(1))
    expect(findLiveV2Daemon(bundleRoot)).toEqual({ pid: 1 })
  })

  it("finds nothing without a descriptor, with an unreadable one, or when its process has exited", () => {
    const bundlesRoot = tempRoot()
    expect(findLiveV2Daemon(path.join(bundlesRoot, "absent.ouro"))).toBeNull()
    const cases: Array<[string, unknown]> = [
      ["torn", "{\"pid\": 12"],
      ["null", "null"],
      ["no-pid", { addr: "127.0.0.1:1" }],
      ["text-pid", descriptor("4242")],
      ["zero-pid", descriptor(0)],
      ["negative-pid", descriptor(-4)],
      ["fractional-pid", descriptor(1.5)],
      ["exited", descriptor(EXITED_PID)],
    ]
    for (const [name, contents] of cases) {
      const bundleRoot = path.join(bundlesRoot, `${name}.ouro`)
      writeDescriptor(bundleRoot, contents)
      expect(findLiveV2Daemon(bundleRoot), name).toBeNull()
    }
  })
})

describe("ouro msg for an agent ouro-v2 serves", () => {
  it("refuses with runs-on-v2 and names the ouro-v2 command, queuing nothing", async () => {
    const bundlesRoot = tempRoot()
    const bundleRoot = path.join(bundlesRoot, "slugger.ouro")
    writeDescriptor(bundleRoot, descriptor(process.pid))
    const deps = msgDeps(bundlesRoot)

    const refusal = await runOuroCli(["msg", "--to", "slugger", "hi"], deps).catch((error: unknown) => error)

    expect(refusal).toBeInstanceOf(Error)
    expect((refusal as Error & { code?: string }).code).toBe("runs-on-v2")
    expect((refusal as Error).message).toBe([
      "slugger runs on ouro-v2, which doesn't read ouro msg's queue, so nothing was sent.",
      `Send it with ouro-v2, which prints slugger's reply: ouro-v2 run-turn --bundle ${bundleRoot} --message "<message>"`,
    ].join("\n"))
    expect(deps.sendCommand).not.toHaveBeenCalled()
    expect(deps.fallbackPendingMessage).not.toHaveBeenCalled()
    expect(fs.existsSync(path.join(bundleRoot, "inbox"))).toBe(false)
  })

  it("quotes a bundle path the shell would split", async () => {
    const bundlesRoot = tempRoot("Agent Bundles")
    const bundleRoot = path.join(bundlesRoot, "slugger.ouro")
    writeDescriptor(bundleRoot, descriptor(process.pid))

    await expect(runOuroCli(["msg", "--to", "slugger", "hi"], msgDeps(bundlesRoot)))
      .rejects.toThrow(`ouro-v2 run-turn --bundle '${bundleRoot}' --message "<message>"`)
  })

  it("still sends through the v1 daemon once ouro-v2's process has exited", async () => {
    const bundlesRoot = tempRoot()
    writeDescriptor(path.join(bundlesRoot, "slugger.ouro"), descriptor(EXITED_PID))
    const deps = msgDeps(bundlesRoot)

    await runOuroCli(["msg", "--to", "slugger", "hi"], deps)

    expect(deps.sendCommand).toHaveBeenCalledWith("/tmp/ouro-test.sock", expect.objectContaining({ kind: "message.send", to: "slugger", content: "hi" }))
  })
})
