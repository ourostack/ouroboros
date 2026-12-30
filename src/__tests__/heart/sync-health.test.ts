import { describe, it, expect, onTestFinished, vi } from "vitest"
import * as fs from "fs"
import * as os from "os"
import * as path from "path"
import { claimPending, getPrivateRuntimePendingDir, hasPendingMessages, queuePendingMessage } from "../../mind/pending"
import { tryAcquireSyncLockSync } from "../../heart/sync-lock"
import {
  checkBundleSyncHealth,
  describeSkippedFiles,
  describeSyncFailure,
  formatMegabytes,
  parseBundleSyncFailure,
  parseBundleSyncSkippedFiles,
  readBundleSyncHealth,
  summarizeSyncError,
  syncNoticeDir,
  type BundleSyncHealthRow,
} from "../../heart/sync-health"
import { queueBundleSyncNotices } from "../../heart/sync"

function makeBundles(records: Record<string, { pending?: unknown; skipped?: unknown }>): string {
  const bundlesRoot = fs.mkdtempSync(path.join(os.tmpdir(), "sync-health-"))
  for (const [agent, record] of Object.entries(records)) {
    const stateDir = path.join(bundlesRoot, `${agent}.ouro`, "state")
    fs.mkdirSync(stateDir, { recursive: true })
    if (record.pending !== undefined) fs.writeFileSync(path.join(stateDir, "pending-sync.json"), JSON.stringify(record.pending), "utf-8")
    if (record.skipped !== undefined) fs.writeFileSync(path.join(stateDir, "sync-skipped-files.json"), JSON.stringify(record.skipped), "utf-8")
  }
  return bundlesRoot
}

const MiB = 1024 * 1024

describe("readBundleSyncHealth", () => {
  it("reads a failing sync and its skipped files", () => {
    const bundlesRoot = makeBundles({
      ouroboros: {
        pending: {
          error: "Command failed: git push origin\nremote: error: GH001: Large files detected.",
          failedAt: "2026-10-10T00:00:00.000Z",
          firstFailedAt: "2026-06-21T22:00:00.000Z",
          consecutiveFailures: 5189,
          classification: "unknown",
          conflictFiles: [],
        },
        skipped: { updatedAt: "2026-10-10T00:00:00.000Z", limitBytes: 50 * MiB, files: [{ path: "arc/big.jsonl", bytes: 110 * MiB }] },
      },
    })

    expect(readBundleSyncHealth(path.join(bundlesRoot, "ouroboros.ouro"))).toEqual({
      failure: {
        error: "Command failed: git push origin\nremote: error: GH001: Large files detected.",
        classification: "unknown",
        firstFailedAt: "2026-06-21T22:00:00.000Z",
        lastFailedAt: "2026-10-10T00:00:00.000Z",
        consecutiveFailures: 5189,
      },
      skippedFiles: [{ path: "arc/big.jsonl", bytes: 110 * MiB }],
    })
    fs.rmSync(bundlesRoot, { recursive: true, force: true })
  })

  it("reads a healthy bundle as no failure and no skipped files", () => {
    const bundlesRoot = makeBundles({ slugger: {} })
    expect(readBundleSyncHealth(path.join(bundlesRoot, "slugger.ouro"))).toEqual({ failure: null, skippedFiles: [] })
    fs.rmSync(bundlesRoot, { recursive: true, force: true })
  })

  it("uses an injected reader", () => {
    const health = readBundleSyncHealth("/fake", {
      readFileSync: (p) => (p.endsWith("pending-sync.json") ? JSON.stringify({ error: "boom" }) : "not json"),
    })
    expect(health.failure).toEqual({
      error: "boom",
      classification: "unknown",
      firstFailedAt: "unknown",
      lastFailedAt: "unknown",
      consecutiveFailures: 1,
    })
    expect(health.skippedFiles).toEqual([])
  })
})

describe("parseBundleSyncFailure", () => {
  it("rejects values that are not failure records", () => {
    expect(parseBundleSyncFailure(null)).toBeNull()
    expect(parseBundleSyncFailure([])).toBeNull()
    expect(parseBundleSyncFailure({ sync: { enabled: true } })).toBeNull()
  })

  it("does not accept arbitrary stored text as a push diagnosis", () => {
    const error = "git push failed: unknown"
    const push = { firstFailedAt: "2026-12-25T08:12:00Z", consecutiveFailures: 2, cause: "unknown" }
    expect(parseBundleSyncFailure({ error, push: { ...push, cause: "untrusted remote text" } })?.push).toBeUndefined()
    expect(parseBundleSyncFailure({ error, push: { ...push, exitCode: "untrusted remote text" } })?.push).toEqual(push)
  })

  it("accepts the status shape with lastFailedAt", () => {
    expect(parseBundleSyncFailure({
      error: "e",
      classification: "auth-failed",
      lastFailedAt: "2026-10-01T00:00:00.000Z",
      consecutiveFailures: 0,
    })).toEqual({
      error: "e",
      classification: "auth-failed",
      firstFailedAt: "2026-10-01T00:00:00.000Z",
      lastFailedAt: "2026-10-01T00:00:00.000Z",
      consecutiveFailures: 1,
    })
  })
})

