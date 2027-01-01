//! The merged library: tracks from every source, plus the albums and artists
//! derived from them.

use std::collections::HashMap;
use std::path::PathBuf;

/// Where a track's audio comes from.
#[derive(Clone, Debug, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub enum Locator {
    /// A file on this machine.
    File(PathBuf),
    /// A song id on the Subsonic server of the track's source.
    Subsonic(String),
    /// An item id on the Jellyfin server of the track's source.
    Jellyfin(String),
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct Track {
    /// Id of the source (see `config::SourceConfig`) this track came from.
    pub source_id: String,
    pub locator: Locator,
    pub title: String,
    pub artist: String,
    pub album: String,
    /// Album artist; falls back to `artist` when the tags have none.
    pub album_artist: String,
    pub disc: u32,
    pub number: u32,
    pub secs: u32,
    /// Seconds since the Unix epoch when the track was added, 0 if unknown.
    pub added: i64,
    /// Where this track's cover is (or will be) cached. The file may not exist.
    pub cover: Option<PathBuf>,
    /// Server-side cover id to download into `cover`, for remote sources.
    pub cover_id: Option<String>,
    /// Audio bitrate in kbit/s, when the source reports it.
    #[serde(default)]
    pub bitrate: Option<u32>,
    /// File type in capitals ("FLAC", "MP3"), when known.
    #[serde(default)]
    pub format: Option<String>,
    /// Bits per sample (16, 24), for formats that have one.
    #[serde(default)]
    pub bit_depth: Option<u8>,
    /// Samples per second, when the source reports it.
    #[serde(default)]
    pub sample_rate: Option<u32>,
    /// ReplayGain in decibels: for this track on its own, and for its album.
    #[serde(default)]
    pub gain_track: Option<f32>,
    #[serde(default)]
    pub gain_album: Option<f32>,
    /// The year it came out, when the source says.
    #[serde(default)]
    pub year: Option<u32>,
}

impl Track {
    /// The audio's quality on one line: "FLAC / 16 bit / 989 kbps / 44.1 kHz".
    /// Parts the source did not report are left out; `playing_rate` (from the
    /// player) fills in a missing sample rate.
    pub fn quality(&self, playing_rate: Option<u32>) -> Option<String> {
        let parts = self.quality_parts(playing_rate);
        (!parts.is_empty()).then(|| parts.join(" / "))
    }

    /// The pieces of `quality`, in order: file type, bit depth, bitrate, sample rate.
    pub fn quality_parts(&self, playing_rate: Option<u32>) -> Vec<String> {
        let rate = self.sample_rate.or(playing_rate).filter(|r| *r > 0);
        [
            self.format.clone(),
            self.bit_depth.filter(|b| *b > 0).map(|bits| format!("{bits} bit")),
            self.bitrate.map(|kbps| format!("{kbps} kbps")),
            // 44100 reads as 44.1, 48000 as 48.
            rate.map(|hz| format!("{} kHz", (hz as f32 / 100.).round() / 10.)),
        ]
        .into_iter()
        .flatten()
        .collect()
    }
}

#[derive(Clone, Debug)]
pub struct Album {
    pub title: String,
    pub artist: String,
    /// The cover on disk, once one of `cover_candidates` exists.
    pub cover: Option<PathBuf>,
    /// Where its tracks say the cover is (or will be) cached.
    pub cover_candidates: Vec<PathBuf>,
    /// Newest `added` among its tracks.
    pub added: i64,
    /// The latest year among its tracks, if any of them has one.
    pub year: Option<u32>,
    /// Indices into `Library::tracks`, in disc/track order.
    pub tracks: Vec<usize>,
}

#[derive(Clone, Debug)]
pub struct Artist {
    pub name: String,
    /// Indices into `Library::albums`.
    pub albums: Vec<usize>,
    /// The picture to show for them, once one is on disk: their own, or for
    /// several artists credited together a collage of theirs, and the first
    /// of them until that is made.
    pub picture: Option<PathBuf>,
    /// For each artist credited here that a source has a picture of, where
    /// the sources keep it (or will), in the order they are credited. An
    /// artist on their own has one entry at most.
    pub members: Vec<Vec<PathBuf>>,
}

impl Artist {
    /// The pictures on disk of the artists credited here, as many as one
    /// collage shows.
    fn pictures(&self) -> Vec<PathBuf> {
        let on_disk = |kept: &Vec<PathBuf>| kept.iter().find(|path| crate::sources::is_picture(path)).cloned();
        self.members.iter().filter_map(on_disk).take(crate::sources::collage::MOST).collect()
    }
}

/// An artist as a source lists them, and the picture it has of them.
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct SourceArtist {
    pub name: String,
    /// The server's own id for them, which it is asked about them by.
    pub id: Option<String>,
    /// Server-side id of the picture to download into `picture`. `None` when
    /// the source has no picture of this artist.
    pub picture_id: Option<String>,
    /// Where that picture is (or will be) cached. The file may not exist.
    pub picture: Option<PathBuf>,
}

/// What identifies a track across launches: its source and where in it.
#[derive(Clone, Debug, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub struct TrackKey {
    pub source_id: String,
    pub locator: Locator,
}

impl Track {
    pub fn key(&self) -> TrackKey {
        TrackKey { source_id: self.source_id.clone(), locator: self.locator.clone() }
    }
}

#[derive(Default)]
pub struct Library {
    /// Where each track is in `tracks`.
    pub by_key: HashMap<TrackKey, usize>,
    /// The library's songs, and after them the ones set aside: see `build_with`.
    pub tracks: Vec<Track>,
    /// How many of `tracks` belong to the library itself.
    pub shown_tracks: usize,
    /// The library's albums, and after them those of the songs set aside.
    pub albums: Vec<Album>,
    /// How many of `albums` belong to the library itself.
    pub shown_albums: usize,
    pub artists: Vec<Artist>,
    /// For each track, the index of its album.
    pub album_of: Vec<usize>,
    /// Track indices, newest first.
    pub recent_tracks: Vec<usize>,
    /// Album indices, newest first.
    pub recent_albums: Vec<usize>,
    /// What search looks through; worked out on the first search.
    search_text: std::sync::OnceLock<SearchText>,
}

/// What a search found, each kind with the best first.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Found {
    /// Indices into `Library::artists`.
    pub artists: Vec<usize>,
    /// Indices into `Library::albums`.
    pub albums: Vec<usize>,
    /// Indices into `Library::tracks`.
    pub tracks: Vec<usize>,
}

/// The library's names as search sees them. Each is kept once, however many
/// songs have it, and everything else says which of them it goes by.
///
/// Every letter typed goes through all of it, so it lies close together: the
/// texts in one piece, and numbers no larger than they have to be.
#[derive(Default)]
struct SearchText {
    text: String,
    /// The ways each name can be typed: as it is, and Chinese, Japanese and
    /// Korean by its reading in Latin letters as well. Those of one name are
    /// next to each other.
    forms: Vec<Form>,
    /// Where in `forms` each name begins.
    names: Vec<u32>,
    /// Title, artist, album artist and album of each track the library shows.
    tracks: Vec<[u32; 4]>,
    /// Title and artist of each album it shows.
    albums: Vec<[u32; 2]>,
    artists: Vec<u32>,
}

/// One way to type a name, folded (see `fold`), and the same with no spaces in
/// it: from where to where in the text.
struct Form {
    letters: u64,
    name: u32,
    words: (u32, u32),
    together: (u32, u32),
}

impl SearchText {
    /// Take in a name that can be typed like this.
    fn add<'a>(&mut self, typed: impl Iterator<Item = &'a str>) -> u32 {
        let name = self.names.len() as u32;
        self.names.push(self.forms.len() as u32);
        for typed in typed {
            let words = fold(typed);
            let mut put = |text: &str| {
                let from = self.text.len() as u32;
                self.text.push_str(text);
                (from, self.text.len() as u32)
            };
            let whole = put(&words);
            let together = if words.contains(' ') { put(&words.replace(' ', "")) } else { whole };
            self.forms.push(Form { letters: letters(&words), name, words: whole, together });
        }
        name
    }

    fn part(&self, (from, to): (u32, u32)) -> &str {
        &self.text[from as usize..to as usize]
    }

    /// The ways to type a name.
    fn forms_of(&self, name: u32) -> &[Form] {
        let begins = |name: usize| self.names.get(name).map_or(self.forms.len(), |at| *at as usize);
        &self.forms[begins(name as usize)..begins(name as usize + 1)]
    }

    /// How well a word matches each name, and whether it matches any.
    fn scores(&self, word: &str) -> (Vec<u8>, bool) {
        let typed = Typed::new(word);
        let (mut scores, mut any) = (vec![0; self.names.len()], false);
        for form in &self.forms {
            // Each letter that is not there takes a slip.
            if (typed.letters & !form.letters).count_ones() as usize > typed.allowed {
                continue;
            }
            let score = typed.score(self.part(form.words), self.part(form.together));
            let best = &mut scores[form.name as usize];
            *best = score.max(*best);
            any |= score > 0;
        }
        (scores, any)
    }
}

/// Which letters are in a text, a bit for each. Some share one, so it tells
/// for sure only what is not there. That is quickly asked, and rules out most names.
fn letters(text: &str) -> u64 {
    text.chars().filter(|c| *c != ' ').fold(0, |letters, c| letters | 1 << (c as u32 % 64))
}

