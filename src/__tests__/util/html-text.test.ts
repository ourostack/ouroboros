import { describe, expect, it } from "vitest"
import { shieldDelegatedBanner } from "../../a2a/delegated-command"
import { parseLinkCode } from "../../mind/friend-link-codes"
import { htmlToText } from "../../repertoire/tools-web"
import { parseTeamsQuotedReply } from "../../senses/teams"
import { htmlBodyText } from "../../util/html-text"
import { expectLinearTime } from "../test-helpers/linear-time"

describe("the words in HTML", () => {
  it("reads what a browser would show", () => {
    expect(htmlBodyText("<head><title>T</title><style>p{}</style></head><h1>Booking</h1><p>Eastport&nbsp;to  Norwick &amp; <b>Lake</b>side.</p><script>x()</script ><td>&#35;1</td><td>&#x41;</td>"))
      .toBe("Booking\n\nEastport to Norwick & Lakeside.\n\n#1\n\nA")
    expect(htmlBodyText("a <3 b<!-->c<!--[if mso]>old<![endif]-->d\r\ne<script>never closed")).toBe("a <3 bcd\ne")
    expect(htmlBodyText("&#x110000; &#xZZ; &madeup; &#99999999999999999999;")).toBe("&#x110000; &#xZZ; &madeup; &#99999999999999999999;")
  })

  it("reads long text in linear time, wherever it comes from", () => {
    for (const part of ["<", "<p ", "<!--", "<script>", "<title", "<nav>", "\r", "\u00a0"]) expectLinearTime((length) => { htmlToText(part.repeat(length)) }, 100_000)
    expectLinearTime((length) => expect(parseLinkCode("<".repeat(length))).toBeNull(), 100_000)
    expectLinearTime((length) => expect(shieldDelegatedBanner("[".repeat(length))).toBe("[".repeat(length)), 100_000)
    expectLinearTime((length) => {
      const quote = `<blockquote itemtype="http://schema.skype.com/Reply">${"<p itemprop=\"preview\"".repeat(length)}</blockquote>`
      expect(parseTeamsQuotedReply([{ contentType: "text/html", content: quote }], {})).toBeUndefined()
    }, 2_000)
  })
})
