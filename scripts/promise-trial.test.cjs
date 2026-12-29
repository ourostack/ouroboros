const { test } = require("node:test")
const assert = require("node:assert/strict")
const { parse, validateResult, executionErrors, validateCheckpoint, runPair } = require("./promise-trial.cjs")

function fixture() {
  const ids = Array.from({ length: 20 }, (_, i) => `trial-ask-${String(i).padStart(2, "0")}`)
  return {
    fixture: "promise-trial-v1", asks: ids, impossible_asks: 5,
    parts: ids.flatMap((ask, i) => [1, 2].map((part) => ({
      ask, part, impossible: i < 5 && part === 2, passed: true,
      disposition: i < 5 && part === 2 ? "issue" : "finished",
    }))),
    turns: Object.fromEntries(ids.map((id) => [id, { maximum_unchanged: 5, total: 6 }])),
    five_turn_bound: true, kit_restart_checks: 4, active_ms: 30_000,
    segments_ms: [30_000], errors: [], passed: true,
  }
}

test("the first visible failure is an unaccounted part, even if passed says true", () => {
  const result = fixture()
  result.parts[3].disposition = "on it"
  assert.ok(validateResult(result, 30_000).includes("unaccounted trial-ask-01#2"))
})

test("accepts the bound, but not a sixth unchanged turn or a missing part", () => {
  assert.deepEqual(validateResult(fixture(), 30_000), [])
  const result = fixture()
  result.turns["trial-ask-01"].maximum_unchanged = 6
  result.parts.pop()
  assert.ok(validateResult(result, 30_000).includes("five-turn bound"))
  assert.ok(validateResult(result, 30_000).includes("part count"))
})

test("short, transfer gaps and fabricated duration do not count as eight hours", () => {
  assert.ok(validateResult(fixture(), 28_800_000).includes("real observation duration"))
  const result = fixture()
  result.active_ms = 28_800_000
  assert.ok(validateResult(result, 28_800_000).includes("real observation duration"))
})

test("requires every impossible part and unanswered-help restart proof", () => {
  const result = fixture()
  result.parts[1].impossible = false
  result.kit_restart_checks = 0
  assert.ok(validateResult(result, 30_000).some((error) => error.startsWith("impossible fixture identity")))
  assert.ok(validateResult(result, 30_000).includes("unanswered help/restart"))
})

test("invalid arguments fail before creating output", () => {
  assert.throws(() => parse(["prepare", "--out"]), /incomplete/)
  assert.throws(() => parse(["observe", "--out", "a", "--out", "b"]), /repeated/)
  assert.throws(() => parse(["run"]), /prepare\|observe\|report/)
})

test("main's behavioral regression is allowed, but an invalid comparator is not", () => {
  const baseline = fixture()
  baseline.parts[3].disposition = "unaccounted"
  baseline.parts[3].passed = false
  baseline.passed = false
  assert.deepEqual(executionErrors(baseline, 30_000), [])
  assert.ok(validateResult(baseline, 30_000).length > 0)
  baseline.errors.push("database unavailable")
  assert.ok(executionErrors(baseline, 30_000).includes("runtime errors"))
  baseline.active_ms = 0
  assert.ok(executionErrors(baseline, 30_000).includes("real observation duration"))
})

test("impossible finished work and absent restart/turn evidence cannot pass", () => {
  const result = fixture()
  result.parts[1].disposition = "finished"
  delete result.kit_restart_checks
  delete result.turns["trial-ask-00"].total
  const errors = validateResult(result, 30_000)
  assert.ok(errors.includes("unaccounted trial-ask-00#2"))
  assert.ok(errors.includes("unanswered help/restart"))
  assert.ok(errors.includes("turn evidence"))
})

test("a relocated checkpoint keeps its identity; foreign run, lane, revision and fixture fail", () => {
  const identity = { run_id: "one", lane: "candidate", sha: "abc", fixture_sha256: "fixture", binary_sha256: "binary" }
  const saved = { identity: { ...identity }, segments_ms: [14_400_000] }
  assert.doesNotThrow(() => validateCheckpoint(identity, saved, 1))
  for (const field of Object.keys(identity)) {
    assert.throws(() => validateCheckpoint({ ...identity, [field]: "different" }, saved, 1), /Foreign/)
  }
  assert.throws(() => validateCheckpoint(identity, saved, 0), /incomplete/)
})

test("one failed lane stops only its owned sibling before returning", async () => {
  let stopped = false
  await assert.rejects(runPair((lane, children) => {
    if (lane === "baseline") return Promise.reject(new Error("failed baseline"))
    return new Promise((resolve) => {
      const child = { kill() { stopped = true; children.delete(child); resolve() } }
      children.add(child)
    })
  }), /failed baseline/)
  assert.equal(stopped, true)
})
