import { expect, it } from "vitest"
import { parseStopArgs, runStopCommand, type HostRun } from "../../eval/stop-command"

/** A fake Docker host: labelled ids per kind, removed when asked. */
function fakeHost(start: { containers: string[]; networks: string[]; images: string[] }, over: { failOn?: string; keep?: string } = {}) {
  const state = { containers: [...start.containers], networks: [...start.networks], images: [...start.images] }
  const calls: string[] = []
  const run: HostRun = async (argv) => {
    const line = argv.join(" ")
    calls.push(line)
    if (over.failOn && line.startsWith(over.failOn)) return { code: 1, stdout: "" }
    const kind = line.startsWith("docker ps") || line.startsWith("docker rm ") ? "containers" : line.startsWith("docker network") ? "networks" : "images"
    if (line.includes("--filter label=ouro.eval=1")) return { code: 0, stdout: state[kind].map((id) => `${id}\n`).join("") }
    state[kind] = state[kind].filter((id) => !argv.includes(id) || id === over.keep)
    return { code: 0, stdout: "" }
  }
  return { run, calls }
}

it("reads only a plain host and an absolute folder", () => {
  expect(parseStopArgs(["--sandbox-ssh", "sanctuary:/mnt/user/eval"])).toEqual({ host: "sanctuary", root: "/mnt/user/eval" })
  for (const bad of [[], ["--sandbox-ssh"], ["--other", "a:/b"], ["--sandbox-ssh", "sanctuary"], ["--sandbox-ssh", ":/b"], ["--sandbox-ssh", "a;b:/c"], ["--sandbox-ssh", "a:rel"], ["--sandbox-ssh", "a:/x/../y"], ["--sandbox-ssh", "a:/x y"], ["--sandbox-ssh", "a:/b", "x"], ["--sandbox-ssh", "-oProxyCommand:/b"]]) {
    expect(() => parseStopArgs(bad), bad.join(" ")).toThrow(/^usage: npm run eval:stop/)
  }
})

it("removes every labelled container, network and image, and reads back that none remain", async () => {
  const host = fakeHost({ containers: ["c1", "c2"], networks: ["n1"], images: ["i1", "i1", "i2"] })
  const printed: string[] = []
  const result = await runStopCommand({ host: "sanctuary", root: "/e" }, host.run, (text) => printed.push(text))
  expect(result).toEqual({ exitCode: 0, removed: { containers: 2, networks: 1, images: 2 }, remaining: { containers: 0, networks: 0, images: 0 } })
  expect(host.calls).toEqual([
    "docker ps -aq --filter label=ouro.eval=1",
    "docker network ls -q --filter label=ouro.eval=1",
    "docker images -q --filter label=ouro.eval=1",
    "docker rm -f c1 c2",
    "docker network rm n1",
    "docker rmi -f i1 i2",
    "docker ps -aq --filter label=ouro.eval=1",
    "docker network ls -q --filter label=ouro.eval=1",
    "docker images -q --filter label=ouro.eval=1",
  ])
  expect(printed).toEqual(["removed 2 containers, 1 networks and 2 images labelled ouro.eval=1 on sanctuary", "read back: none remain"])
})

it("removes nothing when nothing is labelled", async () => {
  const host = fakeHost({ containers: [], networks: [], images: [] })
  const result = await runStopCommand({ host: "s", root: "/e" }, host.run, () => undefined)
  expect(result).toMatchObject({ exitCode: 0 })
  expect(host.calls.filter((call) => call.startsWith("docker rm") || call.startsWith("docker network rm") || call.startsWith("docker rmi"))).toEqual([])
})

it("fails the read-back when something stays", async () => {
  const left = fakeHost({ containers: ["c1"], networks: [], images: [] }, { keep: "c1" })
  const printed: string[] = []
  expect(await runStopCommand({ host: "s", root: "/e" }, left.run, (text) => printed.push(text))).toMatchObject({ exitCode: 1, remaining: { containers: 1 } })
  expect(printed[1]).toBe("read back: 1 containers, 0 networks and 0 images remain")
})

it("throws when a step exits with an error, naming the step only", async () => {
  const host = fakeHost({ containers: ["c1"], networks: [], images: [] }, { failOn: "docker rm" })
  await expect(runStopCommand({ host: "s", root: "/e" }, host.run, () => undefined)).rejects.toThrow(/^docker rm -f exited 1$/)
})
