use directories::ProjectDirs;
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::sync::Arc;
use std::thread;

const FFMPEG_WIN64_URL: &str =
    "https://github.com/BtbN/FFmpeg-Builds/releases/download/latest/ffmpeg-master-latest-win64-gpl.zip";

#[derive(Debug, Clone)]
pub struct FFmpegPaths {
    pub ffmpeg: PathBuf,
    pub ffprobe: PathBuf,
}

#[derive(Debug, Clone)]
pub enum FFmpegDownloadEvent {
    Status(String),
    Progress { received: u64, total: u64 },
    Finished(Result<FFmpegPaths, String>),
}

pub struct FFmpegDownloadHandle {
    pub rx: Receiver<FFmpegDownloadEvent>,
    cancel_flag: Arc<AtomicBool>,
}

impl FFmpegDownloadHandle {
    pub fn cancel(&self) {
        self.cancel_flag.store(true, Ordering::SeqCst);
    }
}

fn exe_names() -> (&'static str, &'static str) {
    #[cfg(windows)]
    {
        ("ffmpeg.exe", "ffprobe.exe")
    }
    #[cfg(not(windows))]
    {
        ("ffmpeg", "ffprobe")
    }
}

pub fn app_data_dir() -> Option<PathBuf> {
    ProjectDirs::from("com", "MediaTools", "Audio Converter Pro")
        .map(|dirs| dirs.data_dir().to_path_buf())
}

pub fn detect_ffmpeg() -> Option<FFmpegPaths> {
    let (ffmpeg_name, ffprobe_name) = exe_names();

    // 1. Adjacent to running executable
    if let Ok(exe_path) = std::env::current_exe() {
        if let Some(dir) = exe_path.parent() {
            let ffmpeg = dir.join(ffmpeg_name);
            let ffprobe = dir.join(ffprobe_name);
            if ffmpeg.is_file() && ffprobe.is_file() {
                return Some(FFmpegPaths { ffmpeg, ffprobe });
            }
        }
    }

    // 2. AppData bootstrap directory
    if let Some(data_dir) = app_data_dir() {
        let ffmpeg = data_dir.join("ffmpeg").join("bin").join(ffmpeg_name);
        let ffprobe = data_dir.join("ffmpeg").join("bin").join(ffprobe_name);
        if ffmpeg.is_file() && ffprobe.is_file() {
            return Some(FFmpegPaths { ffmpeg, ffprobe });
        }
    }

    // 2b. Reuse FFmpeg from sibling MediaTools apps if already bootstrapped
    for sibling in ["Video Merger Pro", "Video Trimmer Pro"] {
        if let Some(dirs) = ProjectDirs::from("com", "MediaTools", sibling) {
            let ffmpeg = dirs.data_dir().join("ffmpeg").join("bin").join(ffmpeg_name);
            let ffprobe = dirs.data_dir().join("ffmpeg").join("bin").join(ffprobe_name);
            if ffmpeg.is_file() && ffprobe.is_file() {
                return Some(FFmpegPaths { ffmpeg, ffprobe });
            }
        }
    }

    // 3. System PATH
    if let (Ok(ffmpeg), Ok(ffprobe)) = (which::which("ffmpeg"), which::which("ffprobe")) {
        return Some(FFmpegPaths { ffmpeg, ffprobe });
    }

    None
}

pub fn start_ffmpeg_download(ctx: egui::Context) -> FFmpegDownloadHandle {
    let (tx, rx) = mpsc::channel();
    let cancel_flag = Arc::new(AtomicBool::new(false));
    let cancel_clone = Arc::clone(&cancel_flag);

    thread::spawn(move || {
        let send = |evt: FFmpegDownloadEvent| {
            let _ = tx.send(evt);
            ctx.request_repaint();
        };

        let result = run_download(&cancel_clone, &send);
        send(FFmpegDownloadEvent::Finished(result));
    });

    FFmpegDownloadHandle { rx, cancel_flag }
}

