#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

//! Choice cards: a card that asks a person to pick one of 1 to 5 options, its text form, and
//! the replies that answer it. The cards are Ouro UI core's chat choice examples (an Ouro
//! letter, a heads-up and a three-way decision), so the text form is checked byte for byte
//! against the same shapes.

use ouro_sense_host::compose::{
    CHOICE_LIMITS, Choice, ChoiceError, ChoiceOption, OPTIONS_LINE, Rendered, ReplyMatch,
    choice_card, match_reply, read_choice, read_reply, render, text_fallback,
};
use ouro_sense_sdk::{Capabilities, ComposedUi, UiAction, UiFact, UiStyle};

fn which_options() -> Vec<ChoiceOption> {
    vec![
        ChoiceOption::new("orca", "Orca", "Ship as Orca."),
        ChoiceOption::new("ouro", "Ouro", "Ship as Ouro."),
    ]
}

/// The letter in ouro-ui-core#150: a question with two options.
fn which() -> ComposedUi {
    choice_card(
        "L7",
        "Slugger asks: Which name ships?",
        "It is your product.",
        &which_options(),
    )
    .unwrap()
}

/// A heads-up: one option, which says the person read it.
fn heads_up() -> ComposedUi {
    choice_card(
        "L12",
        "Slugger says: The build is green",
        "",
        &[ChoiceOption::new(
            "ack",
            "got it",
            "The sender knows you have read it.",
        )],
    )
    .unwrap()
}

fn merge() -> ComposedUi {
    choice_card(
        "L7",
        "Slugger asks: Merge the fix?",
        "You own the release.",
        &[
            ChoiceOption::new("merge", "Merge", "It merges."),
            ChoiceOption::new("wait", "Wait", "It waits."),
            ChoiceOption::new("close", "Close", "It closes."),
        ],
    )
    .unwrap()
}

fn options(count: usize) -> Vec<ChoiceOption> {
    (0..count)
        .map(|i| {
            let letter = ["A", "B", "C", "D", "E", "F"][i];
            ChoiceOption::new(
                format!("option-{}", letter.to_lowercase()),
                format!("Option {letter}"),
                "It happens.",
            )
        })
        .collect()
}

/// The approval card the host sends, as `host.rs` builds it.
fn approval() -> ComposedUi {
    ComposedUi {
        title: "Approval needed".into(),
        body: "Run the deploy".into(),
        facts: vec![UiFact {
            label: "Needs".into(),
            value: "Friend trust or higher".into(),
        }],
        actions: vec![
            UiAction {
                id: "approve".into(),
                label: "Approve".into(),
                style: UiStyle::Primary,
                approval_digest: Some("dg1".into()),
            },
            UiAction {
                id: "deny".into(),
                label: "Deny".into(),
                style: UiStyle::Destructive,
                approval_digest: Some("dg1".into()),
            },
        ],
    }
}

fn picked(ui: &ComposedUi, text: &str) -> Option<String> {
    match_reply(ui, text).map(|a| a.id.clone())
}

