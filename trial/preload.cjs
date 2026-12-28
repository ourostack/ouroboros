// Stands in for the agent's vault, so the trial needs no real credentials.
const path = require("path")
const access = require(path.join(__dirname, "../dist/repertoire/credential-access.js"))
const item = JSON.stringify({
  schemaVersion: 1, kind: "provider-credential", provider: "azure", updatedAt: "2026-12-28T00:00:00.000Z",
  credentials: { apiKey: "stand-in" },
  config: { endpoint: "http://127.0.0.1:18080", deployment: "stand-in", apiVersion: "2025-04-01-preview" },
  provenance: { source: "manual", updatedAt: "2026-12-28T00:00:00.000Z" },
})
access.getCredentialStore = () => ({
  get: async () => null,
  getRawSecret: async (name) => {
    if (name === "providers/azure") return item
    throw new Error(`no credential found for ${name}`)
  },
  store: async () => {}, list: async () => [], delete: async () => false, isReady: () => true,
})
