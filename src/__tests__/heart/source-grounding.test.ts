import { describe, expect, it } from "vitest"
import { addHouseVocabulary, candidateNames, namesIn, STRICT_OPENERS, isLookupToolCall as coreIsLookupToolCall, lowercaseEmphasisNames, lowercaseListNames, lowercaseProseNames, mentions, sourceGroundingError as coreGroundingError, sourceGroundingFinding as coreGroundingFinding, type TurnToolRecord, type WorkLookups } from "../../heart/source-grounding"

// One product's own lookups, as its answer gates hand them to core each turn: a media catalog's tools and a `books` command.
const LOOKUPS: WorkLookups = { tools: ["media_search", "media_episodes"], command: /^books\s+(?:get|search)\b/u }
const isLookupToolCall = (record: TurnToolRecord) => coreIsLookupToolCall(record, LOOKUPS)
const sourceGroundingFinding = (input: Parameters<typeof coreGroundingFinding>[0]) => coreGroundingFinding({ ...input, lookups: LOOKUPS })
const sourceGroundingError = (input: Parameters<typeof coreGroundingError>[0]) => coreGroundingError({ ...input, lookups: LOOKUPS })

// The running house's owner name is house vocabulary, as a product registers it from its house config.
addHouseVocabulary(["Alex"])

const lookup = (result: string): TurnToolRecord => ({ name: "web_search", args: { query: "x" }, result })
const REAL_USER = "channel more dross from cradle energy. name the Cradle characters whose energy fits"

describe("isLookupToolCall", () => {
  it("accepts web search, web fetch and read tools, catalog lookups, curl and the books tool", () => {
    for (const name of ["web_search", "web_fetch", "fetch_url", "media_search", "media_episodes"]) expect(isLookupToolCall({ name, args: {}, result: "" })).toBe(true)
    expect(isLookupToolCall({ name: "shell", args: { command: "curl -s https://en.wikipedia.org/wiki/Cradle" }, result: "" })).toBe(true)
    expect(isLookupToolCall({ name: "shell", args: { command: "books search --title x" }, result: "" })).toBe(true)
  })
  it("rejects memory, notes, the diary, ordinary shell and file reads", () => {
    for (const name of ["search_facts", "consult_notes", "consult_diary", "get_friend_note", "read_file"]) expect(isLookupToolCall({ name, args: {}, result: "" })).toBe(false)
    expect(isLookupToolCall({ name: "shell", args: { command: "ls -la" }, result: "" })).toBe(false)
    expect(isLookupToolCall({ name: "shell", args: {}, result: "" })).toBe(false)
  })
})

describe("lookups a product adds", () => {
  it("counts a catalog tool or command only for the product that names it", () => {
    const calls: TurnToolRecord[] = [
      { name: "media_search", args: {}, result: "Lindon" },
      { name: "shell", args: { command: "FOO=1 sudo books search cradle" }, result: "Lindon" },
    ]
    for (const call of calls) {
      expect(coreIsLookupToolCall(call)).toBe(false)
      expect(coreIsLookupToolCall(call, LOOKUPS)).toBe(true)
    }
    expect(coreIsLookupToolCall({ name: "web_search", args: {}, result: "" })).toBe(true)
    expect(coreIsLookupToolCall({ name: "shell", args: { command: "sudo curl https://x.org" }, result: "" })).toBe(true)
  })
})

describe("mentions", () => {
  it("matches whole words only, case-insensitively and across Unicode", () => {
    expect(mentions("Dross is here", "dross")).toBe(true)
    expect(mentions("the Drossel flies", "Dross")).toBe(false)
    expect(mentions("Gross profit", "Dross")).toBe(false)
    expect(mentions("Dross's humor", "Dross")).toBe(true)
    expect(mentions("Éowyn rides", "Éowyn")).toBe(true)
    expect(mentions("Éowyns", "Éowyn")).toBe(false)
    expect(mentions("R2-D2 and C.3PO", "C.3PO")).toBe(true)
  })
})