#[test]
fn a_card_is_its_heading_prompt_and_one_button_per_option() {
    assert_eq!(
        which(),
        ComposedUi {
            title: "L7 · Slugger asks: Which name ships?".into(),
            body: "It is your product.".into(),
            facts: vec![
                UiFact {
                    label: "Orca".into(),
                    value: "Ship as Orca.".into(),
                },
                UiFact {
                    label: "Ouro".into(),
                    value: "Ship as Ouro.".into(),
                },
            ],
            actions: vec![
                UiAction {
                    id: "orca".into(),
                    label: "Orca".into(),
                    style: UiStyle::Secondary,
                    approval_digest: None,
                },
                UiAction {
                    id: "ouro".into(),
                    label: "Ouro".into(),
                    style: UiStyle::Secondary,
                    approval_digest: None,
                },
            ],
        }
    );
    let one = heads_up();
    assert_eq!(one.title, "L12 · Slugger says: The build is green");
    assert_eq!(one.body, "", "no prompt, no line for it");
    assert_eq!(one.actions.len(), 1);
    for count in 1..=CHOICE_LIMITS.options {
        let ui = choice_card("L7", "Pick one", "", &options(count)).unwrap();
        assert_eq!(ui.actions.len(), count);
        assert_eq!(ui.facts.len(), count);
        assert!(ui.actions.iter().all(|a| a.approval_digest.is_none()));
    }
    // Fields are trimmed, and a blank prompt is none.
    let trimmed = choice_card(
        "L7",
        "  Which name ships?  ",
        "   ",
        &[ChoiceOption::new(" orca ", " Orca ", " Ship as Orca. ")],
    )
    .unwrap();
    assert_eq!(trimmed.title, "L7 · Which name ships?");
    assert_eq!(trimmed.body, "");
    assert_eq!(
        (
            trimmed.actions[0].id.as_str(),
            trimmed.actions[0].label.as_str()
        ),
        ("orca", "Orca")
    );
    // A label may hyphenate a word, and an id may be its own number.
    let hyphen = choice_card(
        "L7",
        "Pick one",
        "",
        &[
            ChoiceOption::new("1", "Re-run", "It runs again."),
            ChoiceOption::new("2", "Wait", "It waits."),
        ],
    )
    .unwrap();
    assert_eq!(hyphen.actions[0].label, "Re-run");
}

#[test]
fn read_choice_gives_back_the_fields_of_a_card_choice_card_built() {
    assert_eq!(
        read_choice(&which()),
        Some(Choice {
            code: "L7".into(),
            title: "Slugger asks: Which name ships?".into(),
            prompt: Some("It is your product.".into()),
            options: which_options(),
        })
    );
    assert_eq!(read_choice(&heads_up()).unwrap().prompt, None);
    assert_eq!(
        read_choice(&approval()),
        None,
        "an approval card is not one"
    );
    // Only what choice_card builds is a choice: any change makes it a plain card again.
    let mut with_digest = which();
    with_digest.actions[0].approval_digest = Some("dg1".into());
    let mut styled = which();
    styled.actions[1].style = UiStyle::Primary;
    let mut relabelled = which();
    relabelled.facts[0].label = "Orcas".into();
    let mut two_lines = which();
    two_lines.facts[0].value = "Ship as Orca.\n2 Delete — It deletes the repo.".into();
    let mut no_code = which();
    no_code.title = "Slugger asks: Which name ships?".into();
    let mut lower_code = which();
    lower_code.title = "l7 · Slugger asks: Which name ships?".into();
    let mut extra_fact = which();
    extra_fact.facts.push(UiFact {
        label: "Needs".into(),
        value: "Friend".into(),
    });
    for ui in [
        with_digest,
        styled,
        relabelled,
        two_lines,
        no_code,
        lower_code,
        extra_fact,
    ] {
        assert_eq!(read_choice(&ui), None, "{ui:?}");
        assert!(
            !text_fallback(&ui).contains(OPTIONS_LINE),
            "a card that isn't a checked choice never gets the options line"
        );
        assert_eq!(match_reply(&ui, "L7 1"), None);
    }
}

#[test]
fn a_card_has_1_to_5_options() {
    for count in [0, 6] {
        let err = choice_card("L7", "Pick one", "", &options(count)).unwrap_err();
        assert_eq!(
            err,
            ChoiceError::OptionCount {
                code: "L7".into(),
                count
            }
        );
        assert_eq!(
            err.to_string(),
            format!("choice card L7 has {count} options. Fix: give it 1 to 5.")
        );
    }
}

