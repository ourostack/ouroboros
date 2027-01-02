import { execFileSync } from "node:child_process"
import * as fs from "node:fs"
import * as os from "node:os"
import * as path from "node:path"

import { afterEach, describe, expect, it, vi } from "vitest"

import { McpClient } from "../../repertoire/mcp-client"
import { bundledDeskDir, deskMcpServerConfig } from "../../repertoire/desk-mcp"

// The real Desk the package ships (vendor/desk, which `npm run build` fetches), run the way the daemon runs it, on a
// synthetic bundle: a desk folder inside the bundle's Git repository, next to files that are not Desk's.

const temps: string[] = []
const clients: Array<{ client: McpClient; closed: Promise<void>; home: string }> = []
// Keep the original integration test's one-minute push budget for the worker exit too.
const pushTimeout = 60_000

function pushes(home: string): string[] {
  return fs.readdirSync(home).filter((name) => /^push-\d+$/.test(name)).map((name) => path.join(home, name))
}

async function cleanup(dirs: string[], workers: string[]) {
  // The remote ref moves before the detached workers finish updating the bundle's .git.
  await vi.waitFor(() => {
    const pending = workers.filter((worker) => !fs.statSync(`${worker}.exit`, { throwIfNoEntry: false })?.size)
    expect(pending, "Desk pushes still running").toEqual([])
  }, { timeout: pushTimeout })
  const exits = workers.map((worker) => ({ worker, code: fs.readFileSync(`${worker}.exit`, "utf8") }))
  for (const dir of dirs) fs.rmSync(dir, { recursive: true, force: true })
  for (const { worker, code } of exits) {
    if (code !== "0") throw new Error(`Desk worker ${worker} exited with code ${code}`)
  }
}

afterEach(async () => {
  const workers: string[] = []
  for (const { client, closed, home } of clients.splice(0)) {
    client.shutdown()
    await closed
    workers.push(...pushes(home))
  }
  await cleanup(temps.splice(0), workers)
})

function temp(prefix: string): string {
  const dir = fs.realpathSync(fs.mkdtempSync(path.join(os.tmpdir(), prefix)))
  temps.push(dir)
  return dir
}

function git(cwd: string, ...args: string[]): string {
  return execFileSync("git", args, { cwd, encoding: "utf8" }).trim()
}

function text(result: { content: Array<{ type: string; text?: string }> }): string {
  return result.content.map((part) => part.text ?? "").join("\n")
}

/** Every file the harness keeps in the desk folder, with its text. */
function harnessFiles(desk: string): Record<string, string> {
  return Object.fromEntries(["_record", "_friction"].flatMap((folder) =>
    fs.readdirSync(path.join(desk, folder), { recursive: true, withFileTypes: true })
      .filter((entry) => entry.isFile())
      .map((entry) => path.join(entry.parentPath, entry.name))
      .map((file) => [path.relative(desk, file), fs.readFileSync(file, "utf8")])))
}

/** A bundle repository with a desk holding only the harness's record and friction, pushed to a bare remote. */
function syntheticBundle(): { bundle: string; desk: string; remote: string } {
  const remote = path.join(temp("bundle-remote-"), "bundle.git")
  git(path.dirname(remote), "init", "-q", "--bare", "-b", "main", remote)
  const bundle = temp("bundle-")
  git(bundle, "init", "-q", "-b", "main")
  git(bundle, "config", "user.email", "agent@example.com")
  git(bundle, "config", "user.name", "Agent")
  fs.writeFileSync(path.join(bundle, "agent.json"), "{}\n")
  fs.mkdirSync(path.join(bundle, "desk", "_record", "notes"), { recursive: true })
  fs.writeFileSync(path.join(bundle, "desk", "_record", "notes", "note.md"), "a note\n")
  fs.mkdirSync(path.join(bundle, "desk", "_friction"))
  fs.writeFileSync(path.join(bundle, "desk", "_friction", "slow-start.json"), "{\"id\":\"fp-1\"}\n")
  git(bundle, "add", "-A")
  git(bundle, "commit", "-qm", "bundle")
  git(bundle, "remote", "add", "origin", remote)
  git(bundle, "push", "-q", "-u", "origin", "main")
  return { bundle, desk: path.join(bundle, "desk"), remote }
}

