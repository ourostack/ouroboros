// Splits the coverage suite across CI runners and checks the split.
//
// Vitest's own --shard orders files by path hash and cuts equal-count slices,
// which here puts 2x the work on one shard (one file alone takes ~3.5 min).
// The shard config's sequencer calls assignShards instead: longest file first,
// each to the least-loaded shard, using measured per-file seconds from
// coverage-shard-weights.json. Every runner computes the same split from the
// same file list, so each file runs on exactly one shard; the merge job checks
// that with checkShardLists before it trusts the merged coverage.
//
// Refresh the weights from a run's shards:
//   gh run download <run> -p 'coverage-shard-*' -D shards
//   node .github/scripts/coverage-shards.cjs weights shards > .github/coverage-shard-weights.json
const fs = require("fs")
const path = require("path")

// Files the weights file does not know yet (new tests) get the median weight.
function weigher(files, weights) {
  const known = files.map((file) => weights[file]).filter((value) => typeof value === "number").sort((a, b) => a - b)
  const fallback = known.length > 0 ? known[Math.floor(known.length / 2)] : 1
  return (file) => (typeof weights[file] === "number" ? weights[file] : fallback)
}

function longestFirst(files, weights) {
  const weightOf = weigher(files, weights)
  return [...files].sort((a, b) => weightOf(b) - weightOf(a) || (a < b ? -1 : a > b ? 1 : 0))
}

function assignShards(files, weights, count) {
  const weightOf = weigher(files, weights)
  const order = longestFirst(files, weights)
  const shards = Array.from({ length: count }, () => ({ files: [], load: 0 }))
  for (const file of order) {
    let target = shards[0]
    for (const shard of shards) if (shard.load < target.load) target = shard
    target.files.push(file)
    target.load += weightOf(file)
  }
  return shards.map((shard) => ({ files: shard.files.sort(), load: shard.load }))
}

// lists: one { index, count, all, assigned } record per shard, as the sequencer
// wrote them. Returns problems; empty means every file ran on exactly one shard.
function checkShardLists(lists, count) {
  const problems = []
  const indexes = lists.map((list) => list.index).sort((a, b) => a - b)
  const expected = Array.from({ length: count }, (_, i) => i + 1)
  if (indexes.join(",") !== expected.join(",")) problems.push(`expected shards ${expected.join(",")}, got ${indexes.join(",") || "none"}`)
  for (const list of lists) if (list.count !== count) problems.push(`shard ${list.index} ran as ${list.index}/${list.count}, expected /${count}`)
  if (lists.length === 0) return problems
  const all = [...lists[0].all].sort()
  for (const list of lists) {
    if ([...list.all].sort().join("\n") !== all.join("\n")) problems.push(`shard ${list.index} saw a different test file list`)
  }
  const seen = new Map()
  for (const list of lists) {
    for (const file of list.assigned) {
      if (seen.has(file)) problems.push(`${file} ran on shards ${seen.get(file)} and ${list.index}`)
      else seen.set(file, list.index)
    }
  }
  for (const file of all) if (!seen.has(file)) problems.push(`${file} ran on no shard`)
  for (const file of seen.keys()) if (!all.includes(file)) problems.push(`${file} ran but is not in the test file list`)
  return problems
}

// Every shard's seconds.json (see coverage-file-seconds.mjs) in one sorted record.
function weightsFromShards(dir) {
  const parts = fs.readdirSync(dir).map((name) => path.join(dir, name, "seconds.json")).filter((file) => fs.existsSync(file))
  const seconds = Object.assign({}, ...parts.map((file) => JSON.parse(fs.readFileSync(file, "utf8"))))
  return Object.fromEntries(Object.entries(seconds).sort(([a], [b]) => (a < b ? -1 : 1)))
}

if (require.main === module) {
  const [command, dir] = process.argv.slice(2)
  if (command !== "weights" || !dir) {
    console.error("usage: coverage-shards.cjs weights <folder of shards>")
    process.exit(2)
  }
  process.stdout.write(`${JSON.stringify(weightsFromShards(dir), null, 1)}\n`)
}

module.exports = { assignShards, checkShardLists, longestFirst, weightsFromShards }
