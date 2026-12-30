//! A proactive send can carry files: the host checks each one (where it is, what it is, how big
//! it is), stages a copy named by its content, and hands the sense that copy, before the text or
//! with none. The journal keeps paths, never bytes.

use crate::common::*;
use ouro_sense_host::media::{
    MediaError, OutboundFile, OutboundMedia, check_staged, outbound_dir, prepare_outbound,
    sniff_mime,
};
use ouro_sense_sdk::{Capabilities, SenseClient};
use std::path::{Path, PathBuf};
use std::sync::Arc;

const PNG: &[u8] = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR-pixels";
const JPEG: &[u8] = b"\xFF\xD8\xFF\xE0\0\x10JFIF\0-pixels";

fn uploads() -> Capabilities {
    Capabilities {
        media_upload: true,
        ..Capabilities::default()
    }
}

/// A host with a `chat` sense connected (able to upload files or not) and a workspace folder.
struct World {
    rig: Rig,
    client: Option<SenseClient>,
    sense: Arc<Recorder>,
    workspace: PathBuf,
}

impl World {
    fn new(caps: Capabilities) -> World {
        Self::with(caps, |_| {})
    }

    fn with(
        caps: Capabilities,
        tweak: impl FnOnce(&mut ouro_sense_host::config::HostConfig),
    ) -> World {
        let rig = rig_with(echo_runner(), tweak);
        let (client, sense) = connect(&rig.host, "chat", "tok-chat", caps);
        assert!(client.wait_connected(T));
        let workspace = rig.dir.path().join("workspace");
        std::fs::create_dir_all(&workspace).unwrap();
        World {
            rig,
            client: Some(client),
            sense,
            workspace,
        }
    }

    fn file(&self, name: &str, bytes: &[u8]) -> String {
        let path = self.workspace.join(name);
        std::fs::write(&path, bytes).unwrap();
        path.to_string_lossy().into_owned()
    }

    fn prepare(&self, files: &[OutboundFile]) -> Vec<OutboundMedia> {
        self.rig.host.prepare_attachments(files).unwrap()
    }

    fn refusal(&self, file: OutboundFile) -> MediaError {
        let err = self
            .rig
            .host
            .prepare_attachments(std::slice::from_ref(&file))
            .unwrap_err();
        assert_eq!(err.path, file.path);
        assert!(
            err.to_string()
                .starts_with(&format!("can't attach `{}`: ", file.path))
        );
        err.error
    }

    fn staged_files(&self) -> Vec<PathBuf> {
        let dir = outbound_dir(&ouro_sense_host::media::MediaPolicy::new(
            &self.rig.dir.path().join("staging"),
        ));
        match std::fs::read_dir(dir) {
            Ok(entries) => entries.flatten().map(|e| e.path()).collect(),
            Err(_) => Vec::new(),
        }
    }
}

impl Drop for World {
    fn drop(&mut self) {
        if let Some(client) = self.client.take() {
            client.shutdown();
        }
    }
}

fn file(path: &str) -> OutboundFile {
    OutboundFile {
        path: path.into(),
        ..OutboundFile::default()
    }
}

#[test]
fn a_photo_goes_out_alone_as_its_staged_copy() {
    let w = World::new(uploads());
    let original = w.file("delivery.png", PNG);
    let media = w.prepare(&[file(&original)]);
    assert_eq!(media.len(), 1);
    let m = &media[0];
    assert_eq!(
        (m.name.as_str(), m.mime.as_str(), m.bytes),
        ("delivery.png", "image/png", PNG.len() as u64)
    );
    assert_eq!(m.sha256.len(), 64);
    assert!(
        m.staged
            .starts_with(w.rig.dir.path().join("staging").join("outbound"))
    );
    assert_eq!(std::fs::read(&m.staged).unwrap(), PNG);

    let id = w
        .rig
        .host
        .send_proactive_with_attachments("chat", "dm-owner", None, "", &media, "k-photo")
        .unwrap();
    assert_eq!(id, "ext-1");
    let sent = w.sense.outbound.lock().unwrap().clone();
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].text, "");
    let att = &sent[0].attachments[0];
    assert_eq!(
        att.handle,
        format!("attachment:outbound:{}", &m.sha256[..16])
    );
    assert_eq!(att.name.as_deref(), Some("delivery.png"));
    assert_eq!(att.mime, "image/png");
    // The sense reads the copy the host vetted, never the agent's original path.
    assert_eq!(att.path.as_deref(), Some(m.staged.to_str().unwrap()));
    assert_ne!(att.path.as_deref(), Some(original.as_str()));
}

