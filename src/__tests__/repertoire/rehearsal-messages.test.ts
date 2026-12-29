import * as fs from "node:fs"
import * as os from "node:os"
import * as path from "node:path"
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest"
import { replayWindowPath } from "../../a2a/replay-harness"
import * as identity from "../../heart/identity"
import { rehearsalMessageRefusal } from "../../repertoire/rehearsal-messages"
import { execTool } from "../../repertoire/tools"
import { mockOwners } from "../test-helpers/replay-owners"

vi.mock("node:fs", async (importOriginal) => ({ ...(await importOriginal<typeof fs>()) }))

let root: string
beforeEach(() => {
  root = fs.mkdtempSync(path.join(os.tmpdir(), "rehearsal-messages-"))
  fs.mkdirSync(path.join(root, "state", "replay"), { recursive: true })
  fs.writeFileSync(path.join(root, "state", "replay", "identities.json"), JSON.stringify({ friends: { "replay-1": {}, "replay-2": {} } }))
})
afterEach(() => { vi.restoreAllMocks(); fs.rmSync(root, { recursive: true, force: true }) })

const turnOf = (friendId: string, more: object = {}) => ({ signin: async () => undefined, agentRoot: root, context: { friend: { id: friendId, name: "Friend", trustLevel: "family" } }, ...more }) as any
const reminder = (name: string, filer: string | null) => {
  fs.mkdirSync(path.join(root, "awaiting"), { recursive: true })
  fs.writeFileSync(path.join(root, "awaiting", `${name}.md`), `---\ncondition: look again\ncadence: 1d\nalert: a2a\nmode: full\nmax_age: null\nstatus: pending\ncreated_at: 2026-12-24T19:36:26.000Z\nfiled_from: a2a\nfiled_for_friend_id: ${filer}\nfiled_from_key: k\n---\n\nlook again\n`)
}
const held = (id: string, friendId: string, friendName: string) => ({ id, friendId, friendName })