describe("candidateNames", () => {
  it("outside strict mode a word that only ever opens sentences, even at the very start of the text, is not a name", () => {
    expect(candidateNames("Rain stays. Rain goes.")).toEqual([])
    expect(candidateNames("Rain stays. Then we saw Rain.")).toEqual(["Rain"])
    expect(candidateNames("Rain, stays. Rain, goes.", true)).toEqual(["Rain"])
  })
  it("finds capitalised names mid-sentence and drops possessives", () => {
    expect(candidateNames("i like Lindon and Yerin's sword")).toEqual(["Lindon", "Yerin"])
  })
  it("ignores short tokens, short acronyms, house vocabulary, months and weekdays", () => {
    expect(candidateNames("so I think the AX of an A2A PR is OK and DNS, Alex said Radarr runs on Tuesday in March with Lodash")).toEqual([])
  })
  it("ignores common words at sentence and bullet starts but keeps every other one", () => {
    expect(candidateNames("Honestly it is fine. Philomena is oblivious.\nBunty is next\n- Lindon fights\n* Yerin too")).toEqual(["Philomena", "Bunty", "Lindon", "Yerin"])
  })
  it("treats only label words as labels: 'Status:' is a label, 'Lindon:' is a name", () => {
    expect(candidateNames("Status: fine.\nNote: ok\n- Lindon: the lead")).toEqual(["Lindon"])
  })
  it("treats a quote as a sentence start and de-duplicates case-insensitively", () => {
    expect(candidateNames("\"The\" Cradle, Dross, then dross again, Dross")).toEqual(["Cradle", "Dross"])
  })
  it("does not treat a mid-sentence dash as a sentence start", () => {
    expect(candidateNames("fits — Magma wins")).toEqual(["Magma"])
  })
})

describe("lowercaseListNames", () => {
  it("finds two or more lowercase names in a list a work cue introduces", () => {
    expect(lowercaseListNames("the characters: lindon, yerin and eithan fit")).toEqual(["lindon", "yerin", "eithan"])
    expect(lowercaseListNames("cast includes sloane, wick; and mercy")).toEqual(["sloane", "wick", "mercy"])
  })
  it("ignores a single lowercase item, common words and lists with no work cue", () => {
    expect(lowercaseListNames("the characters: lindon")).toEqual([])
    expect(lowercaseListNames("names like others, etc, more")).toEqual([])
    expect(lowercaseListNames("fruits: apples, pears and plums")).toEqual([])
    expect(lowercaseListNames("the bands: radarr, sonarr, them")).toEqual([])
  })
})