#[test]
fn a_caption_goes_with_its_photo() {
    let w = World::new(uploads());
    let media = w.prepare(&[file(&w.file("box.jpg", JPEG))]);
    w.rig
        .host
        .send_proactive_with_attachments(
            "chat",
            "dm-owner",
            None,
            "Your package came",
            &media,
            "k-cap",
        )
        .unwrap();
    let sent = w.sense.outbound.lock().unwrap().clone();
    assert_eq!(sent[0].text, "Your package came");
    assert_eq!(sent[0].attachments.len(), 1);
    assert_eq!(sent[0].attachments[0].mime, "image/jpeg");
    let events = w.rig.sink.events();
    let attempted = events
        .iter()
        .find(|e| e.name == "outbound_attempted")
        .unwrap();
    assert_eq!(attempted.attrs["attachments"], 1);
}

#[test]
fn the_journal_keeps_the_staged_path_not_the_bytes() {
    let w = World::new(uploads());
    let mut big = PNG.to_vec();
    big.extend(std::iter::repeat_n(b'x', 64 * 1024));
    let media = w.prepare(&[file(&w.file("scan.png", &big))]);
    w.rig
        .host
        .send_proactive_with_attachments("chat", "dm-owner", None, "scan", &media, "k-journal")
        .unwrap();
    let payload = w
        .rig
        .store
        .side_effect_payload("k-journal")
        .unwrap()
        .unwrap();
    let text = payload.to_string();
    assert!(
        text.len() < 2_000,
        "payload holds file bytes: {} chars",
        text.len()
    );
    assert_eq!(
        payload["attachments"][0]["path"],
        media[0].staged.to_string_lossy().as_ref()
    );
    // A retry of the same key answers from the journal and sends nothing again.
    let again = w
        .rig
        .host
        .send_proactive_with_attachments("chat", "dm-owner", None, "scan", &media, "k-journal")
        .unwrap();
    assert_eq!(again, "ext-1");
    assert_eq!(w.sense.outbound.lock().unwrap().len(), 1);
}

#[test]
fn text_only_sends_still_work_and_an_empty_send_is_refused() {
    let w = World::new(Capabilities::default());
    assert_eq!(
        w.rig
            .host
            .send_proactive("chat", "dm-owner", "hi", "k-text")
            .unwrap(),
        "ext-1"
    );
    let err = w
        .rig
        .host
        .send_proactive_with_attachments("chat", "dm-owner", None, "  ", &[], "k-empty")
        .unwrap_err();
    assert_eq!(
        err,
        "text must not be empty unless the message has an attachment"
    );
    assert_eq!(w.sense.texts(), vec!["hi"]);
}

#[test]
fn a_sense_that_cannot_upload_refuses_files_before_journaling() {
    let w = World::new(Capabilities::default());
    let media = w.prepare(&[file(&w.file("p.png", PNG))]);
    let err = w
        .rig
        .host
        .send_proactive_with_attachments("chat", "dm-owner", None, "look", &media, "k-noupload")
        .unwrap_err();
    assert_eq!(
        err,
        "sense `chat` can't send attachments; send the text alone or use a sense that can"
    );
    assert!(w.sense.outbound.lock().unwrap().is_empty());
    assert!(w.rig.store.get_side_effect("k-noupload").unwrap().is_none());
    let events = w
        .rig
        .store
        .flight_events(&ouro_arc::day_from_ms(ouro_sense_sdk::now_ms()))
        .unwrap();
    assert!(events.iter().any(|e| e["event"] == "side_effect.failed"
        && e["idempotency_key"] == "k-noupload"
        && e["reason"] == err));
}

