use crate::audio_engine::{
    format_bytes, format_duration, is_likely_media_file, probe_media, start_batch_conversion,
    ConversionOptions, ConvertEvent, ConvertHandle, FileStatus, Mp3Quality, OutputMode, QueueItem,
};
use crate::ffmpeg_manager::{
    app_data_dir, detect_ffmpeg, start_ffmpeg_download, FFmpegDownloadEvent, FFmpegDownloadHandle,
    FFmpegPaths,
};
use crate::updater::{
    check_for_updates, launch_installer_and_exit, start_update_download, UpdateCheckResult,
    UpdateDownloadEvent, UpdateDownloadHandle, UpdateInfo, APP_VERSION,
};
use eframe::egui;
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::fs;
use std::path::PathBuf;
use std::sync::mpsc::Receiver;
use std::thread;
use walkdir::WalkDir;

#[derive(Serialize, Deserialize)]
struct PersistedSettings {
    dark_mode: bool,
    quality: Mp3Quality,
    workers: usize,
    preserve_metadata: bool,
    loudnorm: bool,
    overwrite: bool,
    custom_output_dir: Option<String>,
}

impl Default for PersistedSettings {
    fn default() -> Self {
        let def = ConversionOptions::default();
        Self {
            dark_mode: true,
            quality: def.quality,
            workers: def.workers,
            preserve_metadata: def.preserve_metadata,
            loudnorm: def.loudnorm,
            overwrite: def.overwrite,
            custom_output_dir: None,
        }
    }
}

pub struct AudioConverterApp {
    dark_mode: bool,
    options: ConversionOptions,
    use_custom_output: bool,
    custom_output_dir: PathBuf,

    ffmpeg: Option<FFmpegPaths>,
    ffmpeg_dl: Option<FFmpegDownloadHandle>,
    ffmpeg_status: String,
    ffmpeg_progress: f32,

    items: Vec<QueueItem>,
    next_id: u64,
    converting: Option<ConvertHandle>,
    total_batch: usize,
    finished_batch: usize,
    status_banner: String,

    update_rx: Option<Receiver<(bool, UpdateCheckResult)>>,
    update_available: Option<UpdateInfo>,
    update_dl: Option<UpdateDownloadHandle>,
    update_dl_progress: f32,
    update_notice: Option<String>,
}

impl AudioConverterApp {
    pub fn new(cc: &eframe::CreationContext<'_>) -> Self {
        let saved = load_settings();
        apply_theme(&cc.egui_ctx, saved.dark_mode);

        let ffmpeg = detect_ffmpeg();
        let ffmpeg_status = if ffmpeg.is_some() {
            "FFmpeg ready".to_string()
        } else {
            "FFmpeg not found — click Download FFmpeg to install automatically.".to_string()
        };

        let (use_custom_output, custom_output_dir, output_mode) = match saved.custom_output_dir {
            Some(ref s) if !s.is_empty() => {
                let p = PathBuf::from(s);
                (true, p.clone(), OutputMode::CustomFolder(p))
            }
            _ => (false, PathBuf::new(), OutputMode::SameFolder),
        };

        let options = ConversionOptions {
            quality: saved.quality,
            workers: saved.workers.max(1),
            preserve_metadata: saved.preserve_metadata,
            loudnorm: saved.loudnorm,
            overwrite: saved.overwrite,
            output_mode,
        };

        let update_rx = Some(check_for_updates(false, cc.egui_ctx.clone()));

        Self {
            dark_mode: saved.dark_mode,
            options,
            use_custom_output,
            custom_output_dir,
            ffmpeg,
            ffmpeg_dl: None,
            ffmpeg_status,
            ffmpeg_progress: 0.0,
            items: Vec::new(),
            next_id: 1,
            converting: None,
            total_batch: 0,
            finished_batch: 0,
            status_banner: "Drop any audio or video files (or folders) below to convert to MP3."
                .into(),
            update_rx,
            update_available: None,
            update_dl: None,
            update_dl_progress: 0.0,
            update_notice: None,
        }
    }

