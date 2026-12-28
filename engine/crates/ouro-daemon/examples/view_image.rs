//! Open a synthetic PNG alone and after a damaged JPEG in the same turn. Only
//! the first call is scripted. The live model chooses what to do after the error.

#[path = "../../ouro-providers/tests/contract/mod.rs"]
#[allow(dead_code)]
mod contract;

use contract::live;
use ouro_core::hooks::Hooks;
use ouro_core::policy::{MemoryApprovalStore, PolicyEngine};
use ouro_core::redact::SecretRedactor;
use ouro_core::telemetry::NullSink;
use ouro_core::turn::{TurnConfig, TurnDeps, TurnOutcome, run_turn};
use ouro_core::{
    CancelToken, ContentBlock, Message, ModelError, ModelEvent, ModelExecutor, ModelRequest,
    ModelStream, OsRng, StopReason, SystemClock, Trust,
};
use ouro_hands::VisionTools;
use ouro_providers::{BuildContext, TransportConfig, UreqTransport, build_executor};
use serde_json::json;
use std::sync::Arc;

struct OpenPictures {
    damaged: bool,
    reader: Option<Box<dyn ModelExecutor>>,
}

impl ModelExecutor for OpenPictures {
    fn complete(
        &self,
        req: &ModelRequest,
        cancel: &CancelToken,
    ) -> Result<ModelStream, ModelError> {
        let open = |id: &str, path: &str| {
            let call = ContentBlock::tool_use(id, "view_image", json!({"path": path}));
            let events = [
                ModelEvent::Block(call),
                ModelEvent::Stop(StopReason::ToolUse),
            ];
            Ok(Box::new(events.into_iter().map(Ok)) as ModelStream)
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
        let events = [
            ModelEvent::TextDelta("PNG received".into()),
            ModelEvent::Stop(StopReason::EndTurn),
        ];
        Ok(Box::new(events.into_iter().map(Ok)))
    }
}

fn play(target: Option<&live::Target>, damaged: bool) -> Result<(), Box<dyn std::error::Error>> {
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
    let reader = if let Some(target) = target {
        let ctx = BuildContext {
            transport: Arc::new(UreqTransport::new(&TransportConfig::default())),
            clock: Arc::new(SystemClock),
            sink: Arc::new(NullSink),
        };
        Some(build_executor(live::settings(target)?, &ctx))
    } else {
        None
    };
    let model = target.map_or("stand-in", |t| t.model.as_str());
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
    let TurnOutcome::Completed { text, .. } =
        run_turn(&deps, &config, &mut history, Message::user_text(ask))?
    else {
        return Err("The turn did not finish".into());
    };
    let replies: Vec<_> = history
        .iter()
        .flat_map(|m| &m.content)
        .filter_map(|block| match block {
            ContentBlock::ToolResult { content, .. } => Some(content.as_str()),
            _ => None,
        })
        .collect();
    let cell = |s: &str| s.replace('|', "/").replace(['\r', '\n'], " ");
    println!(
        "| {model} | {} | {} |",
        cell(&replies.join(" / ")),
        cell(&text)
    );
    Ok(())
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    println!("### Reading the PNG (red on the left, blue on the right)\n");
    println!("| Model | Tool replies in order | Answer |\n|---|---|---|");
    let mut args = std::env::args().skip(1);
    let Some(path) = args.next() else {
        play(None, false)?;
        return play(None, true);
    };
    let raw = std::fs::read(&path)?;
    std::fs::remove_file(path)?;
    let (targets, _) = live::targets(&serde_json::from_slice(&raw)?);
    let rounds: usize = args.next().ok_or("Missing rounds")?.parse()?;
    if targets.is_empty() || rounds == 0 {
        return Err("Need a configured provider and at least one round".into());
    }
    for target in &targets {
        for _ in 0..rounds {
            play(Some(target), false)?;
            play(Some(target), true)?;
        }
    }
    Ok(())
}

#[test]
fn view_image_in_one_turn() -> Result<(), Box<dyn std::error::Error>> {
    play(None, false)?;
    play(None, true)
}
