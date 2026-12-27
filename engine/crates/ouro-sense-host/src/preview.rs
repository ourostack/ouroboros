//! Pictures the model can see, made from what it can't take as-is: a video becomes a contact
//! sheet of frames across it (and its length), an image a vision model refuses (HEIC, or too
//! big) becomes a JPEG. The original stays where it was staged; the agent gets its path too.

use crate::transcribe::run;
use ouro_core::tools::Tools;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::time::Duration;

#[cfg(target_os = "linux")]
mod linux;

/// Frames on a contact sheet, as a square grid.
const SHEET_SIDE: u32 = 3;
/// Past this length a contact sheet is made from keyframes only, so it doesn't decode the
/// whole video while the person waits.
const KEYFRAMES_PAST_SECONDS: f64 = 20.0;
/// Reading only local files of media formats: a file that is really a playlist or a concat
/// script can't make ffmpeg read other files or the network into the picture.
const SAFE_INPUT: [&str; 4] = [
    "-protocol_whitelist",
    "file",
    "-format_whitelist",
    "mov,mp4,m4a,3gp,3g2,mj2,matroska,webm,avi,mpeg,mpegts,flv,ogg,image2,png_pipe,jpeg_pipe,\
     webp_pipe,gif,bmp_pipe,tiff_pipe,svg_pipe,heif",
];

#[derive(Debug, Clone)]
pub struct Ffmpeg {
    pub ffmpeg: PathBuf,
    pub ffprobe: PathBuf,
    pub timeout: Duration,
}

impl Ffmpeg {
    fn new(ffmpeg: PathBuf, ffprobe: PathBuf) -> Self {
        Self {
            ffmpeg,
            ffprobe,
            timeout: Duration::from_secs(120),
        }
    }

    /// Finds `ffmpeg` and `ffprobe` where this computer keeps its tools, or says what's missing.
    pub fn discover() -> Result<Self, String> {
        #[cfg(target_os = "linux")]
        {
            linux::Linux::here().find()
        }
        #[cfg(not(target_os = "linux"))]
        Self::installed()
    }

    /// Videos and ordinary stills can use an older system installation.
    pub fn installed() -> Result<Self, String> {
        let tools = Tools::of_this_computer();
        Ok(Self::new(tools.find("ffmpeg")?, tools.find("ffprobe")?))
    }

    pub fn can_download() -> bool {
        #[cfg(target_os = "linux")]
        {
            linux::build().is_some()
        }
        #[cfg(not(target_os = "linux"))]
        cfg!(target_os = "macos")
    }

    /// The same local check as discovery, plus the daemon's last download result.
    pub fn missing_for_photos() -> Option<(String, Option<ouro_core::tools::Waiting>)> {
        #[cfg(target_os = "linux")]
        {
            linux::Linux::here().missing()
        }
        #[cfg(not(target_os = "linux"))]
        None
    }

    /// Download progress without probing the caller's own PATH.
    pub fn photo_download() -> Option<ouro_core::tools::Waiting> {
        #[cfg(target_os = "linux")]
        {
            linux::build().map(|(build, to)| build.waiting(&to))
        }
        #[cfg(not(target_os = "linux"))]
        None
    }

    /// Downloads what [`Self::discover`] misses.
    pub fn get() -> Result<(), String> {
        #[cfg(target_os = "linux")]
        {
            linux::Linux::here().get()
        }
        #[cfg(not(target_os = "linux"))]
        {
            let tools = Tools::of_this_computer();
            tools.get("ffmpeg").and_then(|()| tools.get("ffprobe"))
        }
    }

    /// How long the file plays, in seconds.
    pub fn seconds(&self, file: &Path) -> Result<f64, String> {
        let work = scratch()?;
        let mut args = os(&SAFE_INPUT);
        args.extend(os(&["-v", "error", "-show_entries", "format=duration"]));
        args.extend(os(&["-of", "default=nw=1:nk=1"]));
        args.push(file.into());
        let out = run(&self.ffprobe, &args, self.timeout, work.path()).map_err(|f| f.0)?;
        out.trim()
            .parse::<f64>()
            .ok()
            .filter(|s| s.is_finite() && *s > 0.0)
            .ok_or_else(|| format!("ffprobe gave no length ({:?})", out.trim()))
    }

    /// A JPEG grid of frames spread evenly across a video `seconds` long.
    pub fn contact_sheet(&self, video: &Path, seconds: f64) -> Result<Vec<u8>, String> {
        let frames = SHEET_SIDE * SHEET_SIDE;
        let filter = format!(
            "fps={:.6},scale=480:-2,tile={SHEET_SIDE}x{SHEET_SIDE}",
            f64::from(frames) / seconds
        );
        let keyframes: &[&str] = if seconds > KEYFRAMES_PAST_SECONDS {
            &["-skip_frame", "nokey"]
        } else {
            &[]
        };
        self.jpeg(keyframes, video, &filter)
    }

    /// `image` as a JPEG no wider than 1600 pixels.
    pub fn still(&self, image: &Path) -> Result<Vec<u8>, String> {
        self.jpeg(&[], image, "scale='min(1600,iw)':-2")
    }

    fn jpeg(&self, input_options: &[&str], input: &Path, filter: &str) -> Result<Vec<u8>, String> {
        let work = scratch()?;
        let out = work.path().join("picture.jpg");
        let mut args = os(&["-nostdin", "-y", "-loglevel", "error"]);
        args.extend(os(&SAFE_INPUT));
        args.extend(os(input_options));
        args.push("-i".into());
        args.push(input.into());
        args.extend(os(&["-vf", filter, "-frames:v", "1", "-q:v", "5"]));
        args.push(out.clone().into());
        run(&self.ffmpeg, &args, self.timeout, work.path()).map_err(|f| f.0)?;
        match std::fs::read(&out) {
            Ok(bytes) if !bytes.is_empty() => Ok(bytes),
            _ => Err("ffmpeg wrote no picture".into()),
        }
    }
}

/// `image` as a JPEG no bigger than 1600 pixels a side, made by macOS itself. ffmpeg would show
/// one corner of an iPhone's photo: HEIC stores it in tiles, and ffmpeg 8 takes the first.
pub fn still_on_mac(image: &Path) -> Result<Vec<u8>, String> {
    let work = scratch()?;
    let out = work.path().join("picture.jpg");
    let mut args = os(&["-l", "JavaScript", "-e", include_str!("still.js")]);
    args.extend([image.into(), out.clone().into()]);
    let osascript = Path::new("/usr/bin/osascript");
    run(osascript, &args, Duration::from_secs(120), work.path()).map_err(|f| f.0)?;
    std::fs::read(&out).map_err(|e| format!("macOS wrote no picture: {e}"))
}

fn scratch() -> Result<tempfile::TempDir, String> {
    tempfile::Builder::new()
        .prefix("ouro-preview-")
        .tempdir()
        .map_err(|e| format!("no scratch folder: {e}"))
}

fn os(args: &[&str]) -> Vec<OsString> {
    args.iter().map(OsString::from).collect()
}
