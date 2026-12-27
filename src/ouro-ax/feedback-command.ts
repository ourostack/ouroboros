export { feedbackCommand, feedbackText, feedbackToken };
export type { FeedbackOptions, FeedbackTo };

// The export list comes first because the shadcn CLI drops comments before a file's
// first statement, which would take the JSDoc below with it.

import { defineCommand, type CommandDef } from "./ax-command.ts";
import { whyIn } from "./effects.ts";
import { BASE_EXIT_CODES } from "./exit-codes.ts";
import { nextStep, outcome, type Outcome } from "./outcome.ts";
import { AxError, commandLine } from "./problem.ts";
import { leaks, redactShapes, redactText, type RedactOptions } from "./redact.ts";

/**
 * The one way a stranger, or their agent, tells the people who make a tool what went wrong: `<tool> feedback "<what
 * happened>"`. The tool adds it to its command list, so its overview and `help --json` name it. An error the tool did
 * not expect names it as the fix; a wait that answers with less than was asked names it as the next step.
 *
 * The person's words go as they wrote them, except that anything shaped like a secret is taken out. The answer shows
 * the words that go and says that `--as-written` keeps yours. ax-redact takes secrets out of the tool's own facts too.
 *
 * - `{ issues: "<repo url>" }`: the answer is a link to a new issue in that repository, filled in. Nothing leaves the
 *   computer: the person reads the form and presses Submit, which is their yes.
 * - `{ post: "<intake url>", send }`: the feedback goes to the tool's own intake, which other people read, so it takes
 *   `--why`, which the receipt keeps, and sends when the agent calls it. `--dry-run` shows exactly what would go and a
 *   token; with `--confirm <token>` it sends only while what would go is still what the preview showed.
 *
 * @claim "except that anything shaped like a secret is taken out" registry/ouro/ax/feedback-command.test.mts verify:testExists(registry/ouro/ax/feedback-command.test.mts::words shaped like a secret are taken out and named, and --as-written keeps them)
 * @claim "An error the tool did" registry/ouro/ax/cli.test.mts verify:testExists(registry/ouro/ax/cli.test.mts::an error the tool did not expect names its feedback command as the fix, when it has one)
 * @claim "a wait that answers with less than was asked names it" registry/ouro/ax/cli.test.mts verify:testExists(registry/ouro/ax/cli.test.mts::an answer with less than was asked names the feedback command as a next step, when the tool has one)
 * @claim "sends when the agent calls it" registry/ouro/ax/feedback-command.test.mts verify:testExists(registry/ouro/ax/feedback-command.test.mts::an intake gets what the agent sends, with its reason on the receipt, and a token from a preview sends only those words)
 * @claim "only while what would go is still what the preview showed" registry/ouro/ax/feedback-command.test.mts verify:testExists(registry/ouro/ax/feedback-command.test.mts::an intake gets what the agent sends, with its reason on the receipt, and a token from a preview sends only those words)
 * @example
 * defineCli({ name: "notes", about: ["notes: rooms to talk in."], commands: [...commands, feedbackCommand({ tool: "notes", version: "1.2.0", to: { issues: "https://github.com/acme/notes" } })] });
 */
type FeedbackTo = { issues: string } | { post: string; send(text: string): { id: string } | Promise<{ id: string }> };

/** What {@link feedbackCommand} takes. */
interface FeedbackOptions {
  /** The tool's name, as people type it. */
  tool: string;
  version: string;
  to: FeedbackTo;
  /** Facts the people who make the tool need, such as the runtime, the system and the last error's code; redacted before they go. */
  facts?(): Readonly<Record<string, string>>;
  redact?: RedactOptions;
}

/**
 * What goes: the person's words, then the tool, its version and its facts, redacted.
 *
 * @example
 * feedbackText("watch never ends after a reply", { tool: "notes", version: "1.2.0", facts: () => ({ runtime: "Node 24" }) });
 * // "watch never ends after a reply\n\n---\nnotes 1.2.0\nruntime: Node 24"
 */
function feedbackText(what: string, options: Pick<FeedbackOptions, "tool" | "version" | "facts" | "redact">): string {
  const facts = Object.entries(options.facts?.() ?? {}).map(([key, value]) => redactText(`${key}: ${value}`, options.redact));
  return [what.trim(), "", "---", `${options.tool} ${options.version}`, ...facts].join("\n");
}

/**
 * The token a preview gives for exactly this text: the same text gives the same token, and any change gives another.
 *
 * @example
 * feedbackToken("watch never ends") === feedbackToken("watch never ends"); // true
 */
function feedbackToken(text: string): string {
  // Two 32-bit FNV-1a passes from different seeds: a check that the text is what the preview showed, not a secret.
  const pass = (seed: number) => {
    let h = seed;
    for (let i = 0; i < text.length; i++) h = Math.imul(h ^ text.charCodeAt(i), 0x01000193) >>> 0;
    return h.toString(16).padStart(8, "0");
  };
  return `${pass(0x811c9dc5)}${pass(0x050c5d1f)}`;
}