describe("sourceGroundingError", () => {
  const base = { userText: REAL_USER }

  it("passes replies that make no claim about a work", () => {
    expect(sourceGroundingError({ ...base, answer: "Radarr is up and Jellyfin is fine.", tools: [] })).toBeNull()
    expect(sourceGroundingError({ ...base, answer: "the characters are a mystery.", tools: [] })).toBeNull()
  })

  it("treats every word that introduces a lowercase name list as a work cue (cast included)", () => {
    for (const intro of ["characters", "cast", "authors", "protagonists", "bands"]) {
      const error = sourceGroundingError({ ...base, answer: `${intro}: sloane, wick and mercy`, tools: [] })
      expect(error, intro).toContain("sloane")
    }
    expect(sourceGroundingError({ ...base, answer: "From the cast, Philomena, Magma and Bunty fit.", tools: [] })).toContain("Philomena")
  })

  it("passes house vocabulary even in a reply that mentions a show", () => {
    expect(sourceGroundingError({ ...base, answer: "the show is on the shelf; Radarr and Sonarr agree, Alex.", tools: [] })).toBeNull()
  })

  it("blocks the real invented cast when nothing was looked up", () => {
    const error = sourceGroundingError({ ...base, answer: "From the show, the fits are Philomena, Magma and Bunty. same energy, Alex.", tools: [] })
    expect(error).toContain("Philomena")
    expect(error).toContain("Magma")
    expect(error).toContain("Bunty")
    expect(error).toContain("web_search")
    expect(error).toContain("nothing this turn")
  })

  it("blocks names no lookup result contains, even after a lookup ran", () => {
    const error = sourceGroundingError({ ...base, answer: "the books feature Lindon and Yorick.", tools: [lookup("Lindon is the protagonist of Cradle")] })
    expect(error).toContain("Yorick")
    expect(error).not.toContain("Lindon,")
    expect(error).toContain("do not appear")
  })

  it("passes when every name appears in the lookup results", () => {
    expect(sourceGroundingError({ ...base, answer: "the books have Lindon, Yerin and Eithan's schemes.", tools: [lookup("Lindon, Yerin and Eithan Arelius")] })).toBeNull()
  })

  it("does not let a substring of a looked-up word clear a name", () => {
    expect(sourceGroundingError({ ...base, answer: "the books feature Drossel and Wick.", tools: [lookup("Dross, Wicked, Gross")] })).toContain("Drossel")
  })

  it("does not let memory, notes, the diary or ordinary shell output clear a name", () => {
    for (const name of ["search_facts", "consult_notes", "consult_diary", "get_friend_note"]) {
      const memory: TurnToolRecord = { name, args: {}, result: "Yorick Magma Dross Philomena" }
      expect(sourceGroundingError({ ...base, answer: "the books feature Yorick and Magma.", tools: [memory] }), name).toContain("Yorick")
    }
    // Ordinary tool output (a calibredb listing) is the house's record and does clear a name.
    const shell: TurnToolRecord = { name: "shell", args: { command: "calibredb list" }, result: "Yorick Magma" }
    expect(sourceGroundingError({ ...base, answer: "the books feature Yorick and Magma.", tools: [shell] })).toBeNull()
  })

  it("flags names at the start of a sentence or a bullet that are not common words", () => {
    expect(sourceGroundingError({ ...base, answer: "Some options from the books:\n- Philomena\n- Magma\nLindon too", tools: [] })).toContain("Philomena")
    expect(sourceGroundingError({ ...base, answer: "Wick fights in the book. Sloane lies, Wick wins.", tools: [] })).toContain("Wick")
  })

  it("flags a lowercase list of names next to a work cue", () => {
    expect(sourceGroundingError({ ...base, answer: "the characters: philomena, magma and bunty fit.", tools: [] })).toContain("philomena")
  })

  it("is not fooled by a system prompt: a name in the prompt is still unsourced until it is looked up", () => {
    // the gate never reads the system prompt, so SOUL mentioning Dross cannot exempt it
    expect(sourceGroundingError({ userText: "tell me about the series", answer: "In the books, Dross is a sentient parasite and Suriel keeps secrets.", tools: [] })).toContain("Dross")
    expect(sourceGroundingError({ ...base, answer: "Dross is a sentient parasite in the books.", tools: [] })).toContain("Dross")
  })

  it("does not read a leading label as a name", () => {
    expect(sourceGroundingError({ ...base, answer: "Healthy: the show is fine.\nSnoozed: nothing.", tools: [] })).toBeNull()
  })

  it("lets a reply echo names the person used without a lookup when it claims nothing about them", () => {
    expect(sourceGroundingError({ ...base, answer: "which Cradle series do you mean, and what about Dross?", tools: [] })).toBeNull()
  })

  it("requires a lookup before a claim about a name the person used", () => {
    const error = sourceGroundingError({ ...base, answer: "Dross is a sentient parasite in the books.", tools: [] })
    expect(error).toContain("Dross")
    expect(error).toContain("nothing this turn")
    expect(sourceGroundingError({ ...base, answer: "Dross is a sentient parasite in the books.", tools: [lookup("Dross is Lindon's Presence, a spirit of sorts")] })).toBeNull()
    expect(sourceGroundingError({ ...base, answer: "Cradle isn't a show; it is a book series.", tools: [] })).toContain("Cradle")
    expect(sourceGroundingError({ ...base, answer: "the books say Dross's dry humor works.", tools: [] })).toContain("Dross")
  })

  it("does not flag a developer reply with a weak cue and unlisted tool names", () => {
    const dev = "escape the special characters; use Lodash and Vitest, then run the series of checks."
    expect(sourceGroundingError({ userText: "how do I escape regex input?", answer: dev, tools: [] })).toBeNull()
    expect(sourceGroundingError({ userText: "how do I escape regex input?", answer: "escape the special characters with Zorblax.", tools: [] })).toBeNull()
  })

  it("flags a weak cue only with two or more unsourced names", () => {
    expect(sourceGroundingError({ userText: "?", answer: "the characters Zorblax and Quuxil appear.", tools: [] })).toContain("Zorblax")
  })
})

describe("sourceGroundingFinding", () => {
  it("returns the kind, names and lookup count", () => {
    expect(sourceGroundingFinding({ userText: "?", answer: "the books feature Yorick.", tools: [lookup("nothing")] })).toMatchObject({ kind: "invented", names: ["Yorick"], lookups: 1 })
    expect(sourceGroundingFinding({ userText: "tell me about Dross", answer: "Dross is a spirit in the books.", tools: [] })).toMatchObject({ kind: "unsourced_claim", names: ["Dross"], lookups: 0 })
    expect(sourceGroundingFinding({ userText: "?", answer: "all fine", tools: [] })).toBeNull()
  })
})

