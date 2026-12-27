//! Voice-note transcription with stand-in `ffmpeg`, `afconvert` and `whisper-cli` scripts: the
//! real tools' arguments go in, and every way they fail comes back as a reason, never a panic.
#![cfg(unix)]
use ouro_core::tools::{Download, Waiting};
use ouro_sense_host::transcribe::{
    Missing, Transcriber, VOICE_NOTE_PREFIX, Whisper, WhisperCpp, voice_note_line,
};
use sha2::{Digest, Sha256};
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

/// Writes an executable shell script.
///
/// The bytes are written by a short-lived `sh`, not by this process: the tests run in parallel
/// threads, and a thread that forks while this process holds the script open for writing hands
/// that descriptor to its child until the child execs, so running the script then fails on Linux
/// with "Text file busy" (ETXTBSY).
fn script(dir: &Path, name: &str, body: &str) -> PathBuf {
    let path = dir.join(name);
    let mut writer = Command::new("/bin/sh")
        .arg("-c")
        .arg(r#"cat > "$1""#)
        .arg("sh")
        .arg(&path)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let wrote = {
        let mut stdin = writer.stdin.take().unwrap();
        stdin.write_all(format!("#!/bin/sh\n{body}\n").as_bytes())
    };
    let out = writer.wait_with_output().unwrap();
    wrote.unwrap();
    assert!(
        out.status.success(),
        "writing {} failed ({}): {}",
        path.display(),
        out.status,
        String::from_utf8_lossy(&out.stderr)
    );
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    path
}

/// A converter that writes a WAV to its last argument and records how it was called.
const CONVERT: &str = r#"echo "$@" > "$(dirname "$0")/convert.args"
for a; do last=$a; done
printf 'RIFF' > "$last""#;

/// whisper-cli that crashes on the GPU and hears words on the CPU (`-ng`).
const GPU_CRASHES: &str = r#"echo "$@" >> "$(dirname "$0")/whisper.args"
case " $* " in
  *" -ng "*) printf '\n  First of all,\n just confirm this works. \n' ;;
  *) echo "ggml_metal_init: error: failed to create command queue" >&2; kill -SEGV $$ ;;
esac"#;

struct Rig {
    dir: tempfile::TempDir,
    audio: PathBuf,
}

impl Rig {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let audio = dir.path().join("Audio Message.m4a");
        std::fs::write(&audio, b"\x00\x00\x00\x1cftypM4A ").unwrap();
        Self { dir, audio }
    }

    fn whisper(&self, converter: &str, whisper: &str, model: &str) -> WhisperCpp {
        let d = self.dir.path();
        WhisperCpp {
            converter: script(d, converter, CONVERT),
            whisper_cli: script(d, "whisper-cli", whisper),
            model: d.join(model),
            timeout: Duration::from_secs(20),
        }
    }

    fn read(&self, name: &str) -> String {
        std::fs::read_to_string(self.dir.path().join(name)).unwrap_or_default()
    }
}

/// Compares whole arguments: the audio's folder is `ouro-voice-` and random letters, so its path
/// can hold `-ng` too.
fn has_flag(args: &str, flag: &str) -> bool {
    args.split_whitespace().any(|arg| arg == flag)
}

#[test]
fn a_voice_note_is_heard_on_the_gpu_with_beam_search() {
    let rig = Rig::new();
    let w = rig.whisper(
        "ffmpeg",
        r#"echo "$@" >> "$(dirname "$0")/whisper.args"; echo ' hello  there '"#,
        "ggml-large-v3-turbo-q5_0.bin",
    );
    assert_eq!(w.transcribe(&rig.audio).unwrap(), "hello there");
    let convert = rig.read("convert.args");
    assert!(
        convert.contains("-ar 16000 -ac 1 -c:a pcm_s16le"),
        "{convert}"
    );
    assert!(convert.contains("Audio Message.m4a"), "{convert}");
    let args = rig.read("whisper.args");
    assert!(
        args.contains("-l auto") && args.contains("-bs 5 -bo 5"),
        "{args}"
    );
    assert!(!has_flag(&args, "-ng"), "{args}");
}

#[test]
fn a_gpu_crash_falls_back_to_the_cpu() {
    let rig = Rig::new();
    let w = rig.whisper("ffmpeg", GPU_CRASHES, "ggml-base.en.bin");
    assert_eq!(
        w.transcribe(&rig.audio).unwrap(),
        "First of all, just confirm this works."
    );
    let args = rig.read("whisper.args");
    let runs: Vec<&str> = args.lines().collect();
    assert_eq!(runs.len(), 2, "{args}");
    assert!(
        has_flag(runs[1], "-ng") && runs[1].contains("-l en"),
        "{args}"
    );
    assert!(!has_flag(runs[1], "-bs"), "{args}");
}