#[test]
fn files_are_checked_before_anything_is_staged_or_sent() {
    let w = World::with(uploads(), |cfg| cfg.media.max_bytes = 1_024);
    let dir = w.workspace.join("folder");
    std::fs::create_dir_all(&dir).unwrap();
    let elsewhere = tempfile::tempdir().unwrap();
    let outside = elsewhere.path().join("secret.png");
    std::fs::write(&outside, PNG).unwrap();

    assert_eq!(w.refusal(file("photos/p.png")), MediaError::NotAbsolute);
    assert_eq!(
        w.refusal(file(&w.workspace.join("nope.png").to_string_lossy())),
        MediaError::NotFound
    );
    assert_eq!(
        w.refusal(file(&dir.to_string_lossy())),
        MediaError::NotAFile
    );
    assert_eq!(
        w.refusal(file(&w.file("empty.png", b""))),
        MediaError::EmptyFile
    );
    assert_eq!(
        w.refusal(file(&w.file("huge.png", &[PNG, &[0u8; 2_000]].concat()))),
        MediaError::TooLarge {
            bytes: (PNG.len() + 2_000) as u64,
            max: 1_024
        }
    );
    assert!(w.staged_files().is_empty(), "{:?}", w.staged_files());
    assert!(w.sense.outbound.lock().unwrap().is_empty());
    let refused = w
        .rig
        .sink
        .events()
        .into_iter()
        .filter(|e| e.name == "outbound_attachment_refused")
        .count();
    assert_eq!(refused, 5);
}

#[test]
fn any_kind_of_file_goes_out_under_its_own_name() {
    let w = World::new(uploads());
    let files = [
        file(&w.file("bundle.zip", b"PK\x03\x04zipped")),
        file(&w.file("Makefile", b"all:\n")),
        OutboundFile {
            name: Some("Q3 report".into()),
            ..file(&w.file("expenses.xlsx", b"PK\x03\x04sheet"))
        },
        // Their names say PNG and text; their bytes say otherwise.
        file(&w.file("fake.png", b"hello there")),
        file(&w.file("notes.txt", b"one\0two")),
    ];
    let media = w.prepare(&files);
    let went: Vec<_> = media.iter().map(|m| (&*m.name, &*m.mime)).collect();
    let bytes = "application/octet-stream";
    let names = [
        "bundle.zip",
        "Makefile",
        "Q3 report.xlsx",
        "fake.png",
        "notes.txt",
    ];
    assert_eq!(went, names.map(|name| (name, bytes)));
}

#[test]
fn one_bad_file_refuses_the_whole_list() {
    let w = World::new(uploads());
    let good = w.file("good.png", PNG);
    let err = w
        .rig
        .host
        .prepare_attachments(&[file(&good), file("relative.png")])
        .unwrap_err();
    assert_eq!(err.path, "relative.png");
    assert_eq!(err.error, MediaError::NotAbsolute);
}

#[test]
fn the_bytes_decide_the_type_and_the_name_gets_a_matching_extension() {
    let w = World::new(uploads());
    // No extension, a wrong claim: the bytes win, and the name gets `.jpg`.
    let jpeg = OutboundFile {
        path: w.file("IMG_0001", JPEG),
        name: None,
        mime: Some("image/png".into()),
    };
    // Text with no signature: the claim is used, and checked.
    let text = OutboundFile {
        path: w.file("notes", "plain words\n".as_bytes()),
        name: Some("Packing list".into()),
        mime: Some("text/plain; charset=utf-8".into()),
    };
    let media = w.prepare(&[jpeg, text]);
    assert_eq!(
        (media[0].name.as_str(), media[0].mime.as_str()),
        ("IMG_0001.jpg", "image/jpeg")
    );
    assert_eq!(
        (media[1].name.as_str(), media[1].mime.as_str()),
        ("Packing list.txt", "text/plain")
    );
}

