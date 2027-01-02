import { readdirSync, readFileSync } from "fs"
import { join } from "path"
import { runInNewContext } from "vm"

import { describe, expect, it } from "vitest"

const folder = join(process.cwd(), ".github", "workflows")
const workflows = readdirSync(folder).filter((file) => /\.ya?ml$/.test(file))
  .map((file) => ({ file, text: readFileSync(join(folder, file), "utf8") }))

// Why these let an older commit's run go on.
const LEFT: Record<string, string> = {
  "closed-pr-runs.yml": "stops a closed pull request's runs itself",
  "defender-releases.yml": "runs only when its own files change",
  "ffmpeg.yml": "runs only when its own file changes",
  "private-details.yml": "takes seconds, and an edited description starts it again on the same commit",
  "recover-cancelled-checks.yml": "runs only when its own files change",
  "rust-v2-macos.yml": "runs only when its own files change, and its Macs are asked for by hand",
  "rust-v2-pull-request.yml": "rust-v2.yml, which it calls, does it",
  "whisper-cli.yml": "runs only when its own file changes",
}

type Run = { event: string; id: number; number?: number }

function concurrency(text: string, { event, id, number }: Run): { group: string; cancels: boolean } | null {
  const block = text.match(/^concurrency:\n((?: {2}.*\n)+)/m)?.[1]
  if (!block) return null
  const ref = number ? `refs/pull/${number}/merge` : "refs/heads/main"
  const github = { workflow: "w", event_name: event, run_id: id, ref, event: { pull_request: { number } } }
  const value = (key: string) => block.match(new RegExp(`^ {2}${key}: (.+)$`, "m"))![1]
    .replace(/\$\{\{ (.*?) \}\}/g, (_, expression) => String(runInNewContext(expression, { github, inputs: {} })))
  return { group: value("group"), cancels: value("cancel-in-progress") === "true" }
}

describe("a pull request's runs", () => {
  // Every way to write it: a key of its own, in a list, or alone after `on:`. `pull_request_target` is another event.
  const startsOnOne = (text: string): boolean => {
    const on = text.match(/^(?:on|"on"|'on'):(.*\n(?:(?:[ \t#-].*)?\n)*)/m)![1].replace(/#.*/g, "")
    return /(?<![\w-])pull_request(?![\w-])/.test(on)
  }
  const onPullRequests = workflows.filter(({ text }) => startsOnOne(text))

  it("are found however a workflow says that it runs on them", () => {
    for (const on of ["on: pull_request\n", "on: [push, pull_request]\n", "on:\n  - push\n  - pull_request\n", "on:\n\n  # why\n  pull_request:\n", "\"on\":\n    pull_request: {}\n"]) {
      expect(startsOnOne(`name: a\n${on}jobs:\n`)).toBe(true)
    }
    for (const on of ["on: push\n", "on:\n  push: # not pull_request\n", "on:\n  pull_request_target:\n"]) {
      expect(startsOnOne(`name: a\n${on}jobs:\n  a:\n    if: github.event_name == 'pull_request'\n`)).toBe(false)
    }
  })

  it("stop when a newer commit is pushed, and no other pull request's do", () => {
    const goOn = onPullRequests.filter(({ text }) => {
      const first = concurrency(text, { event: "pull_request", id: 1, number: 7 })
      const second = concurrency(text, { event: "pull_request", id: 2, number: 7 })
      const other = concurrency(text, { event: "pull_request", id: 3, number: 8 })
      return !second?.cancels || first!.group !== second.group || other!.group === second.group
    }).map(({ file }) => file)
    expect(goOn).toEqual(Object.keys(LEFT))
  })

  it("is all that stops: what main, the merge queue or somebody by hand started goes on", () => {
    for (const file of ["ax-xray.yml", "moments.yml", "own-psyche.yml", "daily-read.yml"]) {
      const { text } = workflows.find((workflow) => workflow.file === file)!
      for (const event of ["push", "merge_group", "workflow_dispatch"]) {
        const [one, two] = [1, 2].map((id) => concurrency(text, { event, id })!)
        expect(one.cancels).toBe(false)
        expect(one.group).not.toBe(two.group) // a shared one would drop the run that waits
      }
    }
  })
})
