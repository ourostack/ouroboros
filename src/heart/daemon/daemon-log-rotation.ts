import * as fs from "fs"
import * as path from "path"
import { emitNervesEvent } from "../../nerves/runtime"
import { getOuroCliHome } from "../versioning/ouro-version-manager"

/**
 * Daemon-owned copy-and-truncate rotation for `~/.ouro-cli/daemon/logs/ouro-daemon-stdout.log`
 * and `ouro-daemon-stderr.log`.
 *
 * Supervisors such as launchd (`StandardOutPath`), systemd (`StandardOutput=append:...`),
 * and SysV (`>>... 2>&1`) hold open `O_APPEND` file descriptors on the log inode for the
 * lifetime of the daemon. Renaming the active file would leave the open descriptor writing
 * to the renamed file forever; copying to a backup and truncating in place preserves the
 * inode and shrinks the file immediately on every platform.
 */

export const DAEMON_STDIO_LOG_FILES = [
  "ouro-daemon-stdout.log",
  "ouro-daemon-stderr.log",
] as const

/** Standard per-file cap on normal disks (20 MiB). */
export const STANDARD_DAEMON_LOG_MAX_BYTES = 20 * 1024 * 1024
/** Standard rotated backups kept per stream (.1, .2). */
export const STANDARD_DAEMON_LOG_KEEP = 2

/** Volumes smaller than 2 GiB use the tighter small-disk log cap. */
export const SMALL_DISK_THRESHOLD_BYTES = 2 * 1024 * 1024 * 1024
/** Small-disk per-file cap (5 MiB, matching the SysV wrapper). */
export const SMALL_DISK_DAEMON_LOG_MAX_BYTES = 5 * 1024 * 1024
/** Small-disk rotated backups kept per stream (.1). */
export const SMALL_DISK_DAEMON_LOG_KEEP = 1

/** How often the running daemon checks its stdio logs for rotation (5 minutes). */
export const DAEMON_STDIO_LOG_ROTATION_INTERVAL_MS = 5 * 60_000

export interface DaemonLogRotationPolicy {
  maxBytes: number
  keep: number
  smallDisk: boolean
  totalBytes: number | null
}

export interface DaemonLogRotationIo {
  lstatSync: (filePath: string) => Pick<fs.Stats, "isFile" | "isDirectory" | "isSymbolicLink" | "size" | "nlink">
  copyFileSync: (src: string, dest: string) => void
  renameSync: (oldPath: string, newPath: string) => void
  truncateSync: (filePath: string, len: number) => void
  rmSync: (filePath: string, options?: fs.RmOptions) => void
  statfsSync: (dir: string) => Pick<fs.StatsFs, "blocks" | "bsize">
}

export interface RotateDaemonStdioLogsOptions {
  logsDir?: string
  homeDir?: string
  maxBytes?: number
  keep?: number
  smallDiskThresholdBytes?: number
  io?: Partial<DaemonLogRotationIo>
}

export interface RotateDaemonStdioLogsResult {
  rotated: number
  skipped: number
  failed: number
  bytesTruncated: number
  policy: DaemonLogRotationPolicy
}

function errorCodeOf(error: unknown): string {
  const code = (error as NodeJS.ErrnoException | null)?.code
  return typeof code === "string" && code.length > 0 ? code : "unknown"
}

function lstatOptional(
  filePath: string,
  lstatSync: DaemonLogRotationIo["lstatSync"],
): ReturnType<DaemonLogRotationIo["lstatSync"]> | null {
  try {
    return lstatSync(filePath)
  } catch (error) {
    if (errorCodeOf(error) === "ENOENT") return null
    throw error
  }
}

/** Total size in bytes of the volume holding `dir`, or null when unreadable. */
export function readVolumeTotalBytes(
  dir: string,
  statfs: (dir: string) => Pick<fs.StatsFs, "blocks" | "bsize"> = fs.statfsSync,
): number | null {
  try {
    const { blocks, bsize } = statfs(dir)
    if (!(blocks > 0) || !(bsize > 0)) return null
    return blocks * bsize
  } catch {
    return null
  }
}

export function resolveDaemonLogRotationPolicy(
  logsDir: string,
  options: Pick<RotateDaemonStdioLogsOptions, "maxBytes" | "keep" | "smallDiskThresholdBytes" | "io"> = {},
): DaemonLogRotationPolicy {
  const threshold = options.smallDiskThresholdBytes ?? SMALL_DISK_THRESHOLD_BYTES
  const totalBytes = readVolumeTotalBytes(logsDir, options.io?.statfsSync ?? fs.statfsSync)
  const smallDisk = totalBytes !== null && totalBytes < threshold
  const maxBytes = options.maxBytes ?? (smallDisk ? SMALL_DISK_DAEMON_LOG_MAX_BYTES : STANDARD_DAEMON_LOG_MAX_BYTES)
  const keep = Math.max(0, Math.floor(options.keep ?? (smallDisk ? SMALL_DISK_DAEMON_LOG_KEEP : STANDARD_DAEMON_LOG_KEEP)))
  return { maxBytes, keep, smallDisk, totalBytes }
}

