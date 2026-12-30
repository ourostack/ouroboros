import * as fs from "node:fs"
import * as os from "node:os"
import * as path from "node:path"

import { describe, expect, it, vi } from "vitest"

const {
  runCli,
  tellOwners,
  validateIntentionalDebt,
} = require(path.resolve(__dirname, "../../../scripts/intentional-debt-gate.cjs"))

function validDocument(overrides: Record<string, unknown> = {}) {
  return {
    schemaVersion: 1,
    items: [{
      id: "mailroom-encrypted-raw-orphans",
      status: "open",
      owner: "Mailroom",
      due: "2026-09-30",
      removalCriteria: "Replace upload ordering with a transaction and sweep verified orphan raw objects.",
      ...overrides,
    }],
  }
}

describe("intentional debt gate", () => {
  it("accepts a complete open item before its due date", () => {
    expect(validateIntentionalDebt(validDocument(), new Date("2026-09-29T23:59:59.999Z"))).toEqual({
      ok: true,
      errors: [],
      message: "intentional debt gate: pass (1 open item)",
    })
  })

  it("fails an open item on and after its due date", () => {
    const onDueDate = validateIntentionalDebt(validDocument(), new Date("2026-09-30T00:00:00.000Z"))
    expect(onDueDate.ok).toBe(false)
    expect(onDueDate.errors.join("\n")).toContain("mailroom-encrypted-raw-orphans")
    expect(onDueDate.errors.join("\n")).toContain("due 2026-09-30")

    expect(validateIntentionalDebt(validDocument(), new Date("2026-10-01T00:00:00.000Z")).ok).toBe(false)
  })

  it("rejects malformed ownership, dates, status, and removal criteria", () => {
    for (const overrides of [
      { id: "" },
      { owner: "" },
      { due: "September 30" },
      { status: "ignored" },
      { removalCriteria: "" },
    ]) {
      const result = validateIntentionalDebt(validDocument(overrides), new Date("2026-08-18T00:00:00.000Z"))
      expect(result.ok).toBe(false)
    }
  })

  it("does not fail a resolved item after its former due date", () => {
    expect(validateIntentionalDebt(
      validDocument({ status: "resolved" }),
      new Date("2026-10-01T00:00:00.000Z"),
    )).toEqual({
      ok: true,
      errors: [],
      message: "intentional debt gate: pass (0 open items)",
    })
  })

  it("keeps the repository debt file valid at the task's release date", () => {
    const document = JSON.parse(fs.readFileSync(path.resolve(process.cwd(), "docs/intentional-debt.json"), "utf8"))
    expect(validateIntentionalDebt(document, new Date("2026-08-18T00:00:00.000Z")).ok).toBe(true)
  })

  describe("an entry the base branch already has", () => {
    const due = new Date("2026-10-01T00:00:00.000Z")

    it("falls due without failing a change that leaves it alone, and is named", () => {
      const reordered = { schemaVersion: 1, items: [Object.fromEntries(Object.entries(validDocument().items[0]).reverse())] }
      expect(validateIntentionalDebt(validDocument(), due, reordered)).toEqual({
        ok: true,
        errors: [],
        message: "intentional debt gate: pass (1 open item)\n" +
          "already due on the base branch, and its owner's to act on: mailroom-encrypted-raw-orphans (Mailroom, due 2026-09-30)",
      })
    })

    it("still fails a change that adds a due entry, edits one or reopens one", () => {
      for (const base of [
        { schemaVersion: 1, items: [] },
        {},
        validDocument({ id: "something-else" }),
        validDocument({ removalCriteria: "Something easier." }),
        validDocument({ status: "resolved" }),
      ]) {
        const result = validateIntentionalDebt(validDocument(), due, base)
        expect(result.ok).toBe(false)
        expect(result.errors).toEqual(["mailroom-encrypted-raw-orphans: open intentional debt is due 2026-09-30; resolve it or give it a later date"])
      }
    })

    it("still fails when it was never valid", () => {
      const invalid = validDocument({ owner: "" })
      expect(validateIntentionalDebt(invalid, due, invalid).errors).toEqual(["mailroom-encrypted-raw-orphans: owner is required"])
    })
  })

  describe("telling the owner", () => {
    const now = new Date("2026-09-30T00:00:00.000Z")
    const title = "Intentional debt is due: mailroom-encrypted-raw-orphans"
    function fakeGh(open: Array<{ number: number; title: string }>) {
      const calls: string[][] = []
      const gh = (...args: string[]) => {
        calls.push(args)
        return args[1] === "list" ? JSON.stringify(open) : ""
      }
      return { gh, changes: () => calls.filter((args) => args[1] !== "list"), calls }
    }

    it("opens one issue that names the owner, the date and what ends it", () => {
      const { gh, changes } = fakeGh([])
      expect(tellOwners(validDocument(), { repo: "o/r", now, gh })).toEqual([
        "mailroom-encrypted-raw-orphans: due 2026-09-30, opened an issue for Mailroom",
      ])
      expect(changes()).toEqual([["issue", "create", "-R", "o/r", "--title", title, "--label", "bug", "--assignee", "arimendelow", "--body", expect.stringMatching(
        /For Mailroom[^]*due on 2026-09-30[^]*Replace upload ordering/,
      )]])
    })

    it("opens no second one, and looks only at issues this job opened", () => {
      const { gh, changes, calls } = fakeGh([{ number: 7, title }])
      expect(tellOwners(validDocument(), { repo: "o/r", now, gh })).toEqual([
        "mailroom-encrypted-raw-orphans: still due, and its issue is open",
      ])
      expect(changes()).toEqual([])
      expect(calls[0]).toEqual(expect.arrayContaining(["--author", "app/github-actions"]))
    })

    it("closes it once the entry is resolved, re-dated or gone, and touches no other issue", () => {
      for (const document of [validDocument({ status: "resolved" }), validDocument({ due: "2026-10-07" }), { schemaVersion: 1, items: [] }]) {
        const { gh, changes } = fakeGh([{ number: 7, title }, { number: 8, title: "Is any intentional debt is due: soon?" }])
        expect(tellOwners(document, { repo: "o/r", now, gh })).toEqual(["#7: closed, because its entry is no longer due"])
        expect(changes()).toEqual([["issue", "close", "7", "-R", "o/r", "--comment", expect.any(String)]])
      }
    })

    it("says so when nothing is due", () => {
      const { gh, changes } = fakeGh([])
      expect(tellOwners(validDocument({ due: "2026-10-07" }), { repo: "o/r", now, gh })).toEqual(["no intentional debt is due"])
      expect(changes()).toEqual([])
    })

    it("fails instead of skipping an entry it can't read", () => {
      const { gh, calls } = fakeGh([])
      expect(() => tellOwners(validDocument({ due: undefined }), { repo: "o/r", now, gh })).toThrow("due must be a real YYYY-MM-DD date")
      expect(calls).toEqual([])
    })

    it("runs from the command line, where the check itself also works", () => {
      const dir = fs.mkdtempSync(path.join(os.tmpdir(), "intentional-debt-"))
      const filePath = path.join(dir, "debt.json")
      const log = vi.spyOn(console, "log").mockImplementation(() => {})
      const error = vi.spyOn(console, "error").mockImplementation(() => {})
      try {
        fs.writeFileSync(filePath, JSON.stringify(validDocument({ due: "2020-01-01" })))
        const { gh, changes } = fakeGh([])
        expect(runCli(["--tell-owners", "o/r"], { filePath, gh })).toBe(0)
        expect(changes()).toHaveLength(1)
        expect(log).toHaveBeenCalledWith("mailroom-encrypted-raw-orphans: due 2020-01-01, opened an issue for Mailroom")
        expect(runCli([filePath])).toBe(1)
        expect(error).toHaveBeenCalledWith("intentional debt gate: fail (1 error)")
      } finally {
        log.mockRestore()
        error.mockRestore()
        fs.rmSync(dir, { recursive: true, force: true })
      }
    })

    it("has a daily job on main that may open issues", () => {
      const workflow = fs.readFileSync(path.resolve(process.cwd(), ".github/workflows/intentional-debt.yml"), "utf8")
      expect(workflow).toContain("schedule:")
      expect(workflow).toContain("issues: write")
      expect(workflow).toContain("node scripts/intentional-debt-gate.cjs --tell-owners")
    })
  })
})
