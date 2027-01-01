//! Local folders: walk the folder and read tags from every audio file.

use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use anyhow::{Result, bail};
use lofty::file::{AudioFile as _, TaggedFileExt as _};
use lofty::tag::{Accessor as _, ItemKey};

use crate::library::{Locator, Track, parse_gain, parse_r128};

const EXTENSIONS: [&str; 10] = ["mp3", "flac", "ogg", "oga", "opus", "m4a", "aac", "wav", "aiff", "wv"];

pub fn is_audio(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| EXTENSIONS.contains(&e.to_lowercase().as_str()))
}

/// Every audio file under `root`, following directories but not symlink loops.
fn audio_files(root: &Path) -> Vec<PathBuf> {
    let mut files = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    let mut seen = std::collections::HashSet::new();
    while let Some(dir) = stack.pop() {
        // Canonical paths guard against symlink cycles.
        let Ok(real) = dir.canonicalize() else { continue };
        if !seen.insert(real) {
            continue;
        }
        let Ok(entries) = std::fs::read_dir(&dir) else { continue };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
            } else if is_audio(&path) {
                files.push(path);
            }
        }
    }
    files.sort();
    files
}

pub fn scan(source_id: &str, root: &Path) -> Result<Vec<Track>> {
    if !root.is_dir() {
        bail!("{} is not a folder (moved, or a drive that is not connected?)", root.display());
    }
    Ok(audio_files(root).into_iter().map(|path| read_track(source_id, path)).collect())
}

/// Read one file. Unreadable or untagged files still become a track, named
/// after the file, so nothing in the folder silently disappears.
fn read_track(source_id: &str, path: PathBuf) -> Track {
    let stem = path.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
    let folder = path
        .parent()
        .and_then(|p| p.file_name())
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    let added = std::fs::metadata(&path)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);

    let mut track = Track {
        source_id: source_id.to_string(),
        locator: Locator::File(path.clone()),
        title: stem,
        artist: "Unknown artist".into(),
        album: if folder.is_empty() { "Unknown album".into() } else { folder },
        album_artist: String::new(),
        disc: 1,
        number: 0,
        secs: 0,
        added,
        cover: None,
        cover_id: None,
        bitrate: None,
        format: path.extension().and_then(|e| e.to_str()).map(str::to_uppercase),
        bit_depth: None,
        sample_rate: None,
        gain_track: None,
        gain_album: None,
        year: None,
    };

    match lofty::read_from_path(&path) {
        Ok(file) => {
            track.secs = file.properties().duration().as_secs() as u32;
            track.bitrate = file.properties().audio_bitrate().filter(|b| *b > 0);
            track.bit_depth = file.properties().bit_depth().filter(|b| *b > 0);
            track.sample_rate = file.properties().sample_rate().filter(|r| *r > 0);
            if let Some(tag) = file.primary_tag().or_else(|| file.first_tag()) {
                let text = |v: Option<std::borrow::Cow<'_, str>>| {
                    v.map(|s| s.trim().to_string()).filter(|s| !s.is_empty())
                };
                if let Some(v) = text(tag.title()) {
                    track.title = v;
                }
                if let Some(v) = text(tag.artist()) {
                    track.artist = v;
                }
                if let Some(v) = text(tag.album()) {
                    track.album = v;
                }
                if let Some(v) = tag.get_string(ItemKey::AlbumArtist).map(str::trim).filter(|s| !s.is_empty()) {
                    track.album_artist = v.to_string();
                }
                // A file may have these in its second tag. Opus songs have
                // their own kind of them.
                let in_any = |key, parse: fn(&str) -> Option<f32>| {
                    std::iter::once(tag).chain(file.tags()).find_map(|tag| tag.get_string(key).and_then(parse))
                };
                let gain = |replay_gain, r128| in_any(replay_gain, parse_gain).or_else(|| in_any(r128, parse_r128));
                track.gain_track = gain(ItemKey::ReplayGainTrackGain, ItemKey::R128TrackGain);
                track.gain_album = gain(ItemKey::ReplayGainAlbumGain, ItemKey::R128AlbumGain);
                track.number = tag.track().unwrap_or(0);
                track.year = tag.date().map(|date| u32::from(date.year)).filter(|year| *year > 0);
                track.disc = tag.disk().unwrap_or(1);

                // Cache embedded art once per album.
                if let Some(picture) = tag.pictures().first() {
                    let artist = if track.album_artist.is_empty() { &track.artist } else { &track.album_artist };
                    if let Ok(cover) = super::cover_path(&format!("local\n{artist}\n{}", track.album)) {
                        if super::is_picture(&cover) || super::store_embedded_cover(&cover, picture.data()).is_ok() {
                            track.cover = Some(cover);
                        }
                    }
                }
            }
        }
        Err(err) => log::warn!("could not read tags from {}: {err}", path.display()),
    }

    if track.album_artist.is_empty() {
        track.album_artist = track.artist.clone();
    }
    // Tracks without embedded art still share their album's cached cover.
    if track.cover.is_none() {
        track.cover = super::cover_path(&format!("local\n{}\n{}", track.album_artist, track.album)).ok();
    }
    track
}

