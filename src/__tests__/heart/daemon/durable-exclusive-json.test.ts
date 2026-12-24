import * as fs from "node:fs"
import * as os from "node:os"
import * as path from "node:path"
import { afterEach, beforeEach, describe, expect, it } from "vitest"
import { durableExclusiveJson } from "../../../heart/daemon/scheduler-attestation"

const durableFs = { mkdirSync: fs.mkdirSync, openSync: fs.openSync, writeFileSync: fs.writeFileSync, fsyncSync: fs.fsyncSync, closeSync: fs.closeSync, linkSync: fs.linkSync, unlinkSync: fs.unlinkSync }

let root: string
beforeEach(() => { root = fs.mkdtempSync(path.join(os.tmpdir(), "durable-exclusive-json-")) })
afterEach(() => { fs.rmSync(root, { recursive: true, force: true }) })

/** The write that makes a scheduled habit run once: it either reaches the disk whole or fails, and never replaces a file. */
describe("durableExclusiveJson", () => {
  it("closes and removes the temporary receipt after a write failure", () => {
    const failure = Object.assign(new Error("write failed"), { code: "EIO" })
    expect(() => durableExclusiveJson(path.join(root, "receipt.json"), {}, { ...durableFs, writeFileSync: () => { throw failure } })).toThrow(failure)
  })

  it.each(["ENOENT", "EIO"])("handles temporary unlink %s during durable publication", (code) => {
    const failure = Object.assign(new Error("unlink failed"), { code })
    const deps = { ...durableFs, unlinkSync: (target: fs.PathLike) => {
      if (String(target).includes(".tmp-")) throw failure
      return fs.unlinkSync(target)
    } }
    if (code === "ENOENT") expect(() => durableExclusiveJson(path.join(root, "receipt.json"), {}, deps)).not.toThrow()
    else expect(() => durableExclusiveJson(path.join(root, "receipt.json"), {}, deps)).toThrow(failure)
  })

  it("fsyncs every newly created directory entry and the receipt directory after temporary cleanup", () => {
    const receiptPath = path.join(root, "new-parent", "new-child", "receipt.json")
    const descriptorPaths = new Map<number, string>()
    const events: string[] = []
    const deps = {
      ...durableFs,
      mkdirSync: ((target: fs.PathLike, options?: fs.MakeDirectoryOptions & { recursive?: false }) => {
        const existed = fs.existsSync(target)
        const result = fs.mkdirSync(target, options)
        if (!existed) events.push(`mkdir:${String(target)}`)
        return result
      }) as typeof fs.mkdirSync,
      openSync: ((target: fs.PathLike, flags: fs.OpenMode, mode?: fs.Mode) => {
        const descriptor = fs.openSync(target, flags, mode)
        descriptorPaths.set(descriptor, String(target))
        return descriptor
      }) as typeof fs.openSync,
      fsyncSync: (descriptor: number) => {
        events.push(`fsync:${descriptorPaths.get(descriptor)}`)
        fs.fsyncSync(descriptor)
      },
      unlinkSync: (target: fs.PathLike) => {
        events.push(`unlink:${String(target)}`)
        fs.unlinkSync(target)
      },
    }
    durableExclusiveJson(receiptPath, { ok: true }, deps)
    const parent = path.join(root, "new-parent")
    const child = path.join(parent, "new-child")
    expect(events).toContain(`fsync:${root}`)
    expect(events).toContain(`fsync:${parent}`)
    expect(events.filter((event) => event === `fsync:${child}`).length).toBeGreaterThanOrEqual(3)
    const unlinkIndex = events.findIndex((event) => event.startsWith("unlink:"))
    expect(events.slice(unlinkIndex + 1)).toContain(`fsync:${child}`)
  })

  it("propagates a non-collision mkdir race failure before publication", () => {
    const receiptPath = path.join(root, "missing", "receipt.json")
    const failure = Object.assign(new Error("mkdir retry failed"), { code: "EIO" })
    const target = path.dirname(receiptPath)
    let targetAttempts = 0
    const deps = { ...durableFs, mkdirSync: ((directory: fs.PathLike, options?: fs.MakeDirectoryOptions) => {
      if (String(directory) === target) {
        targetAttempts += 1
        if (targetAttempts === 1) throw Object.assign(new Error("parent missing"), { code: "ENOENT" })
        throw failure
      }
      return fs.mkdirSync(directory, options)
    }) as typeof fs.mkdirSync }
    expect(() => durableExclusiveJson(receiptPath, {}, deps)).toThrow(failure)
  })

  it("accepts a concurrent mkdir winner and rejects an impossible missing filesystem root", () => {
    const receiptPath = path.join(root, "raced", "receipt.json")
    const target = path.dirname(receiptPath)
    let targetAttempts = 0
    const racedDeps = { ...durableFs, mkdirSync: ((directory: fs.PathLike, options?: fs.MakeDirectoryOptions) => {
      if (String(directory) === target) {
        targetAttempts += 1
        if (targetAttempts === 1) throw Object.assign(new Error("parent missing"), { code: "ENOENT" })
        fs.mkdirSync(directory, options)
        throw Object.assign(new Error("concurrent creator won"), { code: "EEXIST" })
      }
      return fs.mkdirSync(directory, options)
    }) as typeof fs.mkdirSync }
    const missingRootDeps = { ...durableFs, mkdirSync: (() => { throw Object.assign(new Error("root missing"), { code: "ENOENT" }) }) as typeof fs.mkdirSync }
    expect(() => durableExclusiveJson(receiptPath, { ok: true }, racedDeps)).not.toThrow()
    expect(JSON.parse(fs.readFileSync(receiptPath, "utf8"))).toEqual({ ok: true })
    expect(() => durableExclusiveJson("/receipt.json", {}, missingRootDeps)).toThrow(/root missing/u)
  })

  it("never replaces a file already there", () => {
    const target = path.join(root, "receipt.json")
    durableExclusiveJson(target, { first: true })
    expect(() => durableExclusiveJson(target, { first: false })).toThrow(expect.objectContaining({ code: "EEXIST" }))
    expect(JSON.parse(fs.readFileSync(target, "utf8"))).toEqual({ first: true })
    expect(fs.readdirSync(root)).toEqual(["receipt.json"])
  })
})
