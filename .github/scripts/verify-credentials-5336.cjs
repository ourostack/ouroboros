const fs = require("node:fs");
const path = require("node:path");
const [pkg, mode] = process.argv.slice(2);
const identity = require(path.join(pkg, "dist/heart/identity.js"));
const providers = require(path.join(pkg, "dist/heart/provider-credentials.js"));
const { getCredentialStore } = require(path.join(pkg, "dist/repertoire/credential-access.js"));
const { storeProviderCredentials } = require(path.join(pkg, "dist/heart/auth/auth-flow.js"));
const version = JSON.parse(fs.readFileSync(path.join(pkg, "package.json"), "utf8")).version;
identity.setAgentName("pip");

async function main() {
  if (mode === "seed") {
    const record = providers.createProviderCredentialRecord({
      provider: "openai-codex",
      credentials: {
        apiKey: "SYNTHETIC_EXISTING_API_KEY",
        oauthAccessToken: "SYNTHETIC_OLD_ACCESS",
        refreshToken: "SYNTHETIC_OLD_REFRESH",
        expiresAt: "2020-01-01T00:00:00.000Z",
      },
      config: {},
      provenance: { source: "manual" },
    });
    await getCredentialStore("pip").store("providers/openai-codex", {
      username: "openai-codex", password: JSON.stringify(record),
    });
    console.log(JSON.stringify({ version, mode, stored: true }));
    return;
  }
  if (mode === "refresh") {
    const original = globalThis.fetch;
    let refreshes = 0;
    globalThis.fetch = async (input, init) => {
      const url = String(input?.url ?? input);
      if (url === "https://auth.openai.com/oauth/token") {
        refreshes++;
        return Response.json({ access_token: "SYNTHETIC_NEW_ACCESS", refresh_token: "SYNTHETIC_NEW_REFRESH", expires_in: 3600 });
      }
      if (!url.startsWith("http://localhost:8222/")) throw new Error("Unexpected non-local request");
      return original(input, init);
    };
    const { refreshOpenAICodexProviderCredentials } = require(path.join(pkg, "dist/heart/providers/openai-codex-token.js"));
    await refreshOpenAICodexProviderCredentials("pip");
    console.log(JSON.stringify({ version, mode, refreshes }));
    if (refreshes !== 1) throw new Error("The release did not make exactly one refresh request");
    return;
  }
  if (mode === "sign-in") {
    await storeProviderCredentials("pip", "openai-codex", {
      oauthAccessToken: "SYNTHETIC_NEW_ACCESS", refreshToken: "SYNTHETIC_NEW_REFRESH", expiresAt: "2030-01-01T00:00:00.000Z",
    });
    console.log(JSON.stringify({ version, mode, stored: true }));
    return;
  }
  if (mode === "api-key") {
    await storeProviderCredentials("pip", "openai-codex", { apiKey: "SYNTHETIC_REPLACEMENT_API_KEY" });
    console.log(JSON.stringify({ version, mode, stored: true }));
    return;
  }
  if (mode === "inspect") {
    const record = await providers.readProviderCredentialRecord("pip", "openai-codex");
    console.log(JSON.stringify({
      version, mode,
      existingApiKeyKept: record?.credentials.apiKey === "SYNTHETIC_EXISTING_API_KEY",
      replacementApiKeyKept: record?.credentials.apiKey === "SYNTHETIC_REPLACEMENT_API_KEY",
      oldSignInKept: record?.credentials.oauthAccessToken === "SYNTHETIC_OLD_ACCESS" && record?.credentials.refreshToken === "SYNTHETIC_OLD_REFRESH",
      newSignInKept: record?.credentials.oauthAccessToken === "SYNTHETIC_NEW_ACCESS" && record?.credentials.refreshToken === "SYNTHETIC_NEW_REFRESH",
    }));
    return;
  }
  throw new Error("Unknown credential comparison mode");
}

main().then(() => process.exit(0), (error) => { console.error(String(error)); process.exit(1); });
