//! What an iPhone really sends reaches the model. `tests/fixtures/phone.json` names each file as
//! the phone names it and says how the model must get it: `picture` (shown as an image or a
//! preview of one), `heard` (its sound transcribed) or `told` (named as an attachment it can
//! open). A file a person met in the wild is one file and one line there, never new test code.

use crate::common::*;
use ouro_sense_host::runner::TurnReply;
use ouro_sense_sdk::*;
use serde_json::Value;
use std::path::Path;
use std::sync::{Arc, Mutex};

/// Hears every file as the same words, and remembers which files it heard.
#[derive(Debug, Default)]
struct Ears(Mutex<Vec<String>>);

impl ouro_sense_host::transcribe::Transcriber for Ears {
    fn transcribe(&self, audio: &Path) -> Result<String, String> {
        let name = audio.file_name().unwrap().to_string_lossy().into_owned();
        self.0.lock().unwrap().push(name);
        Ok("see you at six".into())
    }
}

#[test]
fn every_file_a_phone_sends_reaches_the_model() {
    use ouro_sense_host::preview::Ffmpeg;
    let photos = Ffmpeg::discover().is_ok();
    let videos = photos || Ffmpeg::installed().is_ok();
    let seen = Arc::new(Mutex::new((String::new(), 0usize)));
    let s = seen.clone();
    let ears = Arc::new(Ears::default());
    let e = ears.clone();
    let rig = rig_with(
        FnRunner::new(move |req, _| {
            *s.lock().unwrap() = (req.text.clone(), req.media.len());
            TurnReply::Text("ok".into())
        }),
        |cfg| {
            cfg.media.transcriber = Some(e);
            cfg.media.ffmpeg = Ffmpeg::discover;
            cfg.media.basic_ffmpeg = Some(Ffmpeg::installed);
        },
    );
    let (client, _rec) = connect(&rig.host, "chat", "tok-chat", text_caps());
    assert!(client.wait_connected(T));

    let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
    let manifest: Value =
        serde_json::from_str(&std::fs::read_to_string(fixtures.join("phone.json")).unwrap())
            .unwrap();
    let mut failures = Vec::new();
    let files = manifest["files"].as_array().unwrap();
    for (i, row) in files.iter().enumerate() {
        let (name, mime) = (row["file"].as_str().unwrap(), row["mime"].as_str().unwrap());
        let staged = rig.dir.path().join("staging").join(name);
        let bytes = std::fs::copy(fixtures.join(name), &staged).unwrap();
        let mut p = inbound("chat-dm", "c1", "alice-ext", &format!("phone-{i}"), "");
        p.content_blocks.clear();
        p.attachments = vec![AttachmentRef {
            handle: format!("attachment:chat-dm:f{i}"),
            mime: mime.into(),
            bytes,
            name: Some(name.into()),
            path: Some(staged.to_string_lossy().into()),
        }];
        ears.0.lock().unwrap().clear();
        client.send_inbound(&p).unwrap();
        assert!(rig.host.wait_idle(T));
        let (text, pictures) = seen.lock().unwrap().clone();
        let mut whys = Vec::new();
        let mut fail = |why: String| whys.push(why);
        if !text.contains(&format!("attachment:chat-dm:f{i} \"{name}\"")) {
            fail("not named to the model".into());
        }
        if text.contains("could not be received") || text.contains("not allowed") {
            fail("refused".into());
        }
        let can_show = match mime {
            "image/heic" => photos || cfg!(target_os = "macos"),
            _ if mime.starts_with("video/") => videos,
            _ => true,
        };
        for want in row["expect"].as_array().unwrap() {
            match want.as_str().unwrap() {
                "picture" if can_show && pictures == 0 => fail("no picture of it".into()),
                "heard" if ears.0.lock().unwrap().is_empty() => fail("never heard".into()),
                "heard" if !text.contains("see you at six") => fail("transcript missing".into()),
                _ => {}
            }
        }
        if !whys.is_empty() {
            failures.push(format!(
                "{name} ({mime}): {}\n    model read: {text}",
                whys.join(", ")
            ));
        }
    }
    client.shutdown();
    assert!(
        failures.is_empty(),
        "{} of {} phone files did not reach the model as they should:\n{}",
        failures.len(),
        files.len(),
        failures.join("\n")
    );
}
