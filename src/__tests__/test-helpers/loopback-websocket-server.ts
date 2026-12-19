import type { AddressInfo } from "node:net"
import { WebSocketServer } from "ws"

/**
 * A WebSocket server listening on 127.0.0.1, and the ws:// address that reaches it.
 *
 * It listens on the address the code under test dials. A server on the wildcard address
 * (`port: 0` with no host) leaves 127.0.0.1 on its port free on macOS, so another process
 * can take it. Under load a call then reaches that process and fails with
 * "Unexpected server response: 404", and the test waits out its timeout.
 */
export async function loopbackWebSocketServer(): Promise<{ server: WebSocketServer; url: string }> {
  const server = new WebSocketServer({ port: 0, host: "127.0.0.1" })
  await new Promise<void>((resolve, reject) => {
    server.once("listening", resolve)
    server.once("error", reject)
  })
  return { server, url: `ws://127.0.0.1:${(server.address() as AddressInfo).port}` }
}

export function closeWebSocketServer(server: WebSocketServer): Promise<void> {
  return new Promise((resolve, reject) => server.close((error) => (error ? reject(error) : resolve())))
}
