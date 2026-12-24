use ouro_chat_sense::chunk::chunk_markdown;
use ouro_chat_sense::format::mobile_format;
use ouro_chat_sense::reaction::{from_platform, to_emoji};
use ouro_chat_sense::stream::{StreamSession, StreamThrottle};
use ouro_chat_sense::typing::TypingKeepalive;

#[test]
fn chunks_respect_limit_and_lose_no_text() {
    let text = "alpha beta gamma delta\n\n".repeat(40);
    let chunks = chunk_markdown(&text, 100);
    assert!(chunks.len() > 5);
    assert!(chunks.iter().all(|c| c.chars().count() <= 100));
    let joined: String = chunks.join(" ");
    assert_eq!(joined.matches("alpha").count(), 40);
}

#[test]
fn chunks_close_and_reopen_code_fences() {
    let code = (0..40)
        .map(|i| format!("let x{i} = {i};"))
        .collect::<Vec<_>>()
        .join("\n");
    let text = format!("intro\n```rust\n{code}\n```\noutro");
    let chunks = chunk_markdown(&text, 120);
    assert!(chunks.len() > 2);
    for c in &chunks {
        assert_eq!(c.matches("```").count() % 2, 0, "unbalanced fence in {c:?}");
        assert!(c.chars().count() <= 120);
    }
    assert!(chunks[1].starts_with("```rust"));
}

#[test]
fn chunking_never_splits_a_character() {
    let text = "é".repeat(500);
    let chunks = chunk_markdown(&text, 64);
    assert_eq!(chunks.concat().chars().count(), 500);
}

#[test]
fn short_text_is_one_chunk() {
    assert_eq!(chunk_markdown("hi", 100), vec!["hi"]);
}

#[test]
fn mobile_format_flattens_tables_and_headings() {
    let md = "# Title\n\n| a | b |\n|---|---|\n| 1 | 2 |\n| 3 | 4 |\n\n\n\n```\n| keep | me |\n```";
    let out = mobile_format(md);
    assert!(out.starts_with("**Title**"));
    assert!(out.contains("- a: 1, b: 2"));
    assert!(out.contains("- a: 3, b: 4"));
    assert!(out.contains("| keep | me |"));
    assert!(!out.contains("\n\n\n"));
}

/// Telegram shows this text as it is, so its line breaks must come through one for one.
#[test]
fn mobile_format_keeps_line_breaks() {
    let text = "- a stale fact\n- a relay that lost the lead's answers\nYou've been the one catching our mistakes.";
    assert_eq!(mobile_format(text), text);
}

#[test]
fn reactions_map_both_ways() {
    assert_eq!(to_emoji(":+1:"), Some("👍"));
    assert_eq!(to_emoji("thumbs_up"), Some("👍"));
    assert_eq!(to_emoji("nonsense"), None);
    assert_eq!(from_platform("like"), Some("thumbs_up"));
    assert_eq!(from_platform("✅"), Some("check"));
}

#[test]
fn typing_refreshes_on_interval_and_stops() {
    let mut t = TypingKeepalive::new(3_000);
    assert!(t.tick(0));
    assert!(!t.tick(1_000));
    assert!(t.tick(3_000));
    t.stop();
    assert!(!t.is_active());
    assert!(t.tick(3_001));
}

#[test]
fn stream_is_throttled_but_final_always_lands() {
    let mut s = StreamSession::new(StreamThrottle::default(), 0);
    assert_eq!(s.update("Hel", 10).as_deref(), Some("Hel"));
    assert_eq!(s.update("Hello wor", 100), None);
    assert_eq!(s.update("Hello world, this is long enough", 500), None);
    assert!(
        s.update("Hello world, this is long enough now", 1_200)
            .is_some()
    );
    assert_eq!(
        s.finalize("Hello world, this is long enough now."),
        Some("Hello world, this is long enough now.".into())
    );
    assert!(s.is_finalized());
    assert_eq!(s.update("late", 5_000), None);
}

#[test]
fn finalize_is_silent_only_when_text_already_shown() {
    let mut s = StreamSession::new(StreamThrottle::default(), 0);
    s.update("done", 0);
    assert_eq!(s.finalize("done"), None);
}

#[test]
fn stalled_stream_is_flushed_exactly_once() {
    let mut s = StreamSession::new(StreamThrottle::default(), 0);
    s.update("Starting a long answer that", 0);
    s.update("Starting a long answer that never finishes properly", 100);
    assert_eq!(s.flush_stalled(5_000), None);
    assert_eq!(
        s.flush_stalled(16_000).as_deref(),
        Some("Starting a long answer that never finishes properly")
    );
    assert_eq!(s.flush_stalled(40_000), None);
}

#[test]
fn text_held_back_is_shown_once_the_interval_passes() {
    let mut s = StreamSession::new(StreamThrottle::default(), 0);
    assert_eq!(s.held_back(2_000), None, "nothing written yet");
    s.update("On it: I'll", 0);
    assert_eq!(s.held_back(2_000), None, "all of it is on screen");
    s.update("On it: I'll look.", 100);
    assert_eq!(s.held_back(200), None, "too soon after the last edit");
    assert_eq!(s.held_back(2_000).as_deref(), Some("On it: I'll look."));
    assert_eq!(s.held_back(4_000), None);
    s.update("On it: I'll look. Done.", 4_001);
    s.finalize("On it: I'll look. Done.");
    assert_eq!(s.held_back(9_000), None, "a finished message is left alone");
}