/// Text as search compares it: lower case, accents removed (so "jaa" finds
/// "Jää"), and punctuation turned into spaces (so "dont stop" finds "Don't
/// Stop"). Full-width letters are as good as others.
pub(crate) fn fold(text: &str) -> String {
    use unicode_normalization::{UnicodeNormalization, char::compose, char::is_combining_mark};
    let mut out = String::with_capacity(text.len());
    for c in text.nfkd() {
        // The voicing marks of kana are no accents: か and が are two letters.
        if matches!(c, '\u{3099}' | '\u{309A}') && let Some(voiced) = out.chars().last().and_then(|kana| compose(kana, c)) {
            out.pop();
            out.push(voiced);
            continue;
        }
        if is_combining_mark(c) || c == '\'' || c == '\u{2019}' {
            continue;
        }
        if c.is_alphanumeric() {
            out.extend(c.to_lowercase());
        } else if !out.ends_with(' ') {
            out.push(' ');
        }
    }
    out.trim().to_string()
}

/// How many single-letter slips separate two words, if no more than `most`.
fn slips(a: &str, b: &str, most: usize) -> Option<usize> {
    let (a, b): (Vec<char>, Vec<char>) = (a.chars().collect(), b.chars().collect());
    if a.len().abs_diff(b.len()) > most {
        return None;
    }
    let mut row: Vec<usize> = (0..=b.len()).collect();
    for i in 1..=a.len() {
        let mut diagonal = row[0];
        row[0] = i;
        for j in 1..=b.len() {
            let above = row[j];
            row[j] = (diagonal + (a[i - 1] != b[j - 1]) as usize).min(above + 1).min(row[j - 1] + 1);
            diagonal = above;
        }
    }
    (row[b.len()] <= most).then_some(row[b.len()])
}

/// A word as it was typed.
struct Typed<'a> {
    word: &'a str,
    /// How many slips are forgiven in it: one from five letters on, two from
    /// nine. Shorter words have to be right: too many others are one letter away.
    allowed: usize,
    /// The word in one piece more than that. With no more slips in it, one of
    /// them is as it should be, and the first and the last in their places.
    pieces: Vec<&'a str>,
    letters: u64,
}

impl<'a> Typed<'a> {
    fn new(word: &'a str) -> Self {
        let starts: Vec<usize> = word.char_indices().map(|(at, _)| at).collect();
        let allowed = match starts.len() {
            0..=4 => 0,
            5..=8 => 1,
            _ => 2,
        };
        let cut = |n: usize| starts.get(n * starts.len() / (allowed + 1)).copied().unwrap_or(word.len());
        let pieces = (0..=allowed).map(|n| &word[cut(n)..cut(n + 1)]).collect();
        Self { word, allowed, pieces, letters: letters(word) }
    }

    /// How well it matches a name, given with its spaces and without, higher
    /// being better, and 0 where it doesn't. Exact words beat the start of a
    /// word, which beats the middle of one, which beats a near miss (a typo or
    /// two in a longer word).
    fn score(&self, words: &str, together: &str) -> u8 {
        let mut words = words.split(' ');
        // Words run together ("daftpunk") or split differently count as well.
        if together.contains(self.word) {
            let score = |word: &str| match word.strip_prefix(self.word) {
                Some("") => 4,
                Some(_) => 3,
                None => 2,
            };
            return words.map(score).max().unwrap_or(2);
        }
        let [first, middle @ .., last] = self.pieces.as_slice() else { return 0 };
        let may_be = |word: &str| {
            word.starts_with(first) || word.ends_with(last) || middle.iter().any(|piece| word.contains(piece))
        };
        words.any(|word| may_be(word) && slips(self.word, word, self.allowed).is_some()) as u8
    }
}

/// What was typed, and how well each word of it matches each name.
struct Search<'a> {
    text: &'a SearchText,
    /// All of it folded, and the same with no spaces in it.
    query: String,
    together: String,
    scores: Vec<Vec<u8>>,
}

impl Search<'_> {
    /// How well the words match these names of one thing: as well as the worst
    /// of them matches the best name for it. 0 if one matches none.
    fn fit(&self, names: &[u32], artist: u32) -> u8 {
        let best = |scores: &Vec<u8>| names.iter().fold(scores[artist as usize], |best, name| best.max(scores[*name as usize]));
        self.scores.iter().map(best).min().unwrap_or(0)
    }

    /// More than any word can score, for a name that is what was typed or
    /// begins with it. 0 for others.
    fn whole(&self, name: u32) -> u8 {
        let begins = |form: &Form| match self.text.part(form.together).strip_prefix(self.together.as_str()) {
            Some("") => 6,
            Some(_) => 5,
            None => 0,
        };
        self.text.forms_of(name).iter().map(begins).max().unwrap_or(0)
    }

    /// Whether all that was typed stands in a name just like that.
    fn as_typed(&self, name: u32) -> bool {
        // Then each word of it does, which is known already. One that a word
        // begins with is there for sure.
        let least = self.scores.iter().map(|scores| scores[name as usize]).min().unwrap_or(0);
        match (least, self.scores.len()) {
            (0 | 1, _) => false,
            (3.., 1) => true,
            _ => self.text.forms_of(name).iter().any(|form| self.text.part(form.words).contains(&self.query)),
        }
    }
}

/// The places in `scores`, without those of 0: the highest first, and equal
/// ones in the library's own order.
fn best_first(scores: impl Iterator<Item = u32>) -> Vec<usize> {
    let mut found: Vec<(u32, u32)> =
        scores.zip(0..).filter(|(score, _)| *score > 0).collect();
    // It keeps the order of equal ones.
    found.sort_by_key(|(score, _)| std::cmp::Reverse(*score));
    found.into_iter().map(|(_, place)| place as usize).collect()
}

impl Library {
    /// Build the library from every source's tracks. Only tests call it, the
    /// program's among them, and those build against the library without its
    /// own `cfg(test)` items.
    #[doc(hidden)]
    pub fn build(tracks: Vec<Track>) -> Self {
        Self::build_with(tracks, Vec::new())
    }

    /// Build the library from every source's tracks. The songs in `aside` can
    /// be looked up by key, so a playlist can show and play them, but no list
    /// of tracks, albums or artists has them, and search does not find them.
    pub fn build_with(mut tracks: Vec<Track>, mut aside: Vec<Track>) -> Self {
        let key = |s: &str| s.to_lowercase();
        let in_order = |tracks: &mut Vec<Track>| {
            tracks.sort_by(|a, b| {
                (key(&a.album_artist), key(&a.album), a.disc, a.number, key(&a.title)).cmp(&(
                    key(&b.album_artist),
                    key(&b.album),
                    b.disc,
                    b.number,
                    key(&b.title),
                ))
            })
        };
        in_order(&mut tracks);
        let shown_tracks = tracks.len();
        if !aside.is_empty() {
            let mut known: std::collections::HashSet<TrackKey> = tracks.iter().map(Track::key).collect();
            aside.retain(|t| known.insert(t.key()));
            in_order(&mut aside);
            tracks.append(&mut aside);
        }

        let mut albums: Vec<Album> = Vec::new();
        let mut album_index: HashMap<(bool, String, String), usize> = HashMap::new();
        let mut album_of = Vec::with_capacity(tracks.len());
        for (i, t) in tracks.iter().enumerate() {
            // An album with songs of both kinds is kept as two.
            let k = (i < shown_tracks, key(&t.album_artist), key(&t.album));
            let ai = *album_index.entry(k).or_insert_with(|| {
                albums.push(Album {
                    title: t.album.clone(),
                    artist: t.album_artist.clone(),
                    cover: None,
                    cover_candidates: Vec::new(),
                    added: 0,
                    year: None,
                    tracks: Vec::new(),
                });
                albums.len() - 1
            });
            album_of.push(ai);
            let album = &mut albums[ai];
            album.tracks.push(i);
            album.added = album.added.max(t.added);
            album.year = album.year.max(t.year);
            if let Some(path) = &t.cover {
                if !album.cover_candidates.contains(path) {
                    album.cover_candidates.push(path.clone());
                }
            }
        }

        let shown_albums = album_of[..shown_tracks].iter().max().map_or(0, |last| last + 1);

        let mut artists: Vec<Artist> = Vec::new();
        let mut artist_index: HashMap<String, usize> = HashMap::new();
        for (ai, album) in albums[..shown_albums].iter().enumerate() {
            let idx = *artist_index.entry(key(&album.artist)).or_insert_with(|| {
                artists.push(Artist {
                    name: album.artist.clone(),
                    albums: Vec::new(),
                    picture: None,
                    members: Vec::new(),
                });
                artists.len() - 1
            });
            artists[idx].albums.push(ai);
        }

        let mut recent_tracks: Vec<usize> = (0..shown_tracks).collect();
        recent_tracks.sort_by_key(|&i| std::cmp::Reverse(tracks[i].added));
        let mut recent_albums: Vec<usize> = (0..shown_albums).collect();
        recent_albums.sort_by_key(|&i| std::cmp::Reverse(albums[i].added));

        // Each album can also get a cover fetched online; it is tried last.
        for album in &mut albums {
            if let Ok(path) = crate::sources::online_cover_path(&album.artist, &album.title) {
                album.cover_candidates.push(path);
            }
        }
        let by_key = tracks.iter().enumerate().map(|(i, t)| (t.key(), i)).collect();
        let mut library = Self {
            by_key,
            tracks,
            shown_tracks,
            albums,
            shown_albums,
            artists,
            album_of,
            recent_tracks,
            recent_albums,
            search_text: Default::default(),
        };
        library.refresh_covers();
        library
    }

