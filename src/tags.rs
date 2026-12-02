//! Editing a file's own tags (title, artist, BPM, key, cover…), so other apps see the change.

use lofty::config::WriteOptions;
use lofty::picture::{Picture, PictureType};
use lofty::prelude::*;
use lofty::tag::{ItemKey, Tag};
use std::path::{Path, PathBuf};

#[derive(Clone, Default, PartialEq, Debug)]
pub struct Fields {
    pub title: String,
    pub artist: String,
    pub album: String,
    pub album_artist: String,
    pub genre: String,
    pub year: String,
    pub bpm: String,
    pub key: String,
    pub comment: String,
}

#[derive(Clone, PartialEq, Debug)]
pub enum Cover {
    Keep,
    Set(PathBuf),
    Remove,
}

const KEYS: [ItemKey; 8] = [
    ItemKey::TrackTitle,
    ItemKey::TrackArtist,
    ItemKey::AlbumTitle,
    ItemKey::AlbumArtist,
    ItemKey::Genre,
    ItemKey::RecordingDate,
    ItemKey::InitialKey,
    ItemKey::Comment,
];

impl Fields {
    fn get_mut(&mut self, k: &ItemKey) -> &mut String {
        match k {
            ItemKey::TrackTitle => &mut self.title,
            ItemKey::TrackArtist => &mut self.artist,
            ItemKey::AlbumTitle => &mut self.album,
            ItemKey::AlbumArtist => &mut self.album_artist,
            ItemKey::Genre => &mut self.genre,
            ItemKey::RecordingDate => &mut self.year,
            ItemKey::InitialKey => &mut self.key,
            _ => &mut self.comment,
        }
    }
}

/// The file's current tags, and whether it has a cover. Errors when the format can't be tagged.
pub fn read(path: &Path) -> Result<(Fields, bool), String> {
    let file = lofty::read_from_path(path).map_err(|e| e.to_string())?;
    let mut f = Fields::default();
    let Some(tag) = file.primary_tag().or_else(|| file.first_tag()) else { return Ok((f, false)) };
    for k in KEYS {
        if let Some(v) = tag.get_string(k.clone()) {
            *f.get_mut(&k) = v.trim().to_string();
        }
    }
    if f.year.is_empty() {
        if let Some(y) = tag.get_string(ItemKey::Year) {
            f.year = y.to_string();
        }
    }
    f.bpm = tag.get_string(ItemKey::Bpm).or_else(|| tag.get_string(ItemKey::IntegerBpm)).unwrap_or("").trim().to_string();
    Ok((f, !tag.pictures().is_empty()))
}

/// Writes the fields into the file (empty = remove), and changes the cover if asked.
///
/// The edit is made on a copy beside the file; only when the copy reads back cleanly (tags and
/// audio) does it replace the original, so a failed write can never damage a track.
pub fn write(path: &Path, f: &Fields, cover: &Cover) -> Result<(), String> {
    let name = path.file_name().ok_or("No file name")?.to_string_lossy();
    // Hidden, and keeping the extension so the format is recognised.
    let tmp = path.with_file_name(format!(".otodori-edit-{name}"));
    let before = crate::analyze::audio_sig(path);
    std::fs::copy(path, &tmp).map_err(|e| e.to_string())?;
    let result = write_in_place(&tmp, f, cover).and_then(|()| {
        lofty::read_from_path(&tmp).map_err(|_| "The edited file didn't read back correctly. The original is unchanged.".to_string())?;
        if before.is_some() && crate::analyze::audio_sig(&tmp) != before {
            return Err("The edit would have changed the audio. The original is unchanged.".into());
        }
        Ok(())
    });
    match result {
        Ok(()) => std::fs::rename(&tmp, path).map_err(|e| {
            let _ = std::fs::remove_file(&tmp);
            e.to_string()
        }),
        Err(e) => {
            let _ = std::fs::remove_file(&tmp);
            Err(e)
        }
    }
}