    fn save_current_settings(&self) {
        let s = PersistedSettings {
            dark_mode: self.dark_mode,
            quality: self.options.quality,
            workers: self.options.workers,
            preserve_metadata: self.options.preserve_metadata,
            loudnorm: self.options.loudnorm,
            overwrite: self.options.overwrite,
            custom_output_dir: if self.use_custom_output && !self.custom_output_dir.as_os_str().is_empty() {
                Some(self.custom_output_dir.to_string_lossy().into_owned())
            } else {
                None
            },
        };
        save_settings(&s);
    }

    fn add_paths(&mut self, paths: Vec<PathBuf>) {
        let Some(ref ff) = self.ffmpeg else {
            self.status_banner =
                "Install FFmpeg first so Audio Converter Pro can probe and convert files.".into();
            return;
        };

        let existing: HashSet<PathBuf> = self.items.iter().map(|i| i.input_path.clone()).collect();
        let mut to_add = Vec::new();

        for path in paths {
            if path.is_dir() {
                for entry in WalkDir::new(&path)
                    .follow_links(false)
                    .into_iter()
                    .filter_map(|e| e.ok())
                {
                    let p = entry.path().to_path_buf();
                    if p.is_file() && is_likely_media_file(&p) && !existing.contains(&p) {
                        to_add.push(p);
                    }
                }
            } else if path.is_file() && !existing.contains(&path) {
                to_add.push(path);
            }
        }

        let mut added = 0usize;
        let mut no_audio = 0usize;
        for p in to_add {
            let probe = probe_media(&ff.ffprobe, &p);
            let status = if probe.has_audio {
                added += 1;
                FileStatus::Ready
            } else {
                no_audio += 1;
                FileStatus::NoAudio
            };
            let id = self.next_id;
            self.next_id += 1;
            self.items.push(QueueItem {
                id,
                input_path: p,
                probe,
                status,
            });
        }

        if added > 0 || no_audio > 0 {
            self.status_banner = format!(
                "Added {added} file(s) with audio{}.",
                if no_audio > 0 {
                    format!(" ({no_audio} had no audio stream)")
                } else {
                    String::new()
                }
            );
        }
    }

    fn start_conversion(&mut self, ctx: &egui::Context) {
        let Some(ref ff) = self.ffmpeg else {
            return;
        };
        let pending: Vec<QueueItem> = self
            .items
            .iter()
            .filter(|i| matches!(i.status, FileStatus::Ready | FileStatus::Failed(_)))
            .cloned()
            .collect();

        if pending.is_empty() {
            self.status_banner = "No ready files in queue to convert.".into();
            return;
        }

        self.options.output_mode =
            if self.use_custom_output && !self.custom_output_dir.as_os_str().is_empty() {
                OutputMode::CustomFolder(self.custom_output_dir.clone())
            } else {
                OutputMode::SameFolder
            };
        self.save_current_settings();

        self.total_batch = pending.len();
        self.finished_batch = 0;
        self.status_banner = format!(
            "Converting {} file(s) using {} worker(s)...",
            self.total_batch, self.options.workers
        );
        self.converting = Some(start_batch_conversion(
            ff.ffmpeg.clone(),
            pending,
            self.options.clone(),
            ctx.clone(),
        ));
    }

