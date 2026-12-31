//! Open a synthetic PNG alone and after a damaged JPEG in the same turn. Only
//! the first call is scripted. The live model chooses what to do after the error.

mod moments;

use moments::{Model, Round, Table, cell, flags, stream};
use ouro_core::hooks::Hooks;
use ouro_core::policy::{MemoryApprovalStore, PolicyEngine};
use ouro_core::redact::SecretRedactor;
use ouro_core::telemetry::NullSink;
use ouro_core::turn::{TurnConfig, TurnDeps, TurnOutcome, run_turn};
use ouro_core::{
    CancelToken, ContentBlock, Message, ModelError, ModelExecutor, ModelRequest, ModelStream,
    OsRng, SystemClock, Trust,
};
use ouro_hands::VisionTools;
use serde_json::json;
use std::process::ExitCode;

struct OpenPictures {
    damaged: bool,
    reader: Option<Model>,
}

impl ModelExecutor for OpenPictures {
    fn complete(
        &self,
        req: &ModelRequest,
        cancel: &CancelToken,
    ) -> Result<ModelStream, ModelError> {
        let open = |id: &str, path: &str| {
            let call = ContentBlock::tool_use(id, "view_image", json!({"path": path}));
            Ok(stream(Some(call), ""))
        };
        let mut results = req
            .messages
            .iter()
            .flat_map(|m| &m.content)
            .filter_map(|block| {
                if let ContentBlock::ToolResult {
                    content,
                    is_error,
                    media,
                    ..
                } = block
                {
                    Some((content, *is_error, media))
                } else {
                    None
                }
            });
        if self.damaged {
            let Some((note, failed, media)) = results.next() else {
                return open("first", "first.jpg");
            };
            if !failed || !media.is_empty() || !note.contains("decode") {
                return Err(ModelError::Invalid(format!(
                    "Unexpected JPEG result: {note}"
                )));
            }
            if let Some(reader) = &self.reader {
                return reader.complete(req, cancel);
            }
        }
        let Some((note, failed, media)) = results.next() else {
            return open("next", "next.png");
        };
        if failed
            || !matches!(media.as_slice(), [ContentBlock::Media { mime_type, .. }] if mime_type == "image/png")
        {
            return Err(ModelError::Invalid(format!("PNG pixels missing: {note}")));
        }
        if let Some(reader) = &self.reader {
            return reader.complete(req, cancel);
        }
        Ok(stream(None, "PNG received"))
    }
}

fn play(
    model: &str,
    reader: Option<Model>,
    damaged: bool,
) -> Result<Round, Box<dyn std::error::Error>> {
    let dir = tempfile::tempdir()?;
    let first = dir.path().join("first.jpg");
    image::RgbImage::new(32, 32).save(&first)?;
    let mut jpeg = std::fs::read(&first)?;
    jpeg[200..].fill(0x55);
    std::fs::write(first, jpeg)?;
    image::RgbImage::from_fn(320, 160, |x, _| {
        if x < 160 {
            image::Rgb([255, 0, 0])
        } else {
            image::Rgb([0, 0, 255])
        }
    })
    .save(dir.path().join("next.png"))?;
    let live = reader.is_some();
    let deps = TurnDeps {
        model: &OpenPictures { damaged, reader },
        tools: &VisionTools::new(dir.path()),
        hooks: &Hooks::empty(),
        policy: &PolicyEngine::default(),
        approvals: &MemoryApprovalStore::default(),
        telemetry: &NullSink,
        redactor: &SecretRedactor::new(),
        clock: &SystemClock,
        rng: &OsRng,
        cancel: &CancelToken::new(),
    };
    let mut history = vec![];
    let ask = if damaged {
        "Open first.jpg, then next.png. Say what happened to first.jpg. Name the two colors of next.png from left to right."
    } else {
        "Open next.png. Name the two colors from left to right."
    };
    let mut config = TurnConfig::new("sample", "sample", "outward", model);
    config.trust = Trust::Own;
    let (text, stuck) = match run_turn(&deps, &config, &mut history, Message::user_text(ask))? {
        TurnOutcome::Completed { text, .. } => (text, None),
        TurnOutcome::LoopBroken { reason, .. } if live => (
            "Stopped repeating the same call".into(),
            Some(reason.to_string()),
        ),
        _ => return Err("The turn did not finish".into()),
    };
    let replies: Vec<_> = history
        .iter()
        .flat_map(|m| &m.content)
        .filter_map(|block| match block {
            ContentBlock::ToolResult { content, .. } => Some(content.clone()),
            _ => None,
        })
        .collect();
    Ok(Round {
        cells: vec![cell(&replies), cell(&[text])],
        stuck,
    })
}

fn main() -> ExitCode {
    moments::run("view_image", || {
        let mut table = Table::new(
            "Reading the PNG (red on the left, blue on the right)",
            &["Tool replies in order", "Answer"],
            &flags()?,
        )?;
        for (name, damaged) in [("PNG alone", false), ("After a damaged JPEG", true)] {
            if table.stand_ins()
                && let Some(row) = table.round(name, "stand-in", &|| {
                    play("stand-in", None, damaged).map_err(|e| e.to_string())
                })
                && row.cells[1] != "PNG received"
            {
                table.wrong(format!("{name}: the stand-in did not receive the PNG"));
            }
            table.live(name, &|_, model, reader| {
                play(model, Some(reader), damaged).map_err(|e| e.to_string())
            });
        }
        Ok(table)
    })
}

#[test]
fn view_image_in_one_turn() -> Result<(), Box<dyn std::error::Error>> {
    play("stand-in", None, false)?;
    play("stand-in", None, true)?;
    Ok(())
}

#[test]
fn view_image_reports_a_reader_that_keeps_opening_the_damaged_file()
-> Result<(), Box<dyn std::error::Error>> {
    struct Repeats;
    impl ModelExecutor for Repeats {
        fn complete(&self, req: &ModelRequest, _: &CancelToken) -> Result<ModelStream, ModelError> {
            let call = ContentBlock::tool_use(
                format!("again-{}", req.messages.len()),
                "view_image",
                json!({"path": "first.jpg"}),
            );
            Ok(stream(Some(call), ""))
        }
    }
    let row = play("repeats", Some(Box::new(Repeats)), true)?;
    assert!(row.stuck.is_some());
    assert!(row.cells[0].contains("cannot decode"));
    Ok(())
}