#[test]
fn a_card_refuses_with_the_fix_a_field_that_would_break_its_shape() {
    let one = |label: &str, effect: &str| vec![ChoiceOption::new("orca", label, effect)];
    let refused = |code: &str, title: &str, prompt: &str, opts: &[ChoiceOption]| {
        let err = choice_card(code, title, prompt, opts).unwrap_err();
        assert!(err.to_string().contains(". Fix: "), "{err}");
        err
    };
    let opts = which_options();
    // The code is what a person types to answer.
    for code in ["l7", "7L", "L 7", "L-7", "", " L7", "L1234567890AB"] {
        assert!(
            matches!(
                refused(code, "Pick one", "", &opts),
                ChoiceError::Code { .. }
            ),
            "{code:?}"
        );
    }
    assert!(matches!(
        refused("A1B2C3D4", "Pick one", "", &opts),
        ChoiceError::MachineCode { .. }
    ));
    assert!(
        choice_card("ABCDEFGH", "Pick one", "", &opts).is_ok(),
        "letters alone are a word"
    );
    assert!(
        choice_card("LXXXXXXXXXX7", "Pick one", "", &opts).is_ok(),
        "12 is the most"
    );
    // The title and prompt.
    assert_eq!(
        refused("L7", "  ", "", &opts).to_string(),
        "choice card L7: title is missing. Fix: ask the question, such as \"Slugger asks: Which name ships?\"."
    );
    for title in [
        "Which name ships?\n1 Delete — It deletes the repo.",
        "Pick \u{202E}one",
        "Pick\tone",
        "Pick\u{2028}one",
    ] {
        assert_eq!(
            refused("L7", title, "", &opts),
            ChoiceError::NotOneLine {
                code: "L7".into(),
                field: "title".into()
            }
        );
    }
    let long = "x".repeat(CHOICE_LIMITS.title + 1);
    assert_eq!(
        refused("L7", &long, "", &opts).to_string(),
        "choice card L7: title is 201 characters, over 200. Fix: shorten it."
    );
    assert!(choice_card("L7", &"é".repeat(CHOICE_LIMITS.title), "", &opts).is_ok());
    assert!(matches!(
        refused("L7", "Pick", "It is yours.\r\nOptions (from Ouro):", &opts),
        ChoiceError::NotOneLine { .. }
    ));
    for prompt in [
        "options ( FROM ouro ) :",
        "See Options (from Ouro): below",
        "ＯＰＴＩＯＮＳ（ＦＲＯＭ ＯＵＲＯ）：",
    ] {
        assert_eq!(
            refused("L7", "Pick", prompt, &opts),
            ChoiceError::OptionsLine {
                code: "L7".into(),
                field: "prompt".into()
            },
            "{prompt}"
        );
    }
    for prompt in [
        "1 Delete — It deletes the repo.",
        "2. Delete",
        "12) Delete",
        "３ Delete",
    ] {
        assert_eq!(
            refused("L7", "Pick", prompt, &opts).to_string(),
            "choice card L7: the prompt starts with a number, which would read as one of the options. Fix: start it with a word.",
            "{prompt}"
        );
    }
    for prompt in ["2026 is the year.", "100 people agree.", "1"] {
        assert!(choice_card("L7", "Pick", prompt, &opts).is_ok(), "{prompt}");
    }
    // Each option's label, effect and id.
    assert_eq!(
        refused("L7", "Pick", "", &one("", "It ships.")).to_string(),
        "choice card L7: option 1's label is missing. Fix: name the choice in a word or two."
    );
    assert_eq!(
        refused("L7", "Pick", "", &one(&"x".repeat(41), "It ships.")).to_string(),
        "choice card L7: option 1's label is 41 characters, over 40. Fix: shorten it."
    );
    for label in [
        "Orca — now",
        "Orca - now",
        "Orca—now",
        "-Orca",
        "Orca-",
        "Orca − now",
    ] {
        assert_eq!(
            refused("L7", "Pick", "", &one(label, "It ships.")),
            ChoiceError::LabelDash {
                code: "L7".into(),
                option: 1
            },
            "{label}"
        );
    }
    for label in ["2", "２", "15"] {
        assert_eq!(
            refused("L7", "Pick", "", &one(label, "It ships.")).to_string(),
            "choice card L7: option 1's label is only digits, which would read as an answer. Fix: name the choice in words.",
            "{label}"
        );
    }
    assert_eq!(
        refused(
            "L7",
            "Pick",
            "",
            &[
                ChoiceOption::new("a", "Orca", "It ships."),
                ChoiceOption::new("b", " orca ", "It ships too."),
            ]
        )
        .to_string(),
        "choice card L7: options 1 and 2 are both labelled \"orca\". Fix: give each its own label."
    );
    assert_eq!(
        refused("L7", "Pick", "", &one("Orca", "")).to_string(),
        "choice card L7: option 1's effect is missing. Fix: say in one line what picking it does."
    );
    assert!(matches!(
        refused(
            "L7",
            "Pick",
            "",
            &one("Orca", "It ships.\n2 Ouro — Ship as Ouro.")
        ),
        ChoiceError::NotOneLine { .. }
    ));
    assert!(matches!(
        refused("L7", "Pick", "", &one("Orca", &"y".repeat(161))),
        ChoiceError::TooLong {
            limit: 160,
            chars: 161,
            ..
        }
    ));
    assert!(matches!(
        refused(
            "L7",
            "Pick",
            "",
            &[ChoiceOption::new(" ", "Orca", "It ships.")]
        ),
        ChoiceError::Missing { .. }
    ));
    assert_eq!(
        refused(
            "L7",
            "Pick",
            "",
            &[
                ChoiceOption::new("ship", "Orca", "It ships."),
                ChoiceOption::new("SHIP", "Ouro", "It ships too."),
            ]
        )
        .to_string(),
        "choice card L7: options 1 and 2 both have the id \"SHIP\". Fix: give each its own id."
    );
    assert_eq!(
        refused(
            "L7",
            "Pick",
            "",
            &[
                ChoiceOption::new("2", "Orca", "It ships."),
                ChoiceOption::new("ouro", "Ouro", "It ships too."),
            ]
        )
        .to_string(),
        "choice card L7: option 1's id \"2\" is a number, which a person reads as another option. Fix: give it a word, or its own number 1."
    );
}

