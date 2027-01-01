// Run: node --test .github/scripts/defender-releases.node-test.cjs
const assert = require("node:assert/strict")
const { test } = require("node:test")
const { allSaid, readScan, releasesInUse, tell } = require("./defender-releases.cjs")

const ROOT = "D:\\a\\_temp\\defender-x"
const MAC = "v2-2.0.62\\ouro-v2-v2-2.0.62-aarch64-apple-darwin\\ouro-v2"
const TROJAN = "Trojan:Script/Wacatac.C!ml"

// The layout MpCmdRun printed in https://github.com/ourostack/ouroboros/actions/runs/52974270308.
const report = (threats, count = threats.length) => [
  "Scan starting...", "Scan finished.", `Scanning ${ROOT} found ${count} threats.`, "",
  "<===========================LIST OF DETECTED THREATS==========================>",
  ...threats.flatMap(([threat, ...files]) => [
    "----------------------------- Threat information ------------------------------",
    `Threat                  : ${threat}`,
    `Resources               : ${files.length} total`,
    ...files.map((file) => `    file                : ${ROOT}\\${file}`),
  ]),
  "-------------------------------------------------------------------------------", "",
].join("\r\n")
const control = ["Virus:DOS/EICAR_Test_File", "control.txt"]

test("a scan that finds only the test file is clean", () => {
  assert.deepEqual(readScan({ status: 2, output: report([control]) }, ROOT), [])
})

test("a flagged program is named, also when it shares the test file's threat", () => {
  assert.deepEqual(readScan({ status: 2, output: report([control, [TROJAN, MAC]]) }, ROOT), [{ file: MAC, threat: TROJAN }])
  assert.deepEqual(readScan({ status: 2, output: report([[...control, MAC]]) }, ROOT), [{ file: MAC, threat: control[0] }])
})

test("a scan that can't be trusted is an error, never clean", () => {
  const nothing = `Scan starting...\r\nScan finished.\r\nScanning ${ROOT} found no threats.\r\n`
  assert.throws(() => readScan({ status: 0, output: nothing }, ROOT), /nothing is known/)
  assert.throws(() => readScan({ status: 2, output: report([[TROJAN, MAC]]) }, ROOT), /nothing is known/)
  assert.throws(() => readScan({ status: 1, output: report([control]) }, ROOT), /didn't finish/)
  assert.throws(() => readScan({ status: null, output: "" }, ROOT), /didn't finish/)
  assert.throws(() => readScan({ status: 2, output: report([control], 2) }, ROOT), /in full/)
})

test("it takes the releases that were newest now and up to two days ago", () => {
  const now = Date.parse("2027-01-01T12:00:00Z")
  const at = (tagName, hours, isDraft = false) => ({ tagName, isDraft, publishedAt: new Date(now - hours * 3600_000).toISOString() })
  const releases = [at("v0.1.0-alpha.9", 0), at("v2-2.0.9", 1, true), at("v2-2.0.8", 2), at("v2-2.0.7", 5), at("v2-2.0.6", 13), at("v2-2.0.5", 30), at("v2-2.0.4", 90)]
  assert.deepEqual(releasesInUse(releases, now), ["v2-2.0.8", "v2-2.0.6", "v2-2.0.5", "v2-2.0.4"])
  assert.deepEqual(releasesInUse([at("v2-2.0.8", 2)], now), ["v2-2.0.8"])
  assert.throws(() => releasesInUse([at("v0.1.0-alpha.9", 0)], now), /nothing was checked/)
})

test("it speaks once for each change", () => {
  const sent = []
  const say = (issue, found) => {
    sent.length = 0
    tell({ repo: "o/r", issue, found, tags: ["v2-2.0.62"], definitions: "1.2", run: "https://run", gh: (...args) => sent.push(args) })
    return sent.map((args) => [args[1], args.at(-1)])
  }
  const flagged = [{ file: MAC, threat: TROJAN }]
  assert.deepEqual(say(undefined, []), [])

  const [[opened, body]] = say(undefined, flagged)
  assert.equal(opened, "create")
  assert.match(body, /v2-2\.0\.62\/ouro-v2-v2-2\.0\.62-aarch64-apple-darwin\/ouro-v2: Trojan:Script\/Wacatac\.C!ml/)
  const issue = { number: 7, body, comments: [] }
  assert.deepEqual(say(issue, flagged), [])

  const [[added, cleared]] = say(issue, [])
  assert.equal(added, "comment")
  assert.match(cleared, /no longer flags/)
  const later = { ...issue, comments: [{ author: { login: "github-actions" }, body: cleared }] }
  assert.deepEqual(say(later, []), [])
  assert.equal(say(later, flagged).length, 1)
})

test("somebody else's comment doesn't count as its own", () => {
  const comments = [{ author: { login: "someone" }, body: '<!-- defender-found: ["v2-9/x: y"] -->' }]
  assert.deepEqual(allSaid({ body: "<!-- defender-found: [] -->", comments }), [[]])
})