fn write_in_place(path: &Path, f: &Fields, cover: &Cover) -> Result<(), String> {
    use lofty::tag::TagType;
    let mut file = lofty::read_from_path(path).map_err(|e| e.to_string())?;
    let primary = file.primary_tag_type();
    // WAV keeps tags twice: ID3 for most apps, RIFF INFO for the rest (and for Otodori's reader).
    let mut kinds = vec![primary];
    if file.file_type() == lofty::file::FileType::Wav && primary != TagType::RiffInfo {
        kinds.push(TagType::RiffInfo);
    }
    let picture = match cover {
        Cover::Set(img) => {
            let mut r = std::fs::File::open(img).map_err(|e| e.to_string())?;
            let mut p = Picture::from_reader(&mut r).map_err(|e| e.to_string())?;
            p.set_pic_type(PictureType::CoverFront);
            Some(p)
        }
        _ => None,
    };
    let bpm = f.bpm.trim().replace(',', ".");
    let bpm: Option<f32> = if bpm.is_empty() { None } else { Some(bpm.parse().map_err(|_| format!("“{bpm}” isn't a tempo"))?) };
    for (i, kind) in kinds.into_iter().enumerate() {
        if file.tag(kind).is_none() {
            file.insert_tag(Tag::new(kind));
        }
        let tag = file.tag_mut(kind).ok_or("This file can't hold tags")?;
        let mut f = f.clone();
        for k in KEYS {
            let v = f.get_mut(&k).trim().to_string();
            tag.remove_key(k.clone());
            if !v.is_empty() {
                tag.insert_text(k, v);
            }
        }
        tag.remove_key(ItemKey::Year);
        tag.remove_key(ItemKey::Bpm);
        tag.remove_key(ItemKey::IntegerBpm);
        if let Some(n) = bpm {
            // Whole BPM where the format only has an integer field (ID3 TBPM, MP4 tmpo), and the exact
            // value where it has a free one (Vorbis comments, MP4's iTunes BPM). Formats ignore what they can't hold.
            tag.insert_text(ItemKey::IntegerBpm, format!("{}", n.round() as u32));
            let exact = if n.fract() == 0.0 { format!("{n:.0}") } else { format!("{n:.2}") };
            tag.insert_text(ItemKey::Bpm, exact);
        }
        // Pictures live in the main tag only.
        if i == 0 && *cover != Cover::Keep {
            // One cover: replace whatever pictures were there (MP4 can't tell them apart anyway).
            while !tag.pictures().is_empty() {
                tag.remove_picture(0);
            }
            if let Some(p) = picture.clone() {
                tag.push_picture(p);
            }
        }
    }
    file.save_to_path(path, WriteOptions::default()).map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn m4a_variants() {
        let Some(src) = std::env::var_os("OTODORI_M4A") else { return };
        let src = PathBuf::from(src);
        let base = Fields { title: "T".into(), ..Default::default() };
        let cases: Vec<(&str, Fields, Cover)> = vec![
            ("noop", Fields::default(), Cover::Keep),
            ("title", base.clone(), Cover::Keep),
            ("key", Fields { key: "8A".into(), ..base.clone() }, Cover::Keep),
            ("bpmint", Fields { bpm: "128".into(), ..base.clone() }, Cover::Keep),
            ("bpmdec", Fields { bpm: "128.5".into(), ..base.clone() }, Cover::Keep),
            ("cover", base.clone(), Cover::Set(src.with_file_name("cover.jpg"))),
            ("uncover", base.clone(), Cover::Remove),
        ];
        // a plain read/save without edits
        let dst = src.with_file_name("v-plain.m4a");
        std::fs::copy(&src, &dst).unwrap();
        let f = lofty::read_from_path(&dst).unwrap();
        let r = f.save_to_path(&dst, WriteOptions::default());
        eprintln!("plain save {:?} reread {:?}", r, lofty::read_from_path(&dst).map(|_| ()).map_err(|e| e.to_string()));
        for (name, fields, cover) in cases {
            let dst = src.with_file_name(format!("v-{name}.m4a"));
            std::fs::copy(&src, &dst).unwrap();
            let w = write(&dst, &fields, &cover);
            let r = lofty::read_from_path(&dst).map(|_| ()).map_err(|e| format!("{e:?}"));
            eprintln!("{name}: write {:?} reread {:?}", w, r);
        }
    }

    /// Round-trips edits on copies of real files: OTODORI_TAG_TEST=dir with sample files.
    #[test]
    fn round_trip_on_samples() {
        let Some(dir) = std::env::var_os("OTODORI_TAG_TEST") else { return };
        for e in std::fs::read_dir(dir).unwrap().flatten() {
            let p = e.path();
            if p.extension().is_some_and(|x| x == "jpg") {
                continue;
            }
            let want = Fields {
                title: "Tëst Title 曲".into(),
                artist: "Artist X".into(),
                album: "Album Y".into(),
                album_artist: "AA".into(),
                genre: "Techno".into(),
                year: "2024".into(),
                bpm: if p.extension().is_some_and(|x| x == "flac") { "128".into() } else { "128.5".into() },
                key: "8A".into(),
                comment: "hi".into(),
            };
            let cover = p.with_file_name("cover.jpg");
            let res = write(&p, &want, &Cover::Set(cover));
            let got = read(&p);
            eprintln!("{}: write {:?} read {:?}", p.display(), res, got);
            assert!(res.is_ok());
            let (g, has) = got.unwrap();
            assert_eq!(g.title, want.title);
            assert_eq!(g.artist, want.artist);
            assert!((g.bpm.parse::<f32>().unwrap() - 128.5).abs() <= 0.5, "bpm {}", g.bpm);
            assert_eq!(g.key, "8A");
            assert!(has);
            // and the audio still decodes
            let m = crate::analyze::read_meta(&p);
            eprintln!("  symphonia sees title {:?} artist {:?}", m.title, m.artist);
            assert!(!m.title.is_empty());
        }
    }
}
