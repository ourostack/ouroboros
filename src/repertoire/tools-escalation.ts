import * as path from "path"
import { FileFriendStore } from "@ouro.bot/friends"
import { closeFailureReport, fileFailureReport, findFailureReport, listFailureReports, reportDispatchLog, type FailureReportRecord, type FailureSeverity } from "../heart/failure-reports"
import { emitNervesEvent } from "../nerves/runtime"
import type { ToolDefinition } from "./tools-base"
import { withCode } from "./tool-error-code"

function text(value: unknown): string {
  return typeof value === "string" ? value : ""
}

/**
 * Lets the agent hand a failure it cannot work around to the peers who fix it. The session comes from the runtime
 * context, never from the model, so a report cannot be addressed to or attributed to anyone else.
 */
export const reportFailureToolDefinition: ToolDefinition = {
  tool: {
    type: "function",
    function: {
      name: "report_failure",
      description: "File a failure report with the engineers who fix you, for something you were asked for and could not do: no tool of yours covers it, or the tool that should keeps failing every way you try. It files at once and needs nothing from the person who asked. The result says whether it reached them and gives the line to tell the person.",
      parameters: {
        type: "object",
        properties: {
          owner_words: { type: "string", description: "What the owner asked for, verbatim from the conversation." },
          tried: { type: "string", description: "What you tried: tool names and arguments, summarized." },
          error: { type: "string", description: "The tool error, or what stopped you." },
          failed_tool: { type: "string", description: "The tool that failed or that you wished existed, if there is one." },
          severity: { type: "string", enum: ["low", "medium", "high"], description: "How much this blocks the owner." },
        },
        required: ["owner_words", "tried", "error"],
        additionalProperties: false,
      },
    },
  },
  handler: async (args, ctx) => {
    if (!ctx?.agentRoot) return withCode("report_failure is unavailable: no agent runtime.", "no-agent-runtime")
    const severity = (["low", "medium", "high"] as const).includes(args.severity as FailureSeverity) ? args.severity as FailureSeverity : "medium"
    const store = new FileFriendStore(path.join(ctx.agentRoot, "friends"))
    const result = await fileFailureReport(ctx.agentRoot, store, {
      ownerWords: text(args.owner_words), tried: text(args.tried), error: text(args.error),
      ...(text(args.failed_tool) ? { failedTool: text(args.failed_tool) } : {}),
      severity,
      origin: { friendId: ctx.currentSession?.friendId ?? null, channel: ctx.currentSession?.channel ?? null, key: ctx.currentSession?.key ?? null },
    })
    emitNervesEvent({ component: "repertoire", event: "repertoire.report_failure", message: "failure report requested", meta: { ok: result.ok, ...(result.ok ? { duplicate: result.duplicate } : { reason: result.reason }) } })
    if (!result.ok) {
      if ("saved" in result) return JSON.stringify({
        filed: false, saved: true, delivery: "pending_authorization", reason: result.reason, detail: result.detail,
        reportId: result.id, shortId: result.shortId, duplicate: result.duplicate, recipients: 0,
        tellThem: `i couldn't do this one. i saved a report about it (${result.shortId}), but it hasn't reached the engineers yet.`,
        localPath: path.join(ctx.agentRoot, "state", "reports", `${result.id}.json`),
        recovery: "agent-runnable: retain/read this local report and retry report_failure after authorization is repaired. human-required: configure a verified escalation peer and its root-owned grant, or submit a sanitized issue at https://github.com/ourostack/ouroboros/issues/new. No peer was granted access and no external issue was filed.",
      })
      return withCode(`Not filed (${result.reason}): ${result.detail}`, "report-not-filed")
    }
    return JSON.stringify({ filed: true, reportId: result.id, shortId: result.shortId, duplicate: result.duplicate, recipients: result.recipients, tellThem: `i couldn't do this one, so it's filed with the engineers who fix me (report ${result.shortId}).`, next: "If you fix this yourself later, close it with failure_reports so nobody chases it." })
  },
  riskProfile: { mutates: "none", risk: "low", reason: "files a de-duplicated failure report, which must stay possible during a correction hold and in habits" },
  // Eager: it is the door for "no tool of mine does this", so an agent can't be expected to search for it. Held back, its
  // description stayed unseen, and the Butler twice told someone no and filed nothing.
  ax: { id: "tool:report_failure", eager: true, group: "turn-escalation", when: "Pick this when a tool you need is missing or keeps failing in a way you can't get around, to hand it to the engineers who fix you.", effect: "write", errors: [
    { code: "no-agent-runtime", means: "This turn runs without an agent home, so there is nowhere to file from.", fix: "Tell the person plainly what failed; the report can be filed from a normal chat later." },
    { code: "report-not-filed", means: "The report was refused, usually because owner_words, tried or error is missing; the message gives the reason.", fix: "Fill in all three fields and call report_failure again." },
  ] },
}

