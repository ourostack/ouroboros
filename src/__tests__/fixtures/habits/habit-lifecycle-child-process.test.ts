import * as fs from "node:fs"

import Database from "better-sqlite3"
import { describe, expect, it, vi } from "vitest"

import {
  HABIT_LIFECYCLE_POLL_MS,
  HABIT_LIFECYCLE_TIMEOUT_MS,
  acquireHabitLifecycleLock,
  getHabitLifecyclePaths,
  publishNewHabitDefinition,
  publishHabitLifecycleReceipt,
  releaseHabitLifecycleLock,
  type HabitCancellationReceipt,
  type HabitLifecycleLease,
} from "../../../heart/habits/habit-lifecycle"

// The parent waits for the file to exist, so it must never exist half-written.
function writeResultAtomically(resultPath: string, content: string): void {
  const tmpPath = `${resultPath}.${process.pid}.tmp`
  fs.writeFileSync(tmpPath, content, "utf8")
  fs.renameSync(tmpPath, resultPath)
}

const childMode = process.env.HABIT_LIFECYCLE_CHILD_MODE

// The parent can have other children to start first, so this has to last as long as its test.
const PARENT_MS = 60_000

async function waitForParent(filePath: string): Promise<void> {
  await vi.waitFor(() => {
    if (!fs.existsSync(filePath)) throw new Error(`the parent never wrote ${filePath}`)
  }, { timeout: PARENT_MS, interval: 10 })
}

async function enterStartBarrier(): Promise<void> {
  const readyPath = process.env.HABIT_LIFECYCLE_CHILD_READY!
  const startPath = process.env.HABIT_LIFECYCLE_CHILD_START!
  fs.writeFileSync(readyPath, "ready\n", "utf8")
  await waitForParent(startPath)
}

function publicationRaceFs(): typeof fs {
  const precommitPath = process.env.HABIT_LIFECYCLE_CHILD_PRECOMMIT!
  const peerPrecommitPath = process.env.HABIT_LIFECYCLE_CHILD_PEER_PRECOMMIT!
  const adapter = Object.create(fs) as Record<string, unknown>
  adapter.linkSync = (...args: unknown[]) => {
    fs.writeFileSync(precommitPath, "precommit\n", "utf8")
    const startedAt = Date.now()
    const waitCell = new Int32Array(new SharedArrayBuffer(4))
    while (!fs.existsSync(peerPrecommitPath)) {
      if (Date.now() - startedAt >= PARENT_MS) throw new Error("habit lifecycle receipt precommit barrier timed out")
      Atomics.wait(waitCell, 0, 0, 10)
    }
    return Reflect.apply(fs.linkSync, fs, args)
  }
  return adapter as typeof fs
}

describe.skipIf(!childMode || !["lock", "abandon"].includes(childMode))(
  "habit lifecycle lock child process",
  () => {
    it("attempts, acquires, and either releases or abandons one real process lock", async () => {
      const resultPath = process.env.HABIT_LIFECYCLE_CHILD_RESULT!
      await enterStartBarrier()
      fs.writeFileSync(process.env.HABIT_LIFECYCLE_CHILD_ATTEMPTING!, "attempting\n", "utf8")
      const result = await acquireHabitLifecycleLock({
        agentRoot: process.env.HABIT_LIFECYCLE_CHILD_AGENT_ROOT!,
        habitId: process.env.HABIT_LIFECYCLE_CHILD_HABIT_ID!,
        operationId: process.env.HABIT_LIFECYCLE_CHILD_OPERATION_ID!,
      })
      expect(result.status).toBe("acquired")
      if (result.status !== "acquired") throw new Error(`lock was not acquired: ${result.status}`)
      writeResultAtomically(resultPath, JSON.stringify({ pid: process.pid, lease: result.lease }))
      if (childMode === "abandon") return

      await waitForParent(process.env.HABIT_LIFECYCLE_CHILD_RELEASE!)
      const releaseStartedAt = Date.now()
      while (!releaseHabitLifecycleLock(result.lease)) {
        if (Date.now() - releaseStartedAt >= HABIT_LIFECYCLE_TIMEOUT_MS) {
          throw new Error("habit lifecycle lock release timed out")
        }
        await new Promise((resolve) => setTimeout(resolve, HABIT_LIFECYCLE_POLL_MS))
      }
    })
  },
)

describe.skipIf(childMode !== "coordination")(
  "habit lifecycle coordination child process",
  () => {
    it("holds the process-death-safe owner mutation transaction", async () => {
      await enterStartBarrier()
      const paths = getHabitLifecyclePaths({
        agentRoot: process.env.HABIT_LIFECYCLE_CHILD_AGENT_ROOT!,
        habitId: process.env.HABIT_LIFECYCLE_CHILD_HABIT_ID!,
      })
      const database = new Database(paths.coordination)
      database.pragma("busy_timeout = 0")
      database.exec("BEGIN IMMEDIATE")
      fs.writeFileSync(process.env.HABIT_LIFECYCLE_CHILD_RESULT!, "held\n", "utf8")
      await waitForParent(process.env.HABIT_LIFECYCLE_CHILD_RELEASE!)
      // COMMIT needs exclusive access, so it must wait out a contender that still holds a read lock.
      database.pragma("busy_timeout = 5000")
      database.exec("COMMIT")
      database.close()
      expect(fs.existsSync(paths.coordination)).toBe(true)
    })
  },
)

describe.skipIf(childMode !== "receipt")(
  "habit lifecycle receipt child process",
  () => {
    it("races one immutable receipt publication at the no-clobber boundary", async () => {
      const resultPath = process.env.HABIT_LIFECYCLE_CHILD_RESULT!
      await enterStartBarrier()
      const lease = JSON.parse(process.env.HABIT_LIFECYCLE_CHILD_LEASE!) as HabitLifecycleLease
      const receipt = JSON.parse(process.env.HABIT_LIFECYCLE_CHILD_RECEIPT!) as HabitCancellationReceipt
      let outcome: string
      try {
        outcome = publishHabitLifecycleReceipt(
          lease,
          process.env.HABIT_LIFECYCLE_CHILD_EVIDENCE_HASH!,
          receipt,
          { fs: publicationRaceFs() },
        )
      } catch (error) {
        outcome = error instanceof Error && "code" in error ? String(error.code) : String(error)
      }
      writeResultAtomically(resultPath, JSON.stringify({ outcome }))
      expect(["published", "duplicate", "lifecycle_receipt_collision"]).toContain(outcome)
    })
  },
)

describe.skipIf(childMode !== "definition")(
  "habit definition publication child process",
  () => {
    it("races one new definition at the no-clobber boundary", async () => {
      const resultPath = process.env.HABIT_LIFECYCLE_CHILD_RESULT!
      await enterStartBarrier()
      let outcome: string
      try {
        outcome = publishNewHabitDefinition({
          agentRoot: process.env.HABIT_LIFECYCLE_CHILD_AGENT_ROOT!,
          habitId: process.env.HABIT_LIFECYCLE_CHILD_HABIT_ID!,
          bytes: process.env.HABIT_LIFECYCLE_CHILD_DEFINITION_BYTES!,
        }, { fs: publicationRaceFs() })
      } catch (error) {
        outcome = error instanceof Error && "code" in error ? String(error.code) : String(error)
      }
      writeResultAtomically(resultPath, JSON.stringify({ outcome }))
      expect(["published", "exists"]).toContain(outcome)
    })
  },
)
