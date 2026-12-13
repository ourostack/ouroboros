import * as fs from "node:fs"
import * as path from "node:path"
import { describe, expect, it } from "vitest"

function readRepoFile(...parts: string[]): string {
  return fs.readFileSync(path.resolve(process.cwd(), ...parts), "utf-8")
}

describe("state retention documentation contract", () => {
  it("documents schedule, thresholds, safety proofs, and telemetry matching daemon source", () => {
    const doc = readRepoFile("docs", "state-retention.md")
    const retentionSource = readRepoFile("src", "heart", "daemon", "state-retention.ts")
    const proofSource = readRepoFile("src", "heart", "daemon", "mailroom-copy-proof.ts")
    const daemonSource = readRepoFile("src", "heart", "daemon", "daemon.ts")
    const sessionEventsSource = readRepoFile("src", "heart", "session-events.ts")

    expect(daemonSource).toContain("STATE_RETENTION_FIRST_DELAY_MS = 10 * 60_000")
    expect(daemonSource).toContain("STATE_RETENTION_INTERVAL_MS = 24 * 60 * 60_000")
    expect(retentionSource).toContain("DEFAULT_MIN_IDLE_MS = 7 * 24 * 60 * 60_000")
    expect(retentionSource).toContain("MAILROOM_MIN_IDLE_MS = 30 * 24 * 60 * 60_000")
    expect(proofSource).toContain("DEFAULT_MAX_PER_PASS = 5000")
    expect(sessionEventsSource).toContain("EVENT_CONTENT_MAX_CHARS = 256 * 1024")

    for (const eventName of [
      "daemon.state_retention_session_archives",
      "daemon.state_retention_mailroom",
      "daemon.state_retention_mailroom_proven_copies",
      "daemon.state_retention_error",
    ]) {
      expect(retentionSource + "\n" + proofSource).toContain(`"${eventName}"`)
      expect(doc).toContain(eventName)
    }

    for (const phrase of [
      "10 minutes",
      "24 hours",
      "listHomeBundleAgents",
      "*.archive.ndjson",
      "7 days",
      "SHA-256",
      "gunzip",
      "mailroom.azureAccountUrl",
      "state/mailroom/messages/",
      "state/mailroom/raw/",
      "30 days",
      "5,000",
      "rawSha256",
      "rawSize",
      "rawObject",
      "state/sessions/self/inner/dialog.json",
      "EVENT_CONTENT_MAX_CHARS",
      "dropSupersededSystemPrompts",
      "ouro logs prune --agent <name>",
      "ouro-v2 db compact",
    ]) {
      expect(doc).toContain(phrase)
    }
  })

  it("links state retention from bundle, index, recovery, and mail docs", () => {
    const readme = readRepoFile("README.md")
    const docsIndex = readRepoFile("docs", "README.md")
    const recovery = readRepoFile("docs", "known-issues-and-recovery.md")
    const mailSetup = readRepoFile("docs", "agent-mail-setup.md")

    expect(readme).toContain("docs/state-retention.md")
    expect(docsIndex).toContain("state-retention.md")
    expect(recovery).toContain("docs/state-retention.md")
    expect(recovery).toContain("daemon.state_retention_mailroom_proven_copies")
    expect(mailSetup).toContain("docs/state-retention.md")
  })
})
