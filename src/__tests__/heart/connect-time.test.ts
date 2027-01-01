import dns from "node:dns"
import * as http from "node:http"
import type { AddressInfo } from "node:net"
import { afterEach, describe, expect, it, vi } from "vitest"

import "../../heart/connect-time"
import { nodeVaultRequest } from "../../repertoire/bitwarden-native"

/** `vault.example.test` has two addresses, and this process can't look at its sockets for a second once it dials. */
function busyWhileConnecting() {
  vi.spyOn(dns, "lookup").mockImplementation(((_host: string, _options: unknown, done: (error: null, found: dns.LookupAddress[]) => void) => {
    process.nextTick(() => {
      done(null, [{ address: "127.0.0.1", family: 4 }, { address: "::1", family: 6 }])
      process.nextTick(() => Atomics.wait(new Int32Array(new SharedArrayBuffer(4)), 0, 0, 1_000))
    })
  }) as never)
}

describe("connect time", () => {
  afterEach(() => { vi.restoreAllMocks() })

  it("reaches a healthy server from a process too busy to notice the connection for a second", async () => {
    const server = http.createServer((_request, response) => response.end("here"))
    await new Promise<void>((resolve) => server.listen(0, "127.0.0.1", resolve))
    try {
      const url = `http://vault.example.test:${(server.address() as AddressInfo).port}/`
      busyWhileConnecting()
      const vault = await nodeVaultRequest(url, { method: "GET", headers: {} })
      expect(vault.body).toBe("here")
      expect(await (await fetch(url)).text()).toBe("here")
    } finally {
      server.closeAllConnections()
      await new Promise((resolve) => server.close(resolve))
    }
  })

  it("holds a vault request to its own time limit while it connects, not to the 5 s Node's agent gives", async () => {
    // Node runs due timers in order, so after a stall the request's own limit still comes before this one.
    let agentsLimitNear = false
    let timer: ReturnType<typeof setTimeout> | undefined
    vi.spyOn(dns, "lookup").mockImplementation((() => { timer = setTimeout(() => { agentsLimitNear = true }, 4_000) }) as never)
    await expect(nodeVaultRequest("http://vault.example.test/alive", { method: "GET", headers: {} }, 50)).rejects.toMatchObject({ name: "TimeoutError" })
    clearTimeout(timer)
    expect(agentsLimitNear).toBe(false)
  })
})
