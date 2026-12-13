import * as fs from "node:fs"
import * as http from "node:http"
import * as net from "node:net"
import * as os from "node:os"
import * as path from "node:path"
import type { SMTPServer } from "smtp-server"
import { afterEach, describe, expect, it } from "vitest"
import { provisionMailboxRegistry } from "../../mailroom/core"
import { FileMailroomStore, type MailroomStore } from "../../mailroom/file-store"
import { createMailroomHealthServer, createMailroomSmtpServer, startMailroomIngress } from "../../mailroom/smtp-ingress"

type ListenableServer = http.Server | SMTPServer

const tempRoots: string[] = []
const openServers = new Set<ListenableServer>()

function tempDir(): string {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), "ouro-mail-smtp-"))
  tempRoots.push(dir)
  return dir
}

function underlyingNetServer(server: ListenableServer): net.Server {
  return "server" in server ? server.server : server
}

function assignedPort(server: ListenableServer): number {
  const address = underlyingNetServer(server).address()
  if (!address || typeof address === "string") {
    throw new Error("expected TCP server to bind an IP port")
  }
  return address.port
}

function waitForListening(server: ListenableServer): Promise<number> {
  const netServer = underlyingNetServer(server)
  if (netServer.listening) {
    return Promise.resolve(assignedPort(server))
  }
  return new Promise((resolve, reject) => {
    const onError = (error: Error) => {
      netServer.off("listening", onListening)
      reject(error)
    }
    const onListening = () => {
      server.off("error", onError)
      try {
        resolve(assignedPort(server))
      } catch (error) {
        reject(error)
      }
    }
    server.once("error", onError)
    netServer.once("listening", onListening)
  })
}

async function listen(server: ListenableServer): Promise<number> {
  openServers.add(server)
  const ready = waitForListening(server)
  server.listen(0, "127.0.0.1")
  return ready
}