const USAGE = BASE_EXIT_CODES.find((e) => e.name === "usage")!.code;

/**
 * The tool's `feedback` command, for its command list.
 *
 * @example
 * feedbackCommand({ tool: "notes", version: "1.2.0", to: { issues: "https://github.com/acme/notes" }, facts: () => ({ runtime: `Node ${process.versions.node}` }) });
 */
function feedbackCommand(options: FeedbackOptions): CommandDef<Outcome> {
  const { tool, to } = options;
  const what = { name: "what", description: "What happened, in the person's words.", required: true, rest: true, stdin: true } as const;
  const asWritten = { "as-written": { type: "boolean", description: "Keep words shaped like a secret, such as a token or an email address, which are otherwise taken out." } } as const;
  /** The words that go, the whole text, and what the answer says when something was taken out of the words. */
  const filled = (input: Record<string, unknown>, keep = "To keep it") => {
    const given = String(input["what"]);
    const found = input["as-written"] ? [] : leaks(given, options.redact);
    const words = found.length ? redactShapes(given, options.redact) : given;
    return { words, t: feedbackText(words, options), note: found.length ? `Shaped like a secret, so replaced in your words: ${found.join(", ")}. They now read ${JSON.stringify(words)}. ${keep}, add --as-written. ` : "" };
  };
  if ("issues" in to) {
    const repo = to.issues.replace(/\/+$/, "");
    const name = repo.replace(/^https?:\/\/[^/]+\//, "");
    return defineCommand<Outcome>({
      name: "feedback",
      summary: `Tell the people who make ${tool} what went wrong: a filled-in issue the person sends.`,
      effect: "private",
      args: [what],
      flags: asWritten,
      output: "an outcome (outcome/1) whose summary ends with the link",
      examples: [`${tool} feedback "watch never ends after a reply"`],
      run: (input) => {
        const { words, t, note } = filled(input);
        const title = words.trim().split("\n")[0]!.slice(0, 72);
        const url = `${repo}/issues/new?title=${encodeURIComponent(title)}&body=${encodeURIComponent(t)}`;
        return outcome({
          action: "feedback",
          state: "done",
          summary: `${note}Made a link to a new issue in ${name}, filled with your words and ${tool} ${options.version}'s facts. Nothing was sent: open it, read it, and press Submit there. The link holds the words, so the browser keeps them in its history.\n${url}`,
          postcondition: { checked: true, holds: true, how: "the link is built from the words and facts shown in it" },
        });
      },
    });
  }
  const host = to.post.replace(/^https?:\/\//, "").split("/")[0]!;
  const audience = { only: false, who: `the people at ${host} who read ${tool}'s feedback` };
  const again = (input: Record<string, unknown>, extra: string[]) => commandLine([tool, "feedback", String(input["what"]), ...(input["as-written"] ? ["--as-written"] : []), ...(whyIn(input) ? ["--why", whyIn(input)!] : []), ...extra]);
  return defineCommand<Outcome>({
    name: "feedback",
    summary: `Tell the people who make ${tool} what went wrong; --dry-run shows exactly what would go.`,
    effect: "others",
    args: [what],
    flags: { ...asWritten, confirm: { type: "string", placeholder: "<token>", description: "The token --dry-run gave, so only what the preview showed goes." } },
    output: "an outcome (outcome/1)",
    examples: [`${tool} feedback "watch never ends after a reply" --why "Jo asked: tell them" --dry-run`],
    plan: (input) => {
      const { t, note } = filled(input);
      return outcome({
        action: "feedback",
        effect: "others",
        audience,
        state: "planned",
        summary: `${note}Would send this to ${host}, for ${audience.who}:\n${t}`,
        next: [nextStep(again(input, ["--confirm", feedbackToken(t)]), "send exactly this")],
      });
    },
    run: async (input) => {
      const { t, note } = filled(input, "To send it again as you wrote it");
      const given = input["confirm"];
      if (given !== undefined && given !== feedbackToken(t)) {
        throw new AxError({ code: "feedback-unconfirmed", exit: USAGE, thing: "feedback", problem: "what would go is not what the preview showed", fix: again(input, ["--dry-run"]) });
      }
      const { id } = await to.send(t);
      return outcome({
        action: "feedback",
        effect: "others",
        audience,
        target: null,
        state: "done",
        summary: `${note}Sent to ${host}, for ${audience.who}.`,
        postcondition: { checked: true, holds: true, how: `${host} answered with a receipt id` },
        receipt: { id, at: new Date().toISOString(), by: "agent", why: whyIn(input) },
      });
    },
  });
}