fn run_download<F>(cancel: &AtomicBool, send: &F) -> Result<FFmpegPaths, String>
where
    F: Fn(FFmpegDownloadEvent),
{
    let data_dir =
        app_data_dir().ok_or_else(|| "Could not determine application data directory.".to_string())?;
    fs::create_dir_all(&data_dir)
        .map_err(|e| format!("Failed to create app data directory: {e}"))?;

    let temp_zip = data_dir.join("ffmpeg_setup.zip");
    send(FFmpegDownloadEvent::Status(
        "Connecting to FFmpeg build repository...".to_string(),
    ));

    let resp = ureq::get(FFMPEG_WIN64_URL)
        .set("User-Agent", "VideoMergerPro-App")
        .call()
        .map_err(|e| format!("Download failed: {e}"))?;

    let total: u64 = resp
        .header("Content-Length")
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);

    let mut reader = resp.into_reader();
    let mut file = File::create(&temp_zip)
        .map_err(|e| format!("Failed to create temporary archive: {e}"))?;

    let mut buf = [0u8; 64 * 1024];
    let mut received: u64 = 0;

    loop {
        if cancel.load(Ordering::SeqCst) {
            drop(file);
            let _ = fs::remove_file(&temp_zip);
            return Err("Download cancelled by user.".to_string());
        }

        let n = reader
            .read(&mut buf)
            .map_err(|e| format!("Network read error: {e}"))?;
        if n == 0 {
            break;
        }

        file.write_all(&buf[..n])
            .map_err(|e| format!("Disk write error: {e}"))?;
        received += n as u64;
        send(FFmpegDownloadEvent::Progress { received, total });
    }
    drop(file);

    if cancel.load(Ordering::SeqCst) {
        let _ = fs::remove_file(&temp_zip);
        return Err("Download cancelled by user.".to_string());
    }

    send(FFmpegDownloadEvent::Status(
        "Extracting FFmpeg binaries...".to_string(),
    ));

    let extract_dir = data_dir.join("ffmpeg_temp");
    let _ = fs::remove_dir_all(&extract_dir);
    fs::create_dir_all(&extract_dir)
        .map_err(|e| format!("Failed to create extraction directory: {e}"))?;

    extract_zip_safely(&temp_zip, &extract_dir).map_err(|e| {
        let _ = fs::remove_file(&temp_zip);
        let _ = fs::remove_dir_all(&extract_dir);
        format!("Failed to extract FFmpeg archive: {e}")
    })?;
    let _ = fs::remove_file(&temp_zip);

    let unpacked_root = fs::read_dir(&extract_dir)
        .map_err(|e| format!("Failed to inspect extracted directory: {e}"))?
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .find(|p| p.is_dir())
        .ok_or_else(|| "Invalid directory layout in FFmpeg archive.".to_string())?;

    let target_dir = data_dir.join("ffmpeg");
    let _ = fs::remove_dir_all(&target_dir);

    fs::rename(&unpacked_root, &target_dir).map_err(|e| {
        let _ = fs::remove_dir_all(&extract_dir);
        format!("Could not move FFmpeg to target location: {e}")
    })?;
    let _ = fs::remove_dir_all(&extract_dir);

    detect_ffmpeg().ok_or_else(|| {
        "FFmpeg setup concluded, but binaries could not be validated.".to_string()
    })
}

fn extract_zip_safely(zip_path: &Path, dest_dir: &Path) -> io::Result<()> {
    let file = File::open(zip_path)?;
    let mut archive = zip::ZipArchive::new(file)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;

    for i in 0..archive.len() {
        let mut entry = archive
            .by_index(i)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        let Some(rel_path) = entry.enclosed_name() else {
            continue;
        };
        let out_path = dest_dir.join(rel_path);

        if entry.is_dir() {
            fs::create_dir_all(&out_path)?;
        } else {
            if let Some(parent) = out_path.parent() {
                fs::create_dir_all(parent)?;
            }
            let mut out_file = File::create(&out_path)?;
            io::copy(&mut entry, &mut out_file)?;
        }
    }

    Ok(())
}