function close(server: ListenableServer): Promise<void> {
  openServers.delete(server)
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

afterEach(async () => {
  for (const server of Array.from(openServers)) {
    await close(server)
  }
  for (const dir of tempRoots.splice(0)) {
    fs.rmSync(dir, { recursive: true, force: true })
  }
})

describe("mailroom smtp ingress", () => {
  it("answers health checks and can be started as a paired ingress", async () => {
    const { registry } = provisionMailboxRegistry({ agentId: "slugger" })
    const health = createMailroomHealthServer(registry)
    try {
      const healthPort = await listen(health)
      const body = await new Promise<string>((resolve, reject) => {
        const socket = net.createConnection({ host: "127.0.0.1", port: healthPort }, () => {
          socket.write("GET / HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
        })
        let response = ""
        socket.setEncoding("utf-8")
        socket.on("data", (chunk) => { response += chunk })
        socket.on("error", reject)
        socket.on("end", () => resolve(response))
      })
      expect(body).toContain('"service":"ouro-mailroom"')
    } finally {
      await close(health)
    }

    const servers = startMailroomIngress({
      registry,
      store: new FileMailroomStore({ rootDir: tempDir() }),
      smtpPort: 0,
      httpPort: 0,
      host: "127.0.0.1",
    })
    openServers.add(servers.smtp)
    openServers.add(servers.health)
    try {
      const [smtpPort, httpPort] = await Promise.all([
        waitForListening(servers.smtp),
        waitForListening(servers.health),
      ])
      const smtpAddress = servers.smtp.server.address() as net.AddressInfo
      const healthAddress = servers.health.address() as net.AddressInfo
      expect(smtpAddress.port).toBe(smtpPort)
      expect(smtpPort).toBeGreaterThan(0)
      expect(healthAddress.port).toBe(httpPort)
      expect(httpPort).toBeGreaterThan(0)
      expect(smtpPort).not.toBe(httpPort)
    } finally {
      await close(servers.smtp)
      await close(servers.health)
    }
  })

  it("rejects unknown recipients during RCPT TO and stores accepted messages", async () => {
    const rootDir = tempDir()
    const { registry } = provisionMailboxRegistry({ agentId: "slugger" })
    const store = new FileMailroomStore({ rootDir })
    const server = createMailroomSmtpServer({ registry, store })
    try {
      const port = await listen(server)

      const rejected = await smtpSession(port, [
        "HELO localhost\r\n",
        "MAIL FROM:<owner@example.test>\r\n",
        "RCPT TO:<unknown@ouro.bot>\r\n",
        "QUIT\r\n",
      ])
      expect(rejected).toContain("550")

      const accepted = await smtpSession(port, [
        "HELO localhost\r\n",
        "MAIL FROM:<owner@example.test>\r\n",
        "RCPT TO:<slugger@ouro.bot>\r\n",
        "DATA\r\n",
        "From: Ari <owner@example.test>\r\nTo: slugger@ouro.bot\r\nSubject: SMTP proof\r\n\r\nHello Slugger.\r\n.\r\n",
        "QUIT\r\n",
      ])
      expect(accepted).toContain("250")
      expect(await store.listMessages({ agentId: "slugger" })).toHaveLength(1)

      const nullSender = await smtpSession(port, [
        "HELO localhost\r\n",
        "MAIL FROM:<>\r\n",
        "RCPT TO:<slugger@ouro.bot>\r\n",
        "DATA\r\n",
        "From: Mailer Daemon <postmaster@example.com>\r\nTo: slugger@ouro.bot\r\nSubject: Null sender\r\n\r\nDelivery status.\r\n.\r\n",
        "QUIT\r\n",
      ])
      expect(nullSender).toContain("250")
      const stored = await store.listMessages({ agentId: "slugger" })
      expect(stored).toHaveLength(2)
      expect(stored.find((message) => message.bodyForm === "plaintext" && message.envelope.mailFrom === "")).toBeTruthy()
    } finally {
      await close(server)
    }
  })

  it("does not advertise STARTTLS until a real certificate path exists", async () => {
    const { registry } = provisionMailboxRegistry({ agentId: "slugger" })
    const server = createMailroomSmtpServer({
      registry,
      store: new FileMailroomStore({ rootDir: tempDir() }),
    })
    try {
      const port = await listen(server)
      const transcript = await smtpSession(port, [
        "EHLO localhost\r\n",
        "QUIT\r\n",
      ])
      expect(transcript).toContain("250")
      expect(transcript).not.toContain("STARTTLS")
    } finally {
      await close(server)
    }
  })

  it("surfaces data handling failures", async () => {
    const { registry } = provisionMailboxRegistry({ agentId: "slugger" })
    const server = createMailroomSmtpServer({
      registry,
      store: new FileMailroomStore({ rootDir: tempDir() }),
      maxMessageBytes: 1,
    })
    try {
      const port = await listen(server)
      const transcript = await smtpSession(port, [
        "HELO localhost\r\n",
        "MAIL FROM:<owner@example.test>\r\n",
        "RCPT TO:<slugger@ouro.bot>\r\n",
        "DATA\r\n",
        "From: Ari <owner@example.test>\r\n\r\nToo large.\r\n.\r\n",
        "QUIT\r\n",
      ])
      expect(transcript).toMatch(/4\d\d|5\d\d/)
    } finally {
      await close(server)
    }
  })

  it("wraps non-Error store failures from SMTP DATA handling", async () => {
    const { registry } = provisionMailboxRegistry({ agentId: "slugger" })
    const throwingStore = {
      async putRawMessage() {
        throw "string failure"
      },
      async getMessage() {
        return null
      },
      async listMessages() {
        return []
      },
      async readRawMime() {
        return null
      },
      async recordAccess(entry) {
        return { ...entry, id: "access", accessedAt: new Date(0).toISOString() }
      },
      async listAccessLog() {
        return []
      },
    } satisfies MailroomStore
    const server = createMailroomSmtpServer({ registry, store: throwingStore })
    try {
      const port = await listen(server)
      const transcript = await smtpSession(port, [
        "HELO localhost\r\n",
        "MAIL FROM:<owner@example.test>\r\n",
        "RCPT TO:<slugger@ouro.bot>\r\n",
        "DATA\r\n",
        "From: Ari <owner@example.test>\r\n\r\nStore fails.\r\n.\r\n",
        "QUIT\r\n",
      ])
      expect(transcript).toMatch(/4\d\d|5\d\d/)
    } finally {
      await close(server)
    }
  })
})
