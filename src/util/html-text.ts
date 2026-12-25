const ENTITIES: Record<string, string> = { amp: "&", lt: "<", gt: ">", quot: "\"", apos: "'", nbsp: " " }

export function decodeEntities(text: string): string {
  return text.replace(/&(#x[0-9a-f]+|#\d+|[a-z]+);/gi, (whole, body: string) => {
    if (body[0] !== "#") return ENTITIES[body.toLowerCase()] ?? whole
    const code = body[1].toLowerCase() === "x" ? parseInt(body.slice(2), 16) : parseInt(body.slice(1), 10)
    return code <= 0x10ffff ? String.fromCodePoint(code) : whole
  })
}

/**
 * The words in HTML: comments, scripts, styles and the title dropped, block tags as line breaks, entities decoded.
 * What never closes runs to the end, as in a browser, so each step reads the text once however long it is.
 */
export function htmlBodyText(html: string): string {
  const body = html
    .replace(/<!--(-?>|[\s\S]*?(-->|$))/g, "")
    .replace(/<(script|style|title)\b[\s\S]*?(<\/\1\b[^>]*>?|$)/gi, "")
    .replace(/<\/?(address|article|aside|blockquote|br|caption|div|fig(ure|caption)|footer|form|h[1-6r]|header|li|main|[ou]l|p|pre|section|table|t[dhr])\b[^>]*(>|$)/gi, "\n")
    .replace(/<[a-z/!?][^>]*(>|$)/gi, "")
  return decodeEntities(body).replace(/\r\n?/g, "\n").split("\n").map((line) => line.replace(/[ \t\f\v]+/g, " ").trim()).join("\n").replace(/\n{3,}/g, "\n\n").trim()
}