function assertBackupSlotSafe(slotPath: string, io: DaemonLogRotationIo): void {
  const slotStat = lstatOptional(slotPath, io.lstatSync)
  if (slotStat && (slotStat.isSymbolicLink() || !slotStat.isFile())) {
    const err = new Error("refusing to overwrite non-regular backup slot") as NodeJS.ErrnoException
    err.code = "EPERM"
    throw err
  }
}

function copyAndTruncateFile(filePath: string, keep: number, io: DaemonLogRotationIo): void {
  if (keep === 0) {
    io.truncateSync(filePath, 0)
    return
  }

  const tmpPath = `${filePath}.tmp-${process.pid}`
  try {
    io.copyFileSync(filePath, tmpPath)
    for (let gen = keep - 1; gen >= 1; gen -= 1) {
      const fromPath = `${filePath}.${gen}`
      const toPath = `${filePath}.${gen + 1}`
      const fromStat = lstatOptional(fromPath, io.lstatSync)
      if (fromStat && !fromStat.isSymbolicLink() && fromStat.isFile()) {
        assertBackupSlotSafe(toPath, io)
        io.renameSync(fromPath, toPath)
      }
    }
    const firstBackup = `${filePath}.1`
    assertBackupSlotSafe(firstBackup, io)
    io.renameSync(tmpPath, firstBackup)
    io.truncateSync(filePath, 0)
  } catch (error) {
    try {
      io.rmSync(tmpPath, { force: true })
    } catch {
      // Best-effort cleanup of temp file.
    }
    // If the disk is already too full to copy the oversized log, still
    // truncate in place so the volume can recover instead of staying stuck full.
    if (errorCodeOf(error) === "ENOSPC") {
      io.truncateSync(filePath, 0)
      return
    }
    throw error
  }
}

export function rotateDaemonStdioLogs(options: RotateDaemonStdioLogsOptions = {}): RotateDaemonStdioLogsResult {
  const logsDir = options.logsDir ?? path.join(getOuroCliHome(options.homeDir), "daemon", "logs")
  const io: DaemonLogRotationIo = {
    lstatSync: fs.lstatSync,
    copyFileSync: fs.copyFileSync,
    renameSync: fs.renameSync,
    truncateSync: fs.truncateSync,
    rmSync: fs.rmSync,
    statfsSync: fs.statfsSync,
    ...options.io,
  }
  const policy = resolveDaemonLogRotationPolicy(logsDir, { ...options, io })

  let dirStat: ReturnType<DaemonLogRotationIo["lstatSync"]> | null
  try {
    dirStat = lstatOptional(logsDir, io.lstatSync)
  } catch (error) {
    emitNervesEvent({
      level: "warn",
      component: "daemon",
      event: "daemon.stdout_log_rotation_error",
      message: "failed to inspect daemon logs directory for stdio rotation",
      meta: { errorCode: errorCodeOf(error) },
    })
    return { rotated: 0, skipped: 0, failed: 1, bytesTruncated: 0, policy }
  }

  if (!dirStat || dirStat.isSymbolicLink() || !dirStat.isDirectory()) {
    return { rotated: 0, skipped: 0, failed: 0, bytesTruncated: 0, policy }
  }

  let rotated = 0
  let skipped = 0
  let failed = 0
  let bytesTruncated = 0

  for (const fileName of DAEMON_STDIO_LOG_FILES) {
    const filePath = path.join(logsDir, fileName)
    try {
      const stat = lstatOptional(filePath, io.lstatSync)
      if (!stat || stat.isSymbolicLink() || !stat.isFile() || stat.nlink !== 1 || stat.size < policy.maxBytes) {
        skipped += 1
        continue
      }
      copyAndTruncateFile(filePath, policy.keep, io)
      rotated += 1
      bytesTruncated += stat.size
    } catch (error) {
      failed += 1
      emitNervesEvent({
        level: "warn",
        component: "daemon",
        event: "daemon.stdout_log_rotation_error",
        message: "failed to rotate daemon stdio log",
        meta: { errorCode: errorCodeOf(error) },
      })
    }
  }

  if (rotated > 0) {
    emitNervesEvent({
      component: "daemon",
      event: "daemon.stdout_log_rotated",
      message: "rotated daemon stdio logs",
      meta: {
        rotated,
        bytesTruncated,
        failed,
        smallDisk: policy.smallDisk,
        maxBytes: policy.maxBytes,
        keep: policy.keep,
      },
    })
  }

  return { rotated, skipped, failed, bytesTruncated, policy }
}
