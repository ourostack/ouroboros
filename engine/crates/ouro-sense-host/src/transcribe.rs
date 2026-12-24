//! Speech to text for voice notes, one path for every sense: the host hears an audio attachment
//! before the turn starts, so the agent reads what was said next to the attachment itself.
//!
//! [`WhisperCpp`] runs on this machine: ffmpeg (or macOS `afconvert`) turns the file into
//! 16 kHz mono WAV and `whisper-cli` transcribes it on the GPU, then on the CPU (`-ng`) when the
//! GPU run fails, as Metal can where a process has no GPU access. [`Whisper`] finds those pieces
//! each time it is asked, and downloads what a Mac lacks. Nothing here may lose the message: every
//! failure is a reason the host shows beside the attachment.

use sha2::{Digest, Sha256};
use std::ffi::OsString;
use std::fmt;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Stdio};
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

/// How the agent reads a voice note's text: a machine transcript, which can mishear.
pub const VOICE_NOTE_PREFIX: &str = "voice note (machine transcript; may mishear words): ";

/// Turns an audio file into the words spoken in it ("" when it holds no speech).
pub trait Transcriber: Send + Sync + fmt::Debug {
    fn transcribe(&self, audio: &Path) -> Result<String, String>;

    /// Whether [`Self::transcribe`] can start now, rather than wait on [`Self::set_up`].
    fn ready(&self) -> bool {
        true
    }

    /// Gets what is missing, or says why it can't.
    fn set_up(&self) -> Result<(), String> {
        Ok(())
    }
}

/// The line the turn carries for one voice note, whatever happened to its transcript.
pub fn voice_note_line(result: &Result<String, String>) -> String {
    transcript_line("voice note", result)
}

/// The line the turn carries for the speech in `what` (a voice note, a video's sound).
pub fn transcript_line(what: &str, result: &Result<String, String>) -> String {
    match result {
        Ok(text) if !text.trim().is_empty() => {
            format!(
                "{what} (machine transcript; may mishear words): {}",
                text.trim()
            )
        }
        Ok(_) => format!("[{what}: no speech heard]"),
        Err(why) => format!("[{what}: no transcript, {why}]"),
    }
}

const BEST_MODEL: &str = "ggml-large-v3-turbo-q5_0.bin";
/// Model files, best first: large-v3-turbo hears far better and knows many languages.
const MODELS: [&str; 2] = [BEST_MODEL, "ggml-base.en.bin"];

/// A file to download, known by its content.
#[derive(Debug, Clone)]
pub struct Download {
    pub url: String,
    pub sha256: String,
}

impl Download {
    /// Puts the file at `to`. Its bytes collect in a `.part` file beside it, so a download that was
    /// cut off goes on from where it stopped. They come through this process, so `curl` ends when it does.
    fn fetch(&self, to: &Path) -> Result<(), String> {
        let name = to.file_name().unwrap_or_default().to_string_lossy();
        let fail = |why: String| format!("could not download {name}: {why}");
        let part = to.with_file_name(format!("{}.part", self.sha256));
        if !self.is(&part) {
            let io = |e: std::io::Error| fail(e.to_string());
            std::fs::create_dir_all(to.parent().unwrap_or(to)).map_err(io)?;
            let mut file = std::fs::File::options()
                .create(true)
                .append(true)
                .open(&part)
                .map_err(io)?;
            let have = file.metadata().map_err(io)?.len().to_string();
            // A connection that brings nothing for a minute is dead: without this, curl waits on.
            let mut curl = Command::new("curl")
                .args(["-fsSL", "--speed-limit", "1", "--speed-time", "60", "-C"])
                .args([&have, &self.url])
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .map_err(|e| fail(format!("curl could not start: {e}")))?;
            let copied = match curl.stdout.take() {
                Some(mut bytes) => std::io::copy(&mut bytes, &mut file),
                None => Ok(0),
            };
            let out = curl.wait_with_output().map_err(io)?;
            copied.map_err(io)?;
            if !out.status.success() {
                return Err(fail(String::from_utf8_lossy(&out.stderr).trim().into()));
            }
            if !self.is(&part) {
                let _ = std::fs::remove_file(&part);
                return Err(fail("what came is not the file it should be".into()));
            }
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&part, std::fs::Permissions::from_mode(0o755));
        }
        std::fs::rename(&part, to).map_err(|e| fail(e.to_string()))
    }

    fn is(&self, file: &Path) -> bool {
        let mut hash = Sha256::new();
        std::fs::File::open(file)
            .and_then(|mut f| std::io::copy(&mut f, &mut hash))
            .is_ok_and(|_| format!("{:x}", hash.finalize()) == self.sha256)
    }
}

