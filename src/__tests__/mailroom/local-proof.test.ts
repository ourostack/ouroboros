import * as fs from "node:fs"
import * as net from "node:net"
import * as os from "node:os"
import * as path from "node:path"
import type { SMTPServer } from "smtp-server"
import { afterEach, beforeEach, describe, expect, it } from "vitest"
import { resetIdentity, setAgentName } from "../../heart/identity"
import { cacheRuntimeCredentialConfig, resetRuntimeCredentialConfigCache } from "../../heart/runtime-credentials"
import { provisionMailboxRegistry, type MailroomRegistry } from "../../mailroom/core"
import { scanMailScreenerAttention } from "../../mailroom/attention"
import { decryptMessages, FileMailroomStore, ingestRawMailToStore } from "../../mailroom/file-store"
import { createMailroomSmtpServer } from "../../mailroom/smtp-ingress"
import { extractTravelFactsFromMail } from "../../mailroom/travel-extract"
import { mailToolDefinitions } from "../../repertoire/tools-mail"
import type { ToolContext } from "../../repertoire/tools-base"

const tempRoots: string[] = []
const originalHome = process.env.HOME

function tempDir(): string {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), "ouro-mail-local-proof-"))
  tempRoots.push(dir)
  return dir
}

function listen(server: SMTPServer): Promise<number> {
  return new Promise((resolve, reject) => {
    const onError = (error: Error) => {
      server.server.off("listening", onListening)
      reject(error)
    }
    const onListening = () => {
      server.off("error", onError)
      const address = server.server.address()
      if (!address || typeof address === "string") {
        reject(new Error("expected SMTP server to bind an IP port"))
        return
      }
      resolve(address.port)
    }
    server.once("error", onError)
    server.server.once("listening", onListening)
    server.listen(0, "127.0.0.1")
  })
}

function close(server: SMTPServer): Promise<void> {
  return new Promise((resolve) => server.close(() => resolve()))
}

async function smtpSession(port: number, commands: string[]): Promise<string> {
  return new Promise((resolve, reject) => {
    const socket = net.createConnection({ host: "127.0.0.1", port })
    let transcript = ""
    let index = 0
    socket.setEncoding("utf-8")
    socket.on("data", (chunk) => {
      transcript += chunk
      if (index < commands.length && /\r?\n$/.test(transcript)) {
        socket.write(commands[index])
        index += 1
      } else if (index >= commands.length && transcript.includes("221")) {
        socket.end()
      }
    })
    socket.on("error", reject)
    socket.on("end", () => resolve(transcript))
  })
}

function rawMail(input: { from: string; to: string; subject: string; body: string }): Buffer {
  return Buffer.from([
    `From: ${input.from}`,
    `To: ${input.to}`,
    `Subject: ${input.subject}`,
    "",
    input.body,
  ].join("\r\n"))
}

function tool(name: string) {
  const found = mailToolDefinitions.find((definition) => definition.tool.function.name === name)
  if (!found) throw new Error(`missing tool ${name}`)
  return found
}

function familyContext(): ToolContext {
  return {
    signin: async () => undefined,
    context: {
      friend: {
        id: "ari",
        name: "Ari",
        trustLevel: "family",
        externalIds: [],
        tenantMemberships: [],
        toolPreferences: {},
        notes: {},
        totalTokens: 0,
        createdAt: new Date(0).toISOString(),
        updatedAt: new Date(0).toISOString(),
        schemaVersion: 1,
      },
      channel: {
        channel: "cli",
        senseType: "local",
        availableIntegrations: [],
        supportsMarkdown: false,
        supportsStreaming: true,
        supportsRichCards: false,
        maxMessageLength: Infinity,
      },
    },
  }
}

function friendContext(): ToolContext {
  const ctx = familyContext()
  ctx.context!.friend.trustLevel = "friend"
  return ctx
}

beforeEach(() => {
  process.env.HOME = tempDir()
})

afterEach(() => {
  if (originalHome === undefined) delete process.env.HOME
  else process.env.HOME = originalHome
  resetIdentity()
  resetRuntimeCredentialConfigCache()
  for (const dir of tempRoots.splice(0)) {
    fs.rmSync(dir, { recursive: true, force: true })
  }
})

