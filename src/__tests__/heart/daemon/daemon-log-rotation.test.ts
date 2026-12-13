import * as fs from "fs"
import * as os from "os"
import * as path from "path"
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest"

import {
  SMALL_DISK_DAEMON_LOG_KEEP,
  SMALL_DISK_DAEMON_LOG_MAX_BYTES,
  STANDARD_DAEMON_LOG_KEEP,
  STANDARD_DAEMON_LOG_MAX_BYTES,
  readVolumeTotalBytes,
  resolveDaemonLogRotationPolicy,
  rotateDaemonStdioLogs,
} from "../../../heart/daemon/daemon-log-rotation"
import { registerGlobalLogSink, type LogEvent } from "../../../nerves"

function captureRotationEvents(): { events: LogEvent[]; stop: () => void } {
  const events: LogEvent[] = []
  const stop = registerGlobalLogSink((entry: LogEvent) => {
    if (entry.event.startsWith("daemon.stdout_log_")) events.push(entry)
  })
  return { events, stop }
}

function makeTempDir(prefix: string): string {
  return fs.mkdtempSync(path.join(os.tmpdir(), prefix))
}

describe("readVolumeTotalBytes & resolveDaemonLogRotationPolicy", () => {
  it("detects small-disk volumes below 2 GiB and lowers cap and keep count", () => {
    const smallStatfs = () => ({ blocks: 120_000, bsize: 4096 }) // ~491 MB
    expect(readVolumeTotalBytes("/fake", smallStatfs)).toBe(120_000 * 4096)

    const policy = resolveDaemonLogRotationPolicy("/fake", { io: { statfsSync: smallStatfs } })
    expect(policy).toEqual({
      maxBytes: SMALL_DISK_DAEMON_LOG_MAX_BYTES,
      keep: SMALL_DISK_DAEMON_LOG_KEEP,
      smallDisk: true,
      totalBytes: 120_000 * 4096,
    })
  })

  it("uses standard cap and keep count on volumes at or above 2 GiB", () => {
    const largeStatfs = () => ({ blocks: 1_000_000, bsize: 4096 }) // ~4.1 GB
    const policy = resolveDaemonLogRotationPolicy("/fake", { io: { statfsSync: largeStatfs } })
    expect(policy).toEqual({
      maxBytes: STANDARD_DAEMON_LOG_MAX_BYTES,
      keep: STANDARD_DAEMON_LOG_KEEP,
      smallDisk: false,
      totalBytes: 1_000_000 * 4096,
    })
  })

  it("falls back to standard policy when statfs fails or returns non-positive values", () => {
    expect(readVolumeTotalBytes("/fake", () => { throw new Error("ENOSYS") })).toBeNull()
    expect(readVolumeTotalBytes("/fake", () => ({ blocks: 0, bsize: 4096 }))).toBeNull()
    expect(readVolumeTotalBytes("/fake", () => ({ blocks: 100, bsize: 0 }))).toBeNull()

    const policy = resolveDaemonLogRotationPolicy("/fake", {
      io: { statfsSync: () => { throw new Error("ENOSYS") } },
    })
    expect(policy).toEqual({
      maxBytes: STANDARD_DAEMON_LOG_MAX_BYTES,
      keep: STANDARD_DAEMON_LOG_KEEP,
      smallDisk: false,
      totalBytes: null,
    })
  })

  it("honors explicit maxBytes, keep, and smallDiskThresholdBytes overrides", () => {
    const policy = resolveDaemonLogRotationPolicy("/fake", {
      maxBytes: 1024,
      keep: -2,
      smallDiskThresholdBytes: 100,
      io: { statfsSync: () => ({ blocks: 10, bsize: 5 }) },
    })
    expect(policy).toEqual({ maxBytes: 1024, keep: 0, smallDisk: true, totalBytes: 50 })
  })

  it("reads real filesystem volume size by default", () => {
    const dir = makeTempDir("daemon-log-statfs-")
    try {
      const total = readVolumeTotalBytes(dir)
      expect(typeof total).toBe("number")
      expect(total!).toBeGreaterThan(0)
      const policy = resolveDaemonLogRotationPolicy(dir)
      expect(policy.totalBytes).toBe(total)
    } finally {
      fs.rmSync(dir, { recursive: true, force: true })
    }
  })
})

