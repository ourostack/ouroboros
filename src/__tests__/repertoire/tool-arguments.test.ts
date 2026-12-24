import { describe, expect, it } from "vitest"

import { digestJson, validateAdvertisedToolArguments } from "../../repertoire/tool-arguments"

describe("strict advertised tool arguments", () => {
  it("canonicalizes every JSON value shape deterministically", () => {
    const left = { z: [null, true, 3, "x"], a: { second: 2, first: 1 } }
    const right = { a: { first: 1, second: 2 }, z: [null, true, 3, "x"] }

    expect(digestJson(left)).toBe(digestJson(right))
    expect(digestJson(null)).toMatch(/^[a-f0-9]{64}$/)
    expect(digestJson(false)).not.toBe(digestJson(true))
  })

  it("fails closed when the advertised schema itself is invalid", () => {
    const result = validateAdvertisedToolArguments("{}", { type: "not-a-json-schema-type" })

    expect(result).toEqual({
      ok: false,
      reason: expect.stringContaining("advertised schema is invalid"),
    })
  })

  it("fails closed when a property's schema is null", () => {
    expect(validateAdvertisedToolArguments("{}", { type: "object", properties: { value: null } })).toEqual({
      ok: false,
      reason: expect.stringContaining("advertised schema is invalid"),
    })
  })

  const draft07 = "http://json-schema.org/draft-07/schema#"
  const draft2020 = "https://json-schema.org/draft/2020-12/schema"
  it.each([
    ["null type", undefined, { anyOf: [{ type: "string" }, { type: "null" }] }, null, 3],
    ["nullable union", undefined, { type: ["string", "null"] }, null, 3],
    ["three-type union", undefined, { type: ["string", "number", "null"] }, 3, true],
    ["null in an enum", undefined, { enum: ["never", null] }, null, "sometimes"],
    ["null default", undefined, { type: ["string", "null"], default: null }, "text", 3],
    ["format", undefined, { type: "string", format: "date-time" }, "2026-12-24T15:00:00Z", 3],
    ["patternProperties", undefined, { type: "object", patternProperties: { "^x-": { type: "string" } } }, { "x-a": "b" }, { "x-a": 3 }],
    ["draft-07 tuple", draft07, { type: "array", items: [{ type: "string" }, { type: "number" }] }, ["a", 1], [1, "a"]],
    ["2020-12 tuple", draft2020, { type: "array", prefixItems: [{ type: "string" }, { type: "number" }] }, ["a", 1], [1, "a"]],
  ])("takes a good value and refuses a bad one for a schema with a %s", (_label, $schema, value, good, bad) => {
    const schema = { ...($schema ? { $schema } : {}), type: "object", properties: { value }, additionalProperties: false }

    expect(validateAdvertisedToolArguments(JSON.stringify({ value: good }), schema)).toMatchObject({
      ok: true,
      value: { arguments: { value: good } },
    })
    expect(validateAdvertisedToolArguments(JSON.stringify({ value: bad }), schema)).toEqual({
      ok: false,
      reason: expect.stringContaining("/value"),
    })
  })

  it("reuses a compiled schema without coercing values", () => {
    const schema = {
      type: "object",
      properties: { command: { type: "string" } },
      required: ["command"],
      additionalProperties: false,
    }

    expect(validateAdvertisedToolArguments('{"command":"ok"}', schema)).toMatchObject({ ok: true })
    expect(validateAdvertisedToolArguments('{"command":3}', schema)).toMatchObject({
      ok: false,
      reason: expect.stringContaining("/command"),
    })
  })

  it.each(["fragment", "absolute"])("keeps %s self-references valid across independently cloned schemas", (reference) => {
    const id = `urn:ouro:test:tool-arguments:${reference}`
    const schema = {
      $id: id,
      type: "object",
      definitions: { value: { type: "integer", minimum: 1 } },
      properties: { value: { $ref: `${reference === "absolute" ? id : ""}#/definitions/value` } },
      required: ["value"],
      additionalProperties: false,
    }
    const cloned = structuredClone(schema)

    expect(validateAdvertisedToolArguments('{"value":1}', schema)).toMatchObject({ ok: true })
    expect(validateAdvertisedToolArguments('{"value":1}', cloned)).toMatchObject({ ok: true })
    expect(validateAdvertisedToolArguments('{"value":"1"}', cloned)).toMatchObject({ ok: false, reason: expect.stringContaining("/value") })
    expect(validateAdvertisedToolArguments('{"value":0}', cloned)).toMatchObject({ ok: false, reason: expect.stringContaining("/value") })
    expect(validateAdvertisedToolArguments('{"value":1,"extra":true}', cloned)).toMatchObject({ ok: false, reason: expect.stringContaining("unknown parameter 'extra'") })
  })

  it("names the allowed values when an enum argument is wrong", () => {
    const schema = { type: "object", properties: { kind: { type: "string", enum: ["series", "movie"] } }, additionalProperties: false }
    expect(validateAdvertisedToolArguments('{"kind":"show"}', schema)).toMatchObject({ ok: false, reason: '/kind must be one of: "series", "movie"' })
  })

  it("does not resolve a tool's external reference from another tool's compiled schema", () => {
    const schema = {
      $id: "urn:ouro:test:tool-arguments:independent",
      type: "object",
      properties: { value: { type: "string" } },
      required: ["value"],
      additionalProperties: false,
    }
    expect(validateAdvertisedToolArguments('{"value":"own"}', schema)).toMatchObject({ ok: true })
    expect(validateAdvertisedToolArguments('{"value":"own"}', { $ref: schema.$id })).toMatchObject({
      ok: false,
      reason: expect.stringContaining("advertised schema is invalid"),
    })
  })

  it("does not retain a schema ID after failed compilation", () => {
    const id = "urn:ouro:test:tool-arguments:failed-compilation"
    expect(validateAdvertisedToolArguments("{}", { $id: id, type: "not-a-json-schema-type" })).toMatchObject({
      ok: false,
      reason: expect.stringContaining("advertised schema is invalid"),
    })
    expect(validateAdvertisedToolArguments("{}", { $id: id, type: "object" })).toMatchObject({ ok: true })
  })

  it("keeps built-in meta-schema aliases available for fresh schema snapshots", () => {
    const schema = { $schema: "http://json-schema.org/schema#", type: "object" }
    for (let turn = 0; turn < 2; turn++) {
      expect(validateAdvertisedToolArguments("{}", structuredClone(schema))).toMatchObject({ ok: true })
    }
  })

  it("allows shared subschemas that are reused without forming a cycle", () => {
    const reusableProperty = { type: "string" }
    const schema = {
      type: "object",
      properties: {
        first: reusableProperty,
        second: reusableProperty,
      },
      required: ["first", "second"],
      additionalProperties: false,
    }

    expect(validateAdvertisedToolArguments(
      '{"first":"one","second":"two"}',
      schema,
    )).toMatchObject({ ok: true })
  })

  it("fails closed on a schema that contains itself", () => {
    const objectCycle: Record<string, unknown> = { type: "object" }
    objectCycle.properties = { self: objectCycle }
    expect(validateAdvertisedToolArguments("{}", objectCycle)).toEqual({
      ok: false,
      reason: expect.stringContaining("advertised schema is invalid"),
    })

    const arrayCycle: unknown[] = []
    arrayCycle.push(arrayCycle)
    expect(validateAdvertisedToolArguments("{}", arrayCycle)).toEqual({
      ok: false,
      reason: expect.stringContaining("advertised schema is invalid"),
    })
  })
})
