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
    id: "sent_message_status",
    consent: "read",
    label: "Check a sent message",
    description: "See what the receiving agent has done with one sent A2A message.",
    agent: "Read a sent A2A message's receiver state and attempts without sending another message or starting a turn.",
    when: "A peer has gone quiet and you need to distinguish waiting from giving up.",
    input: {
      conversationId: { kind: "string", label: "Sending conversation", description: "The conversation that sent the message." },
      messageId: { kind: "string", label: "Message", description: "Identifier from the A2A send receipt." },
    },
    output: {
      messageId: { kind: "string", label: "Message", description: "Identifier of the message checked." },
      submission: { kind: "string", label: "Submission", description: "Receiver acceptance or relay queueing, not completion." },
      state: { kind: "string", label: "Receiver state", description: "Waiting, running, completed or abandoned, as recorded by the receiver.", returned: true },
      attempts: { kind: "integer", label: "Attempts", description: "Attempts recorded by the receiver." },
      elapsedSinceReceivedMs: { kind: "integer", label: "Time since receipt", description: "Milliseconds since the receiving agent journaled the message, measured at lookup." },
      note: { kind: "string", label: "What this means", description: "What the recorded state does and does not confirm." },
    },
    errors: [
      { code: "invalid_action_input", means: "The sending conversation or its A2A receipt is not available.", fix: "Use the message identifier from the receipt in its original sending conversation." },
      { code: "message_status_unknown", means: "The receiver's progress could not be verified.", fix: "Follow the lookup's guidance and check again rather than sending another message." },
    ],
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
    label: "Restart, pause or resume watches",
    description: "Pause or resume selected watches together, or load a changed script for one watch.",
    agent: "Give id or ids, on the watches' own machine. A group pause takes pause_reason and pause_until, as for tune_habit. A stop remembers only watches it newly paused and asks once after go-ahead; already-paused watches stay separate. Nothing resumes automatically. Restart by id keeps the watch's id, expiry, wakes and prompt.",
    when: "Use after changing the script a watch runs, or when a watch should stop temporarily or continue from a pause.",
    input: {
      id: { kind: "string", label: "Watch", description: "One watch id from list_scheduled_tasks, instead of ids.", optional: true },
      ids: { kind: "list", of: { kind: "string", label: "Watch", description: "Watch id." }, minItems: 1, label: "Watches", description: "Watch ids to pause or resume together, instead of id.", optional: true, protocolOnly: true },
      status: { kind: "enum", values: ["restart", "paused", "watching"], label: "Status", description: "Start the command again, pause the watch or resume watching." },
      pauseReason: { kind: "string", wire: "pause_reason", label: "Reason", description: "One-line reason for the pause; required for a group or an agent-wide stop.", optional: true },
      pauseUntil: { kind: "string", wire: "pause_until", label: "Look again", description: "go_ahead when a person said stop, a future time with a zone, GitHub issue or pull request, or permanent; go-ahead still reviews stop-owned watches.", optional: true },
      reviewAt: { kind: "string", wire: "review_at", label: "Review time", description: "For a GitHub or go_ahead wait, a future time with a zone; the default is twelve hours.", optional: true },
    },
    output: {
      id: { kind: "string", label: "Watch", description: "Identifier for a single-watch call.", optional: true },
      status: { kind: "string", label: "Status", description: "Saved watch status: paused or watching." },
      changed: { kind: "boolean", label: "Changed", description: "Whether the watch changed." },
      expires: { kind: "string", label: "Expiry", description: "Original expiry in UTC for a single-watch call.", optional: true },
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