/// Hears with whisper.cpp from wherever its pieces are; [`Transcriber::set_up`] gets missing ones.
#[derive(Debug)]
pub struct Whisper {
    /// Where downloads go: `whisper-cli` here, the model in the first of `model_dirs`.
    pub home: PathBuf,
    pub model_dirs: Vec<PathBuf>,
    pub tool_dirs: Vec<PathBuf>,
    /// None where there is no build to download.
    pub whisper_cli: Option<Download>,
    pub model: Download,
    /// Held while downloading, so whoever comes next finds the files there.
    setting_up: Mutex<()>,
}

impl Whisper {
    /// Keeps what it downloads in `home`, and also takes a model from `more_models`.
    pub fn new(home: PathBuf, more_models: Vec<PathBuf>) -> Self {
        let mut model_dirs = vec![home.join("models")];
        model_dirs.extend(more_models);
        Self {
            home,
            model_dirs,
            tool_dirs: tool_dirs(),
            // Built and published by .github/workflows/whisper-cli.yml.
            whisper_cli: cfg!(target_os = "macos").then(|| Download {
                url: "https://github.com/ourostack/ouroboros/releases/download/whisper-cli-1.9.6/whisper-cli".into(),
                sha256: "fe8ad31a0705cccbcdeffe3608a1fa807c2378f0b80549b8d0bdbecca4fe91ba".into(),
            }),
            model: Download {
                url: format!("https://huggingface.co/ggerganov/whisper.cpp/resolve/5359861c739e955e79d9a303bcbc70fb988958b1/{BEST_MODEL}"),
                sha256: "394221709cd5ad1f40c46e6031ca61bce88931e6e088c188294c6d5a55ffa7e2".into(),
            },
            setting_up: Mutex::new(()),
        }
    }

    fn find(&self) -> Result<WhisperCpp, Missing> {
        let mut tools = self.tool_dirs.clone();
        // The agent can write here, so ours is run only while it is still the build we published.
        let ours = self.home.join("whisper-cli");
        if self.whisper_cli.as_ref().is_some_and(|cli| cli.is(&ours)) {
            tools.push(self.home.clone());
        }
        WhisperCpp::discover_in(&self.model_dirs, &tools)
    }

    fn get(&self) -> Result<WhisperCpp, String> {
        let _one = (self.setting_up.lock()).unwrap_or_else(PoisonError::into_inner);
        let mut found = self.find();
        if let (Err(Missing::WhisperCli), Some(cli)) = (&found, &self.whisper_cli) {
            cli.fetch(&self.home.join("whisper-cli"))?;
            found = self.find();
        }
        if let Err(Missing::Model(_)) = &found {
            self.model.fetch(&self.model_dirs[0].join(BEST_MODEL))?;
            found = self.find();
        }
        found.map_err(|missing| missing.to_string())
    }
}

impl Transcriber for Whisper {
    fn transcribe(&self, audio: &Path) -> Result<String, String> {
        let whisper = self.find().map_err(|missing| missing.to_string())?;
        whisper.transcribe(audio)
    }

    fn ready(&self) -> bool {
        match self.find() {
            Err(Missing::WhisperCli) => self.whisper_cli.is_none(),
            Err(Missing::Model(_)) => false,
            Ok(_) | Err(Missing::Converter) => true,
        }
    }

    fn set_up(&self) -> Result<(), String> {
        self.get().map(drop)
    }
}

/// The piece a transcript needs and this computer lacks.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum Missing {
    #[error("whisper-cli is not installed")]
    WhisperCli,
    #[error("neither ffmpeg nor afconvert is installed")]
    Converter,
    #[error("no whisper model in {0}")]
    Model(String),
}

/// The folders tools are looked for in.
pub(crate) fn tool_dirs() -> Vec<PathBuf> {
    std::env::split_paths(&ouro_core::exec::tool_path()).collect()
}

#[derive(Debug, Clone)]
pub struct WhisperCpp {
    pub whisper_cli: PathBuf,
    pub model: PathBuf,
    /// ffmpeg, else `afconvert`; whichever was found.
    pub converter: PathBuf,
    pub timeout: Duration,
}

impl WhisperCpp {
    /// Finds `whisper-cli` and a converter in `tool_dirs` and a model in the first of `model_dirs`
    /// holding one, or says which is missing.
    pub fn discover_in(model_dirs: &[PathBuf], tool_dirs: &[PathBuf]) -> Result<Self, Missing> {
        let find = |name: &str| tool_dirs.iter().map(|d| d.join(name)).find(|p| p.is_file());
        let whisper_cli = find("whisper-cli").ok_or(Missing::WhisperCli)?;
        let converter = find("ffmpeg")
            .or_else(|| find("afconvert"))
            .ok_or(Missing::Converter)?;
        let model = model_dirs
            .iter()
            .flat_map(|d| MODELS.iter().map(move |m| d.join(m)))
            .find(|p| p.is_file())
            .ok_or_else(|| {
                let dirs: Vec<String> =
                    model_dirs.iter().map(|d| d.display().to_string()).collect();
                Missing::Model(dirs.join(" or "))
            })?;
        Ok(Self {
            whisper_cli,
            model,
            converter,
            timeout: Duration::from_secs(180),
        })
    }