    fn poll_background_tasks(&mut self) {
        // 1. FFmpeg download
        if let Some(ref handle) = self.ffmpeg_dl {
            let mut finished = false;
            while let Ok(evt) = handle.rx.try_recv() {
                match evt {
                    FFmpegDownloadEvent::Status(s) => self.ffmpeg_status = s,
                    FFmpegDownloadEvent::Progress { received, total } => {
                        self.ffmpeg_progress = if total > 0 {
                            (received as f32 / total as f32).clamp(0.0, 1.0)
                        } else {
                            0.0
                        };
                    }
                    FFmpegDownloadEvent::Finished(Ok(paths)) => {
                        self.ffmpeg = Some(paths);
                        self.ffmpeg_status = "FFmpeg installed and ready!".into();
                        self.ffmpeg_progress = 1.0;
                        finished = true;
                    }
                    FFmpegDownloadEvent::Finished(Err(e)) => {
                        self.ffmpeg_status = format!("FFmpeg download failed: {e}");
                        finished = true;
                    }
                }
            }
            if finished {
                self.ffmpeg_dl = None;
            }
        }

        // 2. Conversion events
        if let Some(ref handle) = self.converting {
            let mut batch_done = false;
            while let Ok(evt) = handle.rx.try_recv() {
                match evt {
                    ConvertEvent::ItemStarted(id) => {
                        if let Some(it) = self.items.iter_mut().find(|i| i.id == id) {
                            it.status = FileStatus::Converting;
                        }
                    }
                    ConvertEvent::ItemFinished { id, status } => {
                        if let Some(it) = self.items.iter_mut().find(|i| i.id == id) {
                            it.status = status;
                        }
                        self.finished_batch += 1;
                    }
                    ConvertEvent::BatchFinished {
                        done,
                        skipped,
                        failed,
                        cancelled,
                    } => {
                        self.status_banner = if cancelled {
                            format!("Cancelled — {done} converted, {skipped} skipped, {failed} failed.")
                        } else {
                            format!("Complete — {done} converted to MP3, {skipped} skipped, {failed} failed.")
                        };
                        batch_done = true;
                    }
                }
            }
            if batch_done {
                self.converting = None;
            }
        }

        // 3. Update checks
        if let Some(ref rx) = self.update_rx {
            if let Ok((manual, res)) = rx.try_recv() {
                match res {
                    UpdateCheckResult::Available(info) => {
                        self.update_available = Some(info);
                    }
                    UpdateCheckResult::UpToDate(v) => {
                        if manual {
                            self.update_notice = Some(format!("You are on the latest version (v{v})."));
                        }
                    }
                    UpdateCheckResult::Failed(e) => {
                        if manual {
                            self.update_notice = Some(format!("Update check failed: {e}"));
                        }
                    }
                }
                self.update_rx = None;
            }
        }

        // 4. Update download
        if let Some(ref handle) = self.update_dl {
            let mut done = false;
            while let Ok(evt) = handle.rx.try_recv() {
                match evt {
                    UpdateDownloadEvent::Progress { received, total } => {
                        self.update_dl_progress = if total > 0 {
                            (received as f32 / total as f32).clamp(0.0, 1.0)
                        } else {
                            0.0
                        };
                    }
                    UpdateDownloadEvent::Finished(Ok(installer_path)) => {
                        if let Err(e) = launch_installer_and_exit(&installer_path) {
                            self.update_notice = Some(format!("Failed to launch installer: {e}"));
                        }
                        done = true;
                    }
                    UpdateDownloadEvent::Finished(Err(e)) => {
                        self.update_notice = Some(format!("Update download failed: {e}"));
                        done = true;
                    }
                }
            }
            if done {
                self.update_dl = None;
            }
        }
    }
}

