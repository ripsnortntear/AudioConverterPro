# Audio Converter Pro

A fast, standalone native Rust desktop utility (`egui` / `eframe` + FFmpeg) that extracts and converts **any file containing an audio stream** (video or audio) into clean, tagged `.mp3` files.

Part of the [Oldsmar Chaos Media Utilities Suite](https://www.oldsmarchaos.com/tools).

## Features

- **Any Audio or Video Input:** Drag and drop files or entire folders (including mapped network drives & UNC shares) — supports `MP4`, `MKV`, `WEBM`, `AVI`, `MOV`, `TS`, `FLAC`, `WAV`, `M4A`, `AAC`, `OGG`, `OPUS`, `WMA`, `AIFF`, `AC3`, `DTS`, `MKA`, and any other FFmpeg-readable container with an audio stream.
- **Parallel Multi-Core Batch Engine:** Convert multiple files simultaneously (configurable worker count) with live per-file status and overall progress.
- **MP3 Quality Presets (`libmp3lame`):**
  - **Insane (320 kbps CBR)** — maximum constant bitrate
  - **High VBR (V0 ~245 kbps)** — audiophile transparent VBR
  - **Standard (192 kbps CBR)** — balanced size and quality
  - **Compact (128 kbps CBR)** — smallest footprint
- **Metadata & Album Art Preservation:** Preserves ID3 tags (`-map_metadata 0`, ID3v2.3) and embedded cover art from audio sources automatically.
- **Optional Loudness Normalization:** EBU R128 (`loudnorm`) toggle for consistent volume across mixed clips.
- **Flexible Output:** Save right next to each source file or into a custom output directory, with Skip-Existing or Overwrite control.
- **Zero-Bloat Native Binary:** ~4.5 MB Windows installer, automatic 64-bit FFmpeg bootstrapping (reuses FFmpeg from Video Merger Pro / Video Trimmer Pro if already installed), persistent Light/Dark themes, and pure-Rust TLS GitHub auto-updater.

## Building from Source

```bash
cargo test
cargo build --release
```

## License

Released under the [GNU General Public License v3.0](LICENSE).