describe("parseBundleSyncSkippedFiles", () => {
  it("accepts a bare array and drops malformed entries", () => {
    expect(parseBundleSyncSkippedFiles([{ path: "a", bytes: 1 }, null, { path: "b" }, "c"])).toEqual([{ path: "a", bytes: 1 }])
  })

  it("returns nothing for a record without files", () => {
    expect(parseBundleSyncSkippedFiles({ files: "no" })).toEqual([])
    expect(parseBundleSyncSkippedFiles(undefined)).toEqual([])
  })
})

describe("sync health text", () => {
  it("summarizes the first non-empty line of a git error and caps its length", () => {
    expect(summarizeSyncError("\n  fatal: denied  \nmore")).toBe("fatal: denied")
    expect(summarizeSyncError("")).toBe("unknown")
    const long = summarizeSyncError("x".repeat(200))
    expect(long).toHaveLength(160)
    expect(long.endsWith("...")).toBe(true)
  })

  it("formats sizes in MiB", () => {
    expect(formatMegabytes(110 * MiB)).toBe("110.0 MiB")
  })

  it("describes a failure with its start date and attempt count", () => {
    expect(describeSyncFailure({
      error: "push rejected",
      classification: "unknown",
      firstFailedAt: "2026-06-21T22:00:00.000Z",
      lastFailedAt: "2026-10-10T00:00:00.000Z",
      consecutiveFailures: 3,
    })).toBe("sync failing since 2026-06-21T22:00:00.000Z (3 attempt(s)): push rejected")
  })

  it("lists up to three skipped files and counts the rest", () => {
    expect(describeSkippedFiles([{ path: "a", bytes: MiB }])).toBe("1 file(s) too large to sync left uncommitted: a (1.0 MiB)")
    const files = ["a", "b", "c", "d", "e"].map((name) => ({ path: name, bytes: MiB }))
    expect(describeSkippedFiles(files)).toBe(
      "5 file(s) too large to sync left uncommitted: a (1.0 MiB), b (1.0 MiB), c (1.0 MiB), and 2 more",
    )
  })
})

