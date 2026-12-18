use serde::{Deserialize, Serialize};
use std::collections::VecDeque;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Mutex};
use std::thread;

#[cfg(windows)]
use std::os::windows::process::CommandExt;

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Mp3Quality {
    Cbr320,
    Vbr0,
    Cbr192,
    Cbr128,
}

impl Mp3Quality {
    pub const ALL: [Mp3Quality; 4] = [
        Mp3Quality::Cbr320,
        Mp3Quality::Vbr0,
        Mp3Quality::Cbr192,
        Mp3Quality::Cbr128,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Mp3Quality::Cbr320 => "320 kbps CBR (Maximum)",
            Mp3Quality::Vbr0 => "V0 VBR (~245 kbps, Best Value)",
            Mp3Quality::Cbr192 => "192 kbps CBR (Standard)",
            Mp3Quality::Cbr128 => "128 kbps CBR (Compact)",
        }
    }

    pub fn ffmpeg_args(self) -> &'static [&'static str] {
        match self {
            Mp3Quality::Cbr320 => &["-b:a", "320k"],
            Mp3Quality::Vbr0 => &["-q:a", "0"],
            Mp3Quality::Cbr192 => &["-b:a", "192k"],
            Mp3Quality::Cbr128 => &["-b:a", "128k"],
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OutputMode {
    SameFolder,
    CustomFolder(PathBuf),
}

#[derive(Debug, Clone)]
pub struct ConversionOptions {
    pub quality: Mp3Quality,
    pub workers: usize,
    pub preserve_metadata: bool,
    pub loudnorm: bool,
    pub overwrite: bool,
    pub output_mode: OutputMode,
}

impl Default for ConversionOptions {
    fn default() -> Self {
        let cores = thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(4);
        Self {
            quality: Mp3Quality::Cbr320,
            workers: cores.clamp(1, 4),
            preserve_metadata: true,
            loudnorm: false,
            overwrite: false,
            output_mode: OutputMode::SameFolder,
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct MediaProbe {
    pub has_audio: bool,
    pub audio_codec: String,
    pub sample_rate: String,
    pub channels: u32,
    pub duration_secs: f64,
    pub has_cover_art: bool,
    pub file_size: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FileStatus {
    Ready,
    NoAudio,
    Converting,
    Done(PathBuf),
    Skipped(String),
    Failed(String),
}

#[derive(Debug, Clone)]
pub struct QueueItem {
    pub id: u64,
    pub input_path: PathBuf,
    pub probe: MediaProbe,
    pub status: FileStatus,
}

#[derive(Debug, Clone)]
pub enum ConvertEvent {
    ItemStarted(u64),
    ItemFinished { id: u64, status: FileStatus },
    BatchFinished { done: usize, skipped: usize, failed: usize, cancelled: bool },
}

pub struct ConvertHandle {
    pub rx: Receiver<ConvertEvent>,
    cancel_flag: Arc<AtomicBool>,
}

impl ConvertHandle {
    pub fn cancel(&self) {
        self.cancel_flag.store(true, Ordering::SeqCst);
    }
}

#[derive(Deserialize)]
struct FfprobeOutput {
    #[serde(default)]
    streams: Vec<FfprobeStream>,
    format: Option<FfprobeFormat>,
}

#[derive(Deserialize)]
struct FfprobeStream {
    codec_type: Option<String>,
    codec_name: Option<String>,
    sample_rate: Option<String>,
    channels: Option<u32>,
    disposition: Option<FfprobeDisposition>,
}

#[derive(Deserialize)]
struct FfprobeDisposition {
    attached_pic: Option<u8>,
}

#[derive(Deserialize)]
struct FfprobeFormat {
    duration: Option<String>,
}

pub fn probe_media(ffprobe_path: &Path, input: &Path) -> MediaProbe {
    let file_size = fs::metadata(input).map(|m| m.len()).unwrap_or(0);
    let mut cmd = Command::new(ffprobe_path);
    cmd.args([
        "-v",
        "quiet",
        "-print_format",
        "json",
        "-show_format",
        "-show_streams",
    ])
    .arg(input)
    .stdout(Stdio::piped())
    .stderr(Stdio::null());

    #[cfg(windows)]
    cmd.creation_flags(CREATE_NO_WINDOW);

    let output = match cmd.output() {
        Ok(o) if o.status.success() => o.stdout,
        _ => {
            return MediaProbe {
                file_size,
                ..Default::default()
            }
        }
    };

    let parsed: FfprobeOutput = match serde_json::from_slice(&output) {
        Ok(p) => p,
        Err(_) => {
            return MediaProbe {
                file_size,
                ..Default::default()
            }
        }
    };

    let audio = parsed
        .streams
        .iter()
        .find(|s| s.codec_type.as_deref() == Some("audio"));

    let has_cover_art = parsed.streams.iter().any(|s| {
        s.codec_type.as_deref() == Some("video")
            && s.disposition.as_ref().and_then(|d| d.attached_pic) == Some(1)
    });

    let duration_secs = parsed
        .format
        .and_then(|f| f.duration)
        .and_then(|d| d.parse::<f64>().ok())
        .unwrap_or(0.0);

    if let Some(a) = audio {
        MediaProbe {
            has_audio: true,
            audio_codec: a.codec_name.clone().unwrap_or_else(|| "audio".into()),
            sample_rate: a.sample_rate.clone().unwrap_or_default(),
            channels: a.channels.unwrap_or(2),
            duration_secs,
            has_cover_art,
            file_size,
        }
    } else {
        MediaProbe {
            has_audio: false,
            duration_secs,
            has_cover_art,
            file_size,
            ..Default::default()
        }
    }
}

pub fn resolve_output_path(input: &Path, mode: &OutputMode) -> PathBuf {
    let stem = input
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("output");
    let file_name = format!("{stem}.mp3");
    match mode {
        OutputMode::SameFolder => input
            .parent()
            .unwrap_or_else(|| Path::new("."))
            .join(file_name),
        OutputMode::CustomFolder(dir) => dir.join(file_name),
    }
}

pub fn build_ffmpeg_args(
    input: &Path,
    output: &Path,
    opts: &ConversionOptions,
    has_cover_art: bool,
) -> Vec<String> {
    let mut args: Vec<String> = vec![
        "-hide_banner".into(),
        "-loglevel".into(),
        "error".into(),
        "-y".into(),
        "-i".into(),
        input.to_string_lossy().into_owned(),
        "-map".into(),
        "0:a:0".into(),
    ];

    if opts.preserve_metadata && has_cover_art {
        args.extend([
            "-map".into(),
            "0:v:0".into(),
            "-c:v".into(),
            "copy".into(),
            "-disposition:v:0".into(),
            "attached_pic".into(),
        ]);
    } else {
        args.push("-vn".into());
    }

    args.extend(["-c:a".into(), "libmp3lame".into()]);
    for a in opts.quality.ffmpeg_args() {
        args.push((*a).into());
    }

    if opts.loudnorm {
        args.extend(["-af".into(), "loudnorm=I=-16:TP=-1.5:LRA=11".into()]);
    }

    if opts.preserve_metadata {
        args.extend([
            "-map_metadata".into(),
            "0".into(),
            "-id3v2_version".into(),
            "3".into(),
        ]);
    } else {
        args.extend(["-map_metadata".into(), "-1".into()]);
    }

    args.push(output.to_string_lossy().into_owned());
    args
}

pub fn start_batch_conversion(
    ffmpeg_path: PathBuf,
    items: Vec<QueueItem>,
    opts: ConversionOptions,
    ctx: egui::Context,
) -> ConvertHandle {
    let (tx, rx) = mpsc::channel();
    let cancel_flag = Arc::new(AtomicBool::new(false));
    let cancel_clone = Arc::clone(&cancel_flag);

    thread::spawn(move || {
        if let OutputMode::CustomFolder(ref dir) = opts.output_mode {
            let _ = fs::create_dir_all(dir);
        }

        let queue = Arc::new(Mutex::new(VecDeque::from(items)));
        let stats = Arc::new(Mutex::new((0usize, 0usize, 0usize))); // done, skipped, failed
        let worker_count = opts.workers.max(1);
        let mut handles = Vec::with_capacity(worker_count);

        for _ in 0..worker_count {
            let queue = Arc::clone(&queue);
            let stats = Arc::clone(&stats);
            let cancel = Arc::clone(&cancel_clone);
            let ffmpeg = ffmpeg_path.clone();
            let opts = opts.clone();
            let tx = tx.clone();
            let ctx = ctx.clone();

            handles.push(thread::spawn(move || loop {
                if cancel.load(Ordering::SeqCst) {
                    break;
                }
                let item = {
                    let mut guard = queue.lock().unwrap();
                    guard.pop_front()
                };
                let Some(item) = item else {
                    break;
                };

                if !item.probe.has_audio {
                    {
                        let mut s = stats.lock().unwrap();
                        s.1 += 1;
                    }
                    let _ = tx.send(ConvertEvent::ItemFinished {
                        id: item.id,
                        status: FileStatus::NoAudio,
                    });
                    ctx.request_repaint();
                    continue;
                }

                let target = resolve_output_path(&item.input_path, &opts.output_mode);

                // Skip if source and destination are identical MP3 and overwrite is false
                let same_file = target == item.input_path;
                if target.exists() && (!opts.overwrite || same_file) {
                    let reason = if same_file && !opts.overwrite {
                        "Already MP3 (enable Overwrite to re-encode)".to_string()
                    } else {
                        "Output .mp3 already exists".to_string()
                    };
                    {
                        let mut s = stats.lock().unwrap();
                        s.1 += 1;
                    }
                    let _ = tx.send(ConvertEvent::ItemFinished {
                        id: item.id,
                        status: FileStatus::Skipped(reason),
                    });
                    ctx.request_repaint();
                    continue;
                }

                let _ = tx.send(ConvertEvent::ItemStarted(item.id));
                ctx.request_repaint();

                // Write to atomic temp file in destination dir
                let tmp_name = format!(
                    ".{}.converting.{}.mp3",
                    target
                        .file_stem()
                        .and_then(|s| s.to_str())
                        .unwrap_or("audio"),
                    item.id
                );
                let tmp_path = target
                    .parent()
                    .unwrap_or_else(|| Path::new("."))
                    .join(tmp_name);

                let args = build_ffmpeg_args(
                    &item.input_path,
                    &tmp_path,
                    &opts,
                    item.probe.has_cover_art,
                );

                let mut cmd = Command::new(&ffmpeg);
                cmd.args(&args)
                    .stdout(Stdio::null())
                    .stderr(Stdio::piped());

                #[cfg(windows)]
                cmd.creation_flags(CREATE_NO_WINDOW);

                let status = match cmd.output() {
                    Ok(out) if out.status.success() => {
                        if cancel.load(Ordering::SeqCst) {
                            let _ = fs::remove_file(&tmp_path);
                            FileStatus::Skipped("Cancelled".into())
                        } else {
                            // Replace destination cleanly
                            if target.exists() {
                                let _ = fs::remove_file(&target);
                            }
                            match fs::rename(&tmp_path, &target) {
                                Ok(()) => FileStatus::Done(target),
                                Err(e) => {
                                    let _ = fs::remove_file(&tmp_path);
                                    FileStatus::Failed(format!("Rename failed: {e}"))
                                }
                            }
                        }
                    }
                    Ok(out) => {
                        let _ = fs::remove_file(&tmp_path);
                        let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
                        FileStatus::Failed(if err.is_empty() {
                            format!("FFmpeg exited with {}", out.status)
                        } else {
                            err.lines().last().unwrap_or(&err).to_string()
                        })
                    }
                    Err(e) => {
                        let _ = fs::remove_file(&tmp_path);
                        FileStatus::Failed(format!("Failed to launch FFmpeg: {e}"))
                    }
                };

                {
                    let mut s = stats.lock().unwrap();
                    match status {
                        FileStatus::Done(_) => s.0 += 1,
                        FileStatus::Skipped(_) | FileStatus::NoAudio => s.1 += 1,
                        FileStatus::Failed(_) => s.2 += 1,
                        _ => {}
                    }
                }

                let _ = tx.send(ConvertEvent::ItemFinished {
                    id: item.id,
                    status,
                });
                ctx.request_repaint();
            }));
        }

        for h in handles {
            let _ = h.join();
        }

        let (done, skipped, failed) = *stats.lock().unwrap();
        let _ = tx.send(ConvertEvent::BatchFinished {
            done,
            skipped,
            failed,
            cancelled: cancel_clone.load(Ordering::SeqCst),
        });
        ctx.request_repaint();
    });

    ConvertHandle { rx, cancel_flag }
}

pub fn format_duration(secs: f64) -> String {
    if secs <= 0.0 || !secs.is_finite() {
        return "--:--".into();
    }
    let total = secs.round() as u64;
    let h = total / 3600;
    let m = (total % 3600) / 60;
    let s = total % 60;
    if h > 0 {
        format!("{h}:{m:02}:{s:02}")
    } else {
        format!("{m:02}:{s:02}")
    }
}

pub fn format_bytes(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut val = bytes as f64;
    let mut idx = 0;
    while val >= 1024.0 && idx < UNITS.len() - 1 {
        val /= 1024.0;
        idx += 1;
    }
    if idx == 0 {
        format!("{bytes} B")
    } else {
        format!("{val:.1} {}", UNITS[idx])
    }
}

pub fn is_likely_media_file(path: &Path) -> bool {
    let Some(ext) = path.extension().and_then(|e| e.to_str()) else {
        return false;
    };
    matches!(
        ext.to_ascii_lowercase().as_str(),
        "mp4" | "mkv" | "webm" | "avi" | "mov" | "ts" | "m2ts" | "m4v" | "flv" | "wmv" | "mpg"
            | "mpeg" | "3gp" | "ogv" | "vob" | "flac" | "wav" | "m4a" | "aac" | "ogg" | "opus"
            | "wma" | "aiff" | "aif" | "alac" | "ac3" | "dts" | "mp3" | "mka" | "caf" | "amr"
            | "ape" | "wv" | "mpc" | "spx" | "m4b" | "m4r"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_format_duration() {
        assert_eq!(format_duration(0.0), "--:--");
        assert_eq!(format_duration(65.0), "01:05");
        assert_eq!(format_duration(3661.0), "1:01:01");
    }

    #[test]
    fn test_format_bytes() {
        assert_eq!(format_bytes(512), "512 B");
        assert_eq!(format_bytes(1536), "1.5 KB");
        assert_eq!(format_bytes(5 * 1024 * 1024), "5.0 MB");
    }

    #[test]
    fn test_resolve_output_path() {
        let src = Path::new("/tmp/music/track01.flac");
        assert_eq!(
            resolve_output_path(src, &OutputMode::SameFolder),
            PathBuf::from("/tmp/music/track01.mp3")
        );
        assert_eq!(
            resolve_output_path(src, &OutputMode::CustomFolder(PathBuf::from("/out"))),
            PathBuf::from("/out/track01.mp3")
        );
    }

    #[test]
    fn test_build_ffmpeg_args_video_and_audio() {
        let opts = ConversionOptions {
            quality: Mp3Quality::Vbr0,
            preserve_metadata: true,
            loudnorm: true,
            ..Default::default()
        };
        let args = build_ffmpeg_args(Path::new("clip.mp4"), Path::new("clip.mp3"), &opts, false);
        assert!(args.contains(&"-vn".to_string()));
        assert!(args.contains(&"libmp3lame".to_string()));
        assert!(args.contains(&"-q:a".to_string()));
        assert!(args.contains(&"0".to_string()));
        assert!(args.contains(&"-af".to_string()));
        assert!(args.contains(&"-map_metadata".to_string()));

        let args_art = build_ffmpeg_args(Path::new("song.flac"), Path::new("song.mp3"), &opts, true);
        assert!(args_art.contains(&"attached_pic".to_string()));
        assert!(!args_art.contains(&"-vn".to_string()));
    }

    #[test]
    fn test_is_likely_media_file() {
        assert!(is_likely_media_file(Path::new("movie.mkv")));
        assert!(is_likely_media_file(Path::new("track.FLAC")));
        assert!(!is_likely_media_file(Path::new("notes.txt")));
    }
}