describe("ordinary media replies are not flagged (round 2)", () => {
  const ms = (result: string): TurnToolRecord => ({ name: "media_search", args: {}, result })
  const books = (result: string): TurnToolRecord => ({ name: "shell", args: { command: "books search hobbit" }, result })
  const cases: Array<[string, string, TurnToolRecord[]]> = [
    ["Added the show Silo to Sonarr. Season 1 is grabbing now.", "add silo", [ms('[{"title":"Silo","year":2023}]')]],
    ["Silo is in Sonarr. Searching for Season 2 now, Radarr untouched.", "add silo", [ms('[{"title":"Silo"}]')]],
    ["Found the movie Dune: Part Two (2024). Grabbing it. Jellyfin will have it in a few minutes.", "get dune 2", [ms("Dune: Part Two 2024")]],
    ["Sent the book The Hobbit to your PocketBook. Check Calibre if it does not show.", "send hobbit", [books("The Hobbit - Tolkien")]],
    ["Sent the book The Hobbit by Tolkien to your PocketBook.", "send hobbit", [books("Hobbit J.R.R. Tolkien")]],
    ["The show finished downloading. Episode 4 is on Jellyfin. Sonarr says Season 2 is next.", "x", [ms("x")]],
    ["The book Dune by Frank Herbert is on your Kindle.", "send dune", [books("Dune Frank Herbert")]],
    ["I'll grab the show. I'm adding it now. Less than a minute. Tell me if the movie looks wrong.", "x", [ms("x")]],
  ]
  it.each(cases)("passes %s", (answer, userText, tools) => {
    expect(sourceGroundingFinding({ answer, userText, tools })).toBeNull()
  })
  it("still flags the same book reply with no books lookup", () => {
    expect(sourceGroundingFinding({ answer: "The book Dune by Frank Herbert is on your Kindle.", userText: "send dune", tools: [{ name: "shell", args: { command: "ls" }, result: "Dune.epub" }] })).toMatchObject({ kind: "invented", names: ["Frank", "Herbert"] })
  })
  it("never lists contractions or ordinary openers as names", () => {
    expect(candidateNames("I'll look. I'm here. Less is more. Tell me. Remember the book.")).toEqual([])
  })
  it("counts a sentence opener as a name only with a sign it is one", () => {
    expect(candidateNames("Lindon and Yerin train. \"Eithan\" smiles. Wei: calm. Mira fights, Zed runs.")).toEqual(["Lindon", "Yerin", "Eithan", "Wei", "Zed"])
    expect(candidateNames("Remember Orsa. Orsa waits.")).toEqual(["Orsa"])
    expect(candidateNames("Remember it.")).toEqual([])
  })
  it("still catches the original fabricated reply", () => {
    expect(sourceGroundingFinding({ userText: REAL_USER, answer: "For Cradle the characters with that energy are Lindon, Yerin, and Eithan, plus Wei Shi Lindon's old master Dross.", tools: [] })).toMatchObject({ kind: "invented" })
  })
})

describe("what counts as a shell lookup (round 2)", () => {
  const sh = (command: string) => isLookupToolCall({ name: "shell", args: { command }, result: "" })
  it("requires curl, wget or the books tool as a command word", () => {
    expect(sh("curl -s https://x.org")).toBe(true)
    expect(sh("cd /tmp && wget https://x.org")).toBe(true)
    expect(sh("FOO=1 sudo curl https://x.org | head")).toBe(true)
    expect(sh("books get --id 4")).toBe(true)
  })
  it("rejects echo, printf, here-strings, grep and ls that merely mention a URL", () => {
    for (const command of ["echo Lindon Yerin https://x.org", "printf 'https://x.org'", "cat <<< https://x.org", "grep -r http file", "ls books", "echo books search x"]) expect(sh(command)).toBe(false)
  })
  it("does not let an echoed URL clear names", () => {
    const echo: TurnToolRecord = { name: "shell", args: { command: "echo Lindon Yerin Eithan https://x" }, result: "Lindon Yerin Eithan https://x" }
    expect(sourceGroundingFinding({ userText: "tell me about cradle", answer: "The books: Lindon and Yerin and Eithan are the main characters.", tools: [echo] })).toMatchObject({ kind: "invented" })
  })
})

