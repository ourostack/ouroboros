// `node dist/eval/interview-entry.js`: what it sends with every job, and how it reports a failure.
import { afterEach, expect, it, vi } from "vitest"

const runner = vi.hoisted(() => ({ parse: vi.fn(), run: vi.fn() }))
vi.mock("../../eval/interviews/runner", () => ({ parseInterviewArgs: runner.parse, runInterviews: runner.run, X_KIT: {} }))
vi.mock("../../eval/targets", () => ({ resolveTarget: vi.fn() }))
vi.mock("../../eval/report", () => ({ writePrivateReport: vi.fn() }))
vi.mock("../../eval/self-test", () => ({ loadCases: vi.fn() }))
const sandbox = vi.hoisted(() => ({ runSandboxed: vi.fn(), remoteRunCase: vi.fn() }))
vi.mock("../../eval/sandbox/docker", () => ({ dockerCli: vi.fn(), runSandboxed: sandbox.runSandboxed }))
vi.mock("../../eval/sandbox/remote", () => ({ remoteRunCase: sandbox.remoteRunCase, sshStart: vi.fn() }))

const previous = process.exitCode
const argv = process.argv
afterEach(() => {
  process.exitCode = previous
  process.argv = argv
  vi.resetModules()
  vi.restoreAllMocks()
  sandbox.remoteRunCase.mockClear()
  runner.run.mockReset()
})

async function run(flags: string[]): Promise<{ stderr: string[]; exitCode: typeof process.exitCode }> {
  const stderr: string[] = []
  vi.spyOn(process.stderr, "write").mockImplementation(((chunk: string) => { stderr.push(String(chunk)); return true }) as typeof process.stderr.write)
  process.argv = ["node", "interview-entry.js", ...flags]
  process.exitCode = undefined
  runner.parse.mockReturnValue({})
  await import("../../eval/interview-entry")
  await vi.waitFor(() => expect(process.exitCode).toBeDefined())
  return { stderr, exitCode: process.exitCode }
}

const REMOTE = ["--sandbox-ssh", "sanctuary:/tmp/x", "--bundle", "/tmp/x/bundle"]

it("reports failed interviews and exits 1", async () => {
  runner.run.mockRejectedValue(new Error("session X-pilot has already started"))
  expect(await run(REMOTE)).toEqual({ stderr: ["interviews: session X-pilot has already started\n", "code: eval-error\n"], exitCode: 1 })
})

it("sends the run's named agent images with every job, beside the agent's and household's", async () => {
  runner.run.mockResolvedValue({ exitCode: 0 })
  expect((await run([...REMOTE, "--images", "ouro-eval-a:1,ouro-eval-h:1,arm-a=ouro-eval-arm-a:1"])).exitCode).toBe(0)
  expect(sandbox.remoteRunCase).toHaveBeenCalledWith(expect.objectContaining({
    paths: expect.objectContaining({ images: { agent: "ouro-eval-a:1", household: "ouro-eval-h:1", named: { "arm-a": "ouro-eval-arm-a:1" } } }),
  }))
  // The runner is told which images the run names, so a kit that needs another refuses before any session; H is registered.
  expect(runner.run).toHaveBeenCalledWith(expect.anything(), expect.objectContaining({ agentImages: ["arm-a"], kits: expect.objectContaining({ H: expect.objectContaining({ images: ["codex", "openhands"] }) }) }))
  runner.run.mockClear()
  vi.resetModules()
  await run(REMOTE)
  expect(runner.run).toHaveBeenCalledWith(expect.anything(), expect.objectContaining({ agentImages: [] }))
})
