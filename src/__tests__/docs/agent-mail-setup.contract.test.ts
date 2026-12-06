import * as fs from "node:fs"
import * as path from "node:path"
import { describe, expect, it } from "vitest"

function readGuide(): string {
  return fs.readFileSync(path.resolve(process.cwd(), "docs", "agent-mail-setup.md"), "utf-8")
}

function readDoc(fileName: string): string {
  return fs.readFileSync(path.resolve(process.cwd(), "docs", fileName), "utf-8")
}

describe("agent mail setup documentation contract", () => {
  it("documents the all-agent signup path and storage boundaries", () => {
    const guide = readGuide()

    expect(guide).toContain("ouro account ensure --agent <agent>")
    expect(guide).toContain("ouro account ensure --agent <agent> --rotate-missing-mail-keys")
    expect(guide).toContain("ouro connect mail --agent <agent>")
    expect(guide).not.toContain("--owner-email")
    expect(guide).not.toContain("--no-delegated-source")
    expect(guide).toContain("ouro status")
    expect(guide).toContain("ouro doctor")
    expect(guide).not.toContain("ouro doctor --agent")
    expect(guide).toContain("Mail row is ready/running")
    expect(guide).toContain("<agent>@ouro.bot")
    expect(guide).toContain("runtime/config")
    expect(guide).toContain("~/AgentBundles/<agent>.ouro/state/mailroom/")
    expect(guide).toContain("Vault coupling")
    expect(guide).toContain("Bundle state")
    expect(guide).toContain("ourostack/ouro-work-substrate")
    expect(guide).toContain("Hosted service source")
  })

  it("locks setup as an agent-guided workflow instead of a human CLI checklist", () => {
    const guide = readGuide()

    expect(guide).toContain("The human should not be the CLI operator for Agent Mail setup")
    expect(guide).toContain("Do not turn this into a terminal checklist for the human")
    expect(guide).toContain("the agent must not tell the human to run `ouro account ensure`, `ouro connect mail`, `ouro status`, or `ouro doctor` for setup")
    expect(guide).toContain("the next step is a tool-capable Ouro setup session or companion, not shifting CLI operation to the human")
    expect(guide).toContain("The agent runs agent-runnable commands itself")
    expect(guide).toContain("The agent verifies each step before asking for the next one")
  })

  it("keeps the agent's mailbox its own inbox, never a copy of the human's", () => {
    const guide = readGuide()

    expect(guide).toContain("Agent Mail is the agent's own inbox")
    expect(guide).toContain("It is not a copy of the human's inbox")
    expect(guide).toContain("never by forwarding the human's mailbox into the agent's")
    expect(guide).toContain("Agent native mailbox")
    expect(guide).toContain("family/friend/stranger remains the trust model")
    expect(guide).toContain("A friend may send email to the agent")
    expect(guide).not.toContain("import-mbox")
    expect(guide).not.toContain("Delegated human-mail alias")
    expect(guide).not.toContain("<source-label>.<agent>@ouro.bot")
  })

  it("documents Screener recovery, human-only external actions, and mail audit expectations", () => {
    const guide = readGuide()

    expect(guide).toContain("mail_status")
    expect(guide).toContain("discard")
    expect(guide).toContain("persist a discard policy for that sender")
    expect(guide).toContain("Discard does not reject, bounce, or return mail to sender")
    expect(guide).toContain("retained recovery drawer")
    expect(guide).toContain("Verify the current `ouro.bot` DNS/MX state")
    expect(guide).toContain("the agent does DNS checks and sign-ins with its vault and browser")
    expect(guide).toContain("confirmation=CONFIRM_SEND")
    expect(guide).toContain("Audit the whole story with the mail tools")
    expect(guide).not.toContain("Ouro Mailbox")
    expect(guide).toContain("mail_access_log")
    expect(guide).toContain("warning: skipped N malformed file-backed mail access log line(s)")
    expect(guide).toContain("N mail message(s) could not be decrypted")
    expect(guide).toContain("No matching mail.")
  })

  it("documents guarded native autonomous sending instead of a blended or always-disabled outbound story", () => {
    const guide = readGuide()

    expect(guide).toContain("autonomous native-agent sending is policy-governed")
    expect(guide).toContain("mailroom.autonomousSendPolicy")
    expect(guide).toContain("kill switch")
    expect(guide).toContain("allowed recipients or domains")
    expect(guide).toContain("recipient and rate limits")
    expect(guide).toContain("new or risky recipients fall back to `CONFIRM_SEND`")
    expect(guide).toContain("The agent's mailbox never sends as the human")
  })

  it("links current production recovery guidance without stale MX proof language", () => {
    const guide = readGuide()
    const recovery = readDoc("agent-mail-recovery.md")

    expect(guide).toContain("docs/agent-mail-recovery.md")
    expect(guide).toContain("Current production proof state as of April 23, 2026")
    expect(guide).toContain("mx1.ouro.bot:25")
    expect(guide).not.toContain("Current proof state as of April 21, 2026")
    expect(guide).not.toContain("did not prove public port `25`")
    expect(guide).not.toContain("Do not publish production MX records")

    for (const term of [
      "Agent-runnable",
      "mail_status",
      "Human-required",
      "DNS/MX drift",
      "daemon stopped or worker state stale",
      "malformed file-backed access log",
      "hosted registry/vault key drift",
      "ouro account ensure --rotate-missing-mail-keys",
      "rotation cannot recover mail already encrypted to a lost private key",
      "Blob reader or decryption failure",
      "delivery event missing",
      "autonomy kill switch",
      "mail_index_refresh",
      "warning: skipped N malformed file-backed mail access log line(s)",
      "mail message(s) could not be decrypted",
      "No matching mail.",
      "could not be decrypted",
      "Do not parse vault item notes",
      "Treat cached `runtime.json` files as hints, not truth.",
    ]) {
      expect(recovery).toContain(term)
    }
  })
})