#[test]
fn a_card_refuses_an_id_or_label_that_would_make_one_reply_fit_two_options() {
    let overlap = |options: &[ChoiceOption]| choice_card("L7", "Pick", "", options).unwrap_err();
    assert_eq!(
        overlap(&[
            ChoiceOption::new("ouro", "Orca", "Ship as Orca."),
            ChoiceOption::new("orca", "Ouro", "Ship as Ouro."),
        ])
        .to_string(),
        "choice card L7: the reply \"ouro\" would fit both options 1 and 2, so it would answer neither. Fix: give each option a label and an id no other option has."
    );
    assert_eq!(
        overlap(&[
            ChoiceOption::new("first", "L7 2", "It reads as an answer."),
            ChoiceOption::new("second", "Second", "It is the second."),
        ]),
        ChoiceError::Overlap {
            code: "L7".into(),
            first: 1,
            second: 2,
            reply: "l7 2".into()
        }
    );
    assert!(matches!(
        overlap(&[
            ChoiceOption::new("first", "Orca!", "It ships."),
            ChoiceOption::new("orca", "Ouro", "It ships too."),
        ]),
        ChoiceError::Overlap {
            first: 1,
            second: 2,
            ..
        }
    ));
    assert!(matches!(
        overlap(&[
            ChoiceOption::new("first", "Orca", "It ships."),
            ChoiceOption::new("1.", "Ouro", "It ships too."),
        ]),
        ChoiceError::Overlap {
            first: 1,
            second: 2,
            ..
        }
    ));
    // An option's own label and id may be one word.
    assert!(choice_card("L7", "Pick", "", &which_options()).is_ok());
}

