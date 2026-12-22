//! Voice-note transcription with stand-in `ffmpeg`, `afconvert` and `whisper-cli` scripts: the
//! real tools' arguments go in, and every way they fail comes back as a reason, never a panic.
#![cfg(unix)]
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use ouro_sense_host::transcribe::{
    Transcriber, Unavailable, VOICE_NOTE_PREFIX, WhisperCpp, voice_note_line,
};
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
    assert!(!args.contains("-ng"), "{args}");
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
        runs[1].contains("-ng") && runs[1].contains("-l en"),
        "{args}"
    );
    assert!(!runs[1].contains("-bs"), "{args}");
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
    assert_eq!(err, "whisper-cli is not installed");
    script(&bin, "whisper-cli", "true");
    let err = WhisperCpp::discover_in(&both, tools).unwrap_err();
    assert_eq!(err, "neither ffmpeg nor afconvert is installed");
    script(&bin, "afconvert", "true");
    let err = WhisperCpp::discover_in(&both, tools).unwrap_err();
    assert!(
        err.starts_with("no whisper model in ") && err.contains(" or "),
        "{err}"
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

    // The real lookup also searches PATH and the usual tool folders; with no model it says so.
    let err = WhisperCpp::discover(std::slice::from_ref(&empty)).map(drop);
    assert!(err.is_err());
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
    let missing = Unavailable("whisper-cli is not installed".into());
    assert_eq!(
        voice_note_line(&missing.transcribe(Path::new("/x.m4a"))),
        "[voice note: no transcript, whisper-cli is not installed]"
    );
}
