//! Pictures the model can see, made from what it can't take as-is: a video becomes a contact
//! sheet of frames across it (and its length), an image a vision model refuses (HEIC, or too
//! big) becomes a JPEG. The original stays where it was staged; the agent gets its path too.

use crate::heif::{self, Photo};
use crate::transcribe::run;
use ouro_core::tools::Tools;
use serde_json::Value;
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

    /// Removes what an unfinished download left, for an agent nobody sends photos to. Only Linux
    /// keeps a lock that says whether another agent is at it.
    pub fn clear_download() {
        #[cfg(target_os = "linux")]
        linux::Linux::here().clear();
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
        Ok(self.jpeg(keyframes, video, &["-vf", &filter])?.0)
    }

    /// `image` as a JPEG no wider than 1600 pixels: the whole of it, the right way up.
    pub fn still(&self, image: &Path) -> Result<Vec<u8>, String> {
        const SCALE: &str = "scale='min(1600,iw)':-2";
        let file = std::fs::read(image).map_err(|e| format!("the file can't be read: {e}"))?;
        let Some(photo) = heif::photo(&file)? else {
            return Ok(self.jpeg(&[], image, &["-vf", SCALE])?.0);
        };
        let mut filter = self.whole(image, &photo)?;
        for turn in photo.turns.iter().chain([&SCALE]) {
            filter.push_str(turn);
            filter.push(',');
        }
        let filter = format!("{}[whole]", filter.trim_end_matches(','));
        // It is turned here, so a version of ffmpeg that does so too must not turn it back.
        let made = self.jpeg(
            &["-noautorotate"],
            image,
            &["-filter_complex", &filter, "-map", "[whole]"],
        );
        match made? {
            (jpeg, complaint) if complaint.is_empty() => Ok(jpeg),
            // ffmpeg fills in what it can't read and calls that a success. It doesn't notice all
            // damage: a few wrong bytes can pass as another picture.
            (_, complaint) => Err(format!("part of it can't be read: {complaint}")),
        }
    }

    /// The start of an ffmpeg filter that gives `photo` whole, putting its tiles together.
    fn whole(&self, image: &Path, photo: &Photo) -> Result<String, String> {
        let is_it = |one: &&Value| one["id"] == format!("{:#x}", photo.id);
        if !photo.in_tiles {
            let found = self.probe(image, &["-show_entries", "stream=index,id"])?;
            let streams = found["streams"].as_array().map_or(&[][..], Vec::as_slice);
            // Before 7, ffmpeg numbers a lone image itself.
            let lone = (photo.alone && streams.len() == 1).then(|| &streams[0]);
            let stream = streams.iter().find(is_it).or(lone);
            let index = stream.and_then(|s| s["index"].as_u64());
            let index = index.ok_or("ffmpeg can't read how this photo is stored")?;
            return Ok(format!("[0:{index}]"));
        }
        let found = self.probe(image, &["-show_stream_groups"]).map_err(|why| {
            format!("it is stored in tiles, which takes ffmpeg 7.1 or later to put together: {why}")
        })?;
        let mut groups = found["stream_groups"].as_array().into_iter().flatten();
        let grid = groups.find(is_it).map(|group| &group["components"][0]);
        let whole = grid.and_then(|grid| {
            let n = |of: &Value, name: &str| of[name].as_u64();
            let tiles = grid["subcomponents"].as_array()?;
            let (mut inputs, mut layout) = (String::new(), Vec::new());
            for tile in tiles {
                inputs.push_str(&format!("[0:{}]", n(tile, "stream_index")?));
                let left = n(tile, "tile_horizontal_offset")?;
                layout.push(format!("{left}_{}", n(tile, "tile_vertical_offset")?));
            }
            if tiles.len() > 1 {
                let (count, layout) = (tiles.len(), layout.join("|"));
                inputs.push_str(&format!("xstack=inputs={count}:layout={layout},"));
            }
            let (width, height) = (n(grid, "width")?, n(grid, "height")?);
            let (x, y) = (n(grid, "horizontal_offset")?, n(grid, "vertical_offset")?);
            Some(format!("{inputs}crop={width}:{height}:{x}:{y},"))
        });
        whole.ok_or_else(|| "ffmpeg can't put the tiles it is stored in together".into())
    }

    /// What ffprobe says about `file` when asked for `what`.
    fn probe(&self, file: &Path, what: &[&str]) -> Result<Value, String> {
        let work = scratch()?;
        let mut args = os(&SAFE_INPUT);
        args.extend(os(&["-v", "error", "-of", "json"]));
        args.extend(os(what));
        args.push(file.into());
        let out = run(&self.ffprobe, &args, self.timeout, work.path()).map_err(|f| f.0)?;
        serde_json::from_str(&out).map_err(|e| format!("ffprobe's answer can't be read: {e}"))
    }

    /// The JPEG ffmpeg makes of `input`, and the last fault it found in the picture, or "".
    fn jpeg(
        &self,
        input_options: &[&str],
        input: &Path,
        filter: &[&str],
    ) -> Result<(Vec<u8>, String), String> {
        let work = scratch()?;
        let out = work.path().join("picture.jpg");
        let mut args = os(&["-nostdin", "-y", "-loglevel", "error"]);
        args.extend(os(&SAFE_INPUT));
        args.extend(os(input_options));
        args.push("-i".into());
        args.push(input.into());
        args.extend(os(filter));
        args.extend(os(&["-frames:v", "1", "-q:v", "5"]));
        args.push(out.clone().into());
        run(&self.ffmpeg, &args, self.timeout, work.path()).map_err(|f| f.0)?;
        let told = std::fs::read_to_string(work.path().join("stderr")).unwrap_or_default();
        // Exif that ffmpeg can't read takes nothing from the picture.
        let of_the_picture = |l: &&str| !l.trim().is_empty() && !l.to_lowercase().contains("exif");
        let complaint = told.lines().rfind(of_the_picture);
        match std::fs::read(&out) {
            Ok(bytes) if !bytes.is_empty() => Ok((bytes, complaint.unwrap_or_default().into())),
            _ => Err("ffmpeg wrote no picture".into()),
        }
    }
}

/// `image` as a JPEG no bigger than 1600 pixels a side, made by macOS itself, so a Mac
/// needs no ffmpeg to see a photo.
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