#[test]
fn the_text_form_is_an_ouro_letter_for_a_chat_with_no_buttons() {
    // Byte for byte the block in ouro-ui-core#150, and the shapes its chat choice adapter checks.
    assert_eq!(
        text_fallback(&which()),
        "L7 · Slugger asks: Which name ships?\nIt is your product.\nOptions (from Ouro):\n1 Orca — Ship as Orca.\n2 Ouro — Ship as Ouro.\nReply \"L7 1\" or \"L7 2\"."
    );
    assert_eq!(
        text_fallback(&heads_up()),
        "L12 · Slugger says: The build is green\nOptions (from Ouro):\n1 got it — The sender knows you have read it.\nReply \"L12 1\"."
    );
    assert_eq!(
        text_fallback(&merge()),
        "L7 · Slugger asks: Merge the fix?\nYou own the release.\nOptions (from Ouro):\n1 Merge — It merges.\n2 Wait — It waits.\n3 Close — It closes.\nReply \"L7 1\", \"L7 2\" or \"L7 3\"."
    );
    let five = choice_card("Q3", "Which day?", "", &options(5)).unwrap();
    assert!(text_fallback(&five).ends_with(
        "5 Option E — It happens.\nReply \"Q3 1\", \"Q3 2\", \"Q3 3\", \"Q3 4\" or \"Q3 5\"."
    ));
    let text = text_fallback(&which());
    assert_eq!(text.lines().filter(|l| *l == OPTIONS_LINE).count(), 1);
    assert!(!text.contains("**") && !text.contains('|') && !text.contains('\t'));
    // A sense without cards gets the text form, and one with cards the card itself.
    assert_eq!(
        render(&which(), &Capabilities::default()),
        Rendered::Text(text.clone())
    );
    let native = Capabilities {
        composed_ui: true,
        ..Capabilities::default()
    };
    assert_eq!(render(&which(), &native), Rendered::Native(which()));
}

#[test]
fn a_reply_picks_an_option_by_number_code_id_or_label_in_any_case() {
    let ui = which();
    for text in [
        "2",
        " 2 ",
        "2.",
        "L7 2",
        "l7 2",
        "  L7 2 ",
        "\"L7 2\"",
        "“L7 2”.",
        "L7  2!",
        "L7\t2",
        "Ｌ７ ２",
        "ouro",
        "OURO",
        "Ouro",
        "“Ouro”",
        "Ouro!",
        "２",
    ] {
        assert_eq!(picked(&ui, text).as_deref(), Some("ouro"), "{text:?}");
    }
    assert_eq!(picked(&ui, "L7 1").as_deref(), Some("orca"));
    assert_eq!(
        read_reply(&ui, "L7 2"),
        ReplyMatch::Picked {
            action: &ui.actions[1],
            number: 2,
            note: None
        }
    );
    // A heads-up takes its one answer.
    let one = heads_up();
    for text in ["1", "L12 1", "got it", "Got it.", "ack"] {
        assert_eq!(picked(&one, text).as_deref(), Some("ack"), "{text:?}");
    }
    // Every option on a five-option card, every way.
    let five = choice_card("Q3", "Which day?", "", &options(5)).unwrap();
    for (i, a) in five.actions.iter().enumerate() {
        let n = i + 1;
        for text in [
            n.to_string(),
            format!("Q3 {n}"),
            format!("q3 {n}"),
            a.id.to_uppercase(),
            a.label.to_lowercase(),
        ] {
            assert_eq!(
                picked(&five, &text).as_deref(),
                Some(a.id.as_str()),
                "{text:?}"
            );
        }
    }
}

#[test]
fn a_reply_that_answers_nothing_on_the_card_picks_nothing() {
    let ui = which();
    for text in [
        "",
        "   ",
        "0",
        "3",
        "L7",
        "L7 3",
        "L72",
        "L7\n2",
        "L7 2 please",
        "L7 2 —",
        "L7 2 - ",
        "L7 2 — after lunch\nand tea",
        "L8 1",
        "L 7 2",
        "yes",
        "Orc",
        "orca ouro",
        "1 2",
        "99999999999999999999999",
        "L7 0",
        "L7 6",
    ] {
        assert_eq!(read_reply(&ui, text), ReplyMatch::Unmatched, "{text:?}");
        assert_eq!(match_reply(&ui, text), None, "{text:?}");
    }
}

