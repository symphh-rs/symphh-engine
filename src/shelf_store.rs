//! Each source as it was last read, kept on disk, so that an app has its
//! library at once when it opens, and also while a server is out of reach.
//!
//! A source has a file of its own, `<its id>.json`, in the folder the app
//! names. There is no address, password or token in it. What it says may be
//! out of date, so a source is read again all the same.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, PoisonError};

use anyhow::{Context as _, Result};
use serde::{Deserialize, Serialize};

use crate::library::{SourceArtist, Track, TrackKey};
use crate::sources::is_abandoned;
use crate::sources::subsonic::PlaylistInfo;

/// A source as it was last read.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Shelf {
    /// When that was, in seconds since 1970. 0 if the file does not say, as
    /// those from before this was noted.
    pub read_at: i64,
    pub tracks: Vec<Track>,
    pub artists: Vec<SourceArtist>,
    pub playlists: Vec<KeptPlaylist>,
}

/// A playlist its server keeps.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct KeptPlaylist {
    #[serde(flatten)]
    pub info: PlaylistInfo,
    /// Its songs, if it was ever opened.
    pub tracks: Option<Vec<TrackKey>>,
}

/// Which version of a source is to be written down: one with a later turn is
/// newer. See `turn`.
#[derive(Debug)]
pub struct Turn {
    path: PathBuf,
    nth: u64,
}

/// How many turns there were, and the last for each file that was carried out.
#[derive(Default)]
struct Turns {
    count: u64,
    done: HashMap<PathBuf, u64>,
}

static TURNS: Mutex<Option<Turns>> = Mutex::new(None);

fn turns() -> MutexGuard<'static, Option<Turns>> {
    TURNS.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Turns {
    fn next(&mut self, path: PathBuf) -> Turn {
        self.count += 1;
        Turn { path, nth: self.count }
    }
}

impl Turn {
    /// Whether nothing newer was done with the file. The file stays as it is
    /// until the answer is dropped, and this is what was done with it last.
    fn take(&self) -> Option<MutexGuard<'static, Option<Turns>>> {
        let mut turns = turns();
        let done = turns.get_or_insert_default().done.entry(self.path.clone()).or_default();
        if *done > self.nth {
            return None;
        }
        *done = self.nth;
        Some(turns)
    }
}

fn file(dir: &Path, source_id: &str) -> PathBuf {
    dir.join(format!("{source_id}.json"))
}

/// Where a file goes that could not be read. There is one at most: all in it
/// can be had from the source again.
fn broken(path: &Path) -> PathBuf {
    path.with_extension("json.broken")
}

