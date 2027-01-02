import * as path from "node:path"
import { createRequire } from "node:module"
import { describe, expect, it } from "vitest"

type Case = { id: string; issue?: number; where: string; given: string; pass: string; trial?: string }
const { wordProblems } = createRequire(import.meta.url)(
  path.resolve(__dirname, "../../../scripts/harness-words-gate.cjs"),
) as { wordProblems: (files: Record<string, string>, cases: Case[], exists?: (file: string) => boolean) => string[] }

const ferry: Case = { id: "ferry", where: "direct", given: "Mira asks about the ferry.", pass: "Opens the timetable." }
const lines = (...all: string[]) => `concat!(\n${all.map((line) => `    ${line},\n`).join("")})\n`

describe("harness words gate", () => {
  it("passes one line or many, with quotes inside and Windows line endings", () => {
    const text = lines('/* ferry */ "Say \\"late\\". "', '/* ferry */ "Look first."')
    expect(wordProblems({ "a.inc": '/* ferry */ "Look first."\n', "b.inc": text, "c.inc": text.replaceAll("\n", "\r\n") }, [ferry])).toEqual([])
  })

  it("fails a line without a case, and one whose case is gone", () => {
    expect(wordProblems({ "a.inc": lines('/* ferry */ "Look first. "', '"Be nice. "', '/* kind */ "Be kind."') }, [ferry])).toEqual([
      expect.stringContaining("a.inc:3: write this line as"),
      expect.stringContaining("a.inc:4: engine/words/cases.json has no case kind"),
    ])
  })

  it("fails a second sentence slipped in beside a labelled one", () => {
    expect(wordProblems({ "a.inc": lines('/* ferry */ "Look first. ", "Be nice."') }, [ferry])).toContainEqual(expect.stringContaining("a.inc:2: write this line as"))
    expect(wordProblems({ "a.inc": '/* ferry */ "Look first. Be nice."' }, [ferry])).toEqual([expect.stringContaining("a.inc:1: give each sentence a line")])
    expect(wordProblems({ "a.inc": '/* ferry */ "Look first."\n/* ferry */ "Be nice."\n' }, [ferry])).toEqual([expect.stringContaining("between `concat!(` and `)`")])
  })

  it("fails a case no line names, unless it is one of the issue's", () => {
    const files = { "a.inc": '/* ferry */ "Look first."' }
    expect(wordProblems(files, [ferry, { ...ferry, id: "quiet", issue: 8 }])).toEqual([])
    expect(wordProblems(files, [ferry, { ...ferry, id: "quiet" }])).toEqual([expect.stringContaining("no line names quiet")])
  })

  it("fails a case that is there twice, is missing a part, or names a trial that is gone", () => {
    const files = { "a.inc": '/* ferry */ "Look first."' }
    expect(wordProblems(files, [ferry, ferry])).toEqual([expect.stringContaining("ferry is there twice")])
    expect(wordProblems(files, [{ ...ferry, where: "space" }])).toEqual([expect.stringContaining("ferry needs `where`")])
    expect(wordProblems(files, [{ ...ferry, trial: "gone.rs" }], () => false)).toEqual([expect.stringContaining("names gone.rs")])
  })

  it("fails when it finds no words", () => {
    expect(wordProblems({}, [])).toEqual(["engine/words: has no words."])
  })
})