impl eframe::App for AudioConverterApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.poll_background_tasks();

        // Handle drag-and-drop files/folders
        if self.converting.is_none() {
            let dropped: Vec<PathBuf> = ctx.input(|i| {
                i.raw
                    .dropped_files
                    .iter()
                    .filter_map(|f| f.path.clone())
                    .collect()
            });
            if !dropped.is_empty() {
                self.add_paths(dropped);
            }
        }

        // Top Bar
        egui::TopBottomPanel::top("top_bar").show(ctx, |ui| {
            ui.add_space(6.0);
            ui.horizontal(|ui| {
                ui.heading("🎵 Audio Converter Pro");
                ui.label(
                    egui::RichText::new(format!("v{APP_VERSION}"))
                        .small()
                        .color(egui::Color32::from_rgb(100, 180, 255)),
                );

                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let theme_label = if self.dark_mode { "☀ Light" } else { "🌙 Dark" };
                    if ui.button(theme_label).clicked() {
                        self.dark_mode = !self.dark_mode;
                        apply_theme(ctx, self.dark_mode);
                        self.save_current_settings();
                    }
                    if ui.button("Check Updates").clicked() && self.update_rx.is_none() {
                        self.update_notice = Some("Checking GitHub releases...".into());
                        self.update_rx = Some(check_for_updates(true, ctx.clone()));
                    }
                });
            });
            ui.add_space(6.0);
        });

        // Bottom Bar
        egui::TopBottomPanel::bottom("bottom_bar").show(ctx, |ui| {
            ui.add_space(6.0);
            ui.horizontal(|ui| {
                if let Some(ref handle) = self.converting {
                    let frac = if self.total_batch > 0 {
                        self.finished_batch as f32 / self.total_batch as f32
                    } else {
                        0.0
                    };
                    ui.add(
                        egui::ProgressBar::new(frac)
                            .text(format!(
                                "{}/{} files",
                                self.finished_batch, self.total_batch
                            ))
                            .desired_width(240.0),
                    );
                    if ui.button("⏹ Cancel").clicked() {
                        handle.cancel();
                    }
                } else {
                    let ready_count = self
                        .items
                        .iter()
                        .filter(|i| matches!(i.status, FileStatus::Ready | FileStatus::Failed(_)))
                        .count();
                    let can_start = self.ffmpeg.is_some() && ready_count > 0;
                    if ui
                        .add_enabled(
                            can_start,
                            egui::Button::new(format!("▶ Convert {ready_count} File(s) to MP3")),
                        )
                        .clicked()
                    {
                        self.start_conversion(ctx);
                    }
                }

                ui.separator();
                ui.label(&self.status_banner);
            });
            ui.add_space(6.0);
        });

        // Main Central Panel
        egui::CentralPanel::default().show(ctx, |ui| {
            // FFmpeg Bootstrap Banner if missing
            if self.ffmpeg.is_none() {
                egui::Frame::group(ui.style()).show(ui, |ui| {
                    ui.horizontal(|ui| {
                        ui.label(
                            egui::RichText::new(&self.ffmpeg_status)
                                .color(egui::Color32::from_rgb(255, 190, 80)),
                        );
                        if self.ffmpeg_dl.is_none() {
                            if ui.button("⬇ Download FFmpeg (64-bit)").clicked() {
                                self.ffmpeg_dl = Some(start_ffmpeg_download(ctx.clone()));
                            }
                        } else {
                            ui.add(
                                egui::ProgressBar::new(self.ffmpeg_progress)
                                    .show_percentage()
                                    .desired_width(180.0),
                            );
                        }
                    });
                });
                ui.add_space(6.0);
            }

            if let Some(ref notice) = self.update_notice.clone() {
                ui.horizontal(|ui| {
                    ui.label(notice);
                    if ui.small_button("Dismiss").clicked() {
                        self.update_notice = None;
                    }
                });
                ui.add_space(4.0);
            }

            // Settings Panel
            let busy = self.converting.is_some();
            egui::Frame::group(ui.style()).show(ui, |ui| {
                ui.add_enabled_ui(!busy, |ui| {
                    ui.horizontal_wrapped(|ui| {
                        ui.label("MP3 Quality:");
                        egui::ComboBox::from_id_salt("mp3_quality")
                            .selected_text(self.options.quality.label())
                            .show_ui(ui, |ui| {
                                for q in Mp3Quality::ALL {
                                    if ui
                                        .selectable_value(&mut self.options.quality, q, q.label())
                                        .changed()
                                    {
                                        self.save_current_settings();
                                    }
                                }
                            });

                        ui.separator();
                        let max_cores = thread::available_parallelism()
                            .map(|n| n.get())
                            .unwrap_or(8)
                            .clamp(1, 16);
                        ui.label("Parallel Workers:");
                        if ui
                            .add(egui::Slider::new(&mut self.options.workers, 1..=max_cores))
                            .changed()
                        {
                            self.save_current_settings();
                        }
                    });

                    ui.add_space(4.0);
                    ui.horizontal_wrapped(|ui| {
                        if ui
                            .checkbox(
                                &mut self.options.preserve_metadata,
                                "Preserve ID3 Tags & Cover Art",
                            )
                            .changed()
                        {
                            self.save_current_settings();
                        }
                        if ui
                            .checkbox(&mut self.options.loudnorm, "Loudness Normalize (EBU R128)")
                            .changed()
                        {
                            self.save_current_settings();
                        }
                        if ui
                            .checkbox(&mut self.options.overwrite, "Overwrite Existing .mp3")
                            .changed()
                        {
                            self.save_current_settings();
                        }
                    });

                    ui.add_space(4.0);
                    ui.horizontal(|ui| {
                        ui.label("Output:");
                        if ui
                            .radio_value(&mut self.use_custom_output, false, "Same folder as source")
                            .changed()
                        {
                            self.save_current_settings();
                        }
                        if ui
                            .radio_value(&mut self.use_custom_output, true, "Custom folder:")
                            .changed()
                        {
                            self.save_current_settings();
                        }
                        if self.use_custom_output {
                            let label = if self.custom_output_dir.as_os_str().is_empty() {
                                "(none selected)".to_string()
                            } else {
                                self.custom_output_dir.to_string_lossy().into_owned()
                            };
                            ui.monospace(label);
                            if ui.button("Browse...").clicked() {
                                if let Some(dir) = rfd::FileDialog::new().pick_folder() {
                                    self.custom_output_dir = dir;
                                    self.save_current_settings();
                                }
                            }
                        }
                    });
                });
            });

            ui.add_space(8.0);

            // Queue Action Buttons
            ui.add_enabled_ui(!busy, |ui| {
                ui.horizontal(|ui| {
                    if ui.button("➕ Add Files").clicked() {
                        if let Some(files) = rfd::FileDialog::new().pick_files() {
                            self.add_paths(files);
                        }
                    }
                    if ui.button("📁 Add Folder").clicked() {
                        if let Some(dir) = rfd::FileDialog::new().pick_folder() {
                            self.add_paths(vec![dir]);
                        }
                    }
                    ui.separator();
                    if ui.button("Clear Done").clicked() {
                        self.items
                            .retain(|i| !matches!(i.status, FileStatus::Done(_) | FileStatus::Skipped(_)));
                    }
                    if ui.button("Clear All").clicked() {
                        self.items.clear();
                    }
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        let total_size: u64 = self.items.iter().map(|i| i.probe.file_size).sum();
                        ui.label(format!(
                            "{} item(s) · {}",
                            self.items.len(),
                            format_bytes(total_size)
                        ));
                    });
                });
            });

            ui.add_space(6.0);

            // Queue Table
            let mut remove_id: Option<u64> = None;
            egui::ScrollArea::vertical()
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    if self.items.is_empty() {
                        ui.vertical_centered(|ui| {
                            ui.add_space(70.0);
                            ui.heading("Drop Any Audio or Video Files Here");
                            ui.label(
                                "MP4, MKV, WEBM, MOV, AVI, FLAC, WAV, M4A, OGG, OPUS, WMA, TS, or entire folders",
                            );
                        });
                        return;
                    }

                    egui::Grid::new("audio_queue_grid")
                        .striped(true)
                        .num_columns(6)
                        .min_col_width(60.0)
                        .show(ui, |ui| {
                            ui.strong("File");
                            ui.strong("Audio Stream");
                            ui.strong("Duration");
                            ui.strong("Size");
                            ui.strong("Status");
                            ui.strong("");
                            ui.end_row();

                            for item in &self.items {
                                let name = item
                                    .input_path
                                    .file_name()
                                    .and_then(|s| s.to_str())
                                    .unwrap_or("unknown");
                                ui.label(name).on_hover_text(item.input_path.to_string_lossy());

                                if item.probe.has_audio {
                                    let sr = if item.probe.sample_rate.is_empty() {
                                        String::new()
                                    } else {
                                        format!(" {}Hz", item.probe.sample_rate)
                                    };
                                    let art = if item.probe.has_cover_art { " 🖼" } else { "" };
                                    ui.monospace(format!(
                                        "{}{} {}ch{}",
                                        item.probe.audio_codec, sr, item.probe.channels, art
                                    ));
                                } else {
                                    ui.label("—");
                                }

                                ui.monospace(format_duration(item.probe.duration_secs));
                                ui.monospace(format_bytes(item.probe.file_size));

                                match &item.status {
                                    FileStatus::Ready => {
                                        ui.label("Queued");
                                    }
                                    FileStatus::NoAudio => {
                                        ui.colored_label(
                                            egui::Color32::from_rgb(230, 150, 60),
                                            "No audio stream",
                                        );
                                    }
                                    FileStatus::Converting => {
                                        ui.colored_label(
                                            egui::Color32::from_rgb(80, 180, 255),
                                            "Converting...",
                                        );
                                    }
                                    FileStatus::Done(out) => {
                                        ui.colored_label(
                                            egui::Color32::from_rgb(60, 210, 130),
                                            "✔ Done",
                                        )
                                        .on_hover_text(out.to_string_lossy());
                                    }
                                    FileStatus::Skipped(msg) => {
                                        ui.colored_label(
                                            egui::Color32::from_rgb(180, 180, 180),
                                            format!("Skipped: {msg}"),
                                        );
                                    }
                                    FileStatus::Failed(err) => {
                                        ui.colored_label(
                                            egui::Color32::from_rgb(240, 80, 80),
                                            "✖ Failed",
                                        )
                                        .on_hover_text(err);
                                    }
                                }

                                if !busy && ui.small_button("✖").clicked() {
                                    remove_id = Some(item.id);
                                } else if busy {
                                    ui.label("");
                                }
                                ui.end_row();
                            }
                        });
                });

            if let Some(id) = remove_id {
                self.items.retain(|i| i.id != id);
            }
        });

        // Update Modal
        if let Some(info) = self.update_available.clone() {
            egui::Window::new(format!("Update Available: {}", info.version))
                .collapsible(false)
                .resizable(false)
                .show(ctx, |ui| {
                    ui.label(format!(
                        "Audio Converter Pro {} is available (current: v{APP_VERSION}).",
                        info.version
                    ));
                    if !info.release_notes.is_empty() {
                        ui.add_space(6.0);
                        egui::ScrollArea::vertical()
                            .max_height(140.0)
                            .show(ui, |ui| {
                                ui.label(&info.release_notes);
                            });
                    }
                    ui.add_space(8.0);
                    if self.update_dl.is_some() {
                        ui.add(
                            egui::ProgressBar::new(self.update_dl_progress).show_percentage(),
                        );
                    } else {
                        ui.horizontal(|ui| {
                            if ui.button("Download & Install").clicked() {
                                self.update_dl = Some(start_update_download(
                                    info.download_url.clone(),
                                    info.asset_name.clone(),
                                    ctx.clone(),
                                ));
                            }
                            if ui.button("Later").clicked() {
                                self.update_available = None;
                            }
                        });
                    }
                });
        }
    }
}

fn apply_theme(ctx: &egui::Context, dark: bool) {
    if dark {
        ctx.set_visuals(egui::Visuals::dark());
    } else {
        ctx.set_visuals(egui::Visuals::light());
    }
    ctx.style_mut(|s| {
        s.interaction.selectable_labels = false;
    });
}

fn settings_file() -> Option<PathBuf> {
    app_data_dir().map(|d| d.join("settings.json"))
}

fn load_settings() -> PersistedSettings {
    settings_file()
        .and_then(|p| fs::read_to_string(p).ok())
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

fn save_settings(settings: &PersistedSettings) {
    if let Some(path) = settings_file() {
        if let Some(parent) = path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        if let Ok(json) = serde_json::to_string_pretty(settings) {
            let _ = fs::write(path, json);
        }
    }
}