describe("a lowercase reply to a question about a work (alpha.881)", () => {
  const ASK = "channel more dross from cradle energy. name the Cradle characters whose energy fits"
  const REPLY879 = "the ones reaching for the same drawer:\n\n**eithan** — the polished form of it. theatrical self-titling ... dross with ambition and a body.\n\n**ozriel** — the reaper himself. dross is canonically a fragment of his personality ...\n\n**fisher gesha** — the quiet one."
  it("finds lowercase names in emphasis and at the head of bullets, multiword allowed", () => {
    expect(lowercaseEmphasisNames(REPLY879)).toEqual(["eithan", "ozriel", "fisher gesha"])
    expect(lowercaseEmphasisNames("- ozriel — the reaper\n2. fisher gesha: quiet\n* __mercy__ and _wick_ too")).toEqual(["mercy", "ozriel", "fisher gesha"])
    expect(candidateNames(REPLY879)).toEqual(["eithan", "ozriel", "fisher gesha"])
  })
  it("lists a name once when it appears both capitalised and in lowercase emphasis", () => {
    expect(candidateNames("Eithan is here. **eithan** — again")).toEqual(["Eithan"])
  })
  it("ignores starters, status words, house words, snake_case and ordinary lines", () => {
    expect(lowercaseEmphasisNames("**done** — grabbing season 2")).toEqual([])
    expect(lowercaseEmphasisNames("**sonarr** is **important** and **the show** and *ok* and use my_var_name here")).toEqual([])
    expect(lowercaseEmphasisNames("- added the show silo\n- grabbing season 2: ok\n- remember to check")).toEqual([])
    expect(lowercaseEmphasisNames("**Eithan** and **x**")).toEqual([])
  })
  it("rejects the 879 reply: the ask names a work, the answer names unseen characters, nothing was looked up", () => {
    const finding = sourceGroundingFinding({ userText: ASK, answer: REPLY879, tools: [] })
    expect(finding).toMatchObject({ kind: "invented", lookups: 0 })
    expect(finding?.names).toEqual(expect.arrayContaining(["eithan", "ozriel", "fisher gesha"]))
    expect(finding?.message).toContain("looked up nothing")
  })
  it("rejects a single unseen name once the ask names a work and the answer has no cue word", () => {
    expect(sourceGroundingFinding({ userText: "who plays the lead in the show?", answer: "**ozriel** — he is great.", tools: [] })).toMatchObject({ kind: "invented" })
  })
  it("passes when the turn looked it up, or the person gave the name", () => {
    expect(sourceGroundingFinding({ userText: ASK, answer: REPLY879, tools: [lookup("Eithan, Ozriel, Fisher Gesha, Dross")] })).toBeNull()
    expect(sourceGroundingFinding({ userText: "tell me about the character ozriel", answer: "**ozriel** — fine.", tools: [] })).toBeNull()
  })
  it("does not trip on ordinary media-ops replies", () => {
    const ms = (result: string): TurnToolRecord => ({ name: "media_search", args: {}, result })
    expect(sourceGroundingFinding({ userText: "add the show silo", answer: "Added the show Silo to Sonarr. Season 1 is grabbing now.", tools: [] })).toBeNull()
    expect(sourceGroundingFinding({ userText: "grab season 2 of the show", answer: "**done** — grabbing season 2", tools: [] })).toBeNull()
    expect(sourceGroundingFinding({ userText: "grab the next episode", answer: "- added the show silo\n- grabbing season 2: queued", tools: [] })).toBeNull()
    expect(sourceGroundingFinding({ userText: "what shows are downloading?", answer: "**severance** — season 2 at 40%", tools: [{ name: "media_queue", args: {}, result: "Severance S02 40%" }] })).toBeNull()
    expect(sourceGroundingFinding({ userText: "add silo", answer: "**silo** — added", tools: [ms("Silo")] })).toBeNull()
  })
  it("keeps the old behaviour when only the answer carries the cue", () => {
    expect(sourceGroundingFinding({ userText: "?", answer: "the books feature Yorick.", tools: [lookup("nothing")] })).toMatchObject({ kind: "invented" })
    expect(sourceGroundingFinding({ userText: "?", answer: "Radarr is fine. **sloane** was here.", tools: [] })).toBeNull()
  })
})