#[test]
fn afconvert_prepares_the_audio_when_ffmpeg_is_absent() {
    let rig = Rig::new();
    let w = rig.whisper("afconvert", "echo words", "ggml-base.en.bin");
    assert_eq!(w.transcribe(&rig.audio).unwrap(), "words");
    assert!(
        rig.read("convert.args")
            .starts_with("-f WAVE -d LEI16@16000 -c 1")
    );
}

#[test]
fn failures_come_back_as_reasons() {
    let rig = Rig::new();
    let both_fail = rig.whisper(
        "ffmpeg",
        "echo 'loading model' >&2; echo 'failed to load model' >&2; exit 3",
        "ggml-base.en.bin",
    );
    let err = both_fail.transcribe(&rig.audio).unwrap_err();
    assert!(err.contains("whisper-cli failed"), "{err}");
    assert!(err.contains("failed to load model"), "{err}");
    assert!(err.contains("on the CPU:"), "{err}");

    let silent_fail = rig.whisper("ffmpeg", "exit 4", "ggml-base.en.bin");
    let err = silent_fail.transcribe(&rig.audio).unwrap_err();
    assert!(
        err.starts_with("whisper-cli failed (exit status: 4)"),
        "{err}"
    );

    let mut bad_audio = rig.whisper("ffmpeg", "echo never", "ggml-base.en.bin");
    bad_audio.converter = script(
        rig.dir.path(),
        "ffmpeg",
        "echo 'Invalid data found' >&2; exit 1",
    );
    let err = bad_audio.transcribe(&rig.audio).unwrap_err();
    assert_eq!(err, "ffmpeg failed (exit status: 1): Invalid data found");

    let mut gone = rig.whisper("ffmpeg", "echo never", "ggml-base.en.bin");
    gone.whisper_cli = rig.dir.path().join("nowhere");
    let err = gone.transcribe(&rig.audio).unwrap_err();
    assert!(err.contains("nowhere could not start"), "{err}");
}

#[test]
fn a_stuck_tool_is_stopped_at_the_timeout() {
    let rig = Rig::new();
    let mut w = rig.whisper(
        "ffmpeg",
        r#"echo "$@" >> "$(dirname "$0")/whisper.args"; exec sleep 600"#,
        "ggml-base.en.bin",
    );
    // The converter runs first, under the same limit, and has to finish: on a busy machine it
    // took over 200 ms only to start.
    w.timeout = Duration::from_secs(5);
    let started = std::time::Instant::now();
    let err = w.transcribe(&rig.audio).unwrap_err();
    assert!(started.elapsed() < Duration::from_secs(300), "{err}");
    assert_eq!(
        err, "whisper-cli took over 5s",
        "a hung GPU run is not retried"
    );
    assert_eq!(
        rig.read("whisper.args").lines().count(),
        1,
        "one run, on the GPU"
    );

    let mut stuck_convert = rig.whisper("ffmpeg", "echo never", "ggml-base.en.bin");
    stuck_convert.converter = script(rig.dir.path(), "ffmpeg", "exec sleep 600");
    stuck_convert.timeout = Duration::from_millis(200);
    let err = stuck_convert.transcribe(&rig.audio).unwrap_err();
    assert_eq!(err, "ffmpeg took over 200ms");
}

#[test]
fn silence_is_no_speech() {
    let rig = Rig::new();
    let w = rig.whisper("ffmpeg", "echo ' [BLANK_AUDIO]'", "ggml-base.en.bin");
    let heard = w.transcribe(&rig.audio);
    assert_eq!(heard, Ok(String::new()));
    assert_eq!(voice_note_line(&heard), "[voice note: no speech heard]");
}