    /// Give each artist the picture a source has of them: the one under
    /// their very name when there is one, and otherwise, for a name that
    /// credits several ("A, B & C"), those of each of them that has one.
    pub fn set_artist_pictures(&mut self, listed: &[SourceArtist]) {
        let key = |name: &str| name.trim().to_lowercase();
        let mut pictures: HashMap<String, Vec<PathBuf>> = HashMap::new();
        for artist in listed {
            if let Some(path) = &artist.picture {
                let kept = pictures.entry(key(&artist.name)).or_default();
                if !kept.contains(path) {
                    kept.push(path.clone());
                }
            }
        }
        for artist in &mut self.artists {
            // The whole name first, then everyone it credits.
            let mut names = crate::sources::coverart::artists(&artist.name).into_iter();
            let of = |name: &str| pictures.get(&key(name));
            let credited: Vec<&Vec<PathBuf>> = match names.next().and_then(of) {
                Some(own) => vec![own],
                None => names.filter_map(of).collect(),
            };
            artist.members.clear();
            for kept in credited {
                if !artist.members.contains(kept) {
                    artist.members.push(kept.clone());
                }
            }
            artist.picture = None;
        }
        self.refresh_covers();
    }

    /// Pick up covers and artists' pictures that have appeared on disk since
    /// the last look. A cover or an artist's own picture stays once found; a
    /// credit of several is looked at each time, as its collage can still
    /// grow. A damaged file is passed over. Returns true if any changed.
    pub fn refresh_covers(&mut self) -> bool {
        let mut changed = false;
        for album in self.albums.iter_mut().filter(|a| a.cover.is_none()) {
            album.cover = album.cover_candidates.iter().find(|p| crate::sources::is_picture(p)).cloned();
            changed |= album.cover.is_some();
        }
        for artist in self.artists.iter_mut().filter(|a| a.members.len() > 1 || a.picture.is_none()) {
            let pictures = artist.pictures();
            let shown = match pictures.as_slice() {
                [] => None,
                [one] => Some(one.clone()),
                several => {
                    let collage = crate::sources::collage::path(several);
                    Some(if crate::sources::is_picture(&collage) { collage } else { several[0].clone() })
                }
            };
            changed |= shown != artist.picture;
            artist.picture = shown;
        }
        changed
    }

    /// The collages still to be made: where each is kept, and the pictures
    /// it is made of.
    pub fn wanted_collages(&self) -> Vec<(PathBuf, Vec<PathBuf>)> {
        let mut wanted: Vec<(PathBuf, Vec<PathBuf>)> = self
            .artists
            .iter()
            .map(Artist::pictures)
            .filter(|pictures| pictures.len() > 1)
            .map(|pictures| (crate::sources::collage::path(&pictures), pictures))
            .filter(|(collage, _)| !crate::sources::is_picture(collage))
            .collect();
        wanted.sort();
        wanted.dedup();
        wanted
    }

    /// Forget how search reads the names. It reads kanji with the dictionary
    /// in use when it first needs them, so a change of dictionary makes what
    /// it kept out of date.
    pub fn forget_readings(&mut self) {
        self.search_text = Default::default();
    }

    /// Cover for a track: its album's cover, when one is on disk.
    pub fn cover_of(&self, track: usize) -> Option<&PathBuf> {
        self.albums[self.album_of[track]].cover.as_ref()
    }

    fn search_text(&self) -> &SearchText {
        self.search_text.get_or_init(|| {
            let mut text = SearchText::default();
            let (mut tracks, mut albums, mut artists) = (Vec::new(), Vec::new(), Vec::new());
            let mut known: HashMap<(&str, bool), u32> = HashMap::new();
            let mut name = |name, japanese| {
                *known.entry((name, japanese)).or_insert_with(|| {
                    let reading = crate::romanize::romanize(name, japanese);
                    text.add([Some(name), reading.as_deref()].into_iter().flatten())
                })
            };
            // Kana anywhere on the track means its kanji are Japanese, not
            // Chinese, and so they are in the names of its album and artist.
            let japanese = |track: &Track| crate::romanize::looks_japanese([track.title.as_str(), &track.artist, &track.album]);
            for track in &self.tracks[..self.shown_tracks] {
                let kana = japanese(track);
                tracks.push([&track.title, &track.artist, &track.album_artist, &track.album].map(|text| name(text, kana)));
            }
            let in_kana: Vec<bool> = self.albums[..self.shown_albums]
                .iter()
                .map(|album| album.tracks.iter().any(|track| japanese(&self.tracks[*track])))
                .collect();
            for (album, kana) in self.albums.iter().zip(&in_kana) {
                albums.push([&album.title, &album.artist].map(|text| name(text, *kana)));
            }
            for artist in &self.artists {
                artists.push(name(&artist.name, artist.albums.iter().any(|album| in_kana[*album])));
            }
            SearchText { tracks, albums, artists, ..text }
        })
    }

    /// Tracks matching `query`, best first.
    ///
    /// Every word typed has to be found somewhere in the track's title,
    /// artist or album, in any order, so "artist title" works. Case, accents
    /// and punctuation don't matter, a typo in a longer word is forgiven, and
    /// Chinese, Japanese and Korean names can be typed in Latin letters.
    pub fn search(&self, query: &str) -> Vec<usize> {
        self.found(query).tracks
    }

    /// Artists, albums and tracks matching `words`, each the best first, and
    /// nothing for no words.
    ///
    /// The tracks are those of `search`. An artist is found by their name, or
    /// the one all their songs go by, and an album by that and its title; in
    /// both, whole names come first, then those that begin with what was typed.
    pub fn found(&self, words: &str) -> Found {
        let query = fold(words);
        if query.is_empty() {
            return Found::default();
        }
        let text = self.search_text();
        let mut scores = Vec::new();
        for word in query.split(' ') {
            let (each, any) = text.scores(word);
            // All have to be found.
            if !any {
                return Found::default();
            }
            scores.push(each);
        }
        let search = Search { text, scores, together: query.replace(' ', ""), query };
        let track = |names: &[u32; 4]| {
            let [title, artist, album_artist, album] = names.map(|name| name as usize);
            let mut total = 0;
            for scores in &search.scores {
                // A match in the title counts most, then the artist, then the album.
                let fields = [(scores[title], 3), (scores[artist].max(scores[album_artist]), 2), (scores[album], 1)];
                let best = fields.map(|(score, weight)| if score > 0 { u32::from(score) * 10 + weight } else { 0 });
                let best = best[0].max(best[1]).max(best[2]);
                if best == 0 {
                    return 0;
                }
                total += best;
            }
            // The whole query appearing as typed is the strongest sign.
            if search.as_typed(names[0]) { total + 20 } else { total }
        };
        // What all songs of an album are found by, their artist among it.
        let by_songs = |album: usize, names: &[u32]| {
            let (mut least, mut last) = (None, None);
            for song in &self.albums[album].tracks {
                let artist = text.tracks[*song][1];
                // Most albums have a single one.
                if last.replace(artist) != Some(artist) {
                    let fit = search.fit(names, artist);
                    least = Some(least.map_or(fit, |least| fit.min(least)));
                }
                if least == Some(0) {
                    break;
                }
            }
            least.unwrap_or(0)
        };
        let album = |(place, names): (usize, &[u32; 2])| {
            match u32::from(by_songs(place, names)) {
                0 => 0,
                // By its title before another by its artist.
                fit => {
                    let [title, artist] = names.map(|name| u32::from(search.whole(name)));
                    (2 * title + 1).max(2 * artist).max(2 * fit)
                }
            }
        };
        let artist = |(place, name): (usize, &u32)| {
            let fit = self.artists[place].albums.iter().map(|album| by_songs(*album, &[*name])).min().unwrap_or(0);
            if fit == 0 { 0 } else { u32::from(fit.max(search.whole(*name))) }
        };
        Found {
            artists: best_first(text.artists.iter().enumerate().map(artist)),
            albums: best_first(text.albums.iter().enumerate().map(album)),
            tracks: best_first(text.tracks.iter().map(track)),
        }
    }
}

/// A ReplayGain tag value such as "-6.54 dB" as decibels.
pub fn parse_gain(text: &str) -> Option<f32> {
    let number = text.trim().trim_end_matches(|c: char| c.is_alphabetic() || c.is_whitespace());
    number.parse::<f32>().ok().filter(|gain| gain.is_finite() && gain.abs() <= 40.)
}

/// An R128 tag value such as "-1674" as decibels. It counts in 256ths of one,
/// and aims 5 dB lower than ReplayGain does.
pub fn parse_r128(text: &str) -> Option<f32> {
    let steps: i32 = text.trim().parse().ok()?;
    Some(steps as f32 / 256. + 5.).filter(|gain| gain.abs() <= 40.)
}

/// One line of lyrics; `at` is its start in seconds when the lyrics are timed.
#[derive(Clone, Debug, PartialEq)]
pub struct LyricLine {
    pub at: Option<f32>,
    pub text: String,
}

