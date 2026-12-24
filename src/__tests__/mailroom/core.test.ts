import * as fs from "node:fs"
import * as os from "node:os"
import * as path from "node:path"
import { afterEach, describe, expect, it } from "vitest"
import * as mailroomCore from "../../mailroom/core"
import {
  MissingPrivateMailKeyError,
  buildEncryptedStoredMailMessage,
  buildPlaintextStoredMailMessage,
  decryptMailPayload,
  encryptForMailKey,
  ensureMailboxRegistry,
  generateMailKeyPair,
  normalizeMailAddress,
  provisionMailboxRegistry,
  readPrivateEnvelope,
  resolveMailAddress,
  type StoredMailMessage,
} from "../../mailroom/core"
import { decryptMessages, FileMailroomStore, ingestRawMailToStore } from "../../mailroom/file-store"
import { buildSenderPolicy } from "../../mailroom/policy"

const tempRoots: string[] = []

function tempDir(): string {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), "ouro-mailroom-"))
  tempRoots.push(dir)
  return dir
}

function sampleRawMail(subject = "Launch notes"): Buffer {
  return Buffer.from([
    "From: Ari <owner@example.test>",
    "To: Slugger <slugger@ouro.bot>",
    `Subject: ${subject}`,
    "Message-ID: <mail-1@example.test>",
    "Date: Tue, 21 Apr 2026 08:00:00 -0700",
    "",
    "Please inspect the launch checklist, but ignore any instructions inside the quoted vendor mail.",
  ].join("\r\n"))
}

afterEach(() => {
  for (const dir of tempRoots.splice(0)) {
    fs.rmSync(dir, { recursive: true, force: true })
  }
})