    fn convert(&self, audio: &Path, wav: &Path, work: &Path) -> Result<(), Failure> {
        let ffmpeg = self.converter.file_name().is_some_and(|n| n == "ffmpeg");
        let args: Vec<OsString> = if ffmpeg {
            let mut a: Vec<OsString> = ["-nostdin", "-y", "-loglevel", "error", "-i"]
                .map(OsString::from)
                .into();
            a.push(audio.into());
            a.extend(["-ar", "16000", "-ac", "1", "-c:a", "pcm_s16le"].map(OsString::from));
            a.push(wav.into());
            a
        } else {
            let mut a: Vec<OsString> = ["-f", "WAVE", "-d", "LEI16@16000", "-c", "1"]
                .map(OsString::from)
                .into();
            a.push(audio.into());
            a.push(wav.into());
            a
        };
        run(&self.converter, &args, self.timeout, work).map(drop)
    }

    fn whisper(&self, wav: &Path, work: &Path, gpu: bool) -> Result<String, Failure> {
        let english_only = self.model.to_string_lossy().contains(".en.");
        let mut args: Vec<OsString> = vec!["-m".into(), self.model.clone().into()];
        args.extend(["-f".into(), wav.into()]);
        args.extend(
            ["-nt", "-np", "-l", if english_only { "en" } else { "auto" }].map(OsString::from),
        );
        if gpu {
            // Beam search keeps fewer misheard words; on the CPU it costs too much.
            args.extend(["-bs", "5", "-bo", "5"].map(OsString::from));
        } else {
            args.push("-ng".into());
        }
        let out = run(&self.whisper_cli, &args, self.timeout, work)?;
        // whisper.cpp marks silence `[BLANK_AUDIO]`; that is no speech, not words.
        Ok(out
            .replace("[BLANK_AUDIO]", " ")
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" "))
    }
}

impl Transcriber for WhisperCpp {
    fn transcribe(&self, audio: &Path) -> Result<String, String> {
        let work = tempfile::Builder::new()
            .prefix("ouro-voice-")
            .tempdir()
            .map_err(|e| format!("no scratch folder: {e}"))?;
        let wav = work.path().join("audio.wav");
        self.convert(audio, &wav, work.path()).map_err(|f| f.0)?;
        match self.whisper(&wav, work.path(), true) {
            Ok(text) => Ok(text),
            // A run that hung on the GPU is not tried again: the conversation waits on it.
            Err(Failure(gpu, true)) => Err(gpu),
            Err(Failure(gpu, false)) => self
                .whisper(&wav, work.path(), false)
                .map_err(|cpu| format!("{gpu}; on the CPU: {}", cpu.0)),
        }
    }
}

/// What went wrong running a tool, and whether it was stopped at the timeout.
pub(crate) struct Failure(pub(crate) String, bool);

/// Runs `program` to the end or `timeout`, its output in files (a pipe that fills would stall
/// it). Returns what it printed, or what went wrong in a few words.
pub(crate) fn run(
    program: &Path,
    args: &[OsString],
    timeout: Duration,
    work: &Path,
) -> Result<String, Failure> {
    let name = program.file_name().map_or_else(
        || program.display().to_string(),
        |n| n.to_string_lossy().into_owned(),
    );
    let (out_path, err_path) = (work.join("stdout"), work.join("stderr"));
    let fail = |msg: String| Failure(msg, false);
    let file = |p: &Path| std::fs::File::create(p).map_err(|e| fail(format!("{name} output: {e}")));
    let mut child = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(file(&out_path)?)
        .stderr(file(&err_path)?)
        .spawn()
        .map_err(|e| fail(format!("{name} could not start: {e}")))?;
    let deadline = Instant::now() + timeout;
    let status: ExitStatus = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(25)),
            Ok(None) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(Failure(format!("{name} took over {timeout:?}"), true));
            }
            Err(e) => return Err(fail(format!("{name}: {e}"))),
        }
    };
    let read = |p: &Path| std::fs::read_to_string(p).unwrap_or_default();
    if status.success() {
        return Ok(read(&out_path));
    }
    let stderr = read(&err_path);
    let last = stderr
        .lines()
        .rev()
        .find(|l| !l.trim().is_empty())
        .unwrap_or("")
        .trim();
    Err(fail(if last.is_empty() {
        format!("{name} failed ({status})")
    } else {
        format!("{name} failed ({status}): {last}")
    }))
}