/// Remove the files of this source that were never finished, as when the app
/// was ended meanwhile. Without `all`, only those that are not being written.
fn remove_halves(path: &Path, all: bool) {
    let (Some(dir), Some(id)) = (path.parent(), path.file_stem().and_then(|id| id.to_str())) else { return };
    for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let name = entry.file_name();
        let rest = name.to_str().and_then(|name| name.strip_prefix(id)?.strip_prefix('.'));
        if rest.is_some_and(|rest| rest.ends_with(".tmp")) && (all || entry.metadata().is_ok_and(|meta| is_abandoned(&meta))) {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

/// To be asked for along with what is to be saved, before that goes off to be
/// written somewhere else. So one that is written late does not take the place
/// of a newer one, nor bring back the file of a source that is gone.
pub fn turn(dir: &Path, source_id: &str) -> Turn {
    turns().get_or_insert_default().next(file(dir, source_id))
}

/// Write a source down, whole or not at all. False if there was something
/// newer, which stays. It takes a while with a large library.
pub fn save(turn: &Turn, shelf: &Shelf) -> Result<bool> {
    let text = serde_json::to_vec(shelf)?;
    if let Some(dir) = turn.path.parent() {
        std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    }
    remove_halves(&turn.path, false);
    crate::sources::write_atomically_if(&turn.path, &text, || turn.take())
        .with_context(|| format!("writing {}", turn.path.display()))
}

/// A source as it was last written down, if it was. A file that cannot be made
/// sense of is set aside, as `<its id>.json.broken`. It takes a while with a
/// large library.
pub fn load(dir: &Path, source_id: &str) -> Option<Shelf> {
    let path = file(dir, source_id);
    let bytes = match std::fs::read(&path) {
        Ok(bytes) => bytes,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return None,
        Err(err) => {
            log::warn!("reading {}: {err}", path.display());
            return None;
        }
    };
    serde_json::from_slice(&bytes)
        .inspect_err(|err| {
            // Where it is at fault, and not what is there.
            log::warn!("{} is damaged (line {}, column {})", path.display(), err.line(), err.column());
            set_aside(&path, &bytes);
        })
        .ok()
}

/// Move a file out of the way that had these bytes in it, unless another was
/// saved in its place since.
fn set_aside(path: &Path, bytes: &[u8]) {
    // None is given its name until this is done.
    let _held = turns();
    if std::fs::read(path).is_ok_and(|now| now == bytes)
        && let Err(err) = std::fs::rename(path, broken(path))
    {
        log::warn!("{} could not be set aside: {err}", path.display());
    }
}

/// Remove what is kept of a source: when it is removed, and when other
/// libraries of it are chosen, as it is then of the old ones. What has yet to
/// be saved with an earlier `turn` is not saved any more.
pub fn forget(dir: &Path, source_id: &str) {
    // Held until all is gone, so that a turn asked for meanwhile comes after
    // this: what is saved with it, as when the source is read again, stays.
    let mut turns = turns();
    let turns = turns.get_or_insert_default();
    let Turn { path, nth } = turns.next(file(dir, source_id));
    turns.done.insert(path.clone(), nth);
    remove_halves(&path, true);
    for path in [broken(&path), path] {
        match std::fs::remove_file(&path) {
            Err(err) if err.kind() != std::io::ErrorKind::NotFound => log::warn!("removing {}: {err}", path.display()),
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::library::Locator;
    use std::time::{Duration, SystemTime};

    fn folder(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("symphh-shelf-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    fn track(n: usize) -> Track {
        Track {
            source_id: "src-1".into(),
            locator: Locator::Subsonic(format!("song-{n}")),
            title: format!("Title \"{n}\" かき"),
            artist: "Artist".into(),
            album: format!("Album {}", n / 12),
            album_artist: "Artist".into(),
            disc: 1,
            number: (n % 12) as u32 + 1,
            secs: 215,
            added: 1_700_000_000,
            cover: Some("/home/someone/.cache/symphh/covers/0123456789abcdef".into()),
            cover_id: Some(format!("al-{n}")),
            bitrate: Some(989),
            format: Some("FLAC".into()),
            bit_depth: Some(16),
            sample_rate: Some(44_100),
            gain_track: Some(-7.25),
            gain_album: None,
            year: Some(2020),
        }
    }

    fn shelf(songs: usize) -> Shelf {
        let artist = SourceArtist { name: "Artist".into(), id: Some("7".into()), picture_id: None, picture: Some("/c/1".into()) };
        let info = PlaylistInfo { id: "p".into(), name: "Night".into(), songs: 2, smart: true };
        Shelf {
            read_at: 1_798_700_000,
            tracks: (0..songs).map(track).collect(),
            artists: vec![artist],
            playlists: vec![
                KeptPlaylist { info: info.clone(), tracks: Some(vec![track(1).key(), track(0).key()]) },
                KeptPlaylist { info: PlaylistInfo { id: "q".into(), smart: false, ..info }, tracks: None },
            ],
        }
    }

    fn told(shelf: &Shelf) -> serde_json::Value {
        serde_json::to_value(shelf).unwrap()
    }

    #[test]
    fn a_source_is_kept_whole() {
        let dir = folder("whole");
        assert!(load(&dir, "src-1").is_none(), "nothing yet, and no folder either");
        let kept = shelf(30);
        assert!(save(&turn(&dir, "src-1"), &kept).unwrap());
        let read = load(&dir, "src-1").unwrap();
        assert_eq!(told(&read), told(&kept));
        assert_eq!((read.tracks[7].key(), &read.artists, &read.playlists), (track(7).key(), &kept.artists, &kept.playlists));
        assert!(load(&dir, "src-2").is_none(), "each source has its own");
        forget(&dir, "src-1");
        assert!(load(&dir, "src-1").is_none());
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 0);
        let _ = std::fs::remove_dir_all(dir);
    }

    /// As the phone app wrote it before the engine did.
    const BEFORE: &str = r#"{"tracks":[{"source_id":"phone-music","locator":{"File":"/m/a.mp3"},"title":"A","artist":"B",
        "album":"C","album_artist":"B","disc":1,"number":1,"secs":60,"added":0,"cover":null,"cover_id":null,"bitrate":320,
        "format":"MP3","bit_depth":null,"sample_rate":44100,"gain_track":null,"gain_album":-3.5,"year":1999}],
        "artists":[{"name":"B","id":"7","picture_id":null,"picture":"/c/b"}],
        "playlists":[{"id":"p","name":"Night","songs":1,"smart":true,"tracks":[{"source_id":"phone-music","locator":{"Subsonic":"s1"}}]},
        {"id":"q","name":"Day","songs":0,"smart":false,"tracks":null}]}"#;

    #[test]
    fn what_the_phone_app_kept_before_is_read() {
        let dir = folder("before");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("phone-music.json"), BEFORE).unwrap();
        let read = load(&dir, "phone-music").unwrap();
        assert_eq!(read.read_at, 0);
        assert_eq!((read.tracks.len(), &read.tracks[0].locator), (1, &Locator::File("/m/a.mp3".into())));
        assert_eq!((read.tracks[0].gain_album, read.tracks[0].year), (Some(-3.5), Some(1999)));
        assert_eq!(read.artists[0].picture, Some("/c/b".into()));
        let key = TrackKey { source_id: "phone-music".into(), locator: Locator::Subsonic("s1".into()) };
        assert_eq!(read.playlists[0].tracks, Some(vec![key]));
        assert_eq!((read.playlists[1].info.name.as_str(), &read.playlists[1].tracks), ("Day", &None));
        // And what is written now says the same under the same names, and one thing more.
        let mut now = told(&read);
        assert_eq!(now.as_object_mut().unwrap().remove("read_at"), Some(0.into()));
        assert_eq!(now, serde_json::from_str::<serde_json::Value>(BEFORE).unwrap());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_broken_file_is_set_aside_and_half_a_one_is_not_read() {
        let dir = folder("broken");
        save(&turn(&dir, "src-1"), &shelf(3)).unwrap();
        let path = dir.join("src-1.json");
        let whole = std::fs::read(&path).unwrap();
        // One that was being written as the power went is no trouble to the other.
        std::fs::write(dir.join("src-1.77-0.tmp"), &whole[..40]).unwrap();
        assert_eq!(load(&dir, "src-1").unwrap().tracks.len(), 3);
        for bad in [&whole[..whole.len() / 2], b"", b"\xff\xfe", b"7", br#"{"tracks":7}"#] {
            std::fs::write(&path, bad).unwrap();
            assert!(load(&dir, "src-1").is_none());
            assert!(!path.exists());
            assert_eq!(std::fs::read(dir.join("src-1.json.broken")).unwrap(), bad, "the last one is kept");
        }
        assert!(save(&turn(&dir, "src-1"), &shelf(2)).unwrap());
        assert_eq!(load(&dir, "src-1").unwrap().tracks.len(), 2);
        forget(&dir, "src-1");
        assert!(!dir.join("src-1.json.broken").exists() && !path.exists());
        let _ = std::fs::remove_dir_all(dir);
    }

    /// Phones end apps in the middle of things, and a large library is some megabytes.
    #[test]
    fn what_was_never_finished_does_not_stay() {
        let dir = folder("halves");
        std::fs::create_dir_all(&dir).unwrap();
        let put = |name: &str, hours: u64| {
            let file = std::fs::File::create(dir.join(name)).unwrap();
            file.set_modified(SystemTime::now() - Duration::from_secs(hours * 3600)).unwrap();
        };
        let left = || {
            let mut names: Vec<String> =
                std::fs::read_dir(&dir).unwrap().map(|entry| entry.unwrap().file_name().into_string().unwrap()).collect();
            names.sort();
            names
        };
        // The last is the phone app's own, from before.
        for (name, hours) in [("src-1.77-0.tmp", 2), ("src-1.78-3.tmp", 0), ("src-12.77-1.tmp", 2), ("src-1.json.tmp", 2)] {
            put(name, hours);
        }
        assert!(save(&turn(&dir, "src-1"), &shelf(1)).unwrap());
        assert_eq!(left(), ["src-1.78-3.tmp", "src-1.json", "src-12.77-1.tmp"], "one may be being written");
        forget(&dir, "src-1");
        assert_eq!(left(), ["src-12.77-1.tmp"], "nothing of it, and all of the other");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_source_that_is_gone_or_was_read_again_is_not_written_over() {
        let dir = folder("turns");
        let (early, late) = (turn(&dir, "src-1"), turn(&dir, "src-1"));
        let other = turn(&dir, "src-2");
        assert!(save(&late, &shelf(2)).unwrap());
        assert!(!save(&early, &shelf(1)).unwrap(), "it is older");
        assert_eq!(load(&dir, "src-1").unwrap().tracks.len(), 2);
        // Removed while it was still to be written.
        let waiting = turn(&dir, "src-1");
        forget(&dir, "src-1");
        assert!(!save(&waiting, &shelf(3)).unwrap());
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 0, "nor is half a file left");
        // The others are not concerned, nor is the same one when it is added again.
        assert!(save(&other, &shelf(1)).unwrap());
        assert!(save(&turn(&dir, "src-1"), &shelf(4)).unwrap());
        assert_eq!(load(&dir, "src-1").unwrap().tracks.len(), 4);
        let _ = std::fs::remove_dir_all(dir);
    }

    /// As when other libraries of a source are chosen, and it is read again at once.
    #[test]
    fn what_is_saved_while_the_old_is_forgotten_is_not_lost() {
        let dir = folder("meanwhile");
        let kept = shelf(1);
        for _ in 0..100 {
            let begin = std::sync::Barrier::new(2);
            let (nth, saved) = std::thread::scope(|scope| {
                let saving = scope.spawn(|| {
                    begin.wait();
                    let turn = turn(&dir, "src-1");
                    (turn.nth, save(&turn, &kept).expect("its unfinished file is its own"))
                });
                begin.wait();
                forget(&dir, "src-1");
                saving.join().unwrap()
            });
            // The last turn of the two is the one that counts.
            let last = turns().as_ref().unwrap().done[&file(&dir, "src-1")];
            assert_eq!(saved && last == nth, load(&dir, "src-1").is_some());
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn what_was_saved_since_is_not_set_aside_for_a_damaged_one() {
        let dir = folder("since");
        assert!(save(&turn(&dir, "src-1"), &shelf(2)).unwrap());
        // Read before that was saved, and made sense of only now.
        set_aside(&file(&dir, "src-1"), b"{");
        assert_eq!(load(&dir, "src-1").unwrap().tracks.len(), 2);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_folder_that_cannot_be_written_in_is_an_error() {
        let dir = folder("no-folder");
        std::fs::write(&dir, "a file").unwrap();
        assert!(save(&turn(&dir, "src-1"), &shelf(1)).is_err());
        assert!(load(&dir, "src-1").is_none());
        let _ = std::fs::remove_file(dir);
    }

    /// What is read of a server is written down without what it was asked with.
    #[test]
    fn no_address_or_token_is_written_down() {
        use crate::sources::StandIn;
        let song = r#"{"id":"s1","title":"A","artist":"B","album":"C","coverArt":"al-7","duration":60}"#;
        let server = StandIn::start(StandIn::json(&format!(
            r#"{{"subsonic-response":{{"status":"ok","searchResult3":{{"song":[{song}],"artist":[{{"id":"ar-1","name":"B","coverArt":"ar-1"}}]}}}}}}"#
        )));
        let credentials = crate::sources::subsonic::Credentials { salt: "pinchofsalt".into(), token: "secrettoken".into() };
        let client = crate::sources::subsonic::Client::new(&server.base, "somebody", credentials);
        let shelf = Shelf {
            tracks: client.all_tracks("src-1", &[]).unwrap(),
            artists: client.artists("src-1").unwrap(),
            ..Shelf::default()
        };
        assert!(shelf.tracks[0].cover.is_some() && shelf.artists[0].picture.is_some());
        let text = serde_json::to_string(&shelf).unwrap();
        for private in [server.base.trim_start_matches("http://"), "http", "somebody", "pinchofsalt", "secrettoken"] {
            assert!(!text.contains(private), "{private} in {text}");
        }
    }

    /// How long a large library takes, for a build with optimisations:
    /// `cargo test --release large_library -- --ignored --nocapture`.
    #[test]
    #[ignore = "a measurement"]
    fn a_large_library_takes() {
        let dir = folder("large");
        let (shelf, since) = (shelf(50_000), std::time::Instant::now());
        save(&turn(&dir, "src-1"), &shelf).unwrap();
        let (saved, since) = (since.elapsed(), std::time::Instant::now());
        let read = load(&dir, "src-1").unwrap();
        let (loaded, since) = (since.elapsed(), std::time::Instant::now());
        let library = crate::library::Library::build(read.tracks);
        println!("saved in {saved:?}, loaded in {loaded:?}, made into a library in {:?}", since.elapsed());
        for words in ["t", "title", "artist 4999", "かき", "title albun"] {
            library.search("a");
            let since = std::time::Instant::now();
            let found = library.found(words).tracks.len();
            println!("{words:?} finds {found} in {:?}", since.elapsed());
        }
        let _ = std::fs::remove_dir_all(dir);
    }
}
