// Regenerate with `node engine/senses/sense-teams/emoji-catalogue.mjs`.
// Keep only the Teams picker's Unicode, IDs and accessible names. Never fetch on a send.
import { createHash } from "node:crypto"
import { writeFileSync } from "node:fs"

const source = "https://statics.teams.cdn.office.net/evergreen-assets/personal-expressions/v1/metadata/ec4576179210cde40ce5494513213583/en-us.json"
const response = await fetch(source)
if (!response.ok) throw new Error(`${source}: ${response.status}`)
const bytes = Buffer.from(await response.arrayBuffer())
const hash = createHash("sha256").update(bytes).digest("hex")
if (hash !== "b5b254d15d41199cc7d012a00da8538f2701df3fbd2f446335f5944b6fdec810") {
  throw new Error(`Review the changed Teams catalogue before regenerating: ${hash}`)
}

// Prefer the ordinary picture over a novelty variant with the same fallback
// (e.g. Sarcastic, The Wave 1, Man playing football). Otherwise keep picker order.
const preferred = new Set([
  "clap", "handsinair", "270b_raisedhand", "1f919_callmehand", "1f918_signofthehorns",
  "soccerball", "1f3a4_microphone", "1f971_yawningface", "1f627_anguishedface",
  "1f62b_tiredface", "koala", "smiledog", "wing", "231b_hourglassdone",
])
const segmenter = new Intl.Segmenter("en")
const rows = new Map()
for (const { emoticons } of JSON.parse(bytes).categories) {
  for (const { unicode, id, description, diverse } of emoticons) {
    // Some entries are shortcuts, whole strings or text symbols like the heart in Cactus love.
    if (!/^\p{Emoji}/u.test(unicode) || !/^\p{Emoji_Presentation}|\uFE0F/u.test(unicode)) continue
    if ([...segmenter.segment(unicode)].length !== 1) continue
    if (!/^[\w-]+$/.test(id) || !description || /[\t\r\n<>&"]/.test(description)) throw new Error(`Check ${id}`)
    const row = rows.get(unicode) ?? { id, description, tones: "-" }
    if (preferred.has(id)) Object.assign(row, { id, description })
    if (diverse && /^\p{Emoji_Modifier_Base}/u.test(unicode)) row.tones = id
    rows.set(unicode, row)
  }
}
const lines = Array.from(rows, ([emoji, { id, tones, description }]) => `${emoji}\t${id}\t${tones}\t${description.trim()}\n`)
writeFileSync(new URL("src/emoji.tsv", import.meta.url), lines.join(""))