#[test]
fn discovery_finds_tools_and_the_best_model_or_says_what_is_missing() {
    let root = tempfile::tempdir().unwrap();
    let (bin, models, empty) = (
        root.path().join("bin"),
        root.path().join("models"),
        root.path().join("empty"),
    );
    for d in [&bin, &models, &empty] {
        std::fs::create_dir_all(d).unwrap();
    }
    let tools = std::slice::from_ref(&bin);
    let both = [empty.clone(), models.clone()];

    let err = WhisperCpp::discover_in(&both, tools).unwrap_err();
    assert_eq!(err, Missing::WhisperCli);
    script(&bin, "whisper-cli", "true");
    let err = WhisperCpp::discover_in(&both, tools).unwrap_err();
    assert_eq!(err, Missing::Converter);
    script(&bin, "afconvert", "true");
    let err = WhisperCpp::discover_in(&both, tools).unwrap_err();
    assert_eq!(
        err.to_string(),
        format!(
            "no whisper model in {} or {}",
            empty.display(),
            models.display()
        )
    );

    std::fs::write(models.join("ggml-base.en.bin"), b"").unwrap();
    let w = WhisperCpp::discover_in(&both, tools).unwrap();
    assert_eq!(w.model, models.join("ggml-base.en.bin"));
    assert!(w.converter.ends_with("afconvert"));

    std::fs::write(models.join("ggml-large-v3-turbo-q5_0.bin"), b"").unwrap();
    script(&bin, "ffmpeg", "true");
    let w = WhisperCpp::discover_in(&both, tools).unwrap();
    assert_eq!(w.model, models.join("ggml-large-v3-turbo-q5_0.bin"));
    assert!(w.converter.ends_with("ffmpeg"));
    assert_eq!(w.whisper_cli, bin.join("whisper-cli"));
    assert_eq!(w.timeout, Duration::from_secs(180));
}

/// `file` as a download: its address and its content's hash.
fn download(file: &Path) -> Download {
    Download {
        url: format!("file://{}", file.display()),
        sha256: format!("{:x}", Sha256::digest(std::fs::read(file).unwrap())),
    }
}

