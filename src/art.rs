//! Cover art for the details panel: the picture embedded in the file or a cover image
//! beside it, and Apple Music motion artwork (square_animated_artwork.mp4) when the album
//! folder has it, played through ffmpeg.

use eframe::egui;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

/// Pixels per side for decoded art; the panel is at most ~480 px wide at 2× scale.
pub const SIZE: u32 = 480;

fn folder_file(path: &Path, pick: impl Fn(&str, &str) -> bool) -> Option<PathBuf> {
    let dir = path.parent()?;
    let mut found: Vec<PathBuf> = std::fs::read_dir(dir)
        .ok()?
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            let name = p.file_name().and_then(|n| n.to_str()).unwrap_or("");
            let stem = p.file_stem().and_then(|n| n.to_str()).unwrap_or("").to_lowercase();
            let ext = p.extension().and_then(|n| n.to_str()).unwrap_or("").to_lowercase();
            !name.starts_with("._") && pick(&stem, &ext)
        })
        .collect();
    found.sort();
    found.into_iter().next()
}

/// The still cover, square, decoded and ready to upload.
pub fn still(path: &Path) -> Option<egui::ColorImage> {
    let bytes = crate::analyze::embedded_art(path).or_else(|| {
        let f = folder_file(path, |stem, ext| {
            matches!(stem, "cover" | "folder" | "front" | "artwork" | "albumart" | "album") && matches!(ext, "jpg" | "jpeg" | "png")
        })?;
        std::fs::read(f).ok()
    })?;
    let img = image::load_from_memory(&bytes).ok()?;
    let img = img.resize_to_fill(SIZE, SIZE, image::imageops::FilterType::Triangle).to_rgba8();
    Some(egui::ColorImage::from_rgba_unmultiplied([img.width() as usize, img.height() as usize], img.as_raw()))
}

/// Apple Music motion artwork in the track's folder, if any.
pub fn motion_file(path: &Path) -> Option<PathBuf> {
    folder_file(path, |stem, ext| ext == "mp4" && (stem == "square_animated_artwork" || stem == "animated_artwork"))
}

/// Motion artwork playing in a background thread; the newest frame is picked up each repaint.
pub struct Motion {
    frame: Arc<Mutex<Option<egui::ColorImage>>>,
    stop: Arc<AtomicBool>,
    child: Arc<Mutex<Option<Child>>>,
}

impl Motion {
    pub fn start(video: PathBuf, ctx: egui::Context) -> Option<Motion> {
        let bin = crate::analyze::ffmpeg_bin()?;
        let frame = Arc::new(Mutex::new(None));
        let stop = Arc::new(AtomicBool::new(false));
        let child: Arc<Mutex<Option<Child>>> = Arc::new(Mutex::new(None));
        let (f2, s2, c2) = (frame.clone(), stop.clone(), child.clone());
        std::thread::spawn(move || {
            let side = SIZE as usize;
            let filter = format!("scale={SIZE}:{SIZE}:force_original_aspect_ratio=increase,crop={SIZE}:{SIZE},fps=24");
            let spawned = Command::new(bin)
                .args(["-v", "error", "-re", "-stream_loop", "-1", "-i"])
                .arg(&video)
                .args(["-an", "-vf", &filter, "-f", "rawvideo", "-pix_fmt", "rgba", "-"])
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .spawn();
            let Ok(mut proc) = spawned else { return };
            let Some(mut out) = proc.stdout.take() else { return };
            *c2.lock().unwrap_or_else(|e| e.into_inner()) = Some(proc);
            let mut buf = vec![0u8; side * side * 4];
            while !s2.load(Ordering::Relaxed) {
                if out.read_exact(&mut buf).is_err() {
                    break;
                }
                *f2.lock().unwrap_or_else(|e| e.into_inner()) = Some(egui::ColorImage::from_rgba_unmultiplied([side, side], &buf));
                ctx.request_repaint();
            }
        });
        Some(Motion { frame, stop, child })
    }

    /// The frame decoded since the last call, if any.
    pub fn take(&self) -> Option<egui::ColorImage> {
        self.frame.lock().unwrap_or_else(|e| e.into_inner()).take()
    }
}

impl Drop for Motion {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(mut c) = self.child.lock().unwrap_or_else(|e| e.into_inner()).take() {
            let _ = c.kill();
            let _ = c.wait();
        }
    }
}