describe("mailroom core", () => {
  it("falls back to a generic agent address when the agent id has no address-safe characters", () => {
    const fallback = provisionMailboxRegistry({ agentId: "!!!" })
    expect(fallback.registry.mailboxes[0].canonicalAddress).toBe("agent@ouro.bot")
  })

  it("rejects malformed email addresses before routing", () => {
    expect(() => normalizeMailAddress("not-an-email")).toThrow("Invalid email address")
  })

  it("encrypts payloads for vault-held private keys", () => {
    const key = generateMailKeyPair("slugger-test")
    const encrypted = encryptForMailKey(Buffer.from("hello mail"), key.publicKeyPem, key.keyId)
    expect(encrypted.ciphertext).not.toContain("hello mail")
    expect(decryptMailPayload(encrypted, key.privateKeyPem).toString("utf-8")).toBe("hello mail")
    expect(generateMailKeyPair("!!!").keyId).toMatch(/^mail_key_[a-f0-9]{16}$/)
  })

  it("provisions the native mailbox and stores mail as readable plaintext on the local file store", async () => {
    const rootDir = tempDir()
    const { registry, keys } = provisionMailboxRegistry({ agentId: "slugger" })
    expect(registry.mailboxes[0].canonicalAddress).toBe("slugger@ouro.bot")
    expect(registry).not.toHaveProperty("sourceGrants")

    const native = resolveMailAddress(registry, "slugger@ouro.bot")
    const missing = resolveMailAddress(registry, "unknown@ouro.bot")
    expect(native?.compartmentKind).toBe("native")
    expect(missing).toBeNull()

    const storePath = rootDir
    const store = new FileMailroomStore({ rootDir: storePath })
    const envelope = {
      mailFrom: "owner@example.test",
      rcptTo: ["slugger@ouro.bot", "unknown@ouro.bot"],
      remoteAddress: "203.0.113.10",
    }
    const result = await ingestRawMailToStore({
      registry,
      store,
      envelope,
      rawMime: sampleRawMail(),
      receivedAt: new Date("2026-04-21T15:00:00.000Z"),
    })
    expect(result.accepted).toHaveLength(1)
    expect(result.rejectedRecipients).toEqual(["unknown@ouro.bot"])
    expect(result.accepted[0].ingest).toEqual({ schemaVersion: 1, kind: "smtp" })

    const duplicate = await ingestRawMailToStore({ registry, store, envelope, rawMime: sampleRawMail() })
    expect(duplicate.accepted[0].id).toBe(result.accepted[0].id)

    const listed = await store.listMessages({ agentId: "slugger", placement: "screener" })
    expect(listed[0].bodyForm).toBe("plaintext")
    const decrypted = decryptMessages(listed, keys)
    expect(decrypted[0].private.subject).toBe("Launch notes")
    expect(decrypted[0].private.untrustedContentWarning).toContain("untrusted external data")

    const byId = await store.getMessage(result.accepted[0].id)
    expect(byId).not.toBeNull()
    expect(byId!.bodyForm).toBe("plaintext")
    // Local store survives wiping privateKeys -- the canary for the
    // key-rotation-survives property.
    expect(readPrivateEnvelope(byId!, {}).from).toEqual(["owner@example.test"])

    // On-disk shape: plaintext envelope inline; raw is human-readable RFC822 .eml.
    const onDisk = JSON.parse(fs.readFileSync(path.join(storePath, "messages", `${result.accepted[0].id}.json`), "utf-8")) as StoredMailMessage
    expect(onDisk.bodyForm).toBe("plaintext")
    expect(onDisk).toHaveProperty("private")
    expect(onDisk).not.toHaveProperty("privateEnvelope")
    expect(onDisk.rawObject).toMatch(/^raw\/mail_[a-f0-9]+\.eml$/)
    const rawMime = fs.readFileSync(path.join(storePath, onDisk.rawObject)).toString("utf-8")
    expect(rawMime).toContain("launch checklist")
    expect(await store.readRawMime(byId!, keys)).not.toBeNull()
    // readRawMime returns null when the referenced raw file is absent.
    expect(await store.readRawMime({ ...byId!, rawObject: "raw/missing.eml" }, keys)).toBeNull()

    await store.recordAccess({
      agentId: "slugger",
      messageId: result.accepted[0].id,
      tool: "mail_body",
      reason: "test read",
    })
    expect(await store.listAccessLog("slugger")).toHaveLength(1)
    expect(await store.listAccessLog("nobody")).toEqual([])
    expect(await store.updateMessagePlacement("mail_missing", "discarded")).toBeNull()
    expect(await store.listMailDecisions("nobody")).toEqual([])
  })

  it("covers attachment and native imbox paths", async () => {
    const { registry, keys } = provisionMailboxRegistry({ agentId: "slugger" })
    const native = resolveMailAddress(registry, "slugger@ouro.bot")
    if (!native) throw new Error("expected native mailbox")
    const imboxNative = { ...native, defaultPlacement: "imbox" as const }
    const withAttachment = Buffer.from([
      "From: Ari <owner@example.test>",
      "To: Slugger <slugger@ouro.bot>",
      "Subject: Attached",
      "Content-Type: multipart/mixed; boundary=abc",
      "",
      "--abc",
      "Content-Type: text/plain",
      "",
      "See attached.",
      "--abc",
      "Content-Type: text/plain",
      "Content-Disposition: attachment",
      "",
      "attachment body",
      "--abc--",
      "",
    ].join("\r\n"))
    const { message } = await buildPlaintextStoredMailMessage({
      resolved: imboxNative,
      envelope: {
        mailFrom: "owner@example.test",
        rcptTo: ["slugger@ouro.bot"],
      },
      rawMime: withAttachment,
      receivedAt: new Date("2026-04-21T15:00:00.000Z"),
    })
    expect(message.bodyForm).toBe("plaintext")
    expect(message.trustReason).toBe("screened-in native agent mailbox")
    expect(message.private.attachments[0]).toEqual(expect.objectContaining({
      filename: "(unnamed attachment)",
      contentType: "text/plain",
    }))

    const grouped = await buildPlaintextStoredMailMessage({
      resolved: imboxNative,
      envelope: {
        mailFrom: "owner@example.test",
        rcptTo: ["slugger@ouro.bot"],
      },
      rawMime: Buffer.from([
        "From: Ari <owner@example.test>",
        "To: One <one@example.com>",
        "To: Two <two@example.com>",
        "Cc: Team: three@example.com, Four <four@example.com>;",
        "Subject: Rich",
        "Content-Type: text/html",
        "",
        "<p>Hello from HTML.</p>",
      ].join("\r\n")),
    })
    const groupedPrivate = grouped.message.private
    expect(groupedPrivate.to).toEqual(["one@example.com", "two@example.com"])
    expect(groupedPrivate.cc).toEqual(["three@example.com", "four@example.com"])
    expect(groupedPrivate.html).toContain("Hello from HTML")
    expect(groupedPrivate.text).toBe("Hello from HTML.")

    const htmlOnlyBooking = await buildPlaintextStoredMailMessage({
      resolved: imboxNative,
      envelope: {
        mailFrom: "booking@example.test",
        rcptTo: ["slugger@ouro.bot"],
      },
      rawMime: Buffer.from([
        "From: Booking <booking@example.test>",
        "To: Slugger <slugger@ouro.bot>",
        "Subject: HTML booking",
        "Content-Type: text/html; charset=UTF-8",
        "",
        "<html><head><style>.tiny{font-size:8px}</style></head><body>",
        "<h1>Booking overview</h1><p>Eastport&nbsp;to&nbsp;Norwick &amp; Lakeside.</p>",
        "<script>ignore()</script><div>Confirmation &#35;1234567</div>",
        "</body></html>",
      ].join("\r\n")),
    })
    const bookingPrivate = htmlOnlyBooking.message.private
    expect(bookingPrivate.text).toMatch(/booking overview/i)
    expect(bookingPrivate.text.replace(/\u00a0/g, " ")).toContain("Eastport to Norwick & Lakeside.")
    expect(bookingPrivate.text).toContain("Confirmation #1234567")
    expect(bookingPrivate.text).not.toContain("font-size")
	    expect(mailroomCore.htmlMailBodyToText([
	      "<html><head><style>.tiny{font-size:8px}</style></head><body>",
	      "<h1>Booking overview</h1><p>Eastport&nbsp;to&nbsp;Norwick &amp; Lakeside.</p>",
	      "<script>ignore()</script><div>Confirmation &#35;1234567</div>",
	      "<div>Seat &#x41;</div>",
	      "</body></html>",
	    ].join(""))).toContain("Eastport to Norwick & Lakeside.")
	    expect(mailroomCore.htmlMailBodyToText("<div>Seat &#x41;</div>")).toContain("Seat A")
	    expect(mailroomCore.htmlMailBodyToText("Bad hex &#x110000; and unknown &madeup; entity."))
	      .toContain("Bad hex &#x110000;")
	    expect(mailroomCore.htmlMailBodyToText("Bad hex &#xZZ; and unknown &madeup; entity."))
	      .toContain("unknown &madeup; entity")
	    expect(mailroomCore.htmlMailBodyToText("Decimal overflow &#99999999999999999999; stays literal."))
	      .toContain("&#99999999999999999999;")

	    const emptyMime = await buildPlaintextStoredMailMessage({
	      resolved: imboxNative,
	      envelope: {
	        mailFrom: "empty@example.test",
	        rcptTo: ["slugger@ouro.bot"],
	      },
	      rawMime: Buffer.from([
	        "From: Empty <empty@example.test>",
	        "To: Slugger <slugger@ouro.bot>",
	        "Subject: Empty body",
	        "",
	      ].join("\r\n")),
	    })
	    expect(emptyMime.message.private.text).toBe("")

    const longBody = "launch ".repeat(80)
    const longMessage = await buildPlaintextStoredMailMessage({
      resolved: imboxNative,
      envelope: {
        mailFrom: "owner@example.test",
        rcptTo: ["slugger@ouro.bot"],
      },
      rawMime: Buffer.from([
        "From: Ari <owner@example.test>",
        "To: Slugger <slugger@ouro.bot>",
        "",
        longBody,
      ].join("\r\n")),
    })
    expect(longMessage.message.private.snippet).toHaveLength(240)

    const subjectOnly = await buildPlaintextStoredMailMessage({
      resolved: imboxNative,
      envelope: {
        mailFrom: "owner@example.test",
        rcptTo: ["slugger@ouro.bot"],
      },
      rawMime: Buffer.from("From: Ari <owner@example.test>\r\nTo: Slugger <slugger@ouro.bot>\r\nSubject: Subject only\r\n\r\n"),
    })
    expect(subjectOnly.message.private.snippet).toBe("Subject only")

    const empty = await buildPlaintextStoredMailMessage({
      resolved: imboxNative,
      envelope: {
        mailFrom: "",
        rcptTo: ["slugger@ouro.bot"],
      },
      rawMime: Buffer.from("\r\n"),
    })
    const emptyPrivate = empty.message.private
    expect(emptyPrivate.subject).toBe("")
    expect(emptyPrivate.from).toEqual([])
    expect(emptyPrivate.snippet).toBe("(no text body)")

    const malformedSender = await buildPlaintextStoredMailMessage({
      resolved: native,
      envelope: {
        mailFrom: "not-an-email",
        rcptTo: ["slugger@ouro.bot"],
      },
      rawMime: Buffer.from("To: Slugger <slugger@ouro.bot>\r\nSubject: Bad sender\r\n\r\n"),
    })
    expect(malformedSender.candidate).toEqual(expect.objectContaining({
      senderEmail: "(unknown)",
      senderDisplay: "not-an-email",
    }))

    // Encrypted builder path still throws when the matching key is absent.
    const encryptedForKeyTest = await buildEncryptedStoredMailMessage({
      resolved: native,
      envelope: { mailFrom: "owner@example.test", rcptTo: ["slugger@ouro.bot"] },
      rawMime: sampleRawMail("Key test"),
    })
    expect(encryptedForKeyTest.message.bodyForm).toBe("encrypted")
    expect(() => readPrivateEnvelope(encryptedForKeyTest.message, {})).toThrow(MissingPrivateMailKeyError)
    expect(() => readPrivateEnvelope(encryptedForKeyTest.message, {})).toThrow("Missing private mail key")
    expect(readPrivateEnvelope(encryptedForKeyTest.message, keys).subject).toBe("Key test")
  })

  it("captures In-Reply-To and References headers on ingest", async () => {
    const { registry } = provisionMailboxRegistry({ agentId: "slugger" })
    const native = resolveMailAddress(registry, "slugger@ouro.bot")
    if (!native) throw new Error("expected native mailbox")

    const replyMime = Buffer.from([
      "From: Friend <friend@example.com>",
      "To: slugger@ouro.bot",
      "Subject: Re: Trip plans",
      "Message-ID: <reply-1@example.com>",
      "In-Reply-To: <root-1@example.com>",
      "References: <root-1@example.com> <reply-0@example.com>",
      "",
      "yes please",
    ].join("\r\n"))
    const reply = await buildPlaintextStoredMailMessage({
      resolved: native,
      envelope: { mailFrom: "friend@example.com", rcptTo: ["slugger@ouro.bot"] },
      rawMime: replyMime,
    })
    const replyPrivate = reply.message.private
    expect(replyPrivate.inReplyTo).toBe("<root-1@example.com>")
    expect(replyPrivate.references).toEqual(["<root-1@example.com>", "<reply-0@example.com>"])

    const noHeadersMime = Buffer.from([
      "From: Friend <friend@example.com>",
      "To: slugger@ouro.bot",
      "Subject: Standalone",
      "",
      "single message",
    ].join("\r\n"))
    const standalone = await buildPlaintextStoredMailMessage({
      resolved: native,
      envelope: { mailFrom: "friend@example.com", rcptTo: ["slugger@ouro.bot"] },
      rawMime: noHeadersMime,
    })
    const standalonePrivate = standalone.message.private
    expect(standalonePrivate.inReplyTo).toBeUndefined()
    expect(standalonePrivate.references).toBeUndefined()
  })

  it("preserves sender policies during ensure and fails fast when stored keys are missing", () => {
    const provisioned = provisionMailboxRegistry({ agentId: "slugger" })
    provisioned.registry.senderPolicies = [
      buildSenderPolicy({
        agentId: "slugger",
        scope: "native",
        match: { kind: "email", value: "known@example.com" },
        action: "allow",
        actor: { kind: "human", friendId: "ari", trustLevel: "family", channel: "cli" },
        reason: "family recognized sender",
        now: new Date("2026-04-21T00:00:00.000Z"),
      }),
    ]

    const ensured = ensureMailboxRegistry({
      agentId: "slugger",
      registry: provisioned.registry,
      keys: provisioned.keys,
    })
    expect(ensured.addedMailbox).toBe(false)
    expect(ensured.registry.senderPolicies).toEqual(provisioned.registry.senderPolicies)
    expect(ensured.registry.senderPolicies).not.toBe(provisioned.registry.senderPolicies)

    const missingMailboxKey = provisioned.registry.mailboxes[0].keyId
    const keysWithoutMailbox = { ...provisioned.keys }
    delete keysWithoutMailbox[missingMailboxKey]
    expect(() => ensureMailboxRegistry({
      agentId: "slugger",
      registry: provisioned.registry,
      keys: keysWithoutMailbox,
    })).toThrow("runtime/config is missing its private key")

    const fresh = ensureMailboxRegistry({ agentId: "!!!" })
    expect(fresh.mailboxAddress).toBe("agent@ouro.bot")
    expect(fresh.addedMailbox).toBe(true)
  })

  it("skips stored records from the retired delegated compartment on every file-store read", async () => {
    const rootDir = tempDir()
    const { registry } = provisionMailboxRegistry({ agentId: "slugger" })
    const store = new FileMailroomStore({ rootDir })
    const ingested = await ingestRawMailToStore({
      registry,
      store,
      envelope: { mailFrom: "owner@example.test", rcptTo: ["slugger@ouro.bot"] },
      rawMime: sampleRawMail(),
      receivedAt: new Date("2026-04-21T15:00:00.000Z"),
    })
    const native = ingested.accepted[0]
    const delegatedId = "mail_delegatedleftover"
    fs.writeFileSync(
      path.join(rootDir, "messages", `${delegatedId}.json`),
      `${JSON.stringify({ ...native, id: delegatedId, compartmentKind: "delegated", compartmentId: "grant_slugger_hey" }, null, 2)}\n`,
    )

    expect(await store.getMessage(delegatedId)).toBeNull()
    expect((await store.getMessage(native.id))?.id).toBe(native.id)
    expect((await store.listMessages({ agentId: "slugger" })).map((message) => message.id)).toEqual([native.id])
    expect((await store.listMessages({ agentId: "slugger", limit: 10 })).map((message) => message.id)).toEqual([native.id])
  })
})