/// Lyrics for a file: a `.lrc` or `.txt` beside it, else the embedded tag.
pub fn lyrics(path: &Path) -> Option<String> {
    for extension in ["lrc", "txt"] {
        if let Ok(text) = std::fs::read_to_string(path.with_extension(extension)) {
            if !text.trim().is_empty() {
                return Some(text);
            }
        }
    }
    let file = lofty::read_from_path(path).ok()?;
    let tag = file.primary_tag().or_else(|| file.first_tag())?;
    [ItemKey::Lyrics, ItemKey::UnsyncLyrics]
        .into_iter()
        .find_map(|key| tag.get_string(key).map(str::to_string))
        .filter(|text| !text.trim().is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;
    use lofty::config::WriteOptions;
    use lofty::tag::{Tag, TagExt as _, TagType};
    use std::sync::atomic::{AtomicU32, Ordering};

    #[test]
    fn recognises_audio_extensions() {
        assert!(is_audio(Path::new("/m/a.FLAC")));
        assert!(is_audio(Path::new("b.mp3")));
        assert!(!is_audio(Path::new("cover.jpg")));
        assert!(!is_audio(Path::new("noext")));
    }

    /// The levelling data read from a copy of a song with these tags and no others.
    fn gains(song: &[u8], extension: &str, tags: &[(TagType, &[(ItemKey, &str)])]) -> (Option<f32>, Option<f32>) {
        static COUNT: AtomicU32 = AtomicU32::new(0);
        let name = format!("symphh-gains-{}-{}", std::process::id(), COUNT.fetch_add(1, Ordering::Relaxed));
        let path = std::env::temp_dir().join(name).with_extension(extension);
        std::fs::write(&path, song).unwrap();
        for (kind, items) in tags {
            let mut tag = Tag::new(*kind);
            for (key, value) in *items {
                assert!(tag.insert_text(*key, value.to_string()), "{key:?} in {kind:?}");
            }
            tag.save_to_path(&path, WriteOptions::default()).unwrap();
        }
        let track = read_track("s", path.clone());
        std::fs::remove_file(&path).unwrap();
        (track.gain_track, track.gain_album)
    }

    const OPUS: &[u8] = include_bytes!("../testdata/opus-stereo.opus");
    const MP3: &[u8] = include_bytes!("../testdata/mp3-info.mp3");

    #[test]
    fn an_opus_songs_own_levelling_data_is_read() {
        use ItemKey::{R128AlbumGain, R128TrackGain, ReplayGainTrackGain};
        let of = |items: &[(ItemKey, &str)]| gains(OPUS, "opus", &[(TagType::VorbisComments, items)]);
        assert_eq!(of(&[]), (None, None));
        assert_eq!(of(&[(R128TrackGain, "-1280"), (R128AlbumGain, "256")]), (Some(0.), Some(6.)));
        // ReplayGain comes first, each for itself, unless it cannot be read.
        assert_eq!(
            of(&[(R128TrackGain, "-1280"), (R128AlbumGain, "256"), (ReplayGainTrackGain, "+3.2 dB")]),
            (Some(3.2), Some(6.))
        );
        assert_eq!(of(&[(R128TrackGain, "-1280"), (ReplayGainTrackGain, "loud")]), (Some(0.), None));
        assert_eq!(of(&[(R128TrackGain, "loud"), (R128AlbumGain, "-32768")]), (None, None));
    }

    #[test]
    fn levelling_data_is_found_in_a_files_second_tag() {
        use ItemKey::{ReplayGainAlbumGain, ReplayGainTrackGain, TrackTitle};
        let both = |first: &[(ItemKey, &str)], second: &[(ItemKey, &str)]| {
            gains(MP3, "mp3", &[(TagType::Id3v2, first), (TagType::Ape, second)])
        };
        let (title, track, album) = ((TrackTitle, "Song"), ReplayGainTrackGain, ReplayGainAlbumGain);
        assert_eq!(both(&[title], &[(track, "-7"), (album, "-6.54 dB")]), (Some(-7.), Some(-6.54)));
        // The main tag's own counts, and the second gives what is missing there.
        assert_eq!(both(&[title, (track, "-3 dB")], &[(track, "-7"), (album, "-8")]), (Some(-3.), Some(-8.)));
        assert_eq!(both(&[title, (track, "-3 dB")], &[title]), (Some(-3.), None));
    }

    #[test]
    fn scan_rejects_missing_folder() {
        assert!(scan("s", Path::new("/definitely/not/here")).is_err());
    }
}
