//! Speech to text for voice notes, one path for every sense: the host hears an audio attachment
//! before the turn starts, so the agent reads what was said next to the attachment itself.
//!
//! [`WhisperCpp`] runs on this machine: ffmpeg (or macOS `afconvert`) turns the file into
//! 16 kHz mono WAV and `whisper-cli` transcribes it on the GPU, then on the CPU (`-ng`) when the
//! GPU run fails, as Metal can where a process has no GPU access. [`Whisper`] finds those pieces
//! each time it is asked, and downloads what a Mac lacks. Nothing here may lose the message: every
//! failure is a reason the host shows beside the attachment.

use ouro_core::tools::{Download, Tools, Waiting};
use std::ffi::OsString;
use std::fmt;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Stdio};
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

fn find_model(dirs: &[PathBuf]) -> Option<PathBuf> {
    dirs.iter()
        .flat_map(|d| MODELS.iter().map(move |m| d.join(m)))
        .find(|p| p.is_file())
}

/// Hears with whisper.cpp from wherever its pieces are; [`Transcriber::set_up`] gets missing ones.
#[derive(Debug)]
pub struct Whisper {
    /// Looked in for a model, in order; only the last takes new downloads.
    pub model_dirs: Vec<PathBuf>,
    pub model: Download,
    pub tools: Tools,
    #[cfg(unix)]
    verified: std::sync::OnceLock<(String, std::fs::Metadata)>,
}

impl Whisper {
    pub fn new(model_dirs: Vec<PathBuf>) -> Self {
        Self {
            model_dirs,
            model: Download {
                url: format!(
                    "https://huggingface.co/ggerganov/whisper.cpp/resolve/5359861c739e955e79d9a303bcbc70fb988958b1/{BEST_MODEL}"
                ),
                sha256: "394221709cd5ad1f40c46e6031ca61bce88931e6e088c188294c6d5a55ffa7e2".into(),
            },
            tools: Tools::of_this_computer(),
            #[cfg(unix)]
            verified: std::sync::OnceLock::new(),
        }
    }

    /// How the download of the model is going, if there is none here.
    pub fn waiting_for_model(&self) -> Option<Waiting> {
        if let Some(path) = find_model(&self.model_dirs) {
            return self
                .check_model(&path)
                .err()
                .map(|e| Waiting::Failed(e.to_string()));
        }
        Some(self.model.waiting_shared(&self.download_path()?))
    }

    fn download_path(&self) -> Option<PathBuf> {
        Some(self.model_dirs.last()?.join(BEST_MODEL))
    }

    fn find(&self) -> Result<WhisperCpp, Missing> {
        let found = WhisperCpp::discover_in(&self.model_dirs, &self.tools.dirs)?;
        self.check_model(&found.model)?;
        Ok(found)
    }

    fn check_model(&self, path: &Path) -> Result<(), Missing> {
        // Only our shared download has a pinned digest. A person's own model can differ.
        if self.download_path().as_deref() != Some(path) {
            return Ok(());
        }
        #[cfg(unix)]
        let current = path.metadata().ok().filter(|meta| {
            use std::os::unix::fs::MetadataExt;
            // Two same-size rewrites can share a filesystem timestamp. Only remember a
            // checksum once the file's change-time second has already ended.
            std::time::UNIX_EPOCH
                .elapsed()
                .is_ok_and(|now| i128::from(meta.ctime()) < i128::from(now.as_secs()))
        });
        #[cfg(unix)]
        if let (Some(meta), Some((sha, old))) = (&current, self.verified.get()) {
            use std::os::unix::fs::MetadataExt;
            if sha == &self.model.sha256
                && meta.dev() == old.dev()
                && meta.ino() == old.ino()
                && meta.len() == old.len()
                && meta.modified().ok() == old.modified().ok()
                && meta.ctime() == old.ctime()
                && meta.ctime_nsec() == old.ctime_nsec()
            {
                return Ok(());
            }
        }
        if !self.model.matches_digest(path) {
            return Err(Missing::InvalidModel(path.display().to_string()));
        }
        #[cfg(unix)]
        if let Some(meta) = current {
            let _ = self.verified.set((self.model.sha256.clone(), meta));
        }
        Ok(())
    }

    // A saved voice note can be read directly, without the inbound host's setup step.
    fn get(&self) -> Result<WhisperCpp, String> {
        self.tools.get("whisper-cli")?;
        let found = self.find();
        if let Err(Missing::Model(_)) = found
            && let Some(path) = self.download_path()
        {
            self.model.fetch_shared(&path)?;
            return self.find().map_err(|missing| missing.to_string());
        }
        found.map_err(|missing| missing.to_string())
    }
}

impl Transcriber for Whisper {
    fn transcribe(&self, audio: &Path) -> Result<String, String> {
        self.get()?.transcribe(audio)
    }

    fn ready(&self) -> bool {
        match self.find() {
            Err(Missing::WhisperCli) => !self.tools.can_get("whisper-cli"),
            Err(Missing::Model(_) | Missing::InvalidModel(_)) => false,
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
    #[error(
        "the shared speech model at {0} failed its checksum; move it aside to download a fresh copy"
    )]
    InvalidModel(String),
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
        let model = find_model(model_dirs).ok_or_else(|| {
            let dirs: Vec<String> = model_dirs.iter().map(|d| d.display().to_string()).collect();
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
