<p align="center">
  <img src="assets/icon.png" width="128" alt="Otodori icon">
</p>

<h1 align="center">Otodori | song checker</h1>

<p align="center">
  Drag in your tracks and see their <b>BPM, key, Camelot</b> and <b>audio quality</b> at a glance.<br>
  Built for DJs who want a quick check before a set. Runs on macOS, Windows and Linux.
</p>

---

## What it does

- **Tempo and key**: BPM, musical key, and Camelot or Open Key for every track.
- **Quality**: Lossy, Lossless, Hi-Res, DSD and Dolby Atmos badges, with codec, sample rate,
  bit depth, channel layout (for example `5.1 bed + 16 obj` for Atmos) and bitrate.
- **Formats**: `.mp3`, `.m4a` / `.mp4` (AAC, ALAC, Dolby Atmos E-AC-3 JOC), `.flac`, `.wav`
  (including Atmos ADM masters), `.aiff`, `.ogg`, `.opus`, `.dsf` / `.dff` (DSD) and more.
- **Mixing help**: right-click a track and choose **Find songs that mix with this** to list tracks
  within a tempo range (including half and double time) in a compatible key. A tab-wide speed
  control shows BPM and key as they would sound sped up or slowed down, with optional key lock.
- **Organising**: tabs (dropping a folder opens it as a tab), colours, stars, 1–5 star ratings and
  your own tags. Search ignores accents, so `cay mau den` finds *Cây Màu Đen*.
- **Columns**: sort, show, hide and drag columns into any order. Columns include size, year, genre,
  folder and more.
- **Text in any language**: Japanese, Chinese, Korean, Vietnamese, Spanish, French and others.
  Tags written in old Shift-JIS, GBK or Big5 encodings are repaired.
- **Fast on the second look**: results are cached, so files that haven't changed open instantly.
- **Updates itself** from GitHub releases. You can turn this off in Settings.

Otodori never writes to your audio files. Stars, ratings and tags are stored in its own data folder.

## Install

Download the build for your system from the [latest release](https://github.com/fentz26/otodori/releases/latest):

| System | File |
| --- | --- |
| macOS (Apple silicon) | `Otodori-…-macos-arm64.zip` |
| macOS (Intel) | `Otodori-…-macos-x64.zip` |
| Windows | `otodori-…-windows-x64.zip` |
| Linux | `otodori-…-linux-x64.tar.gz` |

The builds aren't code-signed yet. On macOS, right-click **Otodori.app** and choose **Open** the
first time. On Windows, choose **More info → Run anyway** in SmartScreen.

DSD (`.dsf` / `.dff`) and E-AC-3 (Dolby Atmos `.mp4`) are decoded through
[FFmpeg](https://ffmpeg.org/), so install it if you need those formats:
`brew install ffmpeg` on macOS, `winget install ffmpeg` on Windows, or your Linux package manager.

## Build from source

Requires Rust 1.95 or newer.

```sh
git clone https://github.com/fentz26/otodori
cd otodori
cargo run --release
```

On Linux, install the windowing libraries first, for example on Debian or Ubuntu:

```sh
sudo apt install libxkbcommon-dev libxcb-render0-dev libxcb-shape0-dev libxcb-xfixes0-dev libgtk-3-dev
```

There is also a command-line mode:

```sh
otodori song.flac some-folder/        # prints BPM, key, Camelot, length and quality
otodori --gui some-folder/            # opens the window with these files loaded
```

## How it works

- **Decoding**: [Symphonia](https://github.com/pdeljanov/Symphonia), a pure-Rust decoder, with
  FFmpeg as a fallback for DSD and E-AC-3.
- **Tempo**: spectral-flux onset envelope, then autocorrelation and a comb filter.
- **Key**: a chroma profile matched against the Krumhansl–Kessler key profiles.
- **Interface**: [egui](https://github.com/emilk/egui).

## Versioning

Otodori uses calendar versioning, `YY.MINOR.PATCH`: `26.1.0` is the first release of 2026.

## License

[GNU Affero General Public License v3.0 or later](LICENSE).
