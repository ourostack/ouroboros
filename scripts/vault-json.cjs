/** Text from the vault, parsed. `JSON.parse` quotes what it can't read, so its own error could give the start of a secret away. */
function parseVaultJson(text, name) {
  try {
    return JSON.parse(text)
  } catch {
    throw new Error(`${name} is not valid JSON`)
  }
}

module.exports = { parseVaultJson }
