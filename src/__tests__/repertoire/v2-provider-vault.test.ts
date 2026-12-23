import * as fs from "node:fs"
import * as os from "node:os"
import * as path from "node:path"
import { Readable } from "node:stream"
import { describe, expect, it, vi } from "vitest"
import { NativeVaultUnsupportedError } from "../../repertoire/bitwarden-native"
import { readVaultUnlockRejection } from "../../repertoire/vault-unlock"
import { copilotCredentialFromV2, readCopilotCredential, readVault, runProviderVaultReader } from "../../repertoire/v2-provider-vault"

const item = {
  id: "fixture",
  name: "providers/github-copilot",
  login: {
    password: JSON.stringify({
      schemaVersion: 1,
      kind: "provider-credential",
      provider: "github-copilot",
      updatedAt: "2026-01-01",
      credentials: { githubToken: "fixture-token", fleetGistToken: "never-export" },
      config: { baseUrl: "https://copilot.example.invalid", fleetGistId: "never-export" },
      provenance: { source: "manual", updatedAt: "2026-01-01" },
    }),
  },
}

function withFields(credentials: Record<string, unknown>, config: Record<string, unknown>) {
  return { ...item, login: { password: JSON.stringify({ ...JSON.parse(item.login.password), credentials, config }) } }
}

describe("v2 provider vault read", () => {
  it("projects only the Copilot token and endpoint from the existing provider record", () => {
    expect(readCopilotCredential([item])).toEqual({
      githubToken: "fixture-token",
      baseUrl: "https://copilot.example.invalid",
    })
  })

  it("distinguishes an absent provider from an ambiguous or malformed entry", () => {
    expect(readCopilotCredential([{ ...item, name: "runtime/config" }])).toBeNull()
    expect(() => readCopilotCredential([item, { ...item, id: "duplicate" }])).toThrow()
    expect(() => readCopilotCredential([{ ...item, login: { password: "{}" } }])).toThrow()
    expect(() => readCopilotCredential([{ ...item, login: undefined }])).toThrow()
    expect(() => readCopilotCredential([withFields({}, {})])).toThrow()
    expect(() => readCopilotCredential([withFields({ githubToken: " " }, {})])).toThrow()
    expect(() => readCopilotCredential([withFields({ githubToken: "token" }, { baseUrl: 1 })])).toThrow()
    expect(() => readCopilotCredential([withFields({ githubToken: "token" }, { baseUrl: " " })])).toThrow()
    expect(readCopilotCredential([withFields({ githubToken: "token" }, {})])).toEqual({ githubToken: "token" })
  })

  it("writes only the projected credential on success and never repeats backend errors", async () => {
    const output: string[] = []
    const write = (value: string) => output.push(value)
    const read = async () => readCopilotCredential([item])
    expect(await runProviderVaultReader(["fixture"], true, read, write)).toBe(0)
    expect(output).toEqual(['{"githubToken":"fixture-token","baseUrl":"https://copilot.example.invalid"}'])
    output.length = 0
    expect(await runProviderVaultReader(["fixture"], true, async () => null, write)).toBe(3)
    expect(await runProviderVaultReader(["fixture"], true, async () => {
      throw new Error("backend text that could include a secret")
    }, write)).toBe(1)
    expect(await runProviderVaultReader(["fixture"], false, read, write)).toBe(2)
    expect(await runProviderVaultReader([], true, read, write)).toBe(2)
    expect(await runProviderVaultReader(["../fixture"], true, read, write)).toBe(2)
    expect(await runProviderVaultReader(["fixture-"], true, read, write)).toBe(2)
    expect(await runProviderVaultReader(["fixture"], true, async () => ({ githubToken: "x".repeat(65536) }), write)).toBe(1)
    expect(await runProviderVaultReader(["fixture"], true, read, async () => { throw new Error("pipe closed") })).toBe(1)
    expect(output).toEqual([])
  })

  it("uses only the supplied unlock and keeps a refused unlock from being retried", async () => {
    const dir = fs.mkdtempSync(path.join(os.tmpdir(), "ouro-v2-vault-"))
    const input = (value: string) => Readable.from([Buffer.from(value)])
    const write = vi.fn()
    const vault = vi.fn(async () => [item])
    try {
      await expect(readVault(input(" fixture unlock "), dir, vault)).resolves.toEqual(readCopilotCredential([item]))
      expect(vault).toHaveBeenCalledWith("fixture unlock")
      await expect(readVault(input(" "), dir, vault)).rejects.toThrow("requires an unlock")
      await expect(readVault(input("x".repeat(65537)), dir, vault)).rejects.toThrow("too large")
      await expect(readVault(Readable.from(["not a buffer"]), dir, vault)).rejects.toThrow("invalid vault reader input")

      const read = () => readVault(input("fixture unlock"), dir, vault)
      vault.mockRejectedValueOnce(new NativeVaultUnsupportedError("fixture device verification"))
      expect(await runProviderVaultReader(["fixture"], true, read, write)).toBe(5)
      expect(readVaultUnlockRejection(dir)).toBeNull()
      vault.mockRejectedValueOnce("opaque backend failure")
      expect(await runProviderVaultReader(["fixture"], true, read, write)).toBe(1)
      vault.mockRejectedValueOnce(new Error("vault login failed (the saved vault unlock secret was rejected)"))
      expect(await runProviderVaultReader(["fixture"], true, read, write)).toBe(4)
      expect(readVaultUnlockRejection(dir)?.reason).toBe("the vault rejected the saved Windows unlock")
      expect(await runProviderVaultReader(["fixture"], true, read, write)).toBe(4)
      expect(vault).toHaveBeenCalledTimes(4)
      expect(write).not.toHaveBeenCalled()
    } finally {
      fs.rmSync(dir, { recursive: true, force: true })
    }
  })
  it("maps what ouro-v2 auth stores to the vault's Copilot record, or says why it can't", () => {
    expect(copilotCredentialFromV2(" gho_synthetic \n")).toEqual({ githubToken: "gho_synthetic" })
    expect(copilotCredentialFromV2('{"githubToken":"gho_synthetic"}')).toEqual({ githubToken: "gho_synthetic" })
    expect(copilotCredentialFromV2('{"token":"gho_synthetic","baseUrl":"https://copilot-api.example.ghe.com"}'))
      .toEqual({ githubToken: "gho_synthetic", baseUrl: "https://copilot-api.example.ghe.com" })
    expect(() => copilotCredentialFromV2("  ")).toThrow("empty")
    expect(() => copilotCredentialFromV2('{"token":5}')).toThrow("no token")
    expect(() => copilotCredentialFromV2('{"token":"t","baseUrl":5}')).toThrow("base URL")
  })
})
