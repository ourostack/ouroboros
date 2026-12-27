import { createServer, type RequestListener } from "node:http"
import { createServer as createTcpServer, type AddressInfo, type Server } from "node:net"
import { afterEach, describe, expect, it, vi } from "vitest"
import { certainlyNotArrived, patientPost } from "../../a2a/client"

const servers: Server[] = []

async function listen(server: Server): Promise<number> {
  servers.push(server)
  await new Promise<void>((ready) => server.listen(0, "127.0.0.1", ready))
  return (server.address() as AddressInfo).port
}

const serve = async (handler: RequestListener) => `http://127.0.0.1:${await listen(createServer(handler))}`
const post = (url: string, signal?: AbortSignal) =>
  patientPost(url, { method: "POST", headers: { "content-type": "application/json" }, body: '{"é":1}', ...(signal ? { signal } : {}) })
const failure = async (sent: Promise<Response>) => await sent.then(() => { throw new Error("it answered") }, (error: Error) => error)

afterEach(async () => {
  vi.useRealTimers()
  await Promise.all(servers.splice(0).map((server) => new Promise((closed) => {
    server.close(closed)
    if ("closeAllConnections" in server) (server as ReturnType<typeof createServer>).closeAllConnections()
  })))
})

describe("patientPost", () => {
  it("sends the body and returns the status and the whole answer, heartbeats included", async () => {
    const url = await serve(async (req, res) => {
      let body = ""
      for await (const chunk of req) body += chunk
      res.writeHead(400, "Bad Request")
      res.write(" ")
      setTimeout(() => res.end(`${req.method} ${req.headers["content-type"]} ${body}`), 20)
    })
    for (let sends = 0; sends < 2; sends++) {
      const response = await post(url)
      expect([response.status, response.statusText]).toEqual([400, "Bad Request"])
      expect(await response.text()).toBe(' POST application/json {"é":1}')
    }
  })

  it("repeats the POST at a 307 or 308's address, and leaves any other redirect to the caller", async () => {
    const seen: string[] = []
    const url = await serve((req, res) => {
      seen.push(`${req.method} ${req.url}`)
      const next = { "/a": [307, "/b"], "/b": [308, "/c"], "/other": [302, "/c"] }[req.url!] as [number, string] | undefined
      if (next) res.writeHead(next[0], { location: next[1] }).end()
      else res.end("arrived")
    })
    expect(await (await post(`${url}/a`)).text()).toBe("arrived")
    expect(seen).toEqual(["POST /a", "POST /b", "POST /c"])
    expect((await post(`${url}/other`)).status).toBe(302)
  })

  it("gives up on an endless redirect", async () => {
    const url = await serve((_req, res) => { res.writeHead(307, { location: "/" }).end() })
    expect((await failure(post(url))).cause).toMatchObject({ message: "redirect count exceeded" })
  })

  it("knows a refused connection never arrived, and that a dropped answer may have", async () => {
    const gone = createServer()
    const port = await listen(gone)
    await new Promise((closed) => servers.pop()!.close(closed))
    expect(certainlyNotArrived(await failure(post(`http://127.0.0.1:${port}`)))).toBe(true)

    const dropped = await serve((_req, res) => { res.write(" "); setTimeout(() => res.destroy(), 20) })
    expect(certainlyNotArrived(await failure(post(dropped)))).toBe(false)
  })

  it("stops when the caller's signal does, even while heartbeats arrive", async () => {
    const stop = new AbortController()
    const url = await serve((_req, res) => { res.write(" "); setTimeout(() => stop.abort(), 20) })
    expect(certainlyNotArrived(await failure(post(url, stop.signal)))).toBe(false)
  })

  it("gives up on a connection that isn't made within ten seconds, and knows the message never arrived", async () => {
    vi.useFakeTimers({ toFake: ["setTimeout", "clearTimeout"] })
    // It accepts the connection and never answers the TLS greeting.
    let greeted!: () => void
    const greeting = new Promise<void>((resolve) => { greeted = resolve })
    const silent = createTcpServer((socket) => { socket.on("error", () => {}); socket.once("data", greeted) })
    const failed = failure(post(`https://127.0.0.1:${await listen(silent)}`))
    await greeting
    vi.advanceTimersByTime(10_000)
    expect(certainlyNotArrived(await failed)).toBe(true)
  })
})