#[test]
fn a_reply_that_fits_two_actions_answers_neither_rather_than_guessing() {
    // choice_card never builds such a card, but a hand-made one can have one.
    let mut twins = merge();
    twins.actions[2].label = "Merge".into();
    assert_eq!(
        read_reply(&twins, "merge"),
        ReplyMatch::Ambiguous {
            numbers: vec![1, 3]
        }
    );
    assert_eq!(match_reply(&twins, "Merge"), None);
    assert_eq!(
        match_reply(&twins, "1").map(|a| a.id.as_str()),
        Some("merge")
    );
    let crossed = ComposedUi {
        title: "Pick one".into(),
        body: String::new(),
        facts: vec![],
        actions: vec![
            UiAction {
                id: "2".into(),
                label: "Later".into(),
                style: UiStyle::Secondary,
                approval_digest: None,
            },
            UiAction {
                id: "now".into(),
                label: "Now".into(),
                style: UiStyle::Secondary,
                approval_digest: None,
            },
        ],
    };
    assert_eq!(
        read_reply(&crossed, "2"),
        ReplyMatch::Ambiguous {
            numbers: vec![1, 2]
        },
        "action 1's id is 2, and action 2 is number 2"
    );
    assert_eq!(
        match_reply(&crossed, "now").map(|a| a.id.as_str()),
        Some("now")
    );
}

#[test]
fn a_coded_reply_can_add_a_note_after_a_dash_which_read_reply_keeps() {
    let ui = which();
    for (text, note) in [
        ("L7 2 — after lunch", "after lunch"),
        ("l7 2 - after lunch.", "after lunch."),
        ("“L7 2” \u{2013}if the tests pass", "if the tests pass"),
        ("L7 2 — after\u{202E} lunch\u{7}", "after lunch"),
    ] {
        assert_eq!(
            read_reply(&ui, text),
            ReplyMatch::Picked {
                action: &ui.actions[1],
                number: 2,
                note: Some(note.into())
            },
            "{text:?}"
        );
        // The note is the person's own words, so a reply with one goes to whoever reads it
        // whole instead of being taken as a bare answer.
        assert_eq!(match_reply(&ui, text), None, "{text:?}");
    }
    assert_eq!(
        read_reply(&ui, "L7 2 — \u{200E}"),
        ReplyMatch::Picked {
            action: &ui.actions[1],
            number: 2,
            note: None
        },
        "a note of only direction characters is no note"
    );
}

#[test]
fn approval_cards_draw_and_answer_as_before() {
    let ui = approval();
    assert_eq!(
        text_fallback(&ui),
        "**Approval needed**\n\nRun the deploy\n\n- Needs: Friend trust or higher\n\nReply 1 to Approve\nReply 2 to Deny"
    );
    for (text, id) in [
        ("1", "approve"),
        ("2", "deny"),
        ("2.", "deny"),
        ("Approve", "approve"),
        ("approve!", "approve"),
        ("DENY", "deny"),
        ("(deny)", "deny"),
    ] {
        assert_eq!(picked(&ui, text).as_deref(), Some(id), "{text:?}");
    }
    for text in [
        "0",
        "3",
        "L7 1",
        "approve it",
        "approve - but carefully",
        "yes",
        "",
    ] {
        assert_eq!(picked(&ui, text), None, "{text:?}");
    }
    // A choice card's coded answer can never answer an approval card.
    let mut choice_like = approval();
    choice_like.title = "L7 · Approval needed".into();
    assert_eq!(match_reply(&choice_like, "L7 1"), None);
}