/** One report as the agent reads it: its state, who it went to by name, and when each copy was sent and picked up. */
async function reportView(agentRoot: string, store: FileFriendStore, record: FailureReportRecord) {
  const name = async (id: string) => (await store.get(id))?.name ?? id
  return {
    shortId: record.shortId, status: record.status, filedAt: record.createdAt, lastSeenAt: record.lastSeenAt, occurrences: record.occurrences,
    asked: record.ownerWords, error: record.error, failedTool: record.failedTool,
    recipients: await Promise.all(record.recipients.map(name)),
    dispatches: await Promise.all(reportDispatchLog(agentRoot, record).map(async sent => ({ ...sent, to: await name(sent.to) }))),
    ...(record.resolution ? { fix: { version: record.resolution.version, note: record.resolution.note } } : {}),
    ...(record.closedAt ? { closedAt: record.closedAt, closedReason: record.closedReason ?? "its fix went live" } : {}),
  }
}

/** Lets the agent see and close the reports it filed, so one it fixed itself stops reaching the engineers. */
export const failureReportsToolDefinition: ToolDefinition = {
  tool: {
    type: "function",
    function: {
      name: "failure_reports",
      description: "Read and close the failure reports you filed with report_failure. With no id: your reports, open ones first. With id: that report's state, recipients and when each copy was sent and picked up. With id and close_reason: close an open report, for a problem you have since fixed or that no longer applies; copies nobody has picked up are withdrawn. A resolved report is an engineer's fix on its way and closes itself once the fix runs.",
      parameters: {
        type: "object",
        properties: {
          id: { type: "string", description: "The report's shortId (8 characters) or full id." },
          close_reason: { type: "string", description: "What fixed it or why it no longer applies, with the evidence, e.g. what you checked and when." },
        },
        additionalProperties: false,
      },
    },
  },
  handler: async (args, ctx) => {
    if (!ctx?.agentRoot) return withCode("failure_reports is unavailable: no agent runtime.", "no-agent-runtime")
    const store = new FileFriendStore(path.join(ctx.agentRoot, "friends"))
    const id = text(args.id).trim()
    const reason = text(args.close_reason).trim()
    emitNervesEvent({ component: "repertoire", event: "repertoire.failure_reports", message: "failure reports read or closed", meta: { byId: Boolean(id), close: Boolean(reason) } })
    if (!id) {
      const order = { open: 0, resolved: 1, closed: 2 }
      const reports = listFailureReports(ctx.agentRoot).filter(record => !record.replay)
        .sort((a, b) => order[a.status] - order[b.status] || b.createdAt.localeCompare(a.createdAt))
      return JSON.stringify({ reports: reports.map(record => ({ shortId: record.shortId, status: record.status, filedAt: record.createdAt, asked: record.ownerWords.slice(0, 160) })) })
    }
    if (!reason) {
      const record = findFailureReport(ctx.agentRoot, id)
      return record ? JSON.stringify(await reportView(ctx.agentRoot, store, record)) : withCode(`No report ${id}. Call failure_reports with no id to list yours.`, "unknown-report")
    }
    const result = await closeFailureReport(ctx.agentRoot, id, reason)
    if (!result.ok) {
      if (result.reason === "unknown_report") return withCode(`No report ${id}. Call failure_reports with no id to list yours.`, "unknown-report")
      return withCode(`Report ${id} is not open; nothing changed.`, "not-open")
    }
    return JSON.stringify({ closed: true, report: await reportView(ctx.agentRoot, store, result.record) })
  },
  riskProfile: { mutates: "none", risk: "low", reason: "reads and closes the agent's own failure reports, which must stay possible during a correction hold and in habits" },
  ax: { id: "tool:failure_reports", group: "turn-escalation", when: "Pick this to see the failure reports you filed, who got them and when, or to close one you have fixed yourself.", effect: "write", errors: [
    { code: "no-agent-runtime", means: "This turn runs without an agent home, so there are no reports to read.", fix: "Read or close the report from a normal chat or sweep." },
    { code: "unknown-report", means: "No report you filed has that id.", fix: "Call failure_reports with no id to list yours, then use a shortId from the list." },
    { code: "not-open", means: "The report is already closed, or resolved: an engineer's fix is on its way and closes it once it runs.", fix: "Nothing to do; read it with failure_reports and its id to see its state." },
  ] },
}
