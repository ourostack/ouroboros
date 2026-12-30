import * as fs from "fs"
import * as path from "path"
import { readJsonFile, writeJsonFile } from "../../arc/json-store"
import { emitNervesEvent } from "../../nerves/runtime"
import { dayOrTimeMs } from "../daemon/cadence"
import type { HabitFile } from "./habit-parser"

interface HabitRuntimeStateRecord {
  schemaVersion: 1
  name: string
  lastRun: string
  updatedAt: string
  activeOperationId: string | null
  latestRunId: string | null
  latestReceiptLocator: string | null
}

export interface HabitRuntimeCursorOptions {
  activeOperationId?: string | null
  latestRunId?: string | null
  latestReceiptLocator?: string | null
}

function habitRuntimeStateDir(agentRoot: string): string {
  return path.join(agentRoot, "state", "habits")
}

function isNonEmptyString(value: unknown): value is string {
  return typeof value === "string" && value.trim().length > 0
}

function nullableCursor(value: unknown): string | null {
  return isNonEmptyString(value) ? value.trim() : null
}

export function readHabitLastRun(agentRoot: string, habitName: string): string | null {
  const record = readJsonFile<Partial<HabitRuntimeStateRecord>>(habitRuntimeStateDir(agentRoot), habitName)
  return isNonEmptyString(record?.lastRun) ? record.lastRun : null
}

/**
 * The habit with what this machine knows of its runs. One that has never run and doesn't say when it was made counts
 * from its file's last change, so its first run can be caught up too.
 */
export function applyHabitRuntimeState(agentRoot: string, habit: HabitFile): HabitFile {
  const runtimeLastRun = readHabitLastRun(agentRoot, habit.name)
  if (runtimeLastRun === null) {
    if (habit.lastRun !== null || dayOrTimeMs(habit.created) !== null) return habit
    const file = fs.statSync(path.join(agentRoot, "habits", `${habit.name}.md`), { throwIfNoEntry: false })
    return file ? { ...habit, created: file.mtime.toISOString() } : habit
  }
  return { ...habit, lastRun: runtimeLastRun }
}

export function writeHabitLastRun(
  agentRoot: string,
  habitName: string,
  lastRun: string,
  updatedAt = lastRun,
  options: HabitRuntimeCursorOptions = {},
): void {
  const record: HabitRuntimeStateRecord = {
    schemaVersion: 1,
    name: habitName,
    lastRun,
    updatedAt,
    activeOperationId: nullableCursor(options.activeOperationId),
    latestRunId: nullableCursor(options.latestRunId),
    latestReceiptLocator: nullableCursor(options.latestReceiptLocator),
  }
  writeJsonFile(habitRuntimeStateDir(agentRoot), habitName, record)
  emitNervesEvent({
    component: "daemon",
    event: "daemon.habit_runtime_state_write",
    message: "wrote habit runtime state",
    meta: {
      agentRoot,
      habitName,
      lastRun,
      updatedAt,
      activeOperationId: record.activeOperationId,
      latestRunId: record.latestRunId,
      latestReceiptLocator: record.latestReceiptLocator,
    },
  })
}

export function recordHabitRun(
  agentRoot: string,
  habitName: string,
  lastRun: string,
  options: { definitionPath?: string } & HabitRuntimeCursorOptions = {},
): void {
  writeHabitLastRun(agentRoot, habitName, lastRun, lastRun, options)
  // Runtime cursor state is the sole authority for lastRun. Definition files
  // are lifecycle-owned and must never be opportunistically rewritten from a
  // run-completion path, even for legacy-field cleanup.
}