describe("a rehearsal's messages (ourostack/butler#202)", () => {
  it("stops send_message to a real agent before anything is written, and says so", async () => {
    vi.spyOn(identity, "getAgentRoot").mockReturnValue(root)
    const said = await execTool("send_message", { friendId: "real-peer", channel: "a2a", content: "hello" }, turnOf("replay-1"))
    expect(said).toContain("this is a rehearsal, so nothing was sent")
    expect(fs.readdirSync(path.join(root, "state"))).toEqual(["replay"])
  })

  it.each([
    ["send_message", { friendId: "real-peer" }], ["send_message", { friendId: "self" }], ["surface", { friendId: "real-peer" }],
    ["a2a_send_message", { friend_id: "real-peer" }], ["coordinate", { friend_id: "real-peer" }], ["send_result", { request_id: "r" }],
    ["mail_send", { draft_id: "d" }], ["mailbox_send", { to: "owner" }], ["mailbox_deliver", { code: "c" }], ["graph_mutate", { method: "POST", path: "/me/sendMail" }], ["teams_send_message", { user_id: "u" }], ["shepherd_send", { session: "s" }],
    ["send_session_message", { session_id: "s" }], ["create_session", { name: "n" }], ["answer_session_input", { session_id: "s" }],
    ["respond_to_session_plan_v2", { session_id: "s" }], ["save_session_automation", { session_id: "s" }], ["run_workflow", { workflow_id: "w" }],
    ["app_sessions_restart", { action: "enqueue", why: "hung" }], ["shepherd_signal", { session: "s", status: "hi" }], ["file_ouroboros_bug", { title: "t" }],
    ["ado_mutate", { method: "POST" }], ["ado_batch_update", {}], ["ado_create_epic", { title: "t" }], ["ado_create_issue", { title: "t" }],
    ["ado_move_items", {}], ["ado_restructure_backlog", {}], ["ado_query", { method: "POST", path: "/p/_apis/wit/workItems/1/comments" }],
    ["shell", { command: "ouro approvals --agent me decide a1 yes" }], ["shell", { command: "ouro approvals 2>&1 && ouro msg --to helper hi" }], ["shell", { command: "shepherd wakes --json poll" }],
    ["shell", { command: "ouro mailbox send" }], ["shell", { command: "ouro approvals decide a1 yes" }], ["shell", { command: "shepherd wakes poll" }],
    ["shell", { command: "command ouro msg --to helper hi" }], ["shell", { command: "sed -n '1e ouro msg --to helper hi' f" }], ["shell", { command: "sed -n 1p -e '1e ouro msg --to helper hi' f" }],
    ["coding_spawn", { prompt: "p" }], ["coding_send_input", { input: "i" }],
    ["shell", { command: "ouro msg --to helper --why x hello" }], ["shell", { command: "cd /tmp && ouro a2a message --to https://peer.example --text hi" }],
    ["shell", { command: "shepherd send abc hi" }], ["shell", { command: "ouro-v2 run-turn --message hi" }], ["shell", { command: "ouro event submit --source x" }],
    ["shell", { command: "ouro \"msg\" --to helper hi" }], ["shell", { command: "echo $(/usr/bin/ouro m\\sg --to helper hi)" }], ["shell", { command: "bash -c 'ouro --agent me poke me'" }],
    ["shell", { command: "ouro \\\n  msg --to helper hi" }], ["shell", { command: "npx ouro.bot@latest msg --to helper hi" }], ["shell", { command: "ouro" }],
    ["shell", { command: "find . -exec ouro msg --to helper hi ;" }], ["shell", { command: "grep x \"$(ouro msg --to helper hi)\"" }],
  ])("refuses %s %j in a rehearsal and leaves it alone in a real turn", (name, args) => {
    expect(rehearsalMessageRefusal(name, args, turnOf("replay-1"))).toContain(`${name} would reach a real person or agent`)
    expect(rehearsalMessageRefusal(name, args, turnOf("household"))).toBeNull()
    expect(rehearsalMessageRefusal(name, args, undefined)).toBeNull()
  })

  it("lets a rehearsal's shell read, and refuses the private turn ponder starts", () => {
    for (const command of ["cat psyche/TACIT.md", "ouro sessions --limit 5", "ouro status; echo msg", "grep -rn \"ouro msg\" docs", "ouro msg --help", "ouro friend list --agent me", "ouro --agent me status", "shepherd messages abc", "git -C ~/code/shepherd log", "find ~/code/ouro -name x", "grep -E \"ouro msg|ouro poke\" docs", "ouro mailbox list", "ouro mailbox read L7", "ouro approvals", "ouro approvals --json --agent me", "ouro approvals 2>&1", "ouro approvals 2>/dev/null | head", "shepherd quota --json", "shepherd wakes --json", "ouro peer-board", "shepherd workflows", "shepherd quota status", "shepherd wakes status", "command -v ouro", "pgrep -fl ouro", "sed -n 1,5p ~/bin/ouro", undefined]) expect(rehearsalMessageRefusal("shell", { command }, turnOf("replay-1"))).toBeNull()
    for (const args of [{ path: "/p/_apis/wit/workItems/1" }, { method: "POST", path: "/p/_apis/wit/wiql" }]) expect(rehearsalMessageRefusal("ado_query", args, turnOf("replay-1"))).toBeNull()
    expect(rehearsalMessageRefusal("ponder", {}, turnOf("replay-1"))).toContain("ponder would start a private turn that can reach a real person or agent")
    expect(rehearsalMessageRefusal("ponder", {}, turnOf("household"))).toBeNull()
  })

  it("lets one replay identity's turn write to another, and other tools run", () => {
    expect(rehearsalMessageRefusal("send_message", { friendId: "replay-2" }, turnOf("replay-1"))).toBeNull()
    expect(rehearsalMessageRefusal("a2a_send_message", { friend_id: "replay-2" }, turnOf("replay-1"))).toBeNull()
    expect(rehearsalMessageRefusal("read_file", { path: "x" }, turnOf("replay-1"))).toBeNull()
    expect(rehearsalMessageRefusal("app_sessions_restart", { action: "status" }, turnOf("replay-1"))).toBeNull()
  })

  it("follows surface to the person behind the held thought it answers", () => {
    const refused = (args: object, delegatedOrigins?: object[]) => rehearsalMessageRefusal("surface", args as never, turnOf("replay-1", { delegatedOrigins })) !== null
    const queue = [held("a", "real-peer", "Robin"), held("b", "replay-2", "Stand-in")]
    expect(refused({ delegationId: "a" }, queue)).toBe(true)
    expect(refused({ delegationId: "b" }, queue)).toBe(false)
    expect(refused({ friendId: "robin" }, queue)).toBe(true)
    expect(refused({ friendId: "stand-in" }, queue)).toBe(false)
    expect(refused({}, [queue[0]!])).toBe(true)
    // Nobody is named, so the tool sends nothing and says what is missing.
    expect(refused({}, queue)).toBe(false)
    expect(refused({ delegationId: "gone" }, queue)).toBe(false)
    expect(refused({})).toBe(false)
  })

  it("holds for a reminder a rehearsal filed, whose turn has no friend", () => {
    vi.spyOn(identity, "getAgentRoot").mockReturnValue(root)
    reminder("later", "replay-1")
    const ticking = { signin: async () => undefined, autonomousAwaitName: "later" } as any
    expect(rehearsalMessageRefusal("surface", { friendId: "real-peer" }, ticking)).not.toBeNull()
    expect(rehearsalMessageRefusal("surface", { friendId: "replay-1" }, ticking)).toBeNull()
    // With no release test running, a question for the owner would go to his real chat.
    expect(rehearsalMessageRefusal("resolve_await", { name: "later", verdict: "ask_owner" }, ticking)).not.toBeNull()
    expect(rehearsalMessageRefusal("resolve_await", { name: "later", verdict: "yes" }, ticking)).toBeNull()
  })

  it("won't close a reminder a real person filed, which would tell them, and leaves the rest to the tool", () => {
    reminder("theirs", "household")
    reminder("nobodys", null)
    const refused = (name: string, verdict: string) => rehearsalMessageRefusal("resolve_await", { name, verdict }, turnOf("replay-1")) !== null
    for (const name of ["theirs", "nobodys"]) expect([refused(name, "yes"), refused(name, "ask_owner"), refused(name, "no")]).toEqual([true, true, false])
    expect(refused("missing", "yes")).toBe(false)
  })

  it("lets a rehearsal ask the owner while its release test runs, since the question goes to the test's own file", () => {
    const dir = path.dirname(replayWindowPath(root))
    fs.writeFileSync(replayWindowPath(root), JSON.stringify({ friends: { "replay-1": { expiresAt: new Date(Date.now() + 600_000).toISOString() } } }))
    fs.chmodSync(dir, 0o755)
    fs.chmodSync(replayWindowPath(root), 0o644)
    mockOwners(fs, (file) => (file.startsWith(dir) ? 0 : fs.statSync(file).uid))
    reminder("later", "replay-1")
    reminder("ended", "replay-2")
    expect(rehearsalMessageRefusal("resolve_await", { name: "later", verdict: "ask_owner" }, turnOf("replay-1"))).toBeNull()
    expect(rehearsalMessageRefusal("resolve_await", { name: "ended", verdict: "ask_owner" }, turnOf("replay-2"))).not.toBeNull()
  })
})