describe("rotateDaemonStdioLogs", () => {
  let dir: string
  beforeEach(() => { dir = makeTempDir("daemon-log-rotate-") })
  afterEach(() => { fs.rmSync(dir, { recursive: true, force: true }) })

  it("rotates stdout and stderr past cap via copy-and-truncate while preserving the open O_APPEND inode", () => {
    const stdoutPath = path.join(dir, "ouro-daemon-stdout.log")
    const stderrPath = path.join(dir, "ouro-daemon-stderr.log")
    const fd = fs.openSync(stdoutPath, "a")
    try {
      const firstBatch = "line-one\n".repeat(40)
      fs.writeSync(fd, firstBatch)
      fs.writeFileSync(stderrPath, "err-one\n".repeat(40))
      const inodeBefore = fs.statSync(stdoutPath).ino

      const capture = captureRotationEvents()
      let result: ReturnType<typeof rotateDaemonStdioLogs>
      try {
        result = rotateDaemonStdioLogs({
          logsDir: dir,
          maxBytes: 100,
          keep: 2,
          io: { statfsSync: () => ({ blocks: 1_000_000, bsize: 4096 }) },
        })
      } finally {
        capture.stop()
      }

      expect(result.rotated).toBe(2)
      expect(result.skipped).toBe(0)
      expect(result.failed).toBe(0)
      expect(result.bytesTruncated).toBe(Buffer.byteLength(firstBatch) + Buffer.byteLength("err-one\n".repeat(40)))
      expect(fs.statSync(stdoutPath).ino).toBe(inodeBefore)
      expect(fs.readFileSync(stdoutPath, "utf8")).toBe("")
      expect(fs.readFileSync(`${stdoutPath}.1`, "utf8")).toBe(firstBatch)
      expect(fs.readFileSync(stderrPath, "utf8")).toBe("")
      expect(fs.readFileSync(`${stderrPath}.1`, "utf8")).toBe("err-one\n".repeat(40))

      // Subsequent writes through the already-open O_APPEND fd land at offset 0 of the truncated file.
      fs.writeSync(fd, "after-rotate\n")
      expect(fs.readFileSync(stdoutPath, "utf8")).toBe("after-rotate\n")

      // Telemetry is counts-only and never leaks filesystem paths.
      const rotatedEvents = capture.events.filter((e) => e.event === "daemon.stdout_log_rotated")
      expect(rotatedEvents).toHaveLength(1)
      expect(rotatedEvents[0].meta).toEqual({
        rotated: 2,
        bytesTruncated: result.bytesTruncated,
        failed: 0,
        smallDisk: false,
        maxBytes: 100,
        keep: 2,
      })
      expect(JSON.stringify(rotatedEvents)).not.toContain(dir)
    } finally {
      fs.closeSync(fd)
    }
  })

  it("shifts backups up to the keep count and drops older generations", () => {
    const stdoutPath = path.join(dir, "ouro-daemon-stdout.log")
    const run = () => rotateDaemonStdioLogs({ logsDir: dir, maxBytes: 10, keep: 2 })

    fs.writeFileSync(stdoutPath, "gen-one-content")
    expect(run().rotated).toBe(1)
    expect(fs.readFileSync(`${stdoutPath}.1`, "utf8")).toBe("gen-one-content")
    expect(fs.existsSync(`${stdoutPath}.2`)).toBe(false)

    fs.writeFileSync(stdoutPath, "gen-two-content")
    expect(run().rotated).toBe(1)
    expect(fs.readFileSync(`${stdoutPath}.1`, "utf8")).toBe("gen-two-content")
    expect(fs.readFileSync(`${stdoutPath}.2`, "utf8")).toBe("gen-one-content")

    fs.writeFileSync(stdoutPath, "gen-three-content")
    expect(run().rotated).toBe(1)
    expect(fs.readFileSync(`${stdoutPath}.1`, "utf8")).toBe("gen-three-content")
    expect(fs.readFileSync(`${stdoutPath}.2`, "utf8")).toBe("gen-two-content")
    expect(fs.existsSync(`${stdoutPath}.3`)).toBe(false)
  })

  it("truncates in place without creating backups when keep is 0", () => {
    const stdoutPath = path.join(dir, "ouro-daemon-stdout.log")
    fs.writeFileSync(stdoutPath, "truncate-only-content")

    const result = rotateDaemonStdioLogs({ logsDir: dir, maxBytes: 5, keep: 0 })

    expect(result.rotated).toBe(1)
    expect(fs.readFileSync(stdoutPath, "utf8")).toBe("")
    expect(fs.existsSync(`${stdoutPath}.1`)).toBe(false)
  })

  it("skips files under cap and missing files without emitting rotation events", () => {
    const stdoutPath = path.join(dir, "ouro-daemon-stdout.log")
    fs.writeFileSync(stdoutPath, "small")

    const capture = captureRotationEvents()
    let result: ReturnType<typeof rotateDaemonStdioLogs>
    try {
      result = rotateDaemonStdioLogs({ logsDir: dir, maxBytes: 1024, keep: 1 })
    } finally {
      capture.stop()
    }

    expect(result.rotated).toBe(0)
    expect(result.skipped).toBe(2)
    expect(result.failed).toBe(0)
    expect(fs.readFileSync(stdoutPath, "utf8")).toBe("small")
    expect(capture.events).toHaveLength(0)
  })

  it("resolves default logsDir from homeDir and handles missing or symlinked logs directories", () => {
    const missing = rotateDaemonStdioLogs({ homeDir: dir })
    expect(missing).toMatchObject({ rotated: 0, skipped: 0, failed: 0, bytesTruncated: 0 })

    const realTarget = makeTempDir("daemon-log-real-")
    const linkDir = path.join(dir, "logs-link")
    fs.symlinkSync(realTarget, linkDir)
    try {
      fs.writeFileSync(path.join(realTarget, "ouro-daemon-stdout.log"), "x".repeat(200))
      const viaLink = rotateDaemonStdioLogs({ logsDir: linkDir, maxBytes: 50, keep: 1 })
      expect(viaLink).toMatchObject({ rotated: 0, skipped: 0, failed: 0 })
      expect(fs.readFileSync(path.join(realTarget, "ouro-daemon-stdout.log"), "utf8")).toBe("x".repeat(200))
    } finally {
      fs.rmSync(realTarget, { recursive: true, force: true })
    }

    // Regular file passed as logsDir is ignored safely.
    const notADir = path.join(dir, "file-not-dir")
    fs.writeFileSync(notADir, "nope")
    expect(rotateDaemonStdioLogs({ logsDir: notADir, maxBytes: 10, keep: 1 })).toMatchObject({ rotated: 0, skipped: 0, failed: 0 })
  })

  it("never follows symlinks, directories, or hardlinks, and refuses symlink backup slots", () => {
    const outside = path.join(dir, "outside.txt")
    fs.writeFileSync(outside, "do-not-touch-".repeat(20))

    // Symlinked stdout log + hardlinked stderr log.
    const stdoutLink = path.join(dir, "ouro-daemon-stdout.log")
    const stderrHardlink = path.join(dir, "ouro-daemon-stderr.log")
    fs.symlinkSync(outside, stdoutLink)
    fs.linkSync(outside, stderrHardlink)

    const skippedResult = rotateDaemonStdioLogs({ logsDir: dir, maxBytes: 10, keep: 1 })
    expect(skippedResult).toMatchObject({ rotated: 0, skipped: 2, failed: 0 })
    expect(fs.readFileSync(outside, "utf8")).toBe("do-not-touch-".repeat(20))

    // Directory at stdout log path is skipped.
    fs.unlinkSync(stdoutLink)
    fs.mkdirSync(stdoutLink)
    expect(rotateDaemonStdioLogs({ logsDir: dir, maxBytes: 10, keep: 1 })).toMatchObject({ rotated: 0, skipped: 2, failed: 0 })

    // Symlink at backup slot .1 refuses to overwrite target and records failure.
    fs.rmSync(stdoutLink, { recursive: true, force: true })
    fs.unlinkSync(stderrHardlink)
    fs.writeFileSync(stdoutLink, "real-log-data".repeat(20))
    fs.symlinkSync(outside, `${stdoutLink}.1`)

    const capture = captureRotationEvents()
    let failResult: ReturnType<typeof rotateDaemonStdioLogs>
    try {
      failResult = rotateDaemonStdioLogs({ logsDir: dir, maxBytes: 10, keep: 2 })
    } finally {
      capture.stop()
    }

    expect(failResult).toMatchObject({ rotated: 0, failed: 1 })
    expect(fs.readFileSync(outside, "utf8")).toBe("do-not-touch-".repeat(20))
    expect(fs.readFileSync(stdoutLink, "utf8")).toBe("real-log-data".repeat(20))
    expect(capture.events.some((e) => e.event === "daemon.stdout_log_rotation_error" && e.meta?.errorCode === "EPERM")).toBe(true)

    // Non-file backup slot .2 refuses shift and records failure.
    fs.unlinkSync(`${stdoutLink}.1`)
    fs.writeFileSync(`${stdoutLink}.1`, "backup-1")
    fs.mkdirSync(`${stdoutLink}.2`)
    const shiftFail = rotateDaemonStdioLogs({ logsDir: dir, maxBytes: 10, keep: 2 })
    expect(shiftFail).toMatchObject({ rotated: 0, failed: 1 })
  })

  it("truncates in place on ENOSPC during copy so a full volume can recover, and preserves log on other errors", () => {
    const stdoutPath = path.join(dir, "ouro-daemon-stdout.log")
    fs.writeFileSync(stdoutPath, "oversized-on-full-disk")

    const enospc = Object.assign(new Error("no space left on device"), { code: "ENOSPC" })
    const recovered = rotateDaemonStdioLogs({
      logsDir: dir,
      maxBytes: 5,
      keep: 1,
      io: {
        copyFileSync: () => { throw enospc },
        rmSync: () => { throw new Error("cleanup failed") },
      },
    })
    expect(recovered.rotated).toBe(1)
    expect(recovered.failed).toBe(0)
    expect(fs.readFileSync(stdoutPath, "utf8")).toBe("")

    // Non-ENOSPC failure (and unknown error without code) leaves the log untouched and emits warning.
    fs.writeFileSync(stdoutPath, "keep-me-on-permission-error")
    const capture = captureRotationEvents()
    let permFail: ReturnType<typeof rotateDaemonStdioLogs>
    try {
      permFail = rotateDaemonStdioLogs({
        logsDir: dir,
        maxBytes: 5,
        keep: 1,
        io: { copyFileSync: () => { throw new Error("boom without code") } },
      })
    } finally {
      capture.stop()
    }
    expect(permFail).toMatchObject({ rotated: 0, failed: 1 })
    expect(fs.readFileSync(stdoutPath, "utf8")).toBe("keep-me-on-permission-error")
    expect(capture.events.some((e) => e.event === "daemon.stdout_log_rotation_error" && e.meta?.errorCode === "unknown")).toBe(true)

    // Failure inspecting logsDir itself (non-ENOENT) emits warning and returns cleanly.
    const eacces = Object.assign(new Error("permission denied"), { code: "EACCES" })
    const dirFail = rotateDaemonStdioLogs({
      logsDir: dir,
      io: { lstatSync: () => { throw eacces } },
    })
    expect(dirFail).toMatchObject({ rotated: 0, skipped: 0, failed: 1 })
  })
})