describe("checkBundleSyncHealth", () => {
  it("is ok when no sync-enabled bundle has a problem", () => {
    expect(checkBundleSyncHealth([
      { agent: "ouroboros", enabled: true },
      { agent: "slugger", enabled: true, skippedFiles: [] },
      { agent: "off", enabled: false, failure: { error: "x", classification: "unknown", firstFailedAt: "t", lastFailedAt: "t", consecutiveFailures: 1 } },
    ])).toEqual({ name: "bundle-sync", status: "ok", message: "bundle sync healthy" })
  })

  describe("private bundle sync notices", () => {
    const now = Date.parse("2026-12-25T10:26:00.000Z")
    const refusal = "git push failed: Permission denied (publickey).\nremote: do not quote this"

    function fixture() {
      const root = makeBundles({ agent: {}, other: {} })
      vi.setSystemTime(now)
      onTestFinished(() => {
        vi.useRealTimers()
        fs.rmSync(root, { recursive: true, force: true })
      })
      const agentRoot = path.join(root, "agent.ouro")
      const state = path.join(agentRoot, "state")
      const pending = syncNoticeDir(getPrivateRuntimePendingDir("agent", agentRoot))
      for (const agent of ["agent", "other"]) fs.mkdirSync(path.join(root, `${agent}.ouro`, ".git"))
      const row = { agent: "agent", enabled: true, gitInitialized: true, remoteUrl: "fake" }
      const failure = (error: string, age = 60_000, classification = "unknown") => ({
        error, classification, firstFailedAt: new Date(now - age).toISOString(),
        lastFailedAt: new Date(now).toISOString(), consecutiveFailures: 2,
      })
      const read = () => {
        const claim = claimPending(pending)
        claim.settle()
        return claim.messages.map((message) => message.content)
      }
      const check = (...rows: BundleSyncHealthRow[]) => {
        for (const current of rows) {
          if (current.failure) fs.writeFileSync(path.join(root, `${current.agent}.ouro`, "state", "pending-sync.json"), JSON.stringify(current.failure))
        }
        queueBundleSyncNotices(rows, root)
        return checkBundleSyncHealth(rows)
      }
      return { root, state, pending, row, failure, read, check }
    }

    it("waits out a transient outage but flags a repeated key refusal, once, without quoting stderr", () => {
      const { root, state, row, failure, read, check } = fixture()
      const refused = failure(refusal, 10_000)
      check(
        { ...row, failure: { ...refused, consecutiveFailures: 1 } },
        { ...row, agent: "other", enabled: false, failure: refused },
      )
      check({ ...row, failure: failure("git push failed: Connection refused") })
      fs.renameSync(path.join(state, "pending-sync.json"), path.join(state, "cleared"))
      check(row)
      expect(read()).toEqual([])
      check({ ...row, failure: refused })
      const notices = read()
      expect(notices).toEqual([expect.stringMatching(/less than a minute.*refused my SSH key/)])
      expect(notices[0]).not.toContain("do not quote")
      check({ ...row, failure: { ...refused, error: "git push timed out" } })
      expect(read()).toEqual([])
      expect(fs.existsSync(path.join(root, "other.ouro", "state", "pending"))).toBe(false)
    })

    it("keeps a prolonged outage distinct from a new incident and never infers recovery from an unreadable record", () => {
      const { state, row, failure, read, check } = fixture()
      const network = failure("git push failed: Could not resolve host", 15 * 60_000)
      check({ ...row, failure: network })
      expect(read()).toEqual([expect.stringMatching(/15 min.*couldn't reach the remote/)])
      fs.writeFileSync(path.join(state, "pending-sync.json"), "{")
      check(row)
      check({ ...row, failure: { ...network, firstFailedAt: "unknown" } })
      fs.unlinkSync(path.join(state, "pending-sync.json"))
      check({ ...row, remoteUrl: undefined })
      expect(read()).toEqual([])
      check({ ...row, failure: failure(refusal) })
      expect(read()).toEqual([expect.stringContaining("recovered"), expect.stringContaining("SSH key")])
    })

    it("does not infer a successful push from a restore or conflict record alone", () => {
      const { row, failure, read, check } = fixture()
      const restore = failure("incomplete", 0, "repair_restore_incomplete")
      const push = { firstFailedAt: new Date(now - 60 * 60_000).toISOString(), consecutiveFailures: 2, cause: "unknown" as const, exitCode: 128 }
      check({ ...row, failure: { ...restore, push } })
      const notices = read()
      expect(notices).toEqual([expect.stringContaining("exit code 128")])
      expect(notices[0]).not.toContain("ouro status")
      check({ ...row, failure: restore })
      check({ ...row, failure: failure("conflict", 0, "pull_rebase_conflict") })
      expect(read()).toEqual([])
    })

    it("ignores stale recoveries after publication, including when a newer push has already failed", () => {
      const { row, failure, read, check } = fixture()
      const restore = failure("incomplete", 0, "repair_restore_incomplete")
      const ended = { firstFailedAt: new Date(now - 120_000).toISOString(), consecutiveFailures: 2, cause: "key", recoveredAt: now - 90_000 }
      const interrupted = { ...restore, recoveredPushes: [null, { ...ended, consecutiveFailures: 1 }, ended] }
      check({ ...row, failure: interrupted })
      expect(read()).toEqual([expect.stringContaining("SSH key"), expect.stringContaining("pushes recovered")])
      check({ ...row, failure: interrupted })
      expect(read()).toEqual([])
      check({ ...row, failure: failure(refusal) })
      expect(read()).toEqual([expect.stringContaining("SSH key")])
      check({ ...row, failure: interrupted })
      expect(read()).toEqual([])
    })

    it("does not skip a queued recovery when a health check misses the remote and sees a new failure", () => {
      const { root, row, failure, read, check } = fixture()
      const restore = {
        ...failure("incomplete", 0, "repair_restore_incomplete"),
        recoveredPushes: [{ firstFailedAt: new Date(now - 3_600_000).toISOString(), consecutiveFailures: 2, cause: "network", recoveredAt: now - 120_000 }],
        push: { firstFailedAt: new Date(now - 60_000).toISOString(), consecutiveFailures: 2, cause: "key" as const },
      }
      check({ ...row, remoteUrl: undefined, failure: restore })
      queueBundleSyncNotices([{ ...row, failure: restore }], root)
      expect(read()).toEqual([expect.stringContaining("couldn't reach"), expect.stringContaining("pushes recovered"), expect.stringContaining("SSH key")])
    })

    it.each([
      ["push_rejected", "non-fast-forward", "branch moved ahead"],
      ["auth-failed", "Authentication failed", "refused authentication"],
      ["unknown", "remote: do not quote this", "ouro status"],
    ])("gives a safe reason for a persistent %s push while another agent's notice state is broken", (kind, reason, expected) => {
      const { root, row, failure, read, check } = fixture()
      fs.writeFileSync(path.join(root, "other.ouro", "state", "bundle-sync-notice.json"), "{}")
      const down = { ...row, failure: failure(`git push failed: ${reason}`, 60 * 60_000, kind) }
      check({ ...down, agent: "other" }, down)
      const notices = read()
      expect(notices).toEqual([expect.stringContaining(expected)])
      expect(notices[0]).not.toContain("do not quote")
    })

    it("does not treat sync advisories as heartbeat or continuation work", () => {
      const { root, row, failure, read, check } = fixture()
      const dir = getPrivateRuntimePendingDir("agent", path.join(root, "agent.ouro"))
      check({ ...row, failure: failure(refusal) })
      expect(hasPendingMessages(dir)).toBe(false)
      expect(read()).toEqual([expect.stringContaining("SSH key")])
      queuePendingMessage(dir, { from: "other", content: "work", timestamp: now })
      expect(hasPendingMessages(dir)).toBe(true)
    })

    it("skips an active writer and rechecks the record rather than publishing a stale discovery row", () => {
      const { root, state, row, failure, read, check } = fixture()
      const stale = { ...row, failure: failure(refusal) }
      const lock = tryAcquireSyncLockSync(path.dirname(state))
      if ("busy" in lock) throw new Error("unexpected sync lock")
      try {
        expect(check(stale).status).toBe("warn")
        expect(read()).toEqual([])
        fs.writeFileSync(path.join(state, "pending-sync.json"), JSON.stringify(failure("git commit failed")))
      } finally {
        lock.release()
      }
      queueBundleSyncNotices([stale], root)
      expect(read()).toEqual([])
    })

    it("resumes an interrupted publication and a crashed claim without repeating either edge after restart", async () => {
      const { root, state, pending, row, failure, read, check } = fixture()
      const down = { ...row, failure: failure(refusal) }
      // Fail after staging but before the cursor can be committed.
      fs.mkdirSync(path.dirname(pending), { recursive: true })
      fs.writeFileSync(pending, "unavailable")
      expect(check(down).status).toBe("warn")
      fs.unlinkSync(pending)
      vi.resetModules()
      const restarted = await import("../../heart/sync")
      restarted.queueBundleSyncNotices([down], root)
      const [file] = fs.readdirSync(pending)
      fs.renameSync(path.join(pending, file), path.join(pending, `${file}.claimed`))
      restarted.queueBundleSyncNotices([down], root)
      expect(read()).toEqual([expect.stringContaining("SSH key")])
      // A directory in the queue prevents only the final rename, after the recovery cursor is durable.
      const blocked = path.join(pending, `${now + 1}-bundle-sync.json`)
      fs.mkdirSync(blocked)
      fs.renameSync(path.join(state, "pending-sync.json"), path.join(state, "cleared"))
      restarted.queueBundleSyncNotices([row], root)
      fs.rmdirSync(blocked)
      vi.resetModules()
      const again = await import("../../heart/sync")
      again.queueBundleSyncNotices([row], root)
      expect(read()).toEqual([expect.stringContaining("recovered")])
      again.queueBundleSyncNotices([row], root)
      expect(read()).toEqual([])
    })
  })

  it("warns, naming each agent, when a sync is failing or files are skipped", () => {
    expect(checkBundleSyncHealth([
      {
        agent: "ouroboros",
        enabled: true,
        failure: { error: "push rejected", classification: "unknown", firstFailedAt: "2026-10-10T00:00:00.000Z", lastFailedAt: "2026-10-10T00:00:00.000Z", consecutiveFailures: 1 },
      },
      { agent: "slugger", enabled: true, skippedFiles: [{ path: "big.bin", bytes: 60 * MiB }] },
    ])).toEqual({
      name: "bundle-sync",
      status: "warn",
      message: "ouroboros: sync failing since 2026-10-10T00:00:00.000Z (1 attempt(s)): push rejected; "
        + "slugger: 1 file(s) too large to sync left uncommitted: big.bin (60.0 MiB)",
    })
  })
})
