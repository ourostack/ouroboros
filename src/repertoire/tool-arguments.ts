import { createHash } from "node:crypto"
import { isAbsolute } from "node:path"

import type { ErrorObject, ValidateFunction } from "ajv"

import { emitNervesEvent } from "../nerves/runtime"
import type { JsonObject, JsonValue } from "../heart/approval-store"
import type { ToolContext } from "./tools-base"

export function assertRelationshipToolOwner(ctx?: ToolContext): void {
  if (ctx?.relationshipAuthorization && (
    typeof ctx.agentName !== "string" || ctx.agentName.length === 0
    || typeof ctx.agentRoot !== "string" || !isAbsolute(ctx.agentRoot)
  )) {
    emitNervesEvent({
      level: "warn", component: "tools", event: "tool.owner_context_rejected",
      message: "relationship-scoped tool has no valid explicit owner",
      meta: { reason: "owner_coordinates_unavailable" },
    })
    throw new Error("an explicit owner name and absolute root are required for relationship-scoped tools")
  }
}

const validators = new WeakMap<object, ValidateFunction>()

function canonicalize(value: JsonValue): string {
  if (value === null || typeof value !== "object") return JSON.stringify(value)
  if (Array.isArray(value)) return `[${value.map(canonicalize).join(",")}]`
  return `{${Object.keys(value).sort().map((key) => `${JSON.stringify(key)}:${canonicalize(value[key]!)}`).join(",")}}`
}

function digest(value: string): string {
  return createHash("sha256").update(value, "utf8").digest("hex")
}

// The model reads these: name the offending parameter and the allowed values so it
// can correct the call instead of guessing again (e.g. an invented dry_run flag).
function renderError(error: ErrorObject): string {
  const where = error.instancePath || "/"
  if (error.keyword === "additionalProperties") {
    return `${where} has unknown parameter '${String(error.params.additionalProperty)}': this tool does not accept it; use only the parameters in its schema`
  }
  if (error.keyword === "enum" && Array.isArray(error.params.allowedValues)) {
    return `${where} must be one of: ${error.params.allowedValues.map((value: unknown) => JSON.stringify(value)).join(", ")}`
  }
  return `${where} ${error.message}`
}

function renderErrors(errors: readonly ErrorObject[]): string {
  return errors.map(renderError).join("; ")
}

export interface ValidatedToolArguments {
  arguments: JsonObject
  canonicalArguments: string
  argumentDigest: string
  schemaDigest: string
}

export type ToolArgumentValidationResult =
  | { ok: true; value: ValidatedToolArguments }
  | { ok: false; reason: string }

export function digestJson(value: JsonValue): string {
  return digest(canonicalize(value))
}

export function freezeToolValue<T>(value: T): T {
  if (value !== null && typeof value === "object") {
    for (const child of Object.values(value)) freezeToolValue(child)
    Object.freeze(value)
  }
  return value
}

export function validateAdvertisedToolArguments(
  rawArguments: string,
  schema: object,
): ToolArgumentValidationResult {
  let parsed: unknown
  try {
    parsed = JSON.parse(rawArguments)
  } catch {
    emitNervesEvent({
      level: "warn",
      component: "repertoire",
      event: "repertoire.tool_arguments_invalid_json",
      message: "tool arguments were not valid JSON",
      meta: { rawLength: rawArguments.length },
    })
    return { ok: false, reason: "malformed JSON" }
  }
  if (!parsed || typeof parsed !== "object" || Array.isArray(parsed)) {
    emitNervesEvent({
      level: "warn",
      component: "repertoire",
      event: "repertoire.tool_arguments_non_object",
      message: "tool arguments were not a JSON object",
      meta: { parsedType: parsed === null ? "null" : Array.isArray(parsed) ? "array" : typeof parsed },
    })
    return { ok: false, reason: "arguments must be a JSON object" }
  }

  let validator = validators.get(schema)
  try {
    // Each snapshot owns its compiler registry; only the weak cache is shared.
    // ajv (about 70 modules) loads with the first schema compiled, not with every process that imports this file.
    // A schema that names the 2020-12 draft needs its own compiler: each one refuses the other's schemas.
    const Ajv = String((schema as { $schema?: unknown }).$schema).includes("2020-12")
      ? (require("ajv/dist/2020") as typeof import("ajv/dist/2020")).default
      : (require("ajv") as typeof import("ajv")).default
    // Any valid schema works, whichever server wrote it: refusing one here takes the tool away whatever the arguments.
    validator ??= new Ajv({
      strict: false,
      validateFormats: false,
      allErrors: true,
      coerceTypes: false,
      removeAdditional: false,
      useDefaults: false,
    }).compile(schema)
    validators.set(schema, validator)
  } catch (error) {
    const reason = String(error)
    emitNervesEvent({
      level: "error",
      component: "repertoire",
      event: "repertoire.tool_schema_invalid",
      message: "advertised tool schema could not be compiled",
      meta: { reason },
    })
    return { ok: false, reason: `advertised schema is invalid: ${reason}` }
  }

  if (!validator(parsed)) {
    const reason = renderErrors(validator.errors!)
    emitNervesEvent({
      level: "warn",
      component: "repertoire",
      event: "repertoire.tool_arguments_schema_rejected",
      message: "tool arguments failed advertised schema validation",
      meta: { reason },
    })
    return { ok: false, reason }
  }

  const argumentsValue = structuredClone(parsed) as JsonObject
  const canonicalArguments = canonicalize(argumentsValue)
  emitNervesEvent({
    component: "repertoire",
    event: "repertoire.tool_arguments_validated",
    message: "tool arguments passed advertised schema validation",
    meta: { argumentDigest: digest(canonicalArguments) },
  })
  return {
    ok: true,
    value: {
      arguments: argumentsValue,
      canonicalArguments,
      argumentDigest: digest(canonicalArguments),
      schemaDigest: digestJson(schema as JsonValue),
    },
  }
}
