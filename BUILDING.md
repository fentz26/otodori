# Building Otodori

Needs Rust 1.95 or newer.

    git clone https://github.com/fentz26/otodori
    cd otodori
    cargo run --release

Linux also needs: `libxkbcommon-dev libxcb-render0-dev libxcb-shape0-dev libxcb-xfixes0-dev libgtk-3-dev`.
DSD and Dolby Atmos (E-AC-3) files are decoded with FFmpeg, if it is installed.

Builds from source don't update themselves; update with `git pull` and build again.