describe("the built-in Desk", () => {
  it.skipIf(process.platform === "win32")("files only the public report through the pinned Desk and finds the issue from another bundle", () => {
    const home = temp("friction-gh-")
    const adapter = fs.readFileSync(path.resolve(__dirname, "../../../engine/crates/ouro-daemon/src/hands/friction_issue.mjs"), "utf8")
    // The only program on the child PATH is a fake gh. Its entire issue store is this test's temporary folder.
    fs.writeFileSync(path.join(home, "gh"), `#!${process.execPath}
      const fs = require("node:fs")
      const args = process.argv.slice(2)
      const file = process.env.HOME + "/issue"
      const route = args.find(arg => arg.startsWith("repos/"))
      const say = value => process.stdout.write(JSON.stringify(value))
      const base = "repos/ourostack/shepherd"
      const accounts = fs.existsSync(file + "-signed-out") ? ["old", "kit"] : ["kit"]
      const works = accounts.length === 1 || process.env.GH_TOKEN === "fixture-kit"
      if (args[0] === "--version") process.stdout.write("gh version 2.80.0")
      else if (args[0] === "auth" && args[1] === "status") process.stdout.write(accounts.map((name, i) => "Logged in to github.com account " + name + " (fixture)\\n  - Active account: " + (i === 0)).join("\\n"))
      else if (args[0] === "auth" && args[1] === "token") process.stdout.write("fixture-" + args[args.indexOf("--user") + 1])
      else if (!works) {
        process.stdout.write("HTTP/2.0 401 Unauthorized\\n\\n{}")
        process.stderr.write("gh: Bad credentials (HTTP 401)")
        process.exitCode = 1
      }
      else if (args.includes("graphql") && args.some(arg => arg.includes("issue(number:"))) {
        const duplicateOf = fs.existsSync(file + "-duplicate") ? {state:"OPEN", url:"https://github.com/ourostack/shepherd/issues/9"} : null
        say({data:{repository:{issue:{duplicateOf}}}})
      }
      else if (args.includes("graphql")) {
        const duplicateOf = {number:22, state:"OPEN", repository:{nameWithOwner:"ourostack/desk"}, url:"https://github.com/ourostack/desk/issues/22"}
        say({data:{search:{nodes:fs.existsSync(file + "-redirect") ? [{duplicateOf}] : []}}})
      }
      else if (args.some(arg => arg.startsWith("search/issues?"))) say({items:fs.existsSync(file + "-near") ? [JSON.parse(fs.readFileSync(file + "-near"))] : []})
      else if (route === "repos/ourostack/desk/issues/22") say({state:fs.existsSync(file + "-elsewhere-open") ? "open" : "closed"})
      else if (route === "repos/ourostack/desk/issues/22/comments") fs.writeFileSync(file + "-wrong-queue", fs.readFileSync(0))
      else if (route === base) say({permissions:{push:!fs.existsSync(file + "-no-push")}})
      else if (route.startsWith(base + "/issues?")) {
        const label = new URLSearchParams(route.split("?")[1]).get("labels")
        const issues = (fs.existsSync(file) ? [JSON.parse(fs.readFileSync(file))] : [])
          .filter(issue => !label || issue.labels.some(({name}) => name === label))
        if (!args.includes("--jq")) say(issues)
        else for (const {number, title, html_url, body, labels} of issues) {
          const marker = args[args.indexOf("--jq") + 1].match(/<!-- desk-tool-issue: [a-f0-9]+ -->/)[0]
          say({number, title, url:html_url, marked:body.includes(marker), labelled:labels.length > 0})
          process.stdout.write("\\n")
        }
      }
      else if (route === base + "/issues" && args.includes("POST")) {
        const sent = JSON.parse(fs.readFileSync(0))
        // GitHub drops the labels of an account that can't push, and says nothing.
        const labels = fs.existsSync(file + "-no-push") ? [] : sent.labels.map(name => ({name}))
        const issue = {...sent, labels, number:17, html_url:"https://github.com/ourostack/shepherd/issues/17"}
        fs.writeFileSync(file, JSON.stringify(issue), {flag:"wx"})
        say(issue)
      } else if (route === base + "/issues/17/comments" && args.includes("POST")) {
        fs.writeFileSync(file + "-comment", fs.readFileSync(0))
        say({})
      } else if (route === base + "/issues/17") say({state:fs.existsSync(file + "-duplicate") ? "closed" : "open"})
      else if (route.startsWith(base + "/issues/17/comments?")) {
        say([[{body:"\\u0060\\u0060\\u0060\\n<!-- ouro-claim: example -->\\n\\u0060\\u0060\\u0060"}],
          [{body:"<!-- ouro-claim: shepherd-worker -->", created_at:new Date().toISOString()}]])
      } else if (route === base + "/git/ref/ouro-claims/17") {
        // Nobody has kept a claim on it in Git.
        process.stderr.write("gh: Not Found (HTTP 404)")
        process.exitCode = 1
      } else process.exitCode = 1
    `, { mode: 0o755 })
    const run = (input: Record<string, string>) => JSON.parse(execFileSync(process.execPath, ["--input-type=module", "--eval", adapter], {
      cwd: bundledDeskDir(), env: { HOME: home, PATH: home }, encoding: "utf8",
      input: JSON.stringify(input),
    }))
    const file = (body: string) => run({ product: "shepherd", title: "Review queue stalls", body })
    expect(file("See /home/kit/private")).toMatchObject({ result: "not_filed" })
    expect(run({ product: "shepherd", title: "Already linked", body: "No repeat", previous: "https://example.org/wrong" })).toMatchObject({ result: "not_filed" })
    const places = ["/Volumes/Ada Backup/clients", ".claude/projects/-Users-ada-code", "D:/clients/acme/plan.md",
      "/media/ada/USB/x", "/root/x", "-home-ada-code", "smb://nas/clients", "//server/share/x"]
    for (const [i, place] of places.entries()) {
      const text = `Fails on ${place}`
      expect(i % 2 ? file(text) : run({ product: "shepherd", title: text, body: "Stops." }), place).toMatchObject({ result: "not_filed" })
    }
    expect(fs.readdirSync(home)).toEqual(["gh"])
    const first = file("Pending reviews disappear after a restart.")
    expect(first).toMatchObject({ result: "filed", url: "https://github.com/ourostack/shepherd/issues/17" })
    expect(run({ check: first.url })).toMatchObject({ claim: "claimed", claimed_by: "shepherd-worker" })
    expect(JSON.parse(fs.readFileSync(path.join(home, "issue"), "utf8"))).toMatchObject({
      title: "Review queue stalls", body: expect.stringMatching(/^Pending reviews disappear after a restart\.\n\n<!-- desk-tool-issue: [a-f0-9]+ -->\n$/),
    })
    expect(file("Also happens when a worker exits.")).toMatchObject({ result: "known", url: first.url })
    expect(JSON.parse(fs.readFileSync(path.join(home, "issue-comment"), "utf8")).body).toContain("Also happens when a worker exits.")
    fs.rmSync(path.join(home, "issue-comment"))
    expect(file(`Fails on ${places[0]}`)).toMatchObject({ result: "not_filed" })
    expect(fs.existsSync(path.join(home, "issue-comment"))).toBe(false)

    fs.rmSync(path.join(home, "issue"))
    fs.writeFileSync(path.join(home, "issue-no-push"), "")
    expect(file("Pending reviews disappear.")).toMatchObject({ result: "filed" })
    expect(file("Again.")).toMatchObject({ result: "known", url: first.url })
    fs.writeFileSync(path.join(home, "issue"), JSON.stringify({ number: 17, title: "review queue  stalls", html_url: first.url, body: "A person wrote this.", labels: [] }))
    expect(file("Again.")).toMatchObject({ result: "known", url: first.url })

    fs.writeFileSync(path.join(home, "issue-duplicate"), "")
    expect(run({ product: "shepherd", title: "Reviews never resume", body: "Again.", previous: first.url }))
      .toMatchObject({ result: "known", url: "https://github.com/ourostack/shepherd/issues/9" })
    fs.rmSync(path.join(home, "issue-duplicate"))

    fs.rmSync(path.join(home, "issue"))
    const near = { number: 9, title: "Reviews get stuck", html_url: "https://github.com/ourostack/shepherd/issues/9", body: "", labels: [] }
    fs.writeFileSync(path.join(home, "issue-near"), JSON.stringify(near))
    expect(file("Pending reviews disappear.")).toMatchObject({ result: "filed", closest_issues: [{ title: near.title, url: near.html_url }], closest_next: expect.stringContaining("--duplicate-of") })

    fs.rmSync(path.join(home, "issue"))
    fs.writeFileSync(path.join(home, "issue-signed-out"), "")
    expect(file("See https://example.org/media/x and state/ouro.db.")).toMatchObject({ result: "filed" })
    expect(file("Again.")).toMatchObject({ result: "known", url: first.url })
    expect(run({ check: first.url })).toMatchObject({ claim: "claimed" })
    fs.rmSync(path.join(home, "issue-signed-out"))

    fs.rmSync(path.join(home, "issue"))
    const elsewhere = "https://github.com/ourostack/desk/issues/22"
    const moved = () => run({ product: "shepherd", title: "Review queue stalls", body: "Again.", previous: elsewhere })
    fs.writeFileSync(path.join(home, "issue-elsewhere-open"), "")
    expect(moved()).toMatchObject({ result: "known", url: elsewhere })
    expect(fs.existsSync(path.join(home, "issue"))).toBe(false)
    fs.rmSync(path.join(home, "issue-elsewhere-open"))
    expect(moved()).toMatchObject({ result: "filed", url: first.url })
    fs.writeFileSync(path.join(home, "issue-redirect"), "")
    expect(run({ product: "shepherd", title: "Worker disappears", body: "Worker exits on reload." })).toMatchObject({ result: "not_filed" })
    expect(fs.existsSync(path.join(home, "issue-wrong-queue"))).toBe(false)
  })

  it("keeps the bundle and remote for a late Git write even when the worker fails", async () => {
    const { bundle, remote } = syntheticBundle()
    const home = temp("home-")
    fs.writeFileSync(path.join(home, "push-1"), "")
    fs.writeFileSync(path.join(home, "push-1.exit"), "1")
    fs.writeFileSync(path.join(home, "push-2"), "")
    const removing = cleanup(temps.splice(0), pushes(home))
    await new Promise((resolve) => setImmediate(resolve))
    git(bundle, "fetch", "origin")
    fs.writeFileSync(path.join(home, "push-2.exit"), "0")
    await expect(removing).rejects.toThrow("push-1 exited with code 1")
    expect(fs.existsSync(bundle)).toBe(false)
    expect(fs.existsSync(path.dirname(remote))).toBe(false)
  })

  it("reports a real removal error", async () => {
    const root = temp("desk-cleanup-")
    fs.writeFileSync(path.join(root, "file"), "")
    await expect(cleanup([path.join(root, "file", "child")], [])).rejects.toMatchObject({ code: "ENOTDIR" })
  })

  it("serves the desk it is bound to, and changes it only through commits of its own", async () => {
    expect(fs.existsSync(path.join(bundledDeskDir(), "mcp", "bootstrap.cjs"))).toBe(true)
    const { bundle, desk, remote } = syntheticBundle()
    const decoy = temp("decoy-desk-")
    const home = temp("home-")
    const config = deskMcpServerConfig(desk)
    const observer = path.join(__dirname, "fixtures", "desk-pushes.cjs")
    const client = new McpClient({ ...config, env: { HOME: home, DESK: decoy, NODE_OPTIONS: `--require ${JSON.stringify(observer)}` } })
    const closed = new Promise<void>((resolve) => client.onClose(resolve))
    clients.push({ client, closed, home })
    await client.connect()

    const tools = (await client.listTools()).map((tool) => tool.name)
    expect(tools).toEqual(expect.arrayContaining(["task_create", "task_update", "task_archive", "track_create", "desk_status", "desk_search", "desk_skill"]))

    // A fresh HOME makes Desk unpack its runtime first; it says when it has bound its root.
    const deadline = Date.now() + 90_000
    let root: { path: string | null; source: string | null } = { path: null, source: null }
    while (root.path === null && Date.now() < deadline) {
      root = JSON.parse(text(await client.callTool("desk_status", {}))).root
      if (root.path === null) await new Promise((resolve) => setTimeout(resolve, 500))
    }
    expect(root).toEqual({ path: desk, source: "explicit-root" })

    fs.writeFileSync(path.join(bundle, "agent.json"), "{\"dirty\":true}\n")
    // What the harness writes while Desk runs, and has not committed yet.
    fs.appendFileSync(path.join(desk, "_record", "notes", "note.md"), "a second line\n")
    fs.writeFileSync(path.join(desk, "_friction", "new.json"), "{\"id\":\"fp-2\"}\n")
    const kept = harnessFiles(desk)
    expect(Object.keys(kept)).toHaveLength(3)
    expect(text(await client.callTool("track_create", { slug: "errands", title: "Errands", scope: "Small things to do" }))).not.toMatch(/error/i)
    await vi.waitFor(() => expect(pushes(home)).toHaveLength(1), { timeout: pushTimeout })
    expect(JSON.parse(text(await client.callTool("task_create", { track: "errands", slug: "buy-milk", title: "Buy milk" })))).toMatchObject({ status: "created", path: "errands/buy-milk/task.md" })

    expect(fs.existsSync(path.join(desk, "errands", "buy-milk", "task.md"))).toBe(true)
    expect(fs.existsSync(path.join(decoy, "errands"))).toBe(false)
    // Desk commits and pushes in the background, a moment after it answers. One push may carry both saves.
    const pushed = () => git(remote, "log", "--format=%s", "main").split("\n").filter((subject) => subject.startsWith("task_create"))
    await vi.waitFor(() => expect(pushed()).toEqual(["task_create: errands/buy-milk"]), { timeout: pushTimeout, interval: 500 })
    expect(git(bundle, "status", "--porcelain", "--", "agent.json")).toBe("M agent.json")
    expect(harnessFiles(desk)).toEqual(kept)
    expect(git(bundle, "status", "--porcelain", "--", "desk").split("\n").map((line) => line.trim())).toEqual(["M desk/_record/notes/note.md", "?? desk/_friction/new.json"])
  })
})
