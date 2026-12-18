use serde::Deserialize;
use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::Path;
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::sync::Arc;
use std::thread;

pub const APP_VERSION: &str = env!("CARGO_PKG_VERSION");
pub const REPO_PATH: &str = "ripsnortntear/AudioConverterPro";

#[derive(Debug, Clone)]
pub struct UpdateInfo {
    pub version: String,
    pub release_notes: String,
    pub download_url: String,
    pub asset_name: String,
}

#[derive(Debug, Clone)]
pub enum UpdateCheckResult {
    Available(UpdateInfo),
    UpToDate(String),
    Failed(String),
}

#[derive(Debug, Clone)]
pub enum UpdateDownloadEvent {
    Progress { received: u64, total: u64 },
    Finished(Result<String, String>),
}

pub struct UpdateDownloadHandle {
    pub rx: Receiver<UpdateDownloadEvent>,
    cancel_flag: Arc<AtomicBool>,
}

impl UpdateDownloadHandle {
    pub fn cancel(&self) {
        self.cancel_flag.store(true, Ordering::SeqCst);
    }
}

#[derive(Deserialize)]
struct GitHubRelease {
    tag_name: String,
    body: Option<String>,
    assets: Vec<GitHubAsset>,
}

#[derive(Deserialize)]
struct GitHubAsset {
    name: String,
    browser_download_url: String,
}

pub fn is_newer_version(latest_tag: &str, current_tag: &str) -> bool {
    let parse = |s: &str| -> [u32; 3] {
        let trimmed = s.trim().trim_start_matches(['v', 'V']);
        let mut parts = [0u32; 3];
        for (i, seg) in trimmed.split('.').take(3).enumerate() {
            let digits: String = seg.chars().take_while(|c| c.is_ascii_digit()).collect();
            parts[i] = digits.parse().unwrap_or(0);
        }
        parts
    };

    parse(latest_tag) > parse(current_tag)
}

pub fn check_for_updates(manual: bool, ctx: egui::Context) -> Receiver<(bool, UpdateCheckResult)> {
    let (tx, rx) = mpsc::channel();

    thread::spawn(move || {
        let url = format!("https://api.github.com/repos/{REPO_PATH}/releases/latest");
        let outcome = match ureq::get(&url)
            .set("User-Agent", "AudioConverterPro-App")
            .set("Accept", "application/vnd.github+json")
            .call()
        {
            Ok(resp) => match resp.into_json::<GitHubRelease>() {
                Ok(release) => {
                    let exe_asset = release
                        .assets
                        .into_iter()
                        .find(|a| a.name.to_ascii_lowercase().ends_with(".exe"));

                    if let Some(asset) = exe_asset {
                        if is_newer_version(&release.tag_name, APP_VERSION) {
                            UpdateCheckResult::Available(UpdateInfo {
                                version: release.tag_name,
                                release_notes: release.body.unwrap_or_default(),
                                download_url: asset.browser_download_url,
                                asset_name: asset.name,
                            })
                        } else {
                            UpdateCheckResult::UpToDate(APP_VERSION.to_string())
                        }
                    } else {
                        UpdateCheckResult::UpToDate(APP_VERSION.to_string())
                    }
                }
                Err(e) => UpdateCheckResult::Failed(format!("Malformed response from GitHub API: {e}")),
            },
            Err(e) => UpdateCheckResult::Failed(format!("{e}")),
        };

        let _ = tx.send((manual, outcome));
        ctx.request_repaint();
    });

    rx
}

pub fn start_update_download(
    download_url: String,
    suggested_name: String,
    ctx: egui::Context,
) -> UpdateDownloadHandle {
    let (tx, rx) = mpsc::channel();
    let cancel_flag = Arc::new(AtomicBool::new(false));
    let cancel_clone = Arc::clone(&cancel_flag);

    thread::spawn(move || {
        let send = |evt: UpdateDownloadEvent| {
            let _ = tx.send(evt);
            ctx.request_repaint();
        };

        let result = download_installer(&download_url, &suggested_name, &cancel_clone, &send);
        send(UpdateDownloadEvent::Finished(result));
    });

    UpdateDownloadHandle { rx, cancel_flag }
}

fn sanitize_filename(name: &str) -> String {
    let base = Path::new(name)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("");
    let cleaned: String = base
        .chars()
        .map(|c| match c {
            '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|' => '_',
            _ => c,
        })
        .collect();
    if cleaned.is_empty() {
        "AudioConverterPro_Setup.exe".to_string()
    } else {
        cleaned
    }
}

fn download_installer<F>(
    download_url: &str,
    suggested_name: &str,
    cancel: &AtomicBool,
    send: &F,
) -> Result<String, String>
where
    F: Fn(UpdateDownloadEvent),
{
    if !download_url.to_ascii_lowercase().starts_with("https://") {
        return Err("Refusing to download update from non-HTTPS URL.".to_string());
    }

    let safe_name = sanitize_filename(suggested_name);
    let dest_path = std::env::temp_dir().join(safe_name);

    let resp = ureq::get(download_url)
        .set("User-Agent", "VideoMergerPro-Updater")
        .call()
        .map_err(|e| format!("Download failed: {e}"))?;

    let total: u64 = resp
        .header("Content-Length")
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);

    let mut reader = resp.into_reader();
    let mut file = File::create(&dest_path)
        .map_err(|e| format!("Could not open temporary installer path: {e}"))?;

    let mut buf = [0u8; 64 * 1024];
    let mut received: u64 = 0;

    loop {
        if cancel.load(Ordering::SeqCst) {
            drop(file);
            let _ = fs::remove_file(&dest_path);
            return Err("Update download cancelled.".to_string());
        }

        let n = reader
            .read(&mut buf)
            .map_err(|e| format!("Download failed: {e}"))?;
        if n == 0 {
            break;
        }

        file.write_all(&buf[..n])
            .map_err(|e| format!("Failed writing installer: {e}"))?;
        received += n as u64;
        send(UpdateDownloadEvent::Progress { received, total });
    }
    drop(file);

    Ok(dest_path.to_string_lossy().to_string())
}

pub fn launch_installer_and_exit(installer_path: &str) -> Result<(), String> {
    Command::new(installer_path)
        .args([
            "/VERYSILENT",
            "/SUPPRESSMSGBOXES",
            "/NORESTART",
            "/CLOSEAPPLICATIONS",
            "/SP-",
        ])
        .spawn()
        .map_err(|e| format!("Failed to launch installer: {e}"))?;
    std::process::exit(0);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compares_semver_tags() {
        assert!(is_newer_version("2.0.0", "1.1.2"));
        assert!(is_newer_version("v2.0.1", "2.0.0"));
        assert!(!is_newer_version("2.0.0", "2.0.0"));
        assert!(!is_newer_version("1.1.2", "2.0.0"));
    }

    #[test]
    fn sanitizes_untrusted_filenames() {
        assert_eq!(sanitize_filename("../../evil.exe"), "evil.exe");
        assert_eq!(sanitize_filename(""), "AudioConverterPro_Setup.exe");
    }
}