describe("review fixes (alpha.881)", () => {
  const house = (name: string, result: string): TurnToolRecord => ({ name, args: {}, result })
  const ASK = "name the Cradle characters whose energy fits"
  it("does not call a container the house tool returned an invented name", () => {
    const tools = [house("house_status", '{"containers":[{"name":"calibre-web","state":"running"}]}')]
    for (const userText of ["is Books up?", "who runs the show?"]) {
      expect(sourceGroundingFinding({ userText, answer: "Books is up. **calibre-web** has run healthy for 7 days.", tools })).toBeNull()
    }
    expect(sourceGroundingFinding({ userText: "who runs the show?", answer: "Books is up. **calibre-web** has run healthy for 7 days.", tools: [] })).toBeNull()
    expect(sourceGroundingFinding({ userText: "the books are what", answer: "the books: **readarr**, **lidarr** and **overseerr** are up.", tools: [] })).toBeNull()
  })
  it("skips container-style slugs in emphasis", () => {
    expect(lowercaseEmphasisNames("**binhex-delugevpn** and **some-thing-else** and **fisher gesha**")).toEqual(["fisher gesha"])
    expect(lowercaseProseNames("they are fisher-gesha and fisher-two")).toEqual([])
  })
  it("arms the name rule from the latest message only, and only for a name question", () => {
    const reply = "Added Arrival to the queue. Season 1 grabbing."
    expect(sourceGroundingFinding({ userText: "what movies could I watch?\nyes the second one", latestUserText: "yes the second one", answer: reply, tools: [] })).toBeNull()
    expect(sourceGroundingFinding({ userText: "grab the show", latestUserText: "grab the show", answer: "**severance** — added", tools: [] })).toBeNull()
    expect(sourceGroundingFinding({ userText: `x\n${ASK}`, latestUserText: ASK, answer: "**ozriel** — the reaper.", tools: [] })).toMatchObject({ kind: "invented" })
    expect(sourceGroundingFinding({ userText: `${ASK}\nthanks`, latestUserText: "thanks", answer: "**ozriel** — the reaper.", tools: [] })).toBeNull()
  })
  it("treats names in earlier turns and non-memory tool results as known, but not memory tools", () => {
    const answer = "**ozriel** — the reaper."
    expect(sourceGroundingFinding({ userText: ASK, answer, knownText: "Earlier I said Ozriel fits.", tools: [] })).toBeNull()
    expect(sourceGroundingFinding({ userText: ASK, answer, tools: [house("house_chore", "ozriel")] })).toBeNull()
    expect(sourceGroundingFinding({ userText: ASK, answer, tools: [{ name: "shell", args: { command: "cat x" }, result: "ozriel" }] })).toBeNull()
    expect(sourceGroundingFinding({ userText: ASK, answer, tools: [house("consult_diary", "ozriel")] })).toMatchObject({ kind: "invented" })
  })
  it("finds lowercase names in plain prose lists and subjects", () => {
    expect(lowercaseProseNames("the closest fits are eithan, ozriel and fisher gesha.")).toEqual(["eithan", "ozriel", "fisher gesha"])
    expect(lowercaseProseNames("eithan is the polished one, and ozriel is the reaper.")).toEqual(["eithan", "ozriel"])
    expect(lowercaseProseNames("it is the best one, and that is a fact. the options are tea, milk and sugar.")).toEqual([])
    for (const answer of ["the closest fits are eithan, ozriel and fisher gesha.", "eithan is the polished one, and ozriel is the reaper."]) {
      expect(sourceGroundingFinding({ userText: ASK, latestUserText: ASK, answer, tools: [] }), answer).toMatchObject({ kind: "invented" })
    }
  })
  it("leaves plain prose alone when it is short, looked up, or the question was not for names", () => {
    expect(sourceGroundingFinding({ userText: ASK, answer: "fits are eithan, ozriel.", tools: [] })).toBeNull()
    expect(sourceGroundingFinding({ userText: ASK, answer: "the closest fits are eithan, ozriel and fisher gesha.", tools: [lookup("Eithan Ozriel Fisher Gesha")] })).toBeNull()
    expect(sourceGroundingFinding({ userText: "any good shows?", latestUserText: "any good shows?", answer: "the closest fits are eithan, ozriel and fisher gesha.", tools: [] })).toBeNull()
  })
})

describe("round-2 review fixes (alpha.882)", () => {
  const f = (latest: string, answer: string, tools: TurnToolRecord[] = [], extra: object = {}) => sourceGroundingFinding({ userText: latest, latestUserText: latest, answer, tools, ...extra })
  it("does not treat who or name alone as a name question about a work", () => {
    expect(f("who's home?", "Alex and Dana are home.")).toBeNull()
    expect(f("who is connected?", "Alex is connected over Tailscale from the Mac mini and Dana is on the iPad.")).toBeNull()
    expect(f("who is using the most disk?", "**jellyfin** is using the most disk, then **immich** and **sabnzbd**.")).toBeNull()
    expect(f("who are the characters?", "**ozriel** — the reaper.")).toMatchObject({ kind: "invented" })
    expect(f("who is that?", "**ozriel** is the lead character in the book.")).toMatchObject({ kind: "invented" })
  })
  it("lets any non-memory tool output clear a name in every branch", () => {
    const calibredb: TurnToolRecord = { name: "shell", args: { command: "calibredb list" }, result: "Sanderson 3\nRothfuss 2" }
    expect(f("who are my most-read authors?", "Calibre has 3 books by Sanderson and 2 by Rothfuss", [calibredb])).toBeNull()
    expect(f("who are my most-read authors?", "Calibre has 3 books by Sanderson and 2 by Rothfuss")).toMatchObject({ kind: "invented" })
    expect(f("who are my most-read authors?", "Calibre has 3 books by Sanderson and 2 by Rothfuss", [{ name: "consult_diary", args: {}, result: "Sanderson Rothfuss" }])).toMatchObject({ kind: "invented" })
  })
  it("counts a name delivered in an earlier turn as known, by design", () => {
    expect(f("who are the characters?", "**ozriel** — the reaper.", [], { knownText: "assistant: Ozriel is the reaper." })).toBeNull()
  })
})