#[test]
fn reading_a_saved_voice_note_can_be_the_first_use_of_the_model() {
    let rig = Rig::new();
    let d = rig.dir.path();
    script(d, "ffmpeg", CONVERT);
    script(d, "whisper-cli", r#"cat "$2""#);
    std::fs::write(d.join("source"), "first note").unwrap();
    let mut ear = Whisper::new(vec![d.join("models")]);
    ear.tools.dirs = vec![d.into()];
    ear.model = download(&d.join("source"));
    assert!(!ear.ready());
    assert!(!d.join("models").exists());
    assert_eq!(ear.transcribe(&rig.audio).unwrap(), "first note");
}

#[test]
fn a_changed_managed_model_is_not_used_or_overwritten() {
    let rig = Rig::new();
    let d = rig.dir.path();
    script(d, "ffmpeg", CONVERT);
    script(d, "whisper-cli", r#"cat "$2""#);
    std::fs::write(d.join("source"), "checked").unwrap();
    let mut ear = Whisper::new(vec![d.join("models")]);
    ear.tools.dirs = vec![d.into()];
    ear.model = download(&d.join("source"));
    ear.set_up().unwrap();
    assert!(ear.ready());
    let model = d.join("models/ggml-large-v3-turbo-q5_0.bin");
    for bad in ["damaged", "", "short"] {
        std::fs::write(&model, bad).unwrap();
        assert!(!ear.ready(), "accepted {bad:?}");
        assert!(
            !ear.needs_setup(),
            "manual repair cannot wait on a download"
        );
        let why = ear.transcribe(&rig.audio).unwrap_err();
        assert!(why.contains("checksum"), "{why}");
        assert_eq!(ear.waiting_for_model(), Some(Waiting::Failed(why)));
        assert_eq!(std::fs::read_to_string(&model).unwrap(), bad);
    }
}

#[test]
fn an_occupied_download_path_requires_repair_not_more_downloads() {
    let rig = Rig::new();
    for kind in ["directory", "dangling"] {
        let dir = rig.dir.path().join(kind);
        std::fs::create_dir(&dir).unwrap();
        let model = dir.join("ggml-large-v3-turbo-q5_0.bin");
        if kind == "directory" {
            std::fs::create_dir(&model).unwrap();
        } else {
            std::os::unix::fs::symlink(dir.join("missing"), &model).unwrap();
        }
        let mut ear = Whisper::new(vec![dir.clone()]);
        ear.tools.dirs = vec![dir];
        ear.tools.builds.clear();
        assert!(!ear.needs_setup());
        let why = ear.transcribe(&rig.audio).unwrap_err();
        assert!(why.contains("move it aside"), "{why}");
        assert_eq!(ear.waiting_for_model(), Some(Waiting::Failed(why)));
        assert!(model.is_dir() || model.is_symlink());
    }
}

#[test]
fn an_occupied_cli_destination_is_not_a_download_to_wait_for() {
    let rig = Rig::new();
    for kind in ["directory", "dangling"] {
        let dir = rig.dir.path().join(kind);
        std::fs::create_dir(&dir).unwrap();
        let cli = dir.join("whisper-cli");
        if kind == "directory" {
            std::fs::create_dir(&cli).unwrap();
        } else {
            std::os::unix::fs::symlink(dir.join("absent"), &cli).unwrap();
        }
        let mut ear = Whisper::new(vec![dir.join("models")]);
        ear.tools.dirs = vec![dir];
        ear.tools.builds = vec![("whisper-cli", download(&rig.audio))];
        assert!(!ear.needs_setup());
        let why = ear.transcribe(&rig.audio).unwrap_err();
        assert!(why.contains("move it aside"), "{why}");
        assert_eq!(ear.tools.waiting("whisper-cli"), Some(Waiting::Failed(why)));
        assert!(cli.is_dir() || cli.is_symlink());
    }
}

#[test]
fn a_computer_with_none_of_the_pieces_gets_them_and_hears() {
    let (rig, server) = (Rig::new(), tempfile::tempdir().unwrap());
    let bin = rig.dir.path().join("bin");
    std::fs::create_dir(&bin).unwrap();
    script(&bin, "afconvert", CONVERT);
    let model = server.path().join("model");
    std::fs::write(&model, "a model").unwrap();
    let (models, ours) = (rig.dir.path().join("models"), rig.dir.path().join("tools"));
    let mut w = Whisper::new(vec![models.clone()]);
    let cli = download(&script(server.path(), "cli", "echo hello"));
    w.tools.dirs = vec![bin.clone(), ours.clone()];
    w.tools.builds = vec![("whisper-cli", cli)];
    w.model = download(&model);

    // Offline, it says what it could not get.
    let online = std::mem::replace(&mut w.model.url, "file:///nowhere/model".into());
    assert!(!w.ready());
    let err = w.set_up().unwrap_err();
    assert!(
        err.starts_with("could not download ggml-large-v3-turbo-q5_0.bin: curl: "),
        "{err}"
    );
    w.model.url = online;

    // An unowned partial might still have a writer. It is neither resumed nor retired.
    let other = models.join(format!("{}.part", w.model.sha256));
    std::fs::write(&other, "other writer").unwrap();
    w.set_up().unwrap();
    assert!(w.ready());
    assert_eq!(w.transcribe(&rig.audio).unwrap(), "hello");
    let kept = models.join("ggml-large-v3-turbo-q5_0.bin");
    assert_eq!(std::fs::read_to_string(&kept).unwrap(), "a model");
    assert_eq!(std::fs::read_to_string(&other).unwrap(), "other writer");
    assert_eq!(std::fs::read_dir(&models).unwrap().count(), 2);

    // A file isn't kept that isn't the one asked for.
    std::fs::remove_file(&kept).unwrap();
    std::fs::write(&model, "another").unwrap();
    let err = w.set_up().unwrap_err();
    assert!(
        err.ends_with("what came is not the file it should be"),
        "{err}"
    );
    // Only why it failed is left by us, for doctor.
    let why = models.join("ggml-large-v3-turbo-q5_0.why");
    assert_eq!(std::fs::read_to_string(why).unwrap(), err);
    assert_eq!(std::fs::read_to_string(&other).unwrap(), "other writer");
    assert_eq!(std::fs::read_dir(&models).unwrap().count(), 2);
    assert_eq!(w.waiting_for_model(), Some(Waiting::Failed(err)));

    // Tools someone installs by hand while the daemon runs are found by the next voice note.
    std::fs::write(&kept, "a model").unwrap();
    script(&bin, "whisper-cli", "echo by hand");
    assert!(w.ready());
    assert_eq!(w.transcribe(&rig.audio).unwrap(), "by hand");
    std::fs::remove_file(bin.join("whisper-cli")).unwrap();

    // Where there is no build to get, there is nothing to wait for: the reason comes at once.
    std::fs::remove_file(ours.join("whisper-cli")).unwrap();
    w.tools.builds.clear();
    assert!(w.ready());
    assert_eq!(
        w.transcribe(&rig.audio).unwrap_err(),
        "whisper-cli is not installed"
    );
}

#[test]
fn the_turn_line_says_what_was_heard_or_why_not() {
    assert_eq!(
        voice_note_line(&Ok(" hi there ".into())),
        format!("{VOICE_NOTE_PREFIX}hi there")
    );
    assert_eq!(
        voice_note_line(&Ok("  ".into())),
        "[voice note: no speech heard]"
    );
    assert_eq!(
        voice_note_line(&Err("whisper-cli is not installed".into())),
        "[voice note: no transcript, whisper-cli is not installed]"
    );
}
