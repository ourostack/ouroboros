import { defineAction, defineActions } from "@ouro.bot/ui-core/src/actions.mts";

export const ouroV2Actions = defineActions("ouro", [
  defineAction({
    id: "get_status",
    consent: "read",
    label: "Check Ouro status",
    description: "See whether Ouro is running and what needs attention.",
    agent: "Read Ouro's current status, including service health and pending work.",
    when: "Use to check whether Ouro is running or needs attention.",
    input: {},
    output: {
      status: { kind: "string", label: "Status", description: "Current Ouro status.", returned: true },
    },
  }),
  defineAction({
    id: "send_message",
    consent: "consequential",
    label: "Send message",
    description: "Send this message to the selected conversation.",
    agent: "Send a message to the selected conversation after the person confirms.",
    confirm: "Send this message to the conversation?",
    when: "Use when the person asks to send a message in a conversation.",
    input: {
      conversationId: { kind: "string", label: "Conversation", description: "Conversation identifier." },
      text: { kind: "string", label: "Message", description: "Message text.", multiline: true },
    },
    output: {
      messageId: { kind: "string", label: "Message", description: "Identifier of the sent message.", returned: true },
    },
  }),
  defineAction({
    id: "set_sense_paused",
    consent: "write",
    label: "Change sense activity",
    description: "Pause or resume the selected sense.",
    agent: "Pause or resume one sense without changing other senses.",
    when: "Use to pause a noisy sense or resume one the person needs.",
    input: {
      senseId: { kind: "string", label: "Sense", description: "Sense identifier." },
      paused: { kind: "boolean", label: "Paused", description: "Whether the sense should be paused." },
    },
    output: {
      paused: { kind: "boolean", label: "Paused", description: "Whether the sense is now paused.", returned: true },
    },
  }),
  defineAction({
    id: "tune_watch",
    consent: "write",
    label: "Restart, pause or resume a watch",
    description: "Start a watch's command again, or stop the watch and hold its wakes until you resume it, even across restarts.",
    agent: "Change one watch on its own machine. Restart loads a changed script, also from the turn the watch woke, and keeps the id, expiry, wakes used and prompt. Resume keeps the saved position and expiry and starts the command afresh if needed.",
    when: "Use after changing the script a watch runs, or when a watch should stop temporarily or continue from a pause.",
    input: {
      id: { kind: "string", label: "Watch", description: "Watch id from list_scheduled_tasks." },
      status: { kind: "enum", values: ["restart", "paused", "watching"], label: "Status", description: "Start the command again, pause the watch or resume watching." },
    },
    output: {
      id: { kind: "string", label: "Watch", description: "Watch identifier." },
      status: { kind: "string", label: "Status", description: "Saved watch status: paused or watching." },
      changed: { kind: "boolean", label: "Changed", description: "Whether the watch changed." },
      expires: { kind: "string", label: "Expiry", description: "Original expiry in UTC." },
      note: { kind: "string", label: "Result", description: "What the scheduler will do next.", returned: true },
    },
  }),
  defineAction({
    id: "decide_checkpoint",
    consent: "consequential",
    label: "Decide checkpoint",
    description: "Approve or deny a checkpoint after checking its digest.",
    agent: "Submit the person's approve or deny decision for a checkpoint with the digest they reviewed.",
    confirm: "Apply this decision to the checkpoint with the reviewed digest?",
    when: "Use when the person has reviewed a checkpoint and explicitly chooses approve or deny.",
    input: {
      approvalId: { kind: "string", label: "Checkpoint", description: "Checkpoint approval identifier." },
      decision: { kind: "enum", values: ["approve", "deny"], label: "Decision", description: "Whether to approve or deny the checkpoint." },
      digest: { kind: "string", label: "Reviewed digest", description: "Digest shown when the person reviewed the checkpoint." },
    },
    output: {
      decision: { kind: "string", label: "Decision", description: "Decision recorded by Ouro.", returned: true },
    },
  }),
  defineAction({
    id: "inspect_obligations",
    consent: "read",
    label: "View obligations",
    description: "See promises kept by older versions of Ouro.",
    agent: "Read promises kept by older versions of Ouro. What people ask for now is on desk cards.",
    when: "Use to look up what an older version of Ouro promised somebody.",
    input: {},
    output: {
      count: { kind: "integer", label: "Obligations", description: "Number of promises kept by older versions.", returned: true },
    },
  }),
  defineAction({
    id: "migrate_bundle",
    consent: "person-only",
    label: "Migrate bundle",
    description: "Move this agent bundle to the selected destination.",
    agent: "This migration must be started by the person in the Ouro companion.",
    personOnly: {
      reason: "Bundle migration changes where the agent's durable state lives and must be started by the person.",
      how: "Open the Ouro companion and choose Migrate bundle.",
    },
    reaches: "private",
    when: "Use only after the person chooses a bundle destination and asks to migrate it.",
    input: {
      destination: { kind: "string", label: "Destination", description: "Destination for the bundle." },
    },
    output: {
      result: { kind: "string", label: "Result", description: "Migration result.", returned: true },
    },
  }),
], { tool: "ouro" });