#[test]
fn names_lose_paths_quotes_and_control_characters_and_stay_short() {
    let w = World::new(uploads());
    let path = w.file("p.png", PNG);
    let named = |name: &str| {
        w.prepare(&[OutboundFile {
            path: path.clone(),
            name: Some(name.into()),
            mime: None,
        }])[0]
            .name
            .clone()
    };
    assert_eq!(named("../../etc/\"evil\"\n.png"), "....etcevil.png");
    assert_eq!(named("  "), "p.png");
    assert_eq!(named("\u{7}/"), "attachment.png");
    let long = named(&format!("{}.png", "a".repeat(300)));
    assert_eq!(long.chars().count(), 120);
    assert!(long.ends_with("aaa.png"));
}

#[test]
fn the_same_file_is_staged_once() {
    let w = World::new(uploads());
    let a = w.prepare(&[file(&w.file("a.png", PNG))]);
    let b = w.prepare(&[file(&w.file("b.png", PNG))]);
    assert_eq!(a[0].staged, b[0].staged);
    assert_eq!(a[0].sha256, b[0].sha256);
    assert_ne!(a[0].name, b[0].name);
    assert_eq!(w.staged_files().len(), 1, "{:?}", w.staged_files());
}

#[test]
fn received_media_can_be_forwarded_and_anywhere_reads_anywhere() {
    let w = World::new(uploads());
    // Media a sense staged when it arrived sits under the staging root.
    let received = w
        .rig
        .dir
        .path()
        .join("staging")
        .join("imessage")
        .join("in.jpg");
    std::fs::create_dir_all(received.parent().unwrap()).unwrap();
    std::fs::write(&received, JPEG).unwrap();
    let media = w.prepare(&[file(&received.to_string_lossy())]);
    assert_eq!(media[0].mime, "image/jpeg");

    let elsewhere = tempfile::tempdir().unwrap();
    let outside = elsewhere.path().join("chart.png");
    std::fs::write(&outside, PNG).unwrap();
    let media = w
        .rig
        .host
        .prepare_attachments(&[file(&outside.to_string_lossy())])
        .unwrap();
    assert_eq!(media[0].name, "chart.png");
}

/// Ways the agent's shell, which can write the staging folder, could put a link where a
/// staged copy goes: a symbolic link, and a second name for the same file.
#[cfg(unix)]
const PLANTS: [fn(&Path, &Path) -> std::io::Result<()>; 2] = [
    |target, at| std::os::unix::fs::symlink(target, at),
    |target, at| std::fs::hard_link(target, at),
];

/// A file outside the workspace, the same size as `PNG` but with different bytes.
#[cfg(unix)]
fn a_secret() -> (tempfile::TempDir, PathBuf, Vec<u8>) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("secret.png");
    let mut bytes = PNG.to_vec();
    *bytes.last_mut().unwrap() ^= 0xff;
    std::fs::write(&path, &bytes).unwrap();
    (dir, path, bytes)
}

#[cfg(unix)]
#[test]
fn a_link_planted_where_the_copy_goes_is_replaced_not_followed() {
    let w = World::new(uploads());
    let mine = w.file("p.png", PNG);
    let copy = w.prepare(&[file(&mine)])[0].staged.clone();
    let (_dir, secret, secret_bytes) = a_secret();

    for plant in PLANTS {
        std::fs::remove_file(&copy).unwrap();
        plant(&secret, &copy).unwrap();
        let media = w.prepare(&[file(&mine)]);
        assert_eq!(media[0].staged, copy);
        assert!(std::fs::symlink_metadata(&copy).unwrap().is_file());
        assert_eq!(std::fs::read(&copy).unwrap(), PNG);
        assert_eq!(std::fs::read(&secret).unwrap(), secret_bytes);
        assert!(check_staged(&policy(&w), &media[0]).is_ok());
    }
    assert_eq!(w.staged_files().len(), 1, "{:?}", w.staged_files());
}

