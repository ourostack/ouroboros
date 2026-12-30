const fs = require("node:fs")

function liveModels(file, from) {
  const secrets = JSON.parse(fs.readFileSync(file, "utf8"))
  fs.rmSync(file)
  const entries = Array.isArray(secrets.providerContract) ? secrets.providerContract : [secrets.providerCheck]
  return entries.filter((entry) => /^(github-)?copilot$/.test(entry?.provider ?? "") && entry.model).map(({ model, config = {} }) => {
    const githubToken = config.githubToken ?? config.token
    if (!githubToken) throw new Error(`the ${model} entry in the secrets file has no token`)
    const baseUrl = config.baseUrl ?? "https://api.githubcopilot.com"
    return () => from("heart/providers/github-copilot").createGithubCopilotProviderRuntime(model, { githubToken, baseUrl })
  })
}

module.exports = { liveModels }