/// Parse lyrics text: LRC (`[mm:ss.xx]line`, possibly several stamps per line)
/// or plain text. LRC metadata tags like `[ar:...]` and the times of single
/// words are dropped, and `[offset:...]` moves every line.
pub fn parse_lyrics(text: &str) -> Vec<LyricLine> {
    let mut lines = Vec::new();
    let mut offset = 0;
    // Editors on Windows begin a file with a mark that is no part of its first line.
    for raw in text.trim_start_matches('\u{feff}').lines() {
        let mut rest = raw.trim();
        let mut stamps = Vec::new();
        let mut metadata = false;
        while let Some(end) = rest.strip_prefix('[').and_then(|r| r.find(']')) {
            let tag = &rest[1..=end];
            match parse_stamp(tag) {
                Some(at) => stamps.push(at),
                None if tag.contains(':') && stamps.is_empty() => {
                    metadata = true;
                    offset = parse_offset(tag).unwrap_or(offset);
                }
                None => break,
            }
            rest = rest[end + 2..].trim_start();
        }
        if metadata && stamps.is_empty() {
            continue;
        }
        let text = without_word_times(rest.trim());
        if stamps.is_empty() {
            lines.push(LyricLine { at: None, text });
        } else {
            lines.extend(stamps.into_iter().map(|at| LyricLine { at: Some(at), text: text.clone() }));
        }
    }
    if lines.iter().any(|l| l.at.is_some()) {
        lines.retain(|l| l.at.is_some());
        lines.sort_by(|a, b| a.at.partial_cmp(&b.at).unwrap_or(std::cmp::Ordering::Equal));
        // Only now, as lines that would come before the song all come at its start.
        for at in lines.iter_mut().filter_map(|line| line.at.as_mut()) {
            *at = (*at - offset as f32 / 1000.).max(0.);
        }
    }
    // Trim blank lines at both ends.
    while lines.last().is_some_and(|l| l.text.is_empty()) {
        lines.pop();
    }
    let first = lines.iter().position(|l| !l.text.is_empty()).unwrap_or(lines.len());
    lines.drain(..first);
    lines
}

/// Whether timed lyrics go on after a song of this length has ended, which
/// means they were timed to a longer version of it.
pub fn runs_past(text: &str, secs: u32) -> bool {
    // Lengths are rounded, and a single line far out is usually a credit.
    let end = secs as f32 + 2.;
    let late = |line: &LyricLine| !line.text.is_empty() && line.at.is_some_and(|at| at > end);
    secs > 0 && parse_lyrics(text).iter().filter(|line| late(line)).count() > 1
}

/// Lyrics without their line times.
pub fn words(text: &str) -> String {
    let lines: Vec<String> = parse_lyrics(text).into_iter().map(|line| line.text).collect();
    lines.join("\n")
}

/// `mm:ss`, `mm:ss.xx` or `hh:mm:ss.xx` to seconds.
fn parse_stamp(tag: &str) -> Option<f32> {
    let mut total = 0.;
    let parts: Vec<&str> = tag.split(':').collect();
    if !(2..=3).contains(&parts.len()) {
        return None;
    }
    for part in parts {
        let value: f32 = part.trim().parse().ok()?;
        if value < 0. {
            return None;
        }
        total = total * 60. + value;
    }
    Some(total)
}

/// The milliseconds of a tag that is an `offset:`. Above 0 the lines come
/// sooner. One that is no whole number moves nothing.
fn parse_offset(tag: &str) -> Option<i64> {
    let (name, ms) = tag.split_once(':')?;
    name.trim().eq_ignore_ascii_case("offset").then(|| ms.trim().parse().unwrap_or(0))
}

/// A line without the times some files have for each word: `<00:12.00>Hello
/// <00:12.50>world`. Anything else in such brackets is part of the text.
fn without_word_times(line: &str) -> String {
    let mut text = String::new();
    let mut rest = line;
    while let Some(start) = rest.find('<') {
        text.push_str(&rest[..start]);
        rest = &rest[start + 1..];
        match rest.split_once('>') {
            Some((tag, after)) if parse_stamp(tag).is_some() => {
                // Between two words there may be a space on either side of it.
                let spaced = text.is_empty() || text.ends_with(char::is_whitespace);
                rest = if spaced { after.trim_start() } else { after };
            }
            _ => text.push('<'),
        }
    }
    text.push_str(rest);
    text.truncate(text.trim_end().len());
    text
}

/// Match an English version of some lyrics to the original, line by line.
/// Timed lyrics are paired by timestamp (within 1.5 s); untimed ones by
/// position when both have the same number of sung lines. `None` when they
/// don't line up well enough to show one under the other.
pub fn align(original: &[LyricLine], english: &[LyricLine]) -> Option<Vec<Option<String>>> {
    let sung = |lines: &[LyricLine]| lines.iter().filter(|l| !l.text.trim().is_empty()).count();
    let wanted = sung(original);
    if wanted == 0 {
        return None;
    }
    let timed = |lines: &[LyricLine]| lines.iter().any(|l| l.at.is_some());
    let out: Vec<Option<String>> = if timed(original) && timed(english) {
        original
            .iter()
            .map(|line| {
                let at = line.at?;
                if line.text.trim().is_empty() {
                    return None;
                }
                english
                    .iter()
                    .filter(|e| !e.text.trim().is_empty())
                    .filter_map(|e| Some(((e.at? - at).abs(), e)))
                    .filter(|(gap, _)| *gap <= 1.5)
                    .min_by(|a, b| a.0.total_cmp(&b.0))
                    .map(|(_, e)| e.text.clone())
            })
            .collect()
    } else if sung(english) == wanted {
        let mut next = english.iter().filter(|l| !l.text.trim().is_empty());
        original
            .iter()
            .map(|line| if line.text.trim().is_empty() { None } else { next.next().map(|e| e.text.clone()) })
            .collect()
    } else {
        return None;
    };
    // Good enough only if nearly every sung line found its partner.
    let matched = out.iter().filter(|l| l.is_some()).count();
    (matched * 10 >= wanted * 8).then_some(out)
}

/// Index of the line being sung at `position` seconds, for timed lyrics.
pub fn current_lyric(lines: &[LyricLine], position: f32) -> Option<usize> {
    lines.iter().rposition(|l| l.at.is_some_and(|at| at <= position))
}

/// Where a lyrics view should scroll to: a line, or the top (`Some(None)`).
/// `None` when it can stay as it is. `shown` is where it last went, if anywhere.
pub fn lyric_move(lines: &[LyricLine], position: f32, shown: Option<Option<usize>>) -> Option<Option<usize>> {
    // Lyrics without times can't be followed: whoever reads them scrolls.
    if lines.iter().all(|line| line.at.is_none()) {
        return None;
    }
    let now = current_lyric(lines, position);
    (shown != Some(now)).then_some(now)
}

/// When the first line after `position` starts, for timed lyrics.
pub fn next_lyric_at(lines: &[LyricLine], position: f32) -> Option<f32> {
    lines.iter().filter_map(|l| l.at).find(|at| *at > position)
}

/// Seconds until the first line after `position` in the song starts, for
/// timed lyrics moved by `timing`, with the song played at `playback` times
/// its own speed.
pub fn until_next_lyric(lines: &[LyricLine], position: f32, timing: LyricsTiming, playback: f32) -> Option<f32> {
    let at = next_lyric_at(lines, timing.in_lyrics(position))?;
    Some((timing.in_song(at) - position).max(0.) / playback.max(0.25))
}

/// How the timed lyrics on screen are moved to fit the song: every line
/// `delay` seconds later, and the lyrics run at `speed` times their own
/// pace, for ones timed to a faster or slower version. A line stamped `at`
/// is sung at `at / speed + delay`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct LyricsTiming {
    pub delay: f32,
    pub speed: f32,
}

impl Default for LyricsTiming {
    fn default() -> Self {
        Self { delay: 0., speed: 1. }
    }
}

impl LyricsTiming {
    /// The furthest lines are moved either way, in seconds.
    pub const DELAY_MOST: f32 = 10.;
    pub const SPEED_LEAST: f32 = 0.5;
    pub const SPEED_MOST: f32 = 1.5;

    /// Whether the lyrics are moved at all.
    pub fn is_set(self) -> bool {
        self != Self::default()
    }

    /// When in the song a line stamped `at` is sung. Never before it starts.
    pub fn in_song(self, at: f32) -> f32 {
        (at / self.speed + self.delay).max(0.)
    }

    /// What the lyrics stamp the moment `song` seconds into the song.
    pub fn in_lyrics(self, song: f32) -> f32 {
        (song - self.delay) * self.speed
    }

    /// The delay as the dialog shows it: "+0.3 s".
    pub fn delay_label(self) -> String {
        let sign = if self.delay > 0. { "+" } else if self.delay < 0. { "−" } else { "" };
        format!("{sign}{:.1} s", self.delay.abs())
    }

    /// What the delay does, in a sentence.
    pub fn delay_hint(self) -> String {
        match self.delay {
            delay if delay > 0. => format!("Lines come {delay:.1} s later."),
            delay if delay < 0. => format!("Lines come {:.1} s earlier.", -delay),
            _ => "Lines show at their own times.".into(),
        }
    }

    /// The speed as the dialog shows it: "1.05×".
    pub fn speed_label(self) -> String {
        format!("{:.2}×", self.speed)
    }

    /// What the speed does, in a sentence.
    pub fn speed_hint(self) -> &'static str {
        match self.speed {
            speed if speed > 1. => "Lines run faster, for a sped-up version.",
            speed if speed < 1. => "Lines run slower, for a slowed version.",
            _ => "The same speed as the song.",
        }
    }

    /// The same within what the dialog offers, on its steps of a tenth of a
    /// second and a hundredth of the speed. What is not a number, or would
    /// leave nothing to divide by, is put at rest: a file can say anything.
    pub fn tidied(self) -> Self {
        let delay = if self.delay.is_nan() { 0. } else { self.delay.clamp(-Self::DELAY_MOST, Self::DELAY_MOST) };
        let speed = if self.speed.is_nan() || self.speed == 0. {
            1.
        } else {
            self.speed.clamp(Self::SPEED_LEAST, Self::SPEED_MOST)
        };
        // Whole tenths and hundredths, with no trace of the sums that got there.
        Self { delay: (delay * 10.).round() / 10. + 0., speed: (speed * 100.).round() / 100. }
    }
}

pub fn format_time(secs: u32) -> String {
    if secs >= 3600 {
        format!("{}:{:02}:{:02}", secs / 3600, secs / 60 % 60, secs % 60)
    } else {
        format!("{}:{:02}", secs / 60, secs % 60)
    }
}