#[cfg(unix)]
#[test]
fn a_staging_folder_that_is_a_link_is_refused() {
    let w = World::new(uploads());
    let elsewhere = tempfile::tempdir().unwrap();
    let outbound = outbound_dir(&policy(&w));
    std::fs::create_dir_all(outbound.parent().unwrap()).unwrap();
    std::os::unix::fs::symlink(elsewhere.path(), &outbound).unwrap();
    assert_eq!(
        w.refusal(file(&w.file("p.png", PNG))),
        MediaError::Staging("the staging folder is a link".into())
    );
    assert_eq!(std::fs::read_dir(elsewhere.path()).unwrap().count(), 0);
}

#[cfg(unix)]
#[test]
fn a_link_swapped_in_after_staging_is_refused_at_send() {
    let w = World::new(uploads());
    let media = w.prepare(&[file(&w.file("p.png", PNG))]);
    let copy = media[0].staged.clone();
    let (_dir, secret, _) = a_secret();
    // A file of the same size already inside the staging folder.
    let neighbour = copy.with_file_name("neighbour.png");
    std::fs::write(&neighbour, PNG).unwrap();

    for (i, (plant, target)) in [
        (PLANTS[0], &secret),
        (PLANTS[0], &neighbour),
        (PLANTS[1], &secret),
    ]
    .into_iter()
    .enumerate()
    {
        std::fs::remove_file(&copy).unwrap();
        plant(target, &copy).unwrap();
        assert!(check_staged(&policy(&w), &media[0]).is_err(), "plant {i}");
        let err = w
            .rig
            .host
            .send_proactive_with_attachments(
                "chat",
                "dm-owner",
                None,
                "",
                &media,
                &format!("k-{i}"),
            )
            .unwrap_err();
        assert!(
            err.starts_with("attachment `p.png` is not ready to send: "),
            "{err}"
        );
    }
    assert!(w.sense.outbound.lock().unwrap().is_empty());
}

#[test]
fn a_copy_the_host_did_not_stage_is_refused_at_send() {
    let w = World::new(uploads());
    let media = w.prepare(&[file(&w.file("p.png", PNG))]);
    let staged = media[0].staged.clone();

    // Forged: an outbound media pointing at the agent's own file, not a staged copy.
    let mut forged = media[0].clone();
    forged.staged = PathBuf::from(w.file("q.png", PNG));
    let err = w
        .rig
        .host
        .send_proactive_with_attachments("chat", "dm-owner", None, "", &[forged], "k-forged")
        .unwrap_err();
    assert_eq!(
        err,
        "attachment `p.png` is not ready to send: attachment path is not under the staging root"
    );

    // Changed after staging: the size no longer matches.
    std::fs::write(&staged, [PNG, b"more"].concat()).unwrap();
    assert!(check_staged(&policy(&w), &media[0]).is_err());
    let err = w
        .rig
        .host
        .send_proactive_with_attachments("chat", "dm-owner", None, "", &media, "k-changed")
        .unwrap_err();
    assert!(err.contains("the staged copy changed"), "{err}");

    // Gone.
    std::fs::remove_file(&staged).unwrap();
    assert!(matches!(
        check_staged(&policy(&w), &media[0]),
        Err(MediaError::Unreadable(_))
    ));
    assert!(w.sense.outbound.lock().unwrap().is_empty());
}

fn policy(w: &World) -> ouro_sense_host::media::MediaPolicy {
    ouro_sense_host::media::MediaPolicy::new(&w.rig.dir.path().join("staging"))
}

