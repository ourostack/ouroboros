// Vitest reporter: writes how many seconds each test file took to COVERAGE_SHARD_SECONDS.
// `coverage-shards.cjs weights` turns these into the durations the next split goes by.
import { writeFileSync } from "node:fs"
import { relative, sep } from "node:path"

export default class FileSeconds {
  onTestRunEnd(modules) {
    const seconds = modules.map((module) => {
      const took = module.diagnostic()
      const ms = took.environmentSetupDuration + took.prepareDuration + took.collectDuration + took.setupDuration + took.duration
      return [relative(process.cwd(), module.moduleId).split(sep).join("/"), Math.round(ms / 100) / 10]
    })
    writeFileSync(process.env.COVERAGE_SHARD_SECONDS, JSON.stringify(Object.fromEntries(seconds)))
  }
}