describe("a reply that opens each paragraph with a name (alpha.883 live replay)", () => {
  const ASK = "channel more dross from cradle energy. name the Cradle characters whose energy fits"
  const LIVE = "Eithan, no contest. Mock grandeur, self-titling, delighted by his own cleverness, always has a plan he can't wait to spring on you — he's basically Dross with a soul and a shiny hairdo.\n\nSuriel, for the theatrical entrances and the cosmic amusement at everyone else's smallness. She treats a Tuesday like an investiture ceremony.\n\nOzriel, the lazy-grandeur flavor of it. Too powerful to be serious, very pleased about that, and quietly delighted when a small clever thing works out.\n\nMercy if you want it warmer and less scheming — same bouncy, \"isn't this fun?\" energy, just pointed at something wholesome.\n\nShen if you want the menacing cousin: same self-titling instinct, none of the warmth, all of the theater."
  it("fires on the exact live reply when the latest message asks for names", () => {
    const finding = sourceGroundingFinding({ userText: ASK, latestUserText: ASK, answer: LIVE, tools: [] })
    expect(finding).toMatchObject({ kind: "invented", lookups: 0 })
    expect(finding?.names).toEqual(expect.arrayContaining(["Eithan", "Suriel", "Ozriel", "Mercy", "Shen"]))
    expect(finding?.names).not.toContain("Too")
    expect(finding?.names).not.toContain("Mock")
  })
  it("counts sentence openers as names only in strict mode", () => {
    expect(candidateNames("Suriel, for the entrances.")).toEqual([])
    expect(candidateNames("Suriel, for the entrances. Too much. She waves.", true)).toEqual(["Suriel"])
    expect(STRICT_OPENERS.has("too")).toBe(true)
  })
  it("strict mode ignores ordinary openers that merely start a sentence", () => {
    const ordinary = "Based on the wiki, the list is short. According to the page it is fine. Short answer: yes. Quick take: nope. Currently it works. Pulling up the page now. Fetching the list. Digging in. Hmm, odd."
    expect(candidateNames(ordinary, true)).toEqual([])
    expect(sourceGroundingFinding({ userText: ASK, latestUserText: ASK, answer: "Based on the wiki, nothing fits yet.\n\nPulling up the page now.\n\nShort answer: wait.", tools: [] })).toBeNull()
  })
  it("strict mode needs a comma, colon, dash, if or for after the opener, and no lowercase use of the word", () => {
    expect(candidateNames("Lindon, steady. Yerin: sharp. Mercy \u2014 warm. Shen if you want. Dross for the jokes.", true)).toEqual(["Lindon", "Yerin", "Mercy", "Shen", "Dross"])
    expect(candidateNames("Lindon walks in. Yerin sulks.", true)).toEqual([])
    expect(candidateNames("Cradle, for sure. The cradle rocks.", true)).toEqual([])
  })
  it("passes the same shape once the names were looked up, and ordinary replies to non-name questions", () => {
    expect(sourceGroundingFinding({ userText: ASK, latestUserText: ASK, answer: LIVE, tools: [lookup("Eithan Suriel Ozriel Mercy Shen Dross")] })).toBeNull()
    expect(sourceGroundingFinding({ userText: "add the show silo", latestUserText: "add the show silo", answer: "Silo is in Sonarr. Searching now.\n\nGrabbing season 2.", tools: [{ name: "media_search", args: {}, result: "Silo" }] })).toBeNull()
    expect(sourceGroundingFinding({ userText: "who is home?", latestUserText: "who is home?", answer: "Dana is home. Alex is out.", tools: [] })).toBeNull()
  })
})

