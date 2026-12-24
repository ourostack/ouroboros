import { describe, expect, it } from "vitest"
import { hasManagedAgentProcess, hasManagedSupercronicProcess, hasManagedTelegramProcess, isContainerRuntimePolicy, isProductModulePath, readContainerRuntimePolicy } from "../../../heart/daemon/container-runtime"

/** The policy file in an image: which product module it may load, and the process checks a product's health check makes. */
describe("container runtime policy", () => {
  it("accepts only the locked scheduler/update policy", () => {
    expect(readContainerRuntimePolicy({ readFile: () => JSON.stringify({ scheduler: "supercronic", updates: "disabled" }) })).toEqual({ scheduler: "supercronic", updates: "disabled" })
    expect(() => readContainerRuntimePolicy({ readFile: () => JSON.stringify({ scheduler: "cron", updates: "disabled" }) })).toThrow()
    expect(() => readContainerRuntimePolicy({ readFile: () => JSON.stringify({ scheduler: "supercronic", updates: "disabled", extra: true }) })).toThrow()
    expect(() => readContainerRuntimePolicy({ readFile: () => JSON.stringify({ scheduler: "supercronic", updates: "enabled" }) })).toThrow("container runtime policy is invalid")
  })

  it("accepts a product module path inside the image, and nothing else", () => {
    const withProduct = (product: unknown) => () => JSON.stringify({ scheduler: "supercronic", updates: "disabled", product })
    expect(readContainerRuntimePolicy({ readFile: withProduct("/opt/ouro/dist/products/helper.js") }))
      .toEqual({ scheduler: "supercronic", updates: "disabled", product: "/opt/ouro/dist/products/helper.js" })
    for (const bad of ["dist/products/helper.js", "/home/ouro/AgentBundles/helper.ouro/product.js", "/opt/ouro/../tmp/x.js", "/opt/ouro/dist/products/helper.ts", 7, null]) {
      expect(() => readContainerRuntimePolicy({ readFile: withProduct(bad) })).toThrow("container runtime policy is invalid")
    }
    expect(isContainerRuntimePolicy([])).toBe(false)
    expect(isContainerRuntimePolicy(null)).toBe(false)
    expect(isProductModulePath("/opt/helper/dist/product.js")).toBe(true)
  })

  it("uses the packaged default path and distinguishes a missing policy from read failures", () => {
    expect(readContainerRuntimePolicy()).toBeNull()
    for (const error of [null, "denied", {}, { code: "EACCES" }]) {
      expect(() => readContainerRuntimePolicy({ readFile: () => { throw error } })).toThrow()
    }
    expect(readContainerRuntimePolicy({ readFile: () => { throw { code: "ENOENT" } } })).toBeNull()
  })

  it("requires exactly one matching managed Telegram process", () => {
    const telegram = "node /opt/ouro/dist/senses/telegram-entry.js --agent helper"
    expect(hasManagedAgentProcess(telegram, "  ", "/opt/ouro")).toBe(false)
    expect(hasManagedTelegramProcess(`node daemon-entry.js\n${telegram}\n`, "helper", "/opt/ouro")).toBe(true)
    expect(hasManagedTelegramProcess("node daemon-entry.js\n", "helper", "/opt/ouro")).toBe(false)
    expect(hasManagedTelegramProcess(`${telegram}\n${telegram}\n`, "helper", "/opt/ouro")).toBe(false)
    expect(hasManagedTelegramProcess("node /opt/ouro/dist/senses/telegram-entry.js --agent other\n", "helper", "/opt/ouro")).toBe(false)
    expect(hasManagedTelegramProcess(telegram, "   ", "/opt/ouro")).toBe(false)
    expect(hasManagedTelegramProcess("node --agent helper\n", "helper", "/opt/ouro")).toBe(false)
    expect(hasManagedTelegramProcess("node /opt/ouro/dist/senses/telegram-entry.js\n", "helper", "/opt/ouro")).toBe(false)
  })

  it("requires exactly one matching owned Supercronic child", () => {
    const scheduler = "/usr/local/bin/supercronic -split-logs -inotify /home/ouro/.ouro-cli/scheduler/helper.crontab"
    expect(hasManagedSupercronicProcess(`node daemon-entry.js\n${scheduler}\n`, "helper")).toBe(true)
    expect(hasManagedSupercronicProcess(`${scheduler}\n${scheduler}\n`, "helper")).toBe(false)
    expect(hasManagedSupercronicProcess("/usr/local/bin/supercronic /tmp/other.crontab\n", "helper")).toBe(false)
  })

  it("requires exactly one matching managed agent process, started from the harness's own package", () => {
    const agent = "node /opt/ouro/dist/heart/agent-entry.js --agent helper"
    expect(hasManagedAgentProcess(`node daemon-entry.js\n${agent}\n`, "helper", "/opt/ouro")).toBe(true)
    expect(hasManagedAgentProcess(`${agent}\n${agent}\n`, "helper", "/opt/ouro")).toBe(false)
    expect(hasManagedAgentProcess(agent, "other", "/opt/ouro")).toBe(false)
    expect(hasManagedAgentProcess(agent, "helper", "/opt/elsewhere")).toBe(false)
    expect(hasManagedAgentProcess("node /opt/ouro/dist/heart/agent-entry.js\n", "helper", "/opt/ouro")).toBe(false)
  })
})
