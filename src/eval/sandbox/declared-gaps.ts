/**
 * What the sandbox fakes or leaves out of a real turn of a household agent, beside what the bundle projection leaves out. Every
 * sandboxed run returns these with its projection gaps, so each report lists them.
 */
export const DECLARED_GAPS: readonly string[] = [
  "no house services: the household agent has no Unraid, service, download-queue or media-catalog tools of its own, and no rule that a question about the house must be answered from them",
  "no MCP server starts, so the media MCP tools (media_*) are not in the turn's tool list",
  "the agent container is on an internal network with no route off the host, so web_search and fetch_url fail",
  "house/house.json is not projected: the turn runs with the generic house config (no owner name, no public endpoints, no books container)",
  "no root host binding, so no host command tool is offered",
  "the owner's message goes straight to the Telegram sense's message handler, skipping the long poll's update parsing, its user and chat filter and the inbox",
  "the owner's prompt does not list skills/: a skill file reaches the model only when the agent reads it with a tool",
  "replies are read back as text: Telegram's HTML is decoded, a message's buttons are not part of the answer, and a send_file shows only as the tool call",
]
