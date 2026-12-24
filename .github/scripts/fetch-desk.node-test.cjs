const assert = require("node:assert/strict")
const { spawnSync } = require("node:child_process")
const { test } = require("node:test")

const fetchError = "desk-vendor: git fetch -q --depth 1 https://github.com/example/repo.git abc failed: fatal: "
const connection = `${fetchError}unable to access 'https://github.com/example/repo.git/': `
const reset = `${connection}Recv failure: Connection reset by peer`
const refused = `${connection}Failed to connect to github.com port 443 after 40 ms: Could not connect to server`
const unresolved = `${connection}Could not resolve host: github.com`

// Each invocation consumes one result from stdin, even inside a command substitution.
function run(...results) {
  return spawnSync("bash", ["-c", `
    node() {
      [[ "$*" == scripts/desk-vendor.cjs ]] || exit 64
      IFS= read -r result || exit 65
      if [[ "$result" == ok ]]; then echo fetched; return 0; fi
      echo "$result" >&2
      return 1
    }
    sleep() { echo wait; }
    source .github/scripts/fetch-desk.sh
  `], { encoding: "utf8", input: results.join("\n") + "\n" })
}

test("stop at the first successful fetch, even after a connection failure, reset or DNS failure", () => {
  for (const errors of [[], [reset], [refused, reset], [unresolved]]) {
    const result = run(...errors, "ok")
    assert.equal(result.status, 0, result.stderr)
    assert.equal(result.stdout, "wait\n".repeat(errors.length) + "fetched\n")
    for (const error of errors) assert.ok(result.stderr.includes(error))
  }
})

test("a persistent outage fails after three fetches", () => {
  const result = run(reset, reset, refused, "ok")
  assert.equal(result.status, 1)
  assert.equal(result.stdout, "wait\nwait\n")
  assert.match(result.stderr, /Failed to connect/)
})

test("authentication, missing commits and validation errors fail immediately", () => {
  for (const error of [
    `${connection}The requested URL returned error: 403`,
    `${fetchError}couldn't find remote ref abc`,
    "desk-vendor: unexpected tree in desk.lock.json",
  ]) {
    const result = run(error, "ok")
    assert.equal(result.status, 1)
    assert.equal(result.stdout, "")
    assert.equal(result.stderr.trim(), error)
  }
})