describe("Agent Mail local proof", () => {
  it("proves native travel mail, SMTP ingress, Screener, tools, confirmed send, sense attention, and the mail audit in one isolated Slugger mailbox", async () => {
    setAgentName("slugger")
    const root = tempDir()
    const storePath = path.join(root, "mailroom")
    const registryPath = path.join(root, "registry.json")
    const sinkPath = path.join(root, "outbound", "sent.jsonl")
    const pendingDir = path.join(root, "pending", "self", "inner", "dialog")
    const attentionPath = path.join(root, "attention.json")
    const { registry, keys } = provisionMailboxRegistry({ agentId: "slugger" })
    fs.writeFileSync(registryPath, `${JSON.stringify(registry, null, 2)}\n`, "utf-8")
    const store = new FileMailroomStore({ rootDir: storePath })
    cacheRuntimeCredentialConfig("slugger", {
      mailroom: {
        mailboxAddress: "slugger@ouro.bot",
        registryPath,
        storePath,
        outbound: { transport: "local-sink", sinkPath },
        privateKeys: keys,
      },
    })

    const screenedInRegistry: MailroomRegistry = {
      ...registry,
      mailboxes: registry.mailboxes.map((mailbox) => ({ ...mailbox, defaultPlacement: "imbox" as const })),
    }
    for (const travel of [
      {
        from: "Example Air <bookings@exampleair.test>",
        subject: "Flight to London confirmed",
        body: "Your flight EA 432 is confirmed.\r\nRoute: SFO -> LHR\r\nDeparture: May 14, 2026 8:15 AM\r\nArrival: May 15, 2026 2:30 AM\r\nConfirmation code: LDN42A",
      },
      {
        from: "Example Lodging <hotel@examplelodging.test>",
        subject: "Hotel booking confirmed for London",
        body: "Hotel: The Agent House London\r\nCheck-in: May 15, 2026\r\nCheck-out: May 19, 2026\r\nConfirmation code: HTL900",
      },
    ]) {
      const ingested = await ingestRawMailToStore({
        registry: screenedInRegistry,
        store,
        envelope: { mailFrom: travel.from.replace(/^.*<|>$/g, ""), rcptTo: ["slugger@ouro.bot"] },
        rawMime: rawMail({ ...travel, to: "slugger@ouro.bot" }),
        receivedAt: new Date("2026-04-20T16:00:00.000Z"),
      })
      expect(ingested.accepted[0]).toMatchObject({ placement: "imbox" })
    }
    const travelFacts = extractTravelFactsFromMail(decryptMessages(await store.listMessages({
      agentId: "slugger",
      placement: "imbox",
    }), keys))
    expect(travelFacts).toEqual(expect.arrayContaining([
      expect.objectContaining({ kind: "flight", fields: expect.objectContaining({ route: "SFO -> LHR" }) }),
      expect.objectContaining({ kind: "lodging", fields: expect.objectContaining({ hotel: "The Agent House London" }) }),
    ]))

    const smtp = createMailroomSmtpServer({ registry, store })
    try {
      const smtpPort = await listen(smtp)
      const rejected = await smtpSession(smtpPort, [
        "HELO localhost\r\n",
        "MAIL FROM:<stranger@example.com>\r\n",
        "RCPT TO:<missing@ouro.bot>\r\n",
        "QUIT\r\n",
      ])
      expect(rejected).toContain("550")

      const accepted = await smtpSession(smtpPort, [
        "HELO localhost\r\n",
        "MAIL FROM:<new.sender@example.com>\r\n",
        "RCPT TO:<slugger@ouro.bot>\r\n",
        "DATA\r\n",
        "From: New Sender <new.sender@example.com>\r\nTo: slugger@ouro.bot\r\nSubject: Native proof\r\n\r\nPlease review when useful.\r\n.\r\n",
        "QUIT\r\n",
      ])
      expect(accepted).toContain("250")
    } finally {
      await close(smtp)
    }

    const screener = await tool("mail_screener").handler({ reason: "check unknown inbound" }, familyContext())
    expect(screener).toContain("new.sender@example.com")
    expect(screener).not.toContain("Please review when useful.")
    const candidateId = /candidate_mail_[a-f0-9]+/.exec(String(screener))?.[0]
    expect(candidateId).toBeTruthy()

    const attention = await scanMailScreenerAttention({
      agentName: "slugger",
      store,
      pendingDir,
      statePath: attentionPath,
      now: () => Date.parse("2026-04-21T22:00:00.000Z"),
    })
    expect(attention.queued).toHaveLength(1)
    const pendingBodies = fs.readdirSync(pendingDir)
      .filter((name) => name.endsWith(".json"))
      .map((name) => JSON.parse(fs.readFileSync(path.join(pendingDir, name), "utf-8")) as { content?: string })
      .map((entry) => entry.content ?? "")
    expect(pendingBodies).toHaveLength(1)
    expect(pendingBodies[0]).toContain("New inbound mail is waiting in the Screener.")
    expect(pendingBodies[0]).not.toContain("Please review when useful.")

    await expect(tool("mail_decide").handler({
      candidate_id: candidateId!,
      action: "allow-sender",
      reason: "family recognized this sender",
    }, friendContext())).resolves.toContain("mail screener decisions require family trust")
    const decision = await tool("mail_decide").handler({
      candidate_id: candidateId!,
      action: "allow-sender",
      reason: "family recognized this sender",
    }, familyContext())
    expect(decision).toContain("Mail decision recorded: allow-sender")
    expect(decision).toContain("sender policy: allow email new.sender@example.com")

    const updatedRegistry = JSON.parse(fs.readFileSync(registryPath, "utf-8")) as MailroomRegistry
    expect(updatedRegistry.senderPolicies).toEqual([
      expect.objectContaining({
        agentId: "slugger",
        scope: "native",
        match: { kind: "email", value: "new.sender@example.com" },
        action: "allow",
      }),
    ])
    const followup = await ingestRawMailToStore({
      registry: updatedRegistry,
      store,
      envelope: { mailFrom: "new.sender@example.com", rcptTo: ["slugger@ouro.bot"] },
      rawMime: rawMail({
        from: "New Sender <new.sender@example.com>",
        to: "slugger@ouro.bot",
        subject: "Follow-up proof",
        body: "This should land in the Imbox after the allow-sender decision.",
      }),
    })
    expect(followup.accepted[0]).toMatchObject({
      placement: "imbox",
      trustReason: "sender policy allow email new.sender@example.com",
    })

    const noisy = await ingestRawMailToStore({
      registry: updatedRegistry,
      store,
      envelope: { mailFrom: "sales@noise.example", rcptTo: ["slugger@ouro.bot"] },
      rawMime: rawMail({
        from: "Noise Sender <sales@noise.example>",
        to: "slugger@ouro.bot",
        subject: "Discard proof",
        body: "This body should not interrupt Slugger again after family discards the sender.",
      }),
    })
    expect(noisy.accepted[0]).toMatchObject({ placement: "screener" })
    const noisyScreener = await tool("mail_screener").handler({ reason: "check discard candidate" }, familyContext())
    expect(noisyScreener).toContain("sales@noise.example")
    const noisyCandidateId = /candidate_mail_[a-f0-9]+/.exec(String(noisyScreener))?.[0]
    expect(noisyCandidateId).toBeTruthy()

    const discardDecision = await tool("mail_decide").handler({
      candidate_id: noisyCandidateId!,
      action: "discard",
      reason: "family says this sender belongs in the recovery drawer",
    }, familyContext())
    expect(discardDecision).toContain("Mail decision recorded: discard")
    expect(discardDecision).toContain("sender policy: discard email sales@noise.example")
    expect(discardDecision).toContain("recovery drawer")

    const discardRegistry = JSON.parse(fs.readFileSync(registryPath, "utf-8")) as MailroomRegistry
    expect(discardRegistry.senderPolicies).toEqual(expect.arrayContaining([
      expect.objectContaining({
        agentId: "slugger",
        scope: "native",
        match: { kind: "email", value: "sales@noise.example" },
        action: "discard",
      }),
    ]))
    const noisyFollowup = await ingestRawMailToStore({
      registry: discardRegistry,
      store,
      envelope: { mailFrom: "sales@noise.example", rcptTo: ["slugger@ouro.bot"] },
      rawMime: rawMail({
        from: "Noise Sender <sales@noise.example>",
        to: "slugger@ouro.bot",
        subject: "Discard follow-up proof",
        body: "This should land in retained discarded mail without returning to Screener.",
      }),
    })
    expect(noisyFollowup.accepted[0]).toMatchObject({
      placement: "discarded",
      trustReason: "sender policy discard email sales@noise.example",
    })

    const search = await tool("mail_search").handler({
      query: "LHR",
      reason: "update travel plan from the agent inbox",
    }, familyContext())
    expect(search).toContain("Flight to London confirmed")
    const messageId = /mail_[a-f0-9]+/.exec(String(search))?.[0]
    expect(messageId).toBeTruthy()
    const thread = await tool("mail_body").handler({
      message_id: messageId!,
      reason: "extract itinerary details",
      max_chars: "1000",
    }, familyContext())
    expect(thread).toContain("body (untrusted external content):")
    expect(thread).toContain("Confirmation code: LDN42A")

    const draft = await tool("mail_compose").handler({
      to: "owner@example.test",
      subject: "Travel proof",
      text: "I found the London itinerary details.",
      reason: "local proof outbound draft",
    }, familyContext())
    const draftId = /draft_[a-f0-9]+/.exec(String(draft))?.[0]
    expect(draftId).toBeTruthy()
    await expect(tool("mail_send").handler({
      draft_id: draftId!,
      confirmation: "NOPE",
      reason: "should refuse",
    }, familyContext())).resolves.toContain("confirmation=CONFIRM_SEND")
    await expect(tool("mail_send").handler({
      draft_id: draftId!,
      confirmation: "CONFIRM_SEND",
      autonomous: "true",
      reason: "should refuse autonomous send",
    }, familyContext())).resolves.toContain("Autonomous mail sending requires an enabled native-agent policy")
    const sent = await tool("mail_send").handler({
      draft_id: draftId!,
      confirmation: "CONFIRM_SEND",
      reason: "human confirmed local-sink proof send",
    }, familyContext())
    expect(sent).toContain("Mail sent:")
    expect(fs.readFileSync(sinkPath, "utf-8")).toContain("Travel proof")

    const imbox = await tool("mail_recent").handler({ placement: "imbox", reason: "audit native inbound" }, familyContext())
    expect(imbox).toContain("Follow-up proof")
    expect(imbox).toContain("Flight to London confirmed")
    expect(await tool("mail_screener").handler({ reason: "audit screener is clear" }, familyContext())).not.toContain("new.sender@example.com")
    const accessLog = await tool("mail_access_log").handler({}, familyContext())
    expect(accessLog).toContain("audit native inbound")
  })
})
