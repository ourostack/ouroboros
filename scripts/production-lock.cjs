#!/usr/bin/env node
"use strict"

// The package npm serves carries a lockfile (npm-shrinkwrap.json), and npm installs every package that file lists, the
// development tools among them: whoever installed @ouro.bot/cli also got its test runner, linter and compiler. This takes
// them out of the lockfile and out of package.json's list. The repository keeps both files whole, because its own installs
// read them, so this runs only where a package is about to be packed.
//   node scripts/production-lock.cjs    (in the release job, just before npm publish; changes the two files in place)

const fs = require("fs")
const path = require("path")

function productionLock(shrinkwrap) {
  const packages = {}
  for (const [name, { devOptional, ...entry }] of Object.entries(shrinkwrap.packages)) {
    if (entry.dev) continue
    // devOptional: the development tools need it, and so does something optional. Only the second half is left.
    packages[name] = devOptional ? { ...entry, optional: true } : entry
  }
  const { devDependencies, ...root } = packages[""]
  return { ...shrinkwrap, packages: { ...packages, "": root } }
}

/** Takes the development tools out of both files and returns a function that puts the files back. */
function stripDevelopmentTools(root) {
  const files = ["package.json", "npm-shrinkwrap.json"].map((name) => path.join(root, name))
  const before = files.map((file) => fs.readFileSync(file, "utf8"))
  const { devDependencies, ...packageJson } = JSON.parse(before[0])
  const after = [packageJson, productionLock(JSON.parse(before[1]))]
  files.forEach((file, i) => fs.writeFileSync(file, `${JSON.stringify(after[i], null, 2)}\n`))
  return () => files.forEach((file, i) => fs.writeFileSync(file, before[i]))
}

module.exports = { productionLock, stripDevelopmentTools }

if (require.main === module) stripDevelopmentTools(process.cwd())