#[test]
fn prepare_outbound_works_without_a_host() {
    let dir = tempfile::tempdir().unwrap();
    let policy = ouro_sense_host::media::MediaPolicy::new(&dir.path().join("staging"));
    let path = dir.path().join("doc.pdf");
    std::fs::write(&path, b"%PDF-1.7\n...").unwrap();
    let m = prepare_outbound(&policy, &file(&path.to_string_lossy())).unwrap();
    assert_eq!(
        (m.mime.as_str(), m.name.as_str()),
        ("application/pdf", "doc.pdf")
    );
    assert!(check_staged(&policy, &m).is_ok());
    assert_eq!(m.attachment_ref().bytes, m.bytes);
    assert!(Path::new(m.attachment_ref().path.as_deref().unwrap()).is_file());
}

#[cfg(unix)]
#[test]
fn the_running_database_is_never_attached() {
    let dir = tempfile::tempdir().unwrap();
    let _store = ouro_arc::ArcStore::open_bundle(dir.path()).unwrap();
    let link = dir.path().join("notes.txt");
    std::fs::hard_link(dir.path().join("state/ouro.db-shm"), &link).unwrap();
    let policy = ouro_sense_host::media::MediaPolicy::new(&dir.path().join("staging"));
    let refused = prepare_outbound(&policy, &file(&link.to_string_lossy())).unwrap_err();
    assert!(refused.to_string().contains("`arc_query`"), "{refused}");
}

#[test]
fn sniffing_knows_the_formats_senses_send() {
    let ftyp = |brand: &[u8]| [b"\0\0\0\x18ftyp".as_slice(), brand, b"\0\0\0\0"].concat();
    let cases: Vec<(Vec<u8>, Option<&str>)> = vec![
        (PNG.to_vec(), Some("image/png")),
        (JPEG.to_vec(), Some("image/jpeg")),
        (b"GIF89a..".to_vec(), Some("image/gif")),
        (b"GIF87a..".to_vec(), Some("image/gif")),
        (b"%PDF-1.4".to_vec(), Some("application/pdf")),
        (b"RIFF\0\0\0\0WEBPVP8 ".to_vec(), Some("image/webp")),
        (b"RIFF\0\0\0\0WAVEfmt ".to_vec(), Some("audio/wav")),
        (b"RIFF\0\0\0\0AVI LIST".to_vec(), None),
        (ftyp(b"heic"), Some("image/heic")),
        (ftyp(b"hevc"), Some("image/heic")),
        (ftyp(b"M4A "), Some("audio/mp4")),
        (ftyp(b"isom"), Some("video/mp4")),
        (ftyp(b"qt  "), Some("video/quicktime")),
        (ftyp(b"3gp4"), Some("video/3gpp")),
        (ftyp(b"avif"), None),
        (b"\x1a\x45\xdf\xa3\x01\0\0\0".to_vec(), Some("video/webm")),
        (b"ID3\x04\0\0".to_vec(), Some("audio/mpeg")),
        (b"plain".to_vec(), None),
    ];
    for (bytes, want) in cases {
        assert_eq!(sniff_mime(&bytes), want, "{bytes:?}");
    }
}

#[test]
fn a_long_name_comes_out_the_same_when_it_is_prepared_again() {
    let dir = tempfile::tempdir().unwrap();
    let policy = ouro_sense_host::media::MediaPolicy::new(&dir.path().join("media"));
    let path = dir.path().join("notes");
    std::fs::write(&path, "hello").unwrap();
    let named = |name: &str| {
        let mut f = file(&path.to_string_lossy());
        (f.name, f.mime) = (Some(name.into()), Some("text/plain".into()));
        prepare_outbound(&policy, &f).unwrap().name
    };
    for name in [
        "n".repeat(118),
        format!("{}.abcdefghijklmnop", "n".repeat(118)),
    ] {
        let once = named(&name);
        assert!(once.ends_with(".txt") && once.len() <= 120, "{once}");
        assert_eq!(named(&once), once);
    }
}