/// A stable hue (0.0..1.0) for placeholder art, derived from a name.
pub fn hue_of(name: &str) -> f32 {
    let mut h: u32 = 2166136261;
    for b in name.bytes() {
        h = (h ^ b as u32).wrapping_mul(16777619);
    }
    (h % 360) as f32 / 360.
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_wait_for_the_next_line_goes_by_the_delay_and_the_speeds() {
        let line = |at: f32| LyricLine { at: Some(at), text: "la".into() };
        let lines = [line(10.), line(20.)];
        let wait = |position: f32, delay: f32, speed: f32, playback: f32| {
            until_next_lyric(&lines, position, LyricsTiming { delay, speed }, playback).unwrap()
        };
        assert!((wait(9., 0., 1., 1.) - 1.).abs() < 1e-4);
        // Half a second later, the line stamped 10 is a second and a half away.
        assert!((wait(9., 0.5, 1., 1.) - 1.5).abs() < 1e-4);
        // Lyrics that run double: at 9 the song sings what is stamped 18, and 20 comes a second on.
        assert!((wait(9., 0., 2., 1.) - 1.).abs() < 1e-4);
        // The song itself played at double speed gets there in half the time.
        assert!((wait(9., 0., 1., 2.) - 0.5).abs() < 1e-4);
        // Past the last line there is nothing to wait for.
        assert_eq!(until_next_lyric(&lines, 25., LyricsTiming::default(), 1.), None);
    }

    #[test]
    fn a_timing_says_what_it_does() {
        let said = |delay: f32, speed: f32| {
            let timing = LyricsTiming { delay, speed };
            (timing.delay_label(), timing.delay_hint(), timing.speed_label(), timing.speed_hint())
        };
        assert_eq!(
            said(0., 1.),
            ("0.0 s".into(), "Lines show at their own times.".into(), "1.00×".into(), "The same speed as the song.")
        );
        let (label, hint, speed, about) = said(0.3, 1.05);
        assert_eq!((label.as_str(), hint.as_str()), ("+0.3 s", "Lines come 0.3 s later."));
        assert_eq!((speed.as_str(), about), ("1.05×", "Lines run faster, for a sped-up version."));
        // A real minus sign, as wide as the plus.
        let (label, hint, speed, about) = said(-10., 0.5);
        assert_eq!((label.as_str(), hint.as_str()), ("−10.0 s", "Lines come 10.0 s earlier."));
        assert_eq!((speed.as_str(), about), ("0.50×", "Lines run slower, for a slowed version."));
    }

    #[test]
    fn lyrics_at_rest_are_where_they_are_stamped() {
        let rest = LyricsTiming::default();
        assert!(!rest.is_set());
        assert_eq!((rest.in_song(42.5), rest.in_lyrics(42.5)), (42.5, 42.5));
    }

    #[test]
    fn a_delay_moves_every_line_later() {
        let late = LyricsTiming { delay: 0.3, speed: 1. };
        assert!(late.is_set());
        assert!((late.in_song(10.) - 10.3).abs() < 1e-4);
        // The song at 10.3 is singing what is stamped 10.
        assert!((late.in_lyrics(10.3) - 10.).abs() < 1e-4);
        // Earlier, and never before the song starts.
        let early = LyricsTiming { delay: -2., speed: 1. };
        assert_eq!(early.in_song(5.), 3.);
        assert_eq!(early.in_song(1.), 0.);
    }

    #[test]
    fn a_speed_fits_lyrics_timed_to_a_faster_or_slower_song() {
        // Lyrics that run a tenth fast: what they stamp 110 is sung at 100.
        let fast = LyricsTiming { delay: 0., speed: 1.1 };
        assert!(fast.is_set());
        assert!((fast.in_song(110.) - 100.).abs() < 1e-3);
        let both = LyricsTiming { delay: 1.5, speed: 0.8 };
        assert!((both.in_song(80.) - 101.5).abs() < 1e-3);
        for at in [0.5, 12., 200.] {
            assert!((both.in_lyrics(both.in_song(at)) - at).abs() < 1e-3, "{at}");
        }
    }

    #[test]
    fn a_timing_from_a_file_is_brought_into_range() {
        let tidy = |delay: f32, speed: f32| LyricsTiming { delay, speed }.tidied();
        // Nothing to divide by, or not a number: at rest.
        assert_eq!(tidy(0., 0.).speed, 1.);
        assert_eq!(tidy(f32::NAN, f32::NAN), LyricsTiming::default());
        assert_eq!(tidy(f32::INFINITY, -3.), LyricsTiming { delay: 10., speed: 0.5 });
        assert_eq!(tidy(-40., 9.), LyricsTiming { delay: -10., speed: 1.5 });
        // To the steps the dialog moves in, so that a value shows as it is kept.
        let stepped = tidy(0.26, 1.014);
        assert!((stepped.delay - 0.3).abs() < 1e-5 && (stepped.speed - 1.01).abs() < 1e-5, "{stepped:?}");
        // A hair off rest, as sums of steps come out, is rest.
        assert!(tidy(0.04, 1.004).delay == 0. && !tidy(0.04, 1.004).is_set());
        assert!(!tidy(-0.000_01, 0.999_99).is_set());
    }


    #[test]
    fn lyrics_rest_at_the_top_until_the_first_line() {
        let line = |at| LyricLine { at, text: String::new() };
        let timed = [line(Some(14.)), line(Some(20.)), line(Some(90.))];
        assert_eq!(lyric_move(&timed, 0., None), Some(None), "a new song starts at the top");
        assert_eq!(lyric_move(&timed, 1., Some(None)), None, "and stays there");
        assert_eq!(lyric_move(&timed, 15., Some(None)), Some(Some(0)));
        assert_eq!(lyric_move(&timed, 16., Some(Some(0))), None);
        assert_eq!(lyric_move(&timed, 21., Some(Some(0))), Some(Some(1)));
        // Back to before the first line, by seeking or starting over.
        assert_eq!(lyric_move(&timed, 2., Some(Some(2))), Some(None));
        // Without times there is nothing to follow, so whoever reads is left alone.
        let plain = [line(None), line(None)];
        assert_eq!(lyric_move(&plain, 30., None), None);
    }

    #[test]
    fn finds_when_the_next_line_starts() {
        let line = |at| LyricLine { at, text: String::new() };
        let lines = [line(Some(2.)), line(Some(5.)), line(None), line(Some(9.))];
        assert_eq!(next_lyric_at(&lines, 0.), Some(2.));
        // On a line's own start, that line is already the current one.
        assert_eq!(next_lyric_at(&lines, 2.), Some(5.));
        assert_eq!(next_lyric_at(&lines, 6.), Some(9.), "lines without a time are skipped");
        assert_eq!(next_lyric_at(&lines, 9.), None);
        assert_eq!(next_lyric_at(&[line(None)], 0.), None);
    }

    fn track(artist: &str, album: &str, n: u32, title: &str, added: i64) -> Track {
        Track {
            source_id: "s".into(),
            locator: Locator::Subsonic(title.into()),
            title: title.into(),
            artist: artist.into(),
            album: album.into(),
            album_artist: artist.into(),
            disc: 1,
            number: n,
            secs: 60,
            added,
            cover: None,
            cover_id: None,
            bitrate: None,
            format: None,
            bit_depth: None,
            sample_rate: None,
            gain_track: None,
            gain_album: None,
            year: None,
        }
    }

    #[test]
    fn an_album_has_the_latest_year_of_its_tracks() {
        let of = |n: u32, title: &str, year: Option<u32>| Track { year, ..track("A", "One", n, title, 0) };
        let lib =
            Library::build(vec![of(1, "a", Some(2023)), of(2, "b", None), of(3, "c", Some(2024)), track("A", "Two", 1, "d", 0)]);
        let years: Vec<(&str, Option<u32>)> = lib.albums.iter().map(|album| (album.title.as_str(), album.year)).collect();
        assert_eq!(years, [("One", Some(2024)), ("Two", None)]);
    }

    #[test]
    fn a_track_written_before_years_still_loads() {
        let mut written = serde_json::to_value(track("A", "One", 1, "a", 0)).unwrap();
        written.as_object_mut().unwrap().remove("year");
        let read: Track = serde_json::from_value(written).unwrap();
        assert_eq!(read.year, None);
    }

    #[test]
    fn songs_set_aside_are_only_found_by_key() {
        let shown = track("B", "Two", 1, "b1", 1);
        // Newest, first by name, and one of them on an album that is shown.
        let aside = [track("A", "One", 1, "a1", 9), track("B", "Two", 2, "b2", 8)];
        let lib = Library::build_with(vec![shown.clone()], vec![aside[0].clone(), aside[1].clone(), shown.clone()]);
        assert_eq!((lib.shown_tracks, lib.shown_albums), (1, 1));
        assert_eq!(lib.tracks.len(), 3, "one the library holds is not set aside too");
        assert_eq!((lib.recent_tracks.as_slice(), lib.recent_albums.as_slice()), ([0].as_slice(), [0].as_slice()));
        assert_eq!(lib.albums[0].tracks, [0]);
        assert_eq!(lib.artists.iter().map(|a| a.name.as_str()).collect::<Vec<_>>(), ["B"]);
        assert_eq!(lib.artists[0].albums, [0]);
        assert!(lib.search("a1").is_empty() && lib.search("b2").is_empty());
        assert_eq!(lib.search("b1"), [0]);
        for song in &aside {
            let at = lib.by_key[&song.key()];
            assert_eq!(lib.tracks[at].title, song.title);
            assert!(lib.albums[lib.album_of[at]].tracks.contains(&at), "its cover can be looked up");
        }
        let none = Library::build_with(Vec::new(), vec![shown]);
        assert_eq!((none.shown_tracks, none.shown_albums, none.artists.len()), (0, 0, 0));
    }

    #[test]
    fn groups_albums_and_artists_in_order() {
        let lib = Library::build(vec![
            track("B", "Two", 2, "b2", 5),
            track("A", "One", 1, "a1", 1),
            track("B", "Two", 1, "b1", 9),
            track("b", "Three", 1, "c1", 3),
        ]);
        assert_eq!(lib.albums.len(), 3);
        assert_eq!(lib.artists.len(), 2, "artist names group case-insensitively");
        let two = lib.albums.iter().find(|a| a.title == "Two").unwrap();
        let titles: Vec<_> = two.tracks.iter().map(|&i| lib.tracks[i].title.as_str()).collect();
        assert_eq!(titles, ["b1", "b2"]);
        assert_eq!(two.added, 9);
        assert_eq!(lib.tracks[lib.recent_tracks[0]].title, "b1");
        assert_eq!(lib.albums[lib.recent_albums[0]].title, "Two");
    }

    /// A folder of its own for a test's files.
    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("symphh-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    use crate::sources::tiny_picture as picture;

    fn listed(name: &str, picture: Option<&PathBuf>) -> SourceArtist {
        SourceArtist { name: name.into(), id: None, picture_id: picture.map(|_| name.to_string()), picture: picture.cloned() }
    }

    fn shown(lib: &Library, name: &str) -> Option<PathBuf> {
        lib.artists.iter().find(|a| a.name == name).unwrap().picture.clone()
    }

    #[test]
    fn artists_get_the_picture_a_source_has_of_them() {
        let dir = scratch("artist-pictures");
        let (ado, eve) = (dir.join("ado"), dir.join("eve"));
        std::fs::write(&ado, picture()).unwrap();
        let mut lib = Library::build(vec![
            track("Ado", "Kyougen", 1, "a", 0),
            track("Eve", "Smile", 1, "b", 0),
            track("Listed", "Bare", 1, "c", 0),
            track("Nobody", "None", 1, "d", 0),
        ]);
        assert_eq!(shown(&lib, "Ado"), None);
        lib.set_artist_pictures(&[listed("ADO", Some(&ado)), listed("Eve", Some(&eve)), listed("Listed", None)]);
        assert_eq!(shown(&lib, "Ado"), Some(ado), "whatever the capitals");
        assert_eq!(shown(&lib, "Listed"), None);
        assert_eq!(shown(&lib, "Nobody"), None);
        // Eve's has not been downloaded yet. Once it is, it is picked up.
        assert_eq!(shown(&lib, "Eve"), None);
        assert!(!lib.refresh_covers());
        std::fs::write(&eve, picture()).unwrap();
        assert!(lib.refresh_covers());
        assert_eq!(shown(&lib, "Eve"), Some(eve));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn artists_credited_together_show_a_collage_of_those_with_a_picture() {
        let dir = scratch("joint-credit");
        let (ado, eve, duo) = (dir.join("ado"), dir.join("eve"), dir.join("duo"));
        for path in [&ado, &eve, &duo] {
            std::fs::write(path, picture()).unwrap();
        }
        let mut lib = Library::build(vec![
            track("Ado, Nobody & Eve", "Split", 1, "a", 0),
            track("Ado x Nobody", "One of two", 1, "b", 0),
            track("Eve • Ado", "A pair with a name", 1, "c", 0),
        ]);
        lib.set_artist_pictures(&[
            listed("Ado", Some(&ado)),
            listed("eve", Some(&eve)),
            // A server lists a joint credit as one more artist, without a picture.
            listed("Ado, Nobody & Eve", None),
            listed("Eve • Ado", Some(&duo)),
        ]);
        assert_eq!(shown(&lib, "Ado x Nobody"), Some(ado.clone()), "one picture needs no collage");
        assert_eq!(shown(&lib, "Eve • Ado"), Some(duo), "a picture under the credit's own name comes first");
        // Two of the three have a picture. Until the collage is made, the first of them shows.
        let collage = crate::sources::collage::path(&[ado.clone(), eve.clone()]);
        assert_eq!(shown(&lib, "Ado, Nobody & Eve"), Some(ado.clone()));
        assert_eq!(lib.wanted_collages(), [(collage.clone(), vec![ado, eve])]);
        assert!(!lib.refresh_covers());
        std::fs::write(&collage, picture()).unwrap();
        assert!(lib.refresh_covers());
        assert_eq!(shown(&lib, "Ado, Nobody & Eve"), Some(collage));
        assert!(lib.wanted_collages().is_empty());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_collage_is_of_the_first_four_with_a_picture() {
        let dir = scratch("large-credit");
        let names = ["A", "B", "C", "D", "E"];
        let paths: Vec<PathBuf> = names.iter().map(|name| dir.join(name)).collect();
        // The second has not been downloaded.
        for path in paths.iter().filter(|path| !path.ends_with("B")) {
            std::fs::write(path, picture()).unwrap();
        }
        let mut lib = Library::build(vec![track("A, B, C, D, E", "All", 1, "a", 0)]);
        let known: Vec<SourceArtist> = names.iter().zip(&paths).map(|(name, path)| listed(name, Some(path))).collect();
        lib.set_artist_pictures(&known);
        let [a, _, c, d, e] = <[PathBuf; 5]>::try_from(paths).unwrap();
        let members = vec![a, c, d, e];
        assert_eq!(lib.wanted_collages(), [(crate::sources::collage::path(&members), members)]);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn what_search_knows_of_readings_can_be_forgotten() {
        let mut lib = Library::build(vec![track("Mira", "Tide", 1, "桜の木", 0)]);
        // Read with the dictionary, so its reading finds it.
        assert_eq!(lib.search("sakura"), [0]);
        assert!(lib.search_text.get().is_some());
        lib.forget_readings();
        assert!(lib.search_text.get().is_none(), "the next search reads the names again");
        assert_eq!(lib.search("sakura"), [0]);
    }

    #[test]
    fn a_damaged_cover_is_passed_over() {
        let dir = scratch("damaged-cover-in-library");
        let (damaged, good) = (dir.join("damaged"), dir.join("good"));
        std::fs::write(&damaged, vec![0u8; 4096]).unwrap();
        std::fs::write(&good, picture()).unwrap();
        let mut first = track("A", "One", 1, "a1", 0);
        first.cover = Some(damaged);
        let mut second = track("A", "One", 2, "a2", 0);
        second.cover = Some(good.clone());
        let lib = Library::build(vec![first, second]);
        assert_eq!(lib.albums[0].cover, Some(good));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn search_matches_any_field_case_insensitively() {
        let lib = Library::build(vec![track("Mira", "Tide", 1, "Harbour", 0), track("Oak", "North", 1, "Pine", 0)]);
        assert_eq!(lib.search("  ").len(), 0);
        assert_eq!(lib.search("harb").len(), 1);
        assert_eq!(lib.search("OAK").len(), 1);
        assert_eq!(lib.search("north").len(), 1);
        assert_eq!(lib.search("zzz").len(), 0);
    }

    #[test]
    fn search_is_forgiving() {
        let lib = Library::build(vec![
            track("CONTROL Resonant", "Zoe's Mixtape", 1, "Manalan Mailla", 0),
            track("Vilma Jää", "Kosto", 1, "Don't Stop", 0),
            track("Daft Punk", "Discovery", 1, "Harder, Better, Faster, Stronger", 0),
            track("MOB CHOIR", "99", 1, "99.9", 0),
        ]);
        let titles = |query: &str| -> Vec<&str> {
            lib.search(query).into_iter().map(|i| lib.tracks[i].title.as_str()).collect()
        };
        // Words from different fields, in any order.
        assert_eq!(titles("resonant manalan"), ["Manalan Mailla"]);
        assert_eq!(titles("mailla control"), ["Manalan Mailla"]);
        // Accents and punctuation don't have to be typed.
        assert_eq!(titles("jaa"), ["Don't Stop"]);
        assert_eq!(titles("dont stop"), ["Don't Stop"]);
        assert_eq!(titles("zoes mixtape"), ["Manalan Mailla"]);
        assert_eq!(titles("harder better faster"), ["Harder, Better, Faster, Stronger"]);
        // A typo in a longer word is forgiven; short words must be right.
        assert_eq!(titles("manalan maila"), ["Manalan Mailla"]);
        assert_eq!(titles("discovry"), ["Harder, Better, Faster, Stronger"]);
        assert_eq!(titles("daftpunk"), ["Harder, Better, Faster, Stronger"]);
        assert!(titles("dafx").is_empty());
        assert!(titles("resonant kosto").is_empty(), "every word has to match the same track");
        assert_eq!(titles("99 9"), ["99.9"]);
    }

    /// The names of the artists and the titles of the albums found.
    fn names(lib: &Library, words: &str) -> (Vec<String>, Vec<String>) {
        let found = lib.found(words);
        let artists = found.artists.iter().map(|&artist| lib.artists[artist].name.clone()).collect();
        (artists, found.albums.iter().map(|&album| lib.albums[album].title.clone()).collect())
    }

    #[test]
    fn albums_and_artists_are_found_by_their_own_names() {
        let lib = Library::build(vec![
            track("Aru", "Harbour", 1, "Night", 0),
            track("Aru", "Harbour", 2, "Day", 0),
            track("Bee", "Other", 1, "Harbour lights", 0),
            track("Beyoncé", "Lemonade", 1, "Sorry", 0),
        ]);
        let empty: [&str; 0] = [];
        assert_eq!(names(&lib, "harbour"), (vec![], vec!["Harbour".into()]), "a song's title finds the song alone");
        assert_eq!(lib.found("harbour").tracks, lib.search("harbour"));
        assert_eq!(lib.found("harbour").tracks.len(), 3);
        for words in ["beyonce", "BEYONCÉ", "Ｂｅｙｏｎｃé", "beyonse"] {
            assert_eq!(names(&lib, words), (vec!["Beyoncé".into()], vec!["Lemonade".into()]), "{words}");
        }
        // Words of both, in any order: the album has them all, its artist has not.
        assert_eq!(names(&lib, "lemonade beyonce"), (vec![], vec!["Lemonade".into()]));
        assert_eq!(names(&lib, "sorry beyonce"), (vec![], vec![]));
        assert_eq!(lib.found("sorry beyonce").tracks.len(), 1);
        assert_eq!(names(&lib, "lemonade aru").1, empty);
        for nothing in ["", "  ", "'", "?!"] {
            assert_eq!(lib.found(nothing), Found::default());
        }
    }

    #[test]
    fn whole_names_are_found_before_parts_of_them() {
        let of = |artist: &str, album: &str| track(artist, album, 1, "x", 0);
        let lib = Library::build(vec![
            of("Tornado", "Zebra"),
            of("Big Ado", "Yak"),
            of("Adore", "Wolf"),
            of("Ado", "Kyougen"),
            of("Mira", "Ado"),
            of("Mira", "Much Ado"),
            of("Mira", "Adorned"),
        ]);
        let (artists, albums) = names(&lib, "ado");
        assert_eq!(artists, ["Ado", "Adore", "Big Ado", "Tornado"]);
        // A title before an artist who fits as well.
        assert_eq!(albums, ["Ado", "Kyougen", "Adorned", "Wolf", "Yak", "Much Ado", "Zebra"]);
        // Words run together are the whole name too.
        assert_eq!(names(&lib, "bigado").0, ["Big Ado"]);
    }

    #[test]
    fn an_artist_is_found_by_the_name_their_songs_have() {
        let by = |artist: &str, title: &str| Track { album_artist: "Yorushika".into(), ..track(artist, "Elma", 1, title, 0) };
        let lib = Library::build(vec![by("ヨルシカ", "a"), by("ヨルシカ", "b")]);
        for words in ["ヨルシカ", "yorushika", "ヨル"] {
            assert_eq!(names(&lib, words), (vec!["Yorushika".into()], vec!["Elma".into()]), "{words}");
        }
        // One they made a single song with is not them.
        let lib = Library::build(vec![by("Yorushika", "a"), by("Aimer", "b")]);
        assert_eq!(names(&lib, "aimer"), (vec![], vec![]));
        assert_eq!(lib.search("aimer").len(), 1);
    }

    #[test]
    fn what_is_hidden_is_not_found() {
        let lib = Library::build_with(vec![track("Aru", "Harbour", 1, "Night", 0)], vec![track("Bee", "Harbour", 1, "Dusk", 0)]);
        assert_eq!((lib.tracks.len(), lib.albums.len()), (2, 2));
        assert_eq!(lib.found("harbour"), Found { artists: vec![], albums: vec![0], tracks: vec![0] });
        assert_eq!(lib.found("bee"), Found::default());
    }

    #[test]
    fn kana_keep_their_voicing_marks() {
        assert_ne!(fold("が"), fold("か"));
        assert_ne!(fold("パ"), fold("ハ"));
        // However they are written: in one piece, in two, or half as wide.
        assert_eq!(fold("か\u{3099}"), fold("が"));
        assert_eq!(fold("ｶﾞﾊﾟ"), fold("ガパ"));
        assert_eq!(fold("Ａｄｏ　Ｊää"), "ado jaa");
        let lib = Library::build(vec![track("A", "あ", 1, "かき", 0), track("B", "い", 1, "がき", 0), track("C", "う", 1, "한글", 0)]);
        let titles = |words: &str| lib.search(words).iter().map(|&i| lib.tracks[i].title.as_str()).collect::<Vec<_>>();
        assert_eq!((titles("か"), titles("が")), (vec!["かき"], vec!["がき"]));
        // A syllable of Korean is found before it is finished.
        assert_eq!((titles("하"), titles("한글")), (vec!["한글"], vec!["한글"]));
    }

    /// A library of made-up words, some in other scripts, and the words.
    fn made_up(songs: usize) -> (Library, Vec<String>) {
        let mut state = 7u32;
        let mut pick = move |of: usize| {
            state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            (state >> 8) as usize % of
        };
        const PARTS: [&str; 14] = ["lo", "mi", "ra", "ven", "tor", "sha", "el", "ni", "ast", "er", "ing", "é", "か", "火"];
        let words: Vec<String> = (0..songs / 4).map(|_| (0..1 + pick(5)).map(|_| PARTS[pick(14)]).collect()).collect();
        let mut name = || (0..1 + pick(3)).map(|_| words[pick(words.len())].as_str()).collect::<Vec<_>>().join([" ", "-", "'"][pick(3)]);
        let artists: Vec<String> = (0..songs / 20).map(|_| name()).collect();
        let song = |n: usize| {
            let (album, artist) = (n / 8, &artists[n / 8 % artists.len()]);
            let by = if n.is_multiple_of(9) { &artists[n % artists.len()] } else { artist };
            let named = Track { album_artist: artist.clone(), ..track(by, &words[album], n as u32 % 8, "", n as i64) };
            Track { title: name(), ..named }
        };
        (Library::build((0..songs).map(song).collect()), words)
    }

    /// What `found` is to give, worked out with no regard to the time it takes.
    fn found_slowly(lib: &Library, words: &str) -> Found {
        let (text, query) = (lib.search_text(), fold(words));
        let together = query.replace(' ', "");
        let forms = |name: u32| text.forms_of(name).iter().map(|form| (text.part(form.words), text.part(form.together)));
        let score = |word: &str, name: u32| {
            let allowed = [0, 0, 0, 0, 0, 1, 1, 1, 1].get(word.chars().count()).copied().unwrap_or(2);
            let of = |(words, together): (&str, &str)| {
                let each = words.split(' ').map(|other| match other.strip_prefix(word) {
                    Some("") => 4,
                    Some(_) => 3,
                    None if together.contains(word) => 2,
                    None => slips(word, other, allowed).is_some() as u32,
                });
                each.max().unwrap()
            };
            forms(name).map(of).max().unwrap()
        };
        let each = |rate: &dyn Fn(&str) -> u32| query.split(' ').map(rate).collect::<Vec<u32>>();
        let track = |names: &[u32; 4]| {
            let found = each(&|word| {
                let weighed = [(0, 3), (1, 2), (2, 2), (3, 1)].map(|(name, weight)| (score(word, names[name]), weight));
                weighed.into_iter().filter(|(score, _)| *score > 0).map(|(score, weight)| score * 10 + weight).max().unwrap_or(0)
            });
            let as_typed = forms(names[0]).any(|(words, _)| words.contains(&query));
            if found.contains(&0) { 0 } else { found.iter().sum::<u32>() + if as_typed { 20 } else { 0 } }
        };
        let by_songs = |album: usize, names: &[u32]| {
            let song = |song: &usize| {
                let names = [names, &[text.tracks[*song][1]]].concat();
                each(&|word| names.iter().map(|name| score(word, *name)).max().unwrap()).into_iter().min().unwrap()
            };
            lib.albums[album].tracks.iter().map(song).min().unwrap()
        };
        let whole = |name: u32| {
            let begins = |(_, name): (&str, &str)| if name == together { 6 } else if name.starts_with(&together) { 5 } else { 0 };
            forms(name).map(begins).max().unwrap()
        };
        let album = |(place, [title, artist]): (usize, &[u32; 2])| match by_songs(place, &[*title, *artist]) {
            0 => 0,
            fit => (2 * whole(*title) + 1).max(2 * whole(*artist)).max(2 * fit),
        };
        let artist = |(place, name): (usize, &u32)| {
            let fit = lib.artists[place].albums.iter().map(|album| by_songs(*album, &[*name])).min().unwrap();
            if fit == 0 { 0 } else { fit.max(whole(*name)) }
        };
        let in_order = |scores: Vec<u32>| {
            let mut places: Vec<usize> = (0..scores.len()).filter(|place| scores[*place] > 0).collect();
            places.sort_by_key(|place| (std::cmp::Reverse(scores[*place]), *place));
            places
        };
        Found {
            artists: in_order(text.artists.iter().enumerate().map(artist).collect()),
            albums: in_order(text.albums.iter().enumerate().map(album).collect()),
            tracks: in_order(text.tracks.iter().map(track).collect()),
        }
    }

    /// All that makes search quick changes neither the hits nor their order.
    #[test]
    fn search_finds_the_same_by_its_short_cuts() {
        let (lib, words) = made_up(400);
        let whole: Vec<&String> = words.iter().take(60).collect();
        let begun = |n: usize| whole[n].chars().take(1 + n % 4).collect::<String>();
        let mistyped = |n: usize| whole[n].chars().enumerate().map(|(i, c)| if i == n % 7 { 'x' } else { c }).collect::<String>();
        let mut asked: Vec<String> = whole.iter().map(|word| word.to_string()).collect();
        for n in 0..whole.len() {
            let other = whole[(n + 7) % whole.len()];
            asked.extend([begun(n), mistyped(n), format!("{} {other}", begun(n)), format!("{other}{}", whole[n]), format!("{} a {}", begun(n), mistyped(n))]);
        }
        asked.extend(lib.tracks.iter().step_by(9).map(|track| track.title.clone()));
        asked.extend(["ka", "ka lo", "か", "zzz", "lo zzz"].map(String::from));
        let mut hits = 0;
        for words in &asked {
            let found = lib.found(words);
            hits += found.artists.len().min(1) + found.albums.len().min(1) + found.tracks.len().min(1);
            assert_eq!(found, found_slowly(&lib, words), "{words:?}");
        }
        assert!(hits > asked.len(), "{hits} of {}", asked.len());
    }

    #[test]
    fn search_ranks_titles_first_and_reads_other_scripts() {
        let lib = Library::build(vec![
            track("Stop", "Halt", 1, "Go", 0),
            track("Mira", "Tide", 1, "Stop", 0),
            track("Mira", "Tide", 2, "Unstoppable", 0),
            track("女王蜂", "十", 1, "火炎", 0),
            track("アイナ", "夜", 1, "きえないで", 0),
        ]);
        let titles = |query: &str| -> Vec<&str> {
            lib.search(query).into_iter().map(|i| lib.tracks[i].title.as_str()).collect()
        };
        // The exact title first, then a title that contains it, then the artist of that name.
        assert_eq!(titles("stop"), ["Stop", "Unstoppable", "Go"]);
        // Typed in Latin letters.
        assert_eq!(titles("kienaide"), ["きえないで"]);
        assert_eq!(titles("火炎"), ["火炎"]);
    }

    #[test]
    fn parses_timed_and_plain_lyrics() {
        let timed = parse_lyrics("[ar:Someone]\n[00:12.50]Second\n[00:01.00][01:05]First\n\n");
        let got: Vec<_> = timed.iter().map(|l| (l.at, l.text.as_str())).collect();
        assert_eq!(got, [(Some(1.0), "First"), (Some(12.5), "Second"), (Some(65.0), "First")]);
        assert_eq!(current_lyric(&timed, 0.5), None);
        assert_eq!(current_lyric(&timed, 12.5), Some(1));
        assert_eq!(current_lyric(&timed, 999.), Some(2));

        let plain = parse_lyrics("\nLine one\n\n[Chorus]\nLine two\n");
        let got: Vec<_> = plain.iter().map(|l| (l.at, l.text.as_str())).collect();
        assert_eq!(got, [(None, "Line one"), (None, ""), (None, "[Chorus]"), (None, "Line two")]);
        assert_eq!(current_lyric(&plain, 10.), None);
        assert!(parse_lyrics("").is_empty());
    }

    /// Lyrics as they are parsed, to compare with.
    fn parsed(text: &str) -> Vec<(Option<f32>, String)> {
        parse_lyrics(text).into_iter().map(|line| (line.at, line.text)).collect()
    }

    #[test]
    fn an_offset_moves_every_line() {
        let at = |text: &str| parsed(text).into_iter().map(|(at, _)| at.unwrap()).collect::<Vec<_>>();
        // Above nought the lines come sooner, wherever the tag stands.
        assert_eq!(at("[offset:+500]\n[00:02.00]one\n[00:04.50]two"), [1.5, 4.]);
        assert_eq!(at("[00:02.00]one\n[00:04.50]two\n[Offset: 500 ]"), [1.5, 4.]);
        assert_eq!(at("[offset:-1500]\n[00:02.00]one"), [3.5]);
        // Never before the song starts, and still in their order.
        let early = parsed("[offset:3000]\n[00:02.50][00:09.00]two\n[00:01.00]one");
        assert_eq!(early, [(Some(0.), "one".into()), (Some(0.), "two".into()), (Some(6.), "two".into())]);
        // One that is no number moves nothing.
        for odd in ["", "soon", "+", "1e", "5,5", "nan"] {
            assert_eq!(at(&format!("[offset:{odd}]\n[00:02.00]one")), [2.], "{odd:?}");
        }
        // Lines without times have nothing to move.
        assert_eq!(parsed("[offset:500]\none"), [(None, "one".into())]);
    }

    #[test]
    fn a_mark_at_the_start_of_the_file_does_not_cost_the_first_line() {
        assert_eq!(parsed("\u{feff}[offset:500]\n[00:02.00]one"), [(Some(1.5), "one".into())]);
        assert_eq!(parsed("\u{feff}[00:02.00]one\n[00:04.00]two").len(), 2);
        assert_eq!(parsed("\u{feff}one"), [(None, "one".into())]);
    }

    #[test]
    fn the_times_of_single_words_do_not_show() {
        let line = |text: &str| parsed(&format!("[00:12.00]{text}")).remove(0).1;
        assert_eq!(line("<00:12.00>Hello <00:12.50>wor<00:12.70>ld<00:13.00>"), "Hello world");
        assert_eq!(line(" <00:12.00> When <00:12.16> the <00:12.82> truth"), "When the truth");
        assert_eq!(line("<00:12.00>\u{6b4c}<00:12.50>\u{3046}"), "\u{6b4c}\u{3046}");
        // Only what is a time goes.
        for kept in ["I <3 you", "<laughs> no", "a < b > c", "<3 <3", "<note: loud>", "<"] {
            assert_eq!(line(kept), kept);
        }
        assert_eq!(line("I <3 <00:12.50>you"), "I <3 you");
        // In lyrics without times for their lines too.
        assert_eq!(parsed("<00:12.00>Hello <00:12.50>world"), [(None, "Hello world".into())]);
        assert_eq!(words("[00:12.00]<00:12.00>Hello <00:12.50>world"), "Hello world");
    }

    #[test]
    fn aligns_english_versions() {
        let line = |at: Option<f32>, text: &str| LyricLine { at, text: text.into() };
        let original = [line(Some(1.), "uno"), line(Some(5.), "dos"), line(Some(9.), "tres")];
        let english = [line(Some(1.2), "one"), line(Some(4.8), "two"), line(Some(9.9), "three")];
        let texts = |v: Option<Vec<Option<String>>>| v.map(|v| v.into_iter().map(|l| l.unwrap_or_default()).collect::<Vec<_>>());
        assert_eq!(texts(align(&original, &english)).unwrap(), ["one", "two", "three"]);
        // Too few lines land near a timestamp: not the same arrangement.
        let off = [line(Some(30.), "x"), line(Some(40.), "y"), line(Some(1.), "one")];
        assert_eq!(align(&original, &off), None);
        // Untimed: same number of sung lines pairs up in order, blanks stay blank.
        let plain = [line(None, "uno"), line(None, ""), line(None, "dos")];
        let plain_en = [line(None, "one"), line(None, "two")];
        assert_eq!(align(&plain, &plain_en).unwrap(), [Some("one".to_string()), None, Some("two".to_string())]);
        assert_eq!(align(&plain, &[line(None, "only one")]), None);
    }

    #[test]
    fn describes_quality() {
        let mut t = track("A", "B", 1, "c", 0);
        assert_eq!(t.quality(None), None);
        assert_eq!(t.quality(Some(48_000)).as_deref(), Some("48 kHz"));
        (t.format, t.bit_depth, t.bitrate, t.sample_rate) = (Some("FLAC".into()), Some(16), Some(989), Some(44_100));
        assert_eq!(t.quality(Some(48_000)).as_deref(), Some("FLAC / 16 bit / 989 kbps / 44.1 kHz"));
        // Lossy files have no bit depth.
        (t.format, t.bit_depth, t.bitrate) = (Some("MP3".into()), None, Some(320));
        assert_eq!(t.quality(None).as_deref(), Some("MP3 / 320 kbps / 44.1 kHz"));
    }

    #[test]
    fn parses_replaygain_tags() {
        assert_eq!(parse_gain("-6.54 dB"), Some(-6.54));
        assert_eq!(parse_gain("+2.1dB"), Some(2.1));
        assert_eq!(parse_gain(" 0.00 "), Some(0.));
        assert_eq!(parse_gain("loud"), None);
        assert_eq!(parse_gain("999 dB"), None);
        assert_eq!(parse_gain("+3.2 dB"), Some(3.2));
        assert_eq!(parse_gain("-7"), Some(-7.));
        assert_eq!(parse_r128("-1674"), Some(-1674. / 256. + 5.));
        assert_eq!(parse_r128(" 0 "), Some(5.));
        assert_eq!(parse_r128("+256"), Some(6.));
        // No whole number, and beyond 40 dB.
        for odd in ["", "-6.54 dB", "1.5", "loud", "32767", "-32768", "99999999999"] {
            assert_eq!(parse_r128(odd), None, "{odd}");
        }
    }

    #[test]
    fn formats_time() {
        assert_eq!(format_time(0), "0:00");
        assert_eq!(format_time(214), "3:34");
        assert_eq!(format_time(3723), "1:02:03");
    }

    #[test]
    fn notices_lyrics_that_outlast_the_song() {
        let text = "[00:10.00]one\n[01:30.00]two\n[02:00.00]three\n[04:05.79]four";
        assert!(runs_past(text, 98));
        assert!(!runs_past(text, 252));
        // Rounded lengths, and lines with nothing to sing.
        assert!(!runs_past("[01:38.50]one\n[01:39.90]two\n[02:30.00]\n[02:40.00]", 98));
        // One line out there is a credit, not another version.
        assert!(!runs_past("[00:10.00]one\n[99:59.00]typed in by someone", 98));
        // Nothing to compare.
        assert!(!runs_past(text, 0));
        assert!(!runs_past("one\ntwo", 98));
    }

    #[test]
    fn takes_the_times_off_lyrics() {
        assert_eq!(words("[ti:Song]\n[00:05.00]two\n[00:01.00][00:09.00]one\n[00:07.00]"), "one\ntwo\n\none");
        assert_eq!(words("one\ntwo"), "one\ntwo");
    }
}