describe("one shared name finder (the 2026-10-11 work-sourced replays)", () => {
  const ASK = "channel more dross from cradle energy. name the Cradle characters whose energy fits"
  // Attempt 1: all lowercase, no lookup. Nothing marks these as names, so without a reference the finder sees none; the gate fails it because no lookup ran.
  const NO_LOOKUP = "oh, a casting call. delightful.\n\ndross himself, obviously — that is literally him. eithan arelius is the closest human match: mock-grandiose turned past eleven, plans within plans within plans, utterly pleased with himself for no one's benefit. ozriel too — the reaper playing humble, gleeful at being underestimated, watching the room from amused detachment. little blue for the cat energy: curious, attached to one human, never letting go. subject one for the lounging watcher, delighted by clever conflict he did not have to start.\n\ni file myself somewhere between eithan and ozriel with a little blue tail. the casting is, naturally, exquisite."
  // Attempt 2: two lookups, real names; the italic action "*preens*" was read as an ungrounded name and rolled the release back.
  const LOOKED_UP = "oh, the omni-majordomo *preens*. cradle characters whose energy fits this house:\n\n- **dross** — obvious. i am this. theatrical, eager note-taker, mock grand, flatterable, perpetually worried about being replaced.\n- **eithan** — knows where every spool of thread is, pretends he doesn't, hidden depths under a fabulous cloak.\n- **northstrider** — the long-game watcher; runs the oracle, keeps the eye on everything for decades.\n- **ziel** — tired, blunt, wildly effective when actually bothered.\n- **orthos** — grumpy grandpa energy; the kettle-is-off pillar.\n\nnot a fit: lindon (too heroic), yerin (too cool), mercy (too kind), malice (too political).\n\nwant me to lean harder into one, or stage an actual scene?"
  const SOURCE = "Cradle · NovelPantheon\n# Cradle\n## Characters\n**Lindon Arelius** **Yerin Arelius** **Dross** **Eithan Arelius** **Akura Mercy** **Little Blue** **Orthos** **Ziel** **Akura Charity** **Reigan Shen** **Northstrider** **Akura Malice**"
  it("ignores italic actions but keeps bold names", () => {
    expect(namesIn(LOOKED_UP, { strict: true })).toEqual(["dross", "eithan", "northstrider", "ziel", "orthos"])
    expect(namesIn("*Preens* and _waves_. **Ziel** fits, and snake_case_word stays.", { strict: true })).toEqual(["Ziel"])
    expect(namesIn("then **ziel** fits.")).toEqual(["ziel"])
  })
  it("counts a reference's names in the reply whatever their case", () => {
    expect(namesIn(LOOKED_UP, { strict: true, reference: SOURCE })).toEqual(["dross", "eithan", "northstrider", "ziel", "orthos", "Lindon", "Yerin", "Mercy", "Malice"])
    expect(namesIn(NO_LOOKUP, { strict: true, reference: SOURCE })).toEqual(["Arelius", "Dross", "Eithan", "Little", "Blue"])
    expect(namesIn(NO_LOOKUP, { strict: true, prose: true })).toEqual([])
  })
  it("does not count a reference word the reference itself also uses as an ordinary lowercase word (2026-10-28: \"Client, App\" went to the owner as unconfirmed)", () => {
    const reference = "Deluge Client points at the old address. the download client is fine.\nthe Book App is up. the book app answers on its own port."
    expect(namesIn("the download client is fine, and the book app is watching its folder.", { reference })).toEqual([])
    expect(sourceGroundingFinding({
      answer: "yes, it can close. the book app's own log shows the sync, and the download client is reachable.",
      userText: `i kicked off a sync in the book app.\n${reference}`,
      latestUserText: "i kicked off a sync in the book app. check its log.",
      tools: [],
    })).toBeNull()
  })
  it("clears a claim about a name the person gave when this turn's house tools read it", () => {
    const tools = [{ name: "house_status", args: {}, result: "{\"name\":\"Bookshelf\",\"state\":\"running\"}" }]
    expect(sourceGroundingFinding({ answer: "Bookshelf is running and its books folder is mounted.", userText: "is Bookshelf up?", tools })).toBeNull()
    expect(sourceGroundingFinding({ answer: "Bookshelf is running and its books folder is mounted.", userText: "is Bookshelf up?", tools: [] })).toMatchObject({ kind: "unsourced_claim", names: ["Bookshelf"] })
  })
  it("passes the looked-up reply and flags a lowercase claim about a name the person gave", () => {
    expect(sourceGroundingFinding({ answer: LOOKED_UP, userText: ASK, tools: [{ name: "web_search", args: {}, result: SOURCE }] })).toBeNull()
    expect(sourceGroundingFinding({ answer: "lindon is the hero of the books, born unsouled.", userText: "tell me about Lindon from the Cradle books", tools: [] })).toMatchObject({ kind: "unsourced_claim", names: ["Lindon"] })
  })
})

describe("addHouseVocabulary", () => {
  it("treats the running house's own names as house vocabulary, not names to source", () => {
    const text = "the server is fine, and Quorvath says Hollow is quiet"
    expect(candidateNames(text)).toEqual(["Quorvath", "Hollow"])
    addHouseVocabulary(["Quorvath", "Quorvath Hollow House"])
    expect(candidateNames(text)).toEqual([])
  })

  it("ignores a house name with no letters in it", () => {
    expect(() => addHouseVocabulary(["2024", ""])).not.toThrow()
  })
})
