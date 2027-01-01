//! Music sources. Each kind turns a `SourceConfig` into tracks for the library
//! and knows how to fetch audio and covers. Everything here blocks: call it
//! from a background thread.

pub(crate) mod arriving;
pub mod biography;
pub mod jellyfin;
pub mod collage;
pub mod coverart;
pub mod local;
pub mod lrclib;
mod original;
mod recent;
pub mod subsonic;
pub mod translate;

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, RecvError, RecvTimeoutError, sync_channel};
use std::sync::{Arc, LazyLock};
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result, anyhow, bail};

pub use arriving::{Arriving, Broken};
use arriving::Incoming;
use recent::{Place, Recent};

use crate::config::{SourceConfig, SourceKind};
use crate::library::{Locator, SourceArtist, Track};

pub use crate::program::set_device;

/// The kinds of server the Add server form offers.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum ServerKind {
    Subsonic,
    Jellyfin,
}

/// What a track's server is told about its playing here.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum PlayReport {
    /// It has started, this far in.
    Started { at: Duration },
    /// It was paused, or goes on after a pause.
    Paused { at: Duration, paused: bool },
    /// It plays, or is paused, at this place. Said now and then, for servers
    /// that take silence to mean it is over, and when the song was moved.
    Still { at: Duration, paused: bool },
    /// It has been listened to for long enough to count as played. `started`
    /// is when the listening began, in milliseconds since 1970.
    Played { started: u64 },
    /// It is over, this far in: it ended, or something else was put on.
    Stopped { at: Duration },
}

impl PlayReport {
    /// The same said a little later: by then a song that plays is further on.
    pub fn later(self, by: Duration) -> Self {
        match self {
            PlayReport::Started { at } => PlayReport::Started { at: at + by },
            PlayReport::Paused { at, paused: false } => PlayReport::Paused { at: at + by, paused: false },
            PlayReport::Still { at, paused: false } => PlayReport::Still { at: at + by, paused: false },
            unmoved => unmoved,
        }
    }
}

/// Somebody else with a song of the same server on.
#[derive(Clone, Debug)]
pub struct Listener {
    pub source_id: String,
    /// The name they sign in with.
    pub user: String,
    /// The app they listen with, as it calls itself.
    pub player: String,
    pub track: Track,
    pub paused: bool,
    /// How far into the song they were at the moment `seen`.
    pub at: Duration,
    /// 1.0 is the song's own speed.
    pub speed: f32,
    pub seen: Instant,
    /// How far off `at` can be: half the time the answer took.
    pub unsure: Duration,
}

impl Listener {
    /// How far into the song they are by now.
    pub fn place(&self, now: Instant) -> Duration {
        let since = if self.paused { Duration::ZERO } else { now.saturating_duration_since(self.seen) };
        let place = self.at + since.mul_f32(self.speed);
        match self.track.secs {
            0 => place,
            secs => place.min(Duration::from_secs(secs as u64)),
        }
    }
}

/// Asks one server who listens to what on it. Kept from one question to the
/// next, so that the connection is as well.
pub struct Watch {
    client: subsonic::Client,
    source_id: String,
}

impl Watch {
    /// `None` for a source that has nobody else on it, or cannot say.
    pub fn on(source: &SourceConfig) -> Result<Option<Self>> {
        let SourceKind::Subsonic { url, username } = &source.kind else { return Ok(None) };
        let client = subsonic::Client::for_source(&source.id, url, username)?;
        Ok(client.takes_reports()?.then(|| Self { client, source_id: source.id.clone() }))
    }

    /// Everybody but the user of this source, and only those whose songs they
    /// may hear.
    pub fn listeners(&self) -> Result<Vec<Listener>> {
        self.client.listeners(&self.source_id)
    }
}

/// A kind of audio a song can be in, as far as fetching and showing it go.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Codec {
    Opus,
    Vorbis,
    Flac,
    Mp3,
    Aac,
    Wav,
}

impl Codec {
    /// As it is shown: "Opus", "FLAC".
    pub fn name(self) -> &'static str {
        match self {
            Codec::Opus => "Opus",
            Codec::Vorbis => "Vorbis",
            Codec::Flac => "FLAC",
            Codec::Mp3 => "MP3",
            Codec::Aac => "AAC",
            Codec::Wav => "WAV",
        }
    }
}

/// A smaller copy of a song to ask its server for: Opus, AAC or MP3 at a
/// bitrate in kbps.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Conversion {
    pub codec: Codec,
    pub kbps: u32,
}

impl Conversion {
    /// Whether to ask for this copy of `track`. A song whose own bitrate is at
    /// or below the copy's is small already and is fetched as it is, whatever
    /// its format: converting it would cost sound and save nothing. A song of
    /// unknown bitrate is asked for as a copy.
    pub fn wanted_for(self, track: &Track) -> bool {
        track.bitrate.is_none_or(|kbps| kbps > self.kbps)
    }
}

/// Check the address and sign-in. Returns the source to save and its secret.
/// The password is used once here and never stored.
pub fn connect(kind: ServerKind, id: &str, url: &str, username: &str, password: &str) -> Result<(SourceKind, String)> {
    let url = normalize_url(url)?;
    let username = username.trim();
    if username.is_empty() {
        bail!("Enter a username");
    }
    if password.is_empty() {
        bail!("Enter a password");
    }
    match kind {
        ServerKind::Subsonic => {
            let credentials = subsonic::Credentials::from_password(password);
            subsonic::Client::new(&url, username, credentials.clone()).ping()?;
            Ok((SourceKind::Subsonic { url, username: username.to_string() }, credentials.to_secret()))
        }
        ServerKind::Jellyfin => {
            let (user_id, token) = jellyfin::sign_in(&url, id, username, password)?;
            Ok((SourceKind::Jellyfin { url, username: username.to_string(), user_id }, token))
        }
    }
}

/// Fetch every track of a source.
pub fn sync(source: &SourceConfig) -> Result<Vec<Track>> {
    match &source.kind {
        SourceKind::Local { path } => local::scan(&source.id, path),
        SourceKind::Subsonic { url, username } => {
            let tracks = subsonic::Client::for_source(&source.id, url, username)?
                .all_tracks(&source.id, &source.hidden_libraries)?;
            drop_cached_placeholders(tracks.iter().filter_map(|t| t.cover.as_deref()).collect());
            Ok(tracks)
        }
        SourceKind::Jellyfin { url, user_id, .. } => {
            jellyfin::Client::for_source(&source.id, url, user_id)?.all_tracks(&source.id)
        }
    }
}

/// A source's artists, each with the picture it has of them, if any. Folders
/// on this computer have none.
pub fn artists(source: &SourceConfig) -> Result<Vec<SourceArtist>> {
    match &source.kind {
        SourceKind::Local { .. } => Ok(Vec::new()),
        SourceKind::Subsonic { url, username } => {
            subsonic::Client::for_source(&source.id, url, username)?.artists(&source.id)
        }
        SourceKind::Jellyfin { url, user_id, .. } => {
            jellyfin::Client::for_source(&source.id, url, user_id)?.artists(&source.id)
        }
    }
}

/// What a source's server writes about the artist it knows by `artist_id`,
/// as plain text. `None` when it has nothing; folders on this computer never do.
pub fn biography(source: &SourceConfig, artist_id: &str) -> Result<Option<String>> {
    match &source.kind {
        SourceKind::Local { .. } => Ok(None),
        SourceKind::Subsonic { url, username } => {
            subsonic::Client::for_source(&source.id, url, username)?.biography(artist_id)
        }
        SourceKind::Jellyfin { url, user_id, .. } => {
            jellyfin::Client::for_source(&source.id, url, user_id)?.biography(artist_id)
        }
    }
}

/// A year as servers send it: a number as a rule, text from some, and from
/// some nothing of use. Whatever is not a whole year above 0 is no year, and
/// never an error: one odd field must not cost a library its songs.
pub(crate) fn loose_year<'de, D: serde::Deserializer<'de>>(from: D) -> std::result::Result<Option<u32>, D::Error> {
    use serde::Deserialize as _;
    let year = match serde_json::Value::deserialize(from)? {
        serde_json::Value::Number(number) => number.as_u64(),
        serde_json::Value::String(text) => text.trim().parse().ok(),
        _ => None,
    };
    Ok(year.and_then(|year| u32::try_from(year).ok()).filter(|year| *year > 0))
}

/// An id as text, whether the server sent it as text or as a number.
pub(crate) fn loose_id<'de, D: serde::Deserializer<'de>>(from: D) -> std::result::Result<Option<String>, D::Error> {
    use serde::Deserialize as _;
    let id = match serde_json::Value::deserialize(from)? {
        serde_json::Value::String(text) => Some(text),
        serde_json::Value::Number(number) => Some(number.to_string()),
        _ => None,
    };
    Ok(id.filter(|id| !id.is_empty()))
}

/// The libraries a source's server keeps its songs in. Only Subsonic servers
/// are asked.
pub fn libraries(source: &SourceConfig) -> Result<Vec<subsonic::ServerLibrary>> {
    match &source.kind {
        SourceKind::Subsonic { url, username } => {
            subsonic::Client::for_source(&source.id, url, username)?.libraries()
        }
        SourceKind::Local { .. } | SourceKind::Jellyfin { .. } => Ok(Vec::new()),
    }
}

/// The playlists a source's server keeps. Only Subsonic servers are asked.
pub fn playlists(source: &SourceConfig) -> Result<Vec<subsonic::PlaylistInfo>> {
    match &source.kind {
        SourceKind::Subsonic { url, username } => {
            subsonic::Client::for_source(&source.id, url, username)?.playlists()
        }
        SourceKind::Local { .. } | SourceKind::Jellyfin { .. } => Ok(Vec::new()),
    }
}

/// One of those playlists and its songs, or `None` when there is no such one.
pub fn playlist(source: &SourceConfig, id: &str) -> Result<Option<(subsonic::PlaylistInfo, Vec<Track>)>> {
    match &source.kind {
        SourceKind::Subsonic { url, username } => {
            subsonic::Client::for_source(&source.id, url, username)?.playlist(id, &source.id)
        }
        SourceKind::Local { .. } | SourceKind::Jellyfin { .. } => Ok(None),
    }
}

/// Read what a server sent, whole, `limit` bytes at most. When the server
/// says first how long it is, room for all of it is taken once. Left to grow
/// as the bytes come in, the buffer is moved to one twice the size again and
/// again: a song of 26 MB ends up in 32, and the ones it outgrew, as much
/// again, are not given back to the system by every allocator.
pub(crate) fn read_whole(body: &mut ureq::Body, limit: u64) -> std::io::Result<Vec<u8>> {
    use std::io::Read as _;
    let mut bytes = Vec::new();
    // A length that is wrong does no harm: reading goes on past it or stops
    // short of it, and the limit holds either way. If there is no room for
    // what is promised, reading finds that out too.
    let _ = bytes.try_reserve_exact(body.content_length().unwrap_or(0).min(limit) as usize);
    body.with_config().limit(limit).reader().read_to_end(&mut bytes)?;
    bytes.shrink_to_fit();
    Ok(bytes)
}

/// A request for audio: for all of it, or for the `part` with these bytes.
/// The bytes are to come as they are, since places in the song are counted in
/// them. `own`: it is the song's own file that is asked for.
fn for_audio<B>(request: ureq::RequestBuilder<B>, own: bool, part: Option<&str>) -> ureq::RequestBuilder<B> {
    let request = request.header("Accept-Encoding", "identity");
    let request = if own { request.config().timeout_per_read(Some(STALLED)).build() } else { request };
    match part {
        Some(part) => request.header("Range", part),
        None => request,
    }
}

/// The reply to a request for audio, of `limit` bytes at most. `ask` makes
/// that request again, for a part of what it asked for.
fn incoming(
    response: ureq::http::Response<ureq::Body>,
    limit: u64,
    ask: impl Fn(Option<&str>) -> Result<ureq::http::Response<ureq::Body>> + Send + 'static,
) -> Incoming {
    let body = move |response: ureq::http::Response<ureq::Body>| -> arriving::Body {
        Box::new(response.into_body().into_with_config().limit(limit).reader())
    };
    let length = response.body().content_length();
    let gives_parts = said(&response, "accept-ranges").is_some_and(|parts| parts.trim().eq_ignore_ascii_case("bytes"));
    let part = length.filter(|_| gives_parts).map(|length| -> arriving::Part {
        Box::new(move |range| {
            let (first, last) = (range.start, range.end - 1);
            let response = ask(Some(&format!("bytes={first}-{last}")))?;
            // Of a file that is no longer the same one, no part is of use.
            let right = response.status() == 206
                && said(&response, "content-range") == Some(format!("bytes {first}-{last}/{length}").as_str());
            Ok(right.then(|| body(response)))
        })
    });
    Incoming { body: body(response), length, part }
}

fn said<'a, B>(response: &'a ureq::http::Response<B>, header: &str) -> Option<&'a str> {
    response.headers().get(header)?.to_str().ok()
}

/// Ask for a remote track's audio: its own file, or the `copy` asked for.
/// This returns when the reply begins.
fn begin(source: &SourceConfig, locator: &Locator, copy: Option<Conversion>) -> Result<Incoming> {
    match (&source.kind, locator) {
        (SourceKind::Subsonic { url, username }, Locator::Subsonic(id)) => {
            subsonic::Client::for_source(&source.id, url, username)?.stream(id, copy)
        }
        (SourceKind::Jellyfin { url, user_id, .. }, Locator::Jellyfin(id)) => {
            jellyfin::Client::for_source(&source.id, url, user_id)?.stream(id, copy)
        }
        _ => bail!("This track does not belong to its source any more. Rescan the source."),
    }
}

/// Tell a track's server how the track is playing here. A file on this
/// computer has no server, and nothing is done for it.
pub fn report(source: &SourceConfig, locator: &Locator, what: PlayReport, converted: bool, speed: f32) -> Result<()> {
    match (&source.kind, locator) {
        (SourceKind::Subsonic { url, username }, Locator::Subsonic(id)) => {
            subsonic::Client::for_source(&source.id, url, username)?.report(id, what, speed)
        }
        (SourceKind::Jellyfin { url, user_id, .. }, Locator::Jellyfin(id)) => {
            jellyfin::Client::for_source(&source.id, url, user_id)?.report(id, what, converted)
        }
        _ => Ok(()),
    }
}

/// Where a track's fetched lyrics are kept on disk: `own` for what its
/// server gave, `online` for what LRCLIB gave.
fn lyrics_cache(track: &Track, kind: &str) -> Result<PathBuf> {
    let dir = crate::config::cache_dir()?.join("lyrics");
    std::fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
    let key = format!("{}\n{:?}", track.source_id, track.locator);
    Ok(dir.join(format!("{:x}.{kind}.lrc", md5::compute(key))))
}

/// How long a "this track has no lyrics" answer is trusted before asking again.
const NO_LYRICS_FOR: std::time::Duration = std::time::Duration::from_secs(24 * 3600);

/// File extension marking such an answer. Change it when the lookup gets
/// better at finding songs, so that earlier misses are asked again. Before
/// this one, a server that could not be reached was marked so too.
const NO_LYRICS_MARK: &str = "none4";

/// Where the lyrics being shown came from.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum LyricsOrigin {
    /// The file itself, or the server it lives on.
    Provided,
    /// LRCLIB.
    Online,
}

pub struct FoundLyrics {
    /// LRC when timed, plain text otherwise.
    pub text: String,
    pub origin: LyricsOrigin,
    /// Whether switching to the other origin could show something else:
    /// always possible from provided lyrics, since online may not have been asked.
    pub other: bool,
}

/// Read a cached answer, or work it out with `fetch` and remember it. A
/// "nothing there" answer is remembered for a day too; a failure is not.
fn remembered(track: &Track, kind: &str, fetch: impl FnOnce() -> Result<Option<String>>) -> Result<Option<String>> {
    let cache = lyrics_cache(track, kind).ok();
    if let Some(text) = cache.as_ref().and_then(|path| std::fs::read_to_string(path).ok()) {
        if !text.trim().is_empty() {
            return Ok(Some(text));
        }
    }
    let marker = cache.as_ref().map(|path| path.with_extension(NO_LYRICS_MARK));
    let recently_none = marker
        .as_ref()
        .and_then(|path| std::fs::metadata(path).ok()?.modified().ok()?.elapsed().ok())
        .is_some_and(|age| age < NO_LYRICS_FOR);
    if recently_none {
        return Ok(None);
    }
    let found = fetch()?;
    match (&found, cache, marker) {
        (Some(text), Some(path), marker) => {
            let _ = write_atomically(&path, text.as_bytes());
            if let Some(marker) = marker {
                let _ = std::fs::remove_file(marker);
            }
        }
        (None, _, Some(marker)) => {
            let _ = std::fs::write(marker, b"");
        }
        _ => {}
    }
    Ok(found)
}

/// Forget that a track had no lyrics, so that the next lookup really asks
/// again. Lyrics that were found stay.
pub fn forget_missing_lyrics(track: &Track) {
    for kind in ["own", "online"] {
        if let Ok(path) = lyrics_cache(track, kind) {
            let _ = std::fs::remove_file(path.with_extension(NO_LYRICS_MARK));
        }
    }
}

/// A track's lyrics from LRCLIB, asked with `look_up` once and then remembered.
fn online_lyrics(track: &Track, look_up: impl Fn() -> Result<Option<String>>) -> Result<Option<String>> {
    let cache = lyrics_cache(track, "online").ok();
    // Marks an answer from a lookup that prefers the original script, the
    // version with the same guests, and timed lyrics under the song's original
    // title. One saved before it did may be worse, so that is asked again.
    // For slowed and sped-up songs it also tells the normal version's times.
    // And lyrics timed to another version now keep those times, where one
    // saved before had only their words left: untimed, so asked again.
    let changed_speed = [&track.title, &track.album].into_iter().any(|name| lrclib::changed_speed(name));
    let mark = if changed_speed { "checked6" } else { "checked5" };
    let marker = cache.as_ref().map(|path| path.with_extension(mark));
    let ask = || {
        let found = look_up()?;
        if let Some(marker) = &marker {
            let _ = std::fs::write(marker, b"");
        }
        Ok(found)
    };
    let found = remembered(track, "online", ask)?;
    let checked = marker.as_ref().is_none_or(|marker| marker.exists());
    let doubtful = |text: &str| {
        changed_speed
            || !is_timed(text)
            || lrclib::may_be_romanised(text)
            || lrclib::names_guests(&track.title, &track.artist)
    };
    if checked || !found.as_deref().is_some_and(doubtful) {
        return Ok(found);
    }
    let Ok(better) = ask() else { return Ok(found) };
    // Keep what there was when there is nothing better.
    let text = better.or(found);
    if let (Some(path), Some(text)) = (&cache, &text) {
        let _ = write_atomically(path, text.as_bytes());
    }
    Ok(text)
}

/// Lyrics for a track, or `None` if there are none. When they could not be
/// asked for and nothing was found elsewhere, that is an error: say that the
/// lyrics could not be loaded, and ask again the next time. Only a real
/// "there are none" is remembered, for a day.
///
/// A track can have lyrics in two places: its own (in the file, or from its
/// server) and online (LRCLIB, asked only with `online`, or when the user
/// chose the online ones for this track). Left on `Auto`, the track's own win
/// unless they are untimed and the online ones are timed: files often carry
/// plain text while a timed version exists online.
///
/// Lyrics fetched from a server or online are saved on this computer and
/// read from there afterwards. Local files are read directly each time, so
/// edits to a `.lrc` file show up at once.
pub fn lyrics(
    source: &SourceConfig,
    track: &Track,
    online: bool,
    choice: crate::config::LyricsChoice,
) -> Result<Option<FoundLyrics>> {
    let provided = match (&source.kind, &track.locator) {
        (SourceKind::Local { .. }, Locator::File(path)) => Ok(local::lyrics(path)),
        (SourceKind::Subsonic { url, username }, Locator::Subsonic(id)) => {
            remembered(track, "own", || subsonic::Client::for_source(&source.id, url, username)?.lyrics(id))
        }
        (SourceKind::Jellyfin { url, user_id, .. }, Locator::Jellyfin(id)) => {
            remembered(track, "own", || jellyfin::Client::for_source(&source.id, url, user_id)?.lyrics(id))
        }
        _ => Ok(None),
    };
    let look_up = || lrclib::lyrics(&track.title, &track.artist, &track.album, track.secs);
    either_lyrics(provided, || online_lyrics(track, look_up), online, choice)
}

/// Which of a track's own lyrics and the ones `from_online` to show, or why
/// there are none to show.
fn either_lyrics(
    provided: Result<Option<String>>,
    from_online: impl Fn() -> Result<Option<String>>,
    online: bool,
    choice: crate::config::LyricsChoice,
) -> Result<Option<FoundLyrics>> {
    use crate::config::LyricsChoice;
    // Its server not answering is no reason not to look online.
    let (provided, failure) = match provided {
        Ok(provided) => (provided, None),
        Err(err) => (None, Some(err)),
    };
    // Its own lyrics are shown as they are, even timed to a longer version of
    // it: the listener can fit those to the song, which words alone do not allow.
    let has_own = provided.is_some();
    let from_online = || match from_online() {
        // Being offline is no reason to hide the lyrics the track has, and
        // when both fail it is its own that are missed.
        Err(err) if has_own || failure.is_some() => {
            log::warn!("online lyrics: {err:#}");
            Ok(None)
        }
        found => found,
    };
    let own = |text: String| FoundLyrics { text, origin: LyricsOrigin::Provided, other: true };
    let fetched = |text: String, other: bool| FoundLyrics { text, origin: LyricsOrigin::Online, other };
    let found = match choice {
        LyricsChoice::Provided if has_own => provided.map(own),
        // Asking for the online ones by hand works even with automatic lookups off.
        LyricsChoice::Online => match from_online()? {
            Some(text) => Some(fetched(text, has_own)),
            None => provided.map(own),
        },
        _ if provided.as_deref().is_some_and(is_timed) || !online => provided.map(own),
        _ => match (provided, from_online()?) {
            // Untimed either way: the track's own are the ones to trust.
            (Some(mine), Some(theirs)) if !is_timed(&theirs) => Some(own(mine)),
            (_, Some(theirs)) => Some(fetched(theirs, has_own)),
            (mine, None) => mine.map(own),
        },
    };
    match (found, failure) {
        (None, Some(err)) => Err(err),
        (found, failure) => {
            if let Some(err) = failure {
                log::warn!("a track's own lyrics: {err:#}");
            }
            Ok(found)
        }
    }
}

/// Whether lyrics text carries a time for its lines.
fn is_timed(text: &str) -> bool {
    crate::library::parse_lyrics(text).iter().any(|line| line.at.is_some())
}

/// English for a track's lyrics, asked for by the user. First an English
/// version of the song's lyrics by name (LRCLIB), when one lines up with the
/// original and really is English; otherwise a machine translation
/// (MyMemory). `machine_only` skips the lookup by name.
pub fn english(
    track: &Track,
    original: &[crate::library::LyricLine],
    language: &str,
    machine_only: bool,
) -> Result<translate::Translation> {
    let texts: Vec<String> = original.iter().map(|l| l.text.clone()).collect();
    // A translation done before costs nothing; use it without looking further.
    if let Some(done) = translate::cached(&texts, language) {
        return Ok(done);
    }
    if !machine_only {
        for version in lrclib::english_versions(&track.title, &track.artist, track.secs) {
            let aligned = crate::library::align(original, &crate::library::parse_lyrics(&version));
            // Some "English" entries are the same lyrics in Latin letters; skip those.
            if let Some(lines) = aligned.filter(|lines| translate::is_real_english(&texts, lines)) {
                return Ok(translate::Translation { lines, from_lyrics: true, cut_short: false });
            }
        }
    }
    translate::translate(&texts, language)
}

/// The pictures Navidrome sends, as if they were covers, for albums that have
/// none: size in bytes and MD5. It sends the file as it is, never resized, so
/// an exact match is enough. (Jellyfin says outright when there is no cover.)
const PLACEHOLDERS: [(usize, &str); 4] = [
    // Blue record, 0.55 and later.
    (69228, "83d193cefca2810f217cffd533241508"),
    // 0.54.
    (17464, "4b0f367782816e4fc2f30c1fb2ecbf06"),
    // PNG, up to 0.53.
    (300162, "7aa122cd523ed1f6a77aa512df21644d"),
    // Not Navidrome's own: the grey outline of a person that the service it
    // asks for artists' pictures gives for one it has none of, as 0.66 sends
    // it on at the size we ask for.
    (4601, "91b81cd5b727d89bca279116332d89ce"),
];

/// Whether a server sent its stand-in picture instead of a real cover.
fn is_placeholder(bytes: &[u8]) -> bool {
    PLACEHOLDERS.iter().any(|(size, _)| *size == bytes.len()) && {
        let hash = format!("{:x}", md5::compute(bytes));
        PLACEHOLDERS.iter().any(|(_, md5)| *md5 == hash)
    }
}

/// Remove placeholders that were cached as covers before they were
/// recognised, so those albums can get a real one.
fn drop_cached_placeholders(covers: std::collections::HashSet<&Path>) {
    for path in covers {
        // Only a file of exactly the right size is worth reading.
        let suspect = std::fs::metadata(path)
            .is_ok_and(|m| PLACEHOLDERS.iter().any(|(size, _)| *size as u64 == m.len()));
        if suspect && std::fs::read(path).is_ok_and(|bytes| is_placeholder(&bytes)) {
            let _ = std::fs::remove_file(path);
            mark_no_cover(path);
        }
    }
}

/// How long a "there is no cover" answer is trusted before asking again.
const NO_COVER_FOR: std::time::Duration = std::time::Duration::from_secs(7 * 24 * 3600);

/// File extension marking such an answer. Change it when the lookup gets
/// better at finding albums, so that earlier misses are asked again.
const NO_COVER_MARK: &str = "none3";

fn mark_no_cover(cover: &Path) {
    let _ = std::fs::write(cover.with_extension(NO_COVER_MARK), b"");
}

/// Whether the cover cached at `path` should be fetched: it isn't there, or
/// is damaged, and wasn't found to be missing in the last week.
pub fn wants_cover(path: &Path) -> bool {
    let recently_none = std::fs::metadata(path.with_extension(NO_COVER_MARK))
        .ok()
        .and_then(|m| m.modified().ok()?.elapsed().ok())
        .is_some_and(|age| age < NO_COVER_FOR);
    !recently_none && !is_picture(path)
}

/// Download covers `(server cover id, destination)` for a remote source.
/// Failures are logged and skipped: a missing cover is not an error. A
/// server's placeholder is not kept, which leaves the album to the online lookup.
pub fn fetch_covers(source: &SourceConfig, covers: &[(String, PathBuf)]) -> Result<()> {
    enum Remote {
        Subsonic(subsonic::Client),
        Jellyfin(jellyfin::Client),
    }
    let remote = match &source.kind {
        SourceKind::Local { .. } => return Ok(()),
        SourceKind::Subsonic { url, username } => {
            Remote::Subsonic(subsonic::Client::for_source(&source.id, url, username)?)
        }
        SourceKind::Jellyfin { url, user_id, .. } => {
            Remote::Jellyfin(jellyfin::Client::for_source(&source.id, url, user_id)?)
        }
    };
    // A few downloads at a time: quick, without hammering the server.
    let next = std::sync::atomic::AtomicUsize::new(0);
    std::thread::scope(|scope| {
        for _ in 0..4.min(covers.len()) {
            scope.spawn(|| {
                while let Some((cover_id, dest)) = covers.get(next.fetch_add(1, std::sync::atomic::Ordering::Relaxed)) {
                    let result = match &remote {
                        Remote::Subsonic(c) => c.cover(cover_id),
                        Remote::Jellyfin(c) => c.cover(cover_id),
                    }
                    .and_then(|bytes| {
                        if is_placeholder(&bytes) {
                            mark_no_cover(dest);
                            return Ok(());
                        }
                        store_cover(dest, &bytes)
                    });
                    if let Err(err) = result {
                        log::warn!("cover {cover_id} not fetched: {err}");
                    }
                }
            });
        }
    });
    Ok(())
}

/// How old an unfinished file must be to count as abandoned. One in progress
/// is minutes old at most.
const ABANDONED_AFTER: std::time::Duration = std::time::Duration::from_secs(3600);

pub(crate) fn is_abandoned(unfinished: &std::fs::Metadata) -> bool {
    unfinished.modified().ok().and_then(|at| at.elapsed().ok()).is_some_and(|age| age > ABANDONED_AFTER)
}

/// Remove from the cover cache what is no longer used: covers, and marks for
/// missing ones, that `keep` does not name; marks left by earlier versions;
/// and downloads abandoned half-way. Returns how many files went.
pub fn prune_covers(keep: &std::collections::HashSet<PathBuf>) -> usize {
    crate::config::cache_dir().map(|dir| prune_covers_in(&dir.join("covers"), keep)).unwrap_or(0)
}

fn prune_covers_in(dir: &Path, keep: &std::collections::HashSet<PathBuf>) -> usize {
    let Ok(entries) = std::fs::read_dir(dir) else { return 0 };
    let mut removed = 0;
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(meta) = entry.metadata() else { continue };
        if !meta.is_file() {
            continue;
        }
        let unused = match path.extension().and_then(|ext| ext.to_str()) {
            // A cover.
            None => !keep.contains(&path),
            Some("tmp") => is_abandoned(&meta),
            Some(NO_COVER_MARK) => !keep.contains(&path.with_extension("")),
            // A mark from before the lookup changed, which nothing reads.
            Some(other) => other.starts_with("none"),
        };
        if unused && std::fs::remove_file(&path).is_ok() {
            removed += 1;
        }
    }
    removed
}

/// Where an album's online-fetched cover is cached.
pub fn online_cover_path(artist: &str, album: &str) -> Result<PathBuf> {
    cover_path(&format!("online\n{}\n{}", artist.to_lowercase(), album.to_lowercase()))
}

/// Look an album's cover up online and cache it at `dest`. When nothing is
/// found, a marker is left so it isn't asked for again for a week; a lookup
/// that failed leaves none.
pub fn fetch_online_cover(artist: &str, album: &str, dest: &Path) -> bool {
    match coverart::fetch(artist, album) {
        Ok(Some(bytes)) => store_cover(dest, &bytes).is_ok(),
        Ok(None) => {
            mark_no_cover(dest);
            false
        }
        Err(err) => {
            log::warn!("online cover for {album} not fetched: {err:#}");
            false
        }
    }
}

/// Whether there is a file at `path` that starts the way a picture does. A
/// cover whose writing a crash cut short can have its full length and nothing
/// at its start; it will never show, so it counts as missing.
pub fn is_picture(path: &Path) -> bool {
    use std::io::Read as _;
    let mut start = Vec::with_capacity(32);
    std::fs::File::open(path).is_ok_and(|file| file.take(32).read_to_end(&mut start).is_ok())
        && image::guess_format(&start).is_ok()
}

/// How long a server may send nothing in the middle of a download. A phone
/// that changes from one network to another leaves its connections open, with
/// nothing to come from them any more, and a song would be waited for until
/// the app is closed.
const SILENT_AT_MOST: Duration = if cfg!(test) { Duration::from_millis(700) } else { Duration::from_secs(30) };

/// The same for a song's own file, which somebody is listening to and which
/// can mostly be asked for anew from where it stopped. A copy can take the
/// server longer, which is still making it, and comes only from its beginning.
const STALLED: Duration = if cfg!(test) { Duration::from_millis(400) } else { Duration::from_secs(12) };

/// What asks a music server. A download may take as long as it needs, as long
/// as something of it keeps coming.
fn agent() -> ureq::Agent {
    let config = ureq::Agent::config_builder()
        .timeout_connect(Some(Duration::from_secs(15)))
        .timeout_recv_response(Some(Duration::from_secs(60)))
        .timeout_per_read(Some(SILENT_AT_MOST));
    // A proxy set on this machine must not come between a test and its server.
    #[cfg(test)]
    let config = config.proxy(None);
    config.build().into()
}

/// Keep a cover that was inside a song, made smaller when it is more than any
/// window shows: some are 3000 pixels wide, 36 MB each once unpacked.
pub(crate) fn store_embedded_cover(dest: &Path, bytes: &[u8]) -> Result<()> {
    const SIDE: u32 = 1000;
    let size = image::ImageReader::new(std::io::Cursor::new(bytes)).with_guessed_format()?.into_dimensions();
    if size.is_ok_and(|(width, height)| width.max(height) > SIDE)
        && let Ok(picture) = image::load_from_memory(bytes)
    {
        let smaller = picture.resize(SIDE, SIDE, image::imageops::FilterType::Triangle).to_rgb8();
        let mut bytes = Vec::new();
        image::codecs::jpeg::JpegEncoder::new_with_quality(&mut bytes, 90).encode_image(&smaller)?;
        return store_cover(dest, &bytes);
    }
    store_cover(dest, bytes)
}

/// Keep `bytes` as the cover at `dest`, unless they are no picture: something
/// in front of a server can answer with a page of text instead.
pub(crate) fn store_cover(dest: &Path, bytes: &[u8]) -> Result<()> {
    if image::guess_format(bytes).is_err() {
        bail!("what came is not a picture");
    }
    write_atomically(dest, bytes)
}

/// Put `bytes` at `dest` so that the file is either not there or whole, also
/// after a crash or a power cut: written under another name, made sure to be
/// on the disk, and only then given its name. The other name is this
/// writer's own, so that two writing the same file each finish theirs.
pub(crate) fn write_atomically(dest: &Path, bytes: &[u8]) -> Result<()> {
    write_atomically_if(dest, bytes, || Some(())).map(drop)
}

/// The same, with the name given only if `still` has an answer by then, which
/// is kept until it has its name. False if it has none, and `dest` is as it was.
pub(crate) fn write_atomically_if<T>(dest: &Path, bytes: &[u8], still: impl FnOnce() -> Option<T>) -> Result<bool> {
    use std::io::Write as _;
    static WRITES: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let nth = WRITES.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let tmp = dest.with_extension(format!("{}-{nth}.tmp", std::process::id()));
    let written = std::fs::File::create(&tmp).and_then(|mut file| {
        file.write_all(bytes)?;
        file.sync_all()?;
        let Some(_kept) = still() else { return Ok(false) };
        std::fs::rename(&tmp, dest).map(|()| true)
    });
    if !matches!(written, Ok(true)) {
        let _ = std::fs::remove_file(&tmp);
    }
    Ok(written?)
}

/// The largest file that is taken for a song.
const MAX_SONG_BYTES: u64 = 1024 * 1024 * 1024;

/// The smallest and largest size the song cache can be set to, in megabytes.
pub const SONG_CACHE_MB: (u32, u32) = (100, 30 * 1024);

fn song_cache_dir() -> Result<PathBuf> {
    let dir = crate::config::cache_dir()?.join("songs");
    std::fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
    Ok(dir)
}

/// A remote track's audio, ready to play.
#[derive(Clone)]
pub enum Song {
    /// In the song cache on disk.
    File(PathBuf),
    /// On its way from the server, to be played meanwhile.
    Arriving(Arriving),
}

impl Song {
    /// Its place in the song cache, if it has one by now.
    pub fn file(&self) -> Option<PathBuf> {
        match self {
            Song::File(path) => Some(path.clone()),
            Song::Arriving(song) => song.file(),
        }
    }

    /// How much of it is here, from its beginning on, as a part of the whole.
    /// `None` where that cannot be told yet.
    pub fn loaded(&self) -> Option<f32> {
        match self {
            Song::File(_) => Some(1.),
            Song::Arriving(song) => song.loaded(),
        }
    }

    /// How much memory it takes, or will take once all of it is here.
    pub fn in_memory(&self) -> usize {
        match self {
            Song::File(_) => 0,
            Song::Arriving(song) => song.in_memory(),
        }
    }

    /// Whether all of it is here, so that it can be opened without waiting.
    pub fn is_here(&self) -> bool {
        match self {
            Song::File(_) => true,
            Song::Arriving(song) => song.is_over() && song.broken().is_none(),
        }
    }

    /// Whether it broke off, and why.
    pub fn broken(&self) -> Option<Broken> {
        match self {
            Song::File(_) => None,
            Song::Arriving(song) => song.broken(),
        }
    }

    /// Open it. This waits for the beginning of a song that is on its way; for
    /// one that `is_here` it takes a moment. A file that is no song is taken
    /// out of the song cache.
    pub fn open(&self) -> Result<crate::player::Audio> {
        self.open_unless(&AtomicBool::new(false))
    }

    /// The same for as long as the song is wanted: with `stop` set
    /// ([`Waiting`]) this ends at once, and the song is not fetched further.
    pub fn open_unless(&self, stop: &AtomicBool) -> Result<crate::player::Audio> {
        let opened = match self {
            Song::File(path) => crate::player::Audio::from_file(path),
            Song::Arriving(song) => crate::player::Audio::arriving_unless(song, stop),
        };
        if opened.is_err() && stop.load(Ordering::Relaxed) {
            // It may be a good one all the same.
            if let Song::Arriving(song) = self {
                song.skip();
            }
            return opened;
        }
        if let (Err(_), Some(file)) = (&opened, self.file()) {
            let _ = std::fs::remove_file(file);
        }
        opened
    }
}

/// The most audio held in memory at once when the song cache is off: the
/// playing track always, and the next one only while both fit. A long
/// high-resolution FLAC is 100 to 150 MB, so two ordinary tracks fit with
/// room to spare, and two very large ones don't pile up.
pub const SONG_MEMORY_BUDGET: usize = 256 * 1024 * 1024;

/// What a fetched song turned out to be.
#[derive(Clone, Debug, PartialEq)]
pub struct Arrived {
    /// Its format, told from its first bytes. `None` when they are none that
    /// sympHH knows.
    pub codec: Option<Codec>,
    /// Its size. 0 for a song on its way whose server did not say it first;
    /// [`Arriving::size`] tells once all of it is here.
    pub bytes: u64,
    /// It is the copy that was asked for, and not the song's own file.
    pub converted: bool,
    /// A copy was asked for and was no use, so the song's own file was
    /// fetched after it. A program does well to remember that for the song
    /// and not ask for a copy of it again, or it is fetched twice each time.
    pub fell_back: bool,
}

impl Arrived {
    /// The bitrate in kbps as measured: the bytes that arrived over the
    /// song's length. `None` where one of the two is not known.
    pub fn kbps(&self, secs: u32) -> Option<u32> {
        (secs > 0 && self.bytes > 0).then(|| (self.bytes as f64 * 8. / secs as f64 / 1000.).round() as u32)
    }
}

impl Arrived {
    /// Whether a converted copy is all there, going by the length its
    /// decoder `says` it has and the song's length in the library. A copy
    /// whose converter stopped part-way opens and plays like a whole one, and
    /// ends early; kept in the song cache it would do so every time.
    ///
    /// Opus says exactly how long it is, and says nothing when it was cut off
    /// before its end. MP3 and AAC give a length worked out from their size,
    /// roughly so for AAC. Where nothing can be told (a song of unknown
    /// length, no length said) the copy is taken to be whole. The song's own
    /// file is played as it is.
    ///
    /// Asked when all of the copy has come. It may have begun to play by then,
    /// so where the answer is no the program is told, with
    /// [`Broken::cut_short`], and the copy is not kept.
    fn whole(&self, says: Option<std::time::Duration>, secs: u32) -> bool {
        if !self.converted || secs == 0 {
            return true;
        }
        let Some(says) = says else { return self.codec != Some(Codec::Opus) };
        let secs = secs as f64;
        let short_by = match self.codec {
            Some(Codec::Aac) => (secs * 0.1).max(5.),
            _ => (secs * 0.02).max(3.),
        };
        says.as_secs_f64() + short_by >= secs
    }
}

/// What the library says of a song's own file, as far as it helps to tell
/// that file from a copy of it.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Own {
    /// Its format, where its file type names one.
    pub codec: Option<Codec>,
    pub kbps: Option<u32>,
    /// Its length in seconds, 0 when not known.
    pub secs: u32,
}

impl Own {
    pub fn of(track: &Track) -> Self {
        // As `sniff` names them: what is in an M4A is taken for AAC there too.
        // An Ogg file holds Vorbis, Opus or FLAC, and its type does not say which.
        let codec = match track.format.as_deref() {
            Some("FLAC") => Some(Codec::Flac),
            Some("MP3") => Some(Codec::Mp3),
            Some("OPUS") => Some(Codec::Opus),
            Some("AAC" | "M4A" | "M4B" | "MP4") => Some(Codec::Aac),
            Some("WAV") => Some(Codec::Wav),
            _ => None,
        };
        Self { codec, kbps: track.bitrate.filter(|kbps| *kbps > 0), secs: track.secs }
    }
}

/// Whether audio that arrived when a copy was `asked` for is the song's own
/// file after all, sent by a server that converted nothing.
///
/// The format says so where it can: anything in another format than the
/// file's is a copy, also when it is not the format asked for (a server
/// without a converter for that one may send another), and the file's own
/// format, when it is not the one asked for, is the file. Where the format
/// cannot say (it is the one asked for and the file's own as well, or the
/// library does not know the file's) the size does: nearer the file's bitrate
/// than the one asked for, it is the file. And where the size cannot say
/// either, it is taken for a copy, since a copy taken for the song's own file
/// would be kept and played as that file.
///
/// `bytes` is not known where the server did not say it first. Then it is
/// still converting, as it would know the size of a file it has.
fn is_own_file(arrived: Codec, bytes: Option<u64>, asked: Conversion, own: Own) -> bool {
    match own.codec {
        Some(file) if file != arrived => false,
        Some(_) if arrived != asked.codec => true,
        _ => {
            let bytes = bytes.filter(|_| own.secs > 0);
            let measured = bytes.map(|bytes| (bytes as f64 * 8. / own.secs as f64 / 1000.).round() as u32);
            own.kbps.zip(measured).is_some_and(|(file, measured)| measured.abs_diff(file) < measured.abs_diff(asked.kbps))
        }
    }
}

/// A fetched song and what it turned out to be.
pub struct Fetched {
    pub song: Song,
    pub arrived: Arrived,
}

/// The format of audio that begins with `head`, or `None` when it begins
/// like nothing sympHH knows: an error page, say, or a server's complaint in
/// JSON. Some sixty bytes are enough.
pub fn sniff(head: &[u8]) -> Option<Codec> {
    if head.starts_with(b"OggS") {
        // The first packet follows the page's 27 bytes and its table of
        // pieces, and says what the stream holds.
        let packet = head.get(27 + *head.get(26)? as usize..)?;
        return [(&b"OpusHead"[..], Codec::Opus), (b"\x01vorbis", Codec::Vorbis), (b"\x7FFLAC", Codec::Flac)]
            .into_iter()
            .find_map(|(mark, codec)| packet.starts_with(mark).then_some(codec));
    }
    if head.starts_with(b"fLaC") {
        return Some(Codec::Flac);
    }
    if head.starts_with(b"RIFF") && head.get(8..12) == Some(b"WAVE") {
        return Some(Codec::Wav);
    }
    // M4A. What it holds is nearly always AAC, and is taken for it.
    if head.get(4..8) == Some(b"ftyp") {
        return Some(Codec::Aac);
    }
    if head.starts_with(b"ID3") {
        return Some(Codec::Mp3);
    }
    match head {
        // Twelve bits set begin a frame of raw AAC or of MPEG audio; the
        // two after the next tell them apart, and are 00 only in AAC.
        [0xFF, second, _, _, ..] if second & 0xF6 == 0xF0 => Some(Codec::Aac),
        [0xFF, second, _, _, ..] if second & 0xE0 == 0xE0 && second & 0x06 != 0 => Some(Codec::Mp3),
        _ => None,
    }
}

/// An MPEG audio frame (Layer III, which is MP3).
struct Mp3Frame {
    /// Its length in bytes.
    len: usize,
    /// The length of the side information that follows its header.
    side_info: usize,
    /// How many such frames make a second.
    a_second: f64,
}

/// The frame that begins with this header, or `None` for anything that is
/// not such a header.
fn mp3_frame(header: [u8; 4]) -> Option<Mp3Frame> {
    let [sync, second, third, fourth] = header;
    // Eleven bits set, then the version, and Layer III.
    if sync != 0xFF || second & 0xE0 != 0xE0 || second & 0x06 != 0x02 {
        return None;
    }
    // MPEG-1, or the half-rate MPEG-2 and 2.5, whose frames hold half as much.
    let mono = fourth >> 6 == 3;
    let (kbps, rates, side_info, by_rate): (&[u32; 15], [u32; 3], usize, u32) = match second >> 3 & 3 {
        3 => (&[0, 32, 40, 48, 56, 64, 80, 96, 112, 128, 160, 192, 224, 256, 320], [44_100, 48_000, 32_000], if mono { 17 } else { 32 }, 144_000),
        2 => (&[0, 8, 16, 24, 32, 40, 48, 56, 64, 80, 96, 112, 128, 144, 160], [22_050, 24_000, 16_000], if mono { 9 } else { 17 }, 72_000),
        0 => (&[0, 8, 16, 24, 32, 40, 48, 56, 64, 80, 96, 112, 128, 144, 160], [11_025, 12_000, 8_000], if mono { 9 } else { 17 }, 72_000),
        _ => return None,
    };
    let kbps = *kbps.get((third >> 4) as usize).filter(|kbps| **kbps > 0)?;
    let rate = *rates.get((third >> 2 & 3) as usize)?;
    // `by_rate` is an eighth of the frame's samples, for a bitrate in thousands.
    let a_second = rate as f64 / (by_rate as f64 / 125.);
    Some(Mp3Frame { len: (by_rate * kbps / rate + (third >> 1 & 1) as u32) as usize, side_info, a_second })
}

/// Where the first frame of an MP3 begins. An ID3v2 tag may come before it;
/// its length is in four bytes of seven bits.
fn mp3_start(bytes: &[u8]) -> usize {
    match bytes.get(..10) {
        Some(id3) if id3.starts_with(b"ID3") => {
            let size = id3[6..10].iter().fold(0usize, |size, byte| size << 7 | (*byte & 0x7F) as usize);
            10 + size + if id3[5] & 0x10 != 0 { 10 } else { 0 }
        }
        _ => 0,
    }
}

fn mp3_frame_at(bytes: &[u8], at: usize) -> Option<Mp3Frame> {
    bytes.get(at..at + 4).and_then(|four| mp3_frame(four.try_into().ok()?))
}

/// The tag at the start of an MP3 that says the song has no frames.
struct EmptyTag {
    /// The place of the frame it is in, and that frame.
    start: usize,
    frame: Mp3Frame,
    /// Its own place.
    at: usize,
}

/// Find such a tag. It is named Xing or Info, is in a first frame of its own,
/// and is where an encoder notes, once it is done, how many frames and bytes
/// it wrote.
fn empty_mp3_tag(bytes: &[u8]) -> Option<EmptyTag> {
    let start = mp3_start(bytes);
    let frame = mp3_frame_at(bytes, start)?;
    // The tag follows the frame's header and side information, where
    // Symphonia looks for it, and lies inside the frame.
    let at = start + 4 + frame.side_info;
    if at + 16 > start + frame.len || start + frame.len > bytes.len() {
        return None;
    }
    let named = &bytes[at..at + 4] == b"Xing" || &bytes[at..at + 4] == b"Info";
    // The lowest flag says a count of frames follows.
    let empty = named && bytes[at + 7] & 1 != 0 && bytes[at + 8..at + 12] == [0; 4];
    empty.then_some(EmptyTag { start, frame, at })
}

/// How many bytes of a song have to be here to tell what it is and to put
/// its tag right, going by those that are.
fn head_enough(head: &[u8]) -> usize {
    // No frame of an MP3 is longer than 1441 bytes.
    if head.starts_with(b"ID3") || mp3_frame_at(head, 0).is_some() { mp3_start(head) + 1500 } else { 64 }
}

/// Fill in the tag of an MP3 of which only the beginning is here, by the
/// song's length in the library and a little over: a decoder ends where the
/// tag says the song does. Without a length the tag's name is taken away, and
/// it is a frame of silence. Returns the tag's place and what was there, for
/// [`mend_mp3_tag`] to begin with once the song is whole.
fn guess_mp3_tag(head: &mut [u8], secs: u32) -> Option<(usize, [u8; 16])> {
    let tag = empty_mp3_tag(head)?;
    let bytes = head.get_mut(tag.at..tag.at + 16)?;
    let was = <[u8; 16]>::try_from(&*bytes).ok()?;
    if secs == 0 {
        bytes[..4].fill(0);
    } else {
        let frames = ((secs as f64 + 2.) * tag.frame.a_second) as u32;
        bytes[8..12].copy_from_slice(&frames.to_be_bytes());
    }
    Some((tag.at, was))
}

/// Put right the tag at the start of an MP3 that says the song has no
/// frames. Returns whether there was one.
///
/// A server that sends an MP3 while still converting it (Jellyfin does) sends
/// the tag as it was written at the start, both counts still 0. Symphonia
/// 0.5 takes the count at its word and subtracts the encoder's delay from
/// it: a crash in a debug build, a song of 2^64 frames in a release one.
///
/// The whole song is here, so its frames are counted and the counts written
/// in, as the encoder would have done; the length is then exact, also for
/// frames of varying size. Where the frames cannot be counted to the end
/// (the copy stops inside one), the tag's name is taken away instead, which
/// leaves a frame of silence, and Symphonia works the length out from the
/// size, as it does for an MP3 that never had a tag. Not a byte is added or
/// taken out, since the song may be playing.
fn mend_mp3_tag(bytes: &mut [u8]) -> bool {
    let Some(EmptyTag { start, frame, at: tag }) = empty_mp3_tag(bytes) else { return false };
    // The second flag says a count of bytes follows that of the frames.
    let flags = bytes[tag + 7];
    // The frames of sound: those after the one that holds the tag.
    let (mut at, mut frames) = (start + frame.len, 0u32);
    while let Some(next) = mp3_frame_at(bytes, at).filter(|next| at + next.len <= bytes.len()) {
        at += next.len;
        frames += 1;
    }
    // Counted to the end of the song, or to an ID3v1 tag after it.
    if frames > 0 && (at == bytes.len() || bytes[at..].starts_with(b"TAG")) {
        let all = (bytes.len() - start) as u32;
        bytes[tag + 8..tag + 12].copy_from_slice(&frames.to_be_bytes());
        if flags & 2 != 0 {
            bytes[tag + 12..tag + 16].copy_from_slice(&all.to_be_bytes());
        }
    } else {
        bytes[tag..tag + 4].fill(0);
    }
    true
}

/// Fetch a remote track's audio: its own file, or the `copy` asked for. This
/// returns as soon as it has begun to come, with a song that can be played
/// while the rest does ([`Song::Arriving`]). Once it is whole it goes into the
/// song cache when `cache_mb` gives the cache's size, and otherwise stays in
/// memory.
///
/// A song that was let go of a few minutes ago is given out again with all that
/// had come of it, and one that somebody still has is given out a second time.
///
/// A copy that does not come, or is no audio, gives way to the song's own
/// file. One that comes and stops short is found when it has come to its end:
/// [`Arriving::broken`] tells, and the program asks for the song's own file
/// then. The cache is kept under its size by removing the songs played
/// longest ago; `keep` names files that must stay (the ones playing or about
/// to).
///
/// A server can take its time to answer. With `stop` set ([`Waiting`]) this
/// returns at once, and the connection is closed when the answer comes.
pub fn song(
    source: &SourceConfig,
    track: &Track,
    copy: Option<Conversion>,
    cache_mb: Option<u32>,
    keep: &[PathBuf],
    stop: &Arc<AtomicBool>,
) -> Result<Fetched> {
    static RECENT: LazyLock<Recent> = LazyLock::new(Recent::default);
    let dir = cache_mb.map(|_| song_cache_dir()).transpose()?;
    let (source, locator, own) = (source.clone(), track.locator.clone(), Own::of(track));
    let (keep, stopped) = (keep.to_vec(), stop.clone());
    unless(stop, move || {
        let key = format!("{}\n{locator:?}", source.id);
        let fetch = |copy: Option<Conversion>| begin(&source, &locator, copy);
        let cache = dir.as_deref().zip(cache_mb).map(|(dir, limit_mb)| Cache { dir, limit_mb, keep: &keep });
        song_with(&fetch, cache, &RECENT, &key, copy, own, &stopped)
    })
}

/// Why there is no song: nobody waits for it any more.
pub(crate) const GIVEN_UP: &str = "This song is no longer waited for.";

/// Held by whoever waits for a song. Once it is dropped, everything that was
/// given its `stop` ends: somebody who presses "next" ten times is to get the
/// tenth song, and not wait for the nine before it.
#[derive(Default)]
pub struct Waiting(Arc<AtomicBool>);

impl Waiting {
    pub fn stop(&self) -> Arc<AtomicBool> {
        self.0.clone()
    }
}

impl Drop for Waiting {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

/// The next thing from a channel, or `None` once `stop` is set.
pub(crate) fn next_unless<T>(from: &Receiver<T>, stop: &AtomicBool) -> Option<Result<T, RecvError>> {
    const LOOK_AGAIN: Duration = Duration::from_millis(20);
    loop {
        if stop.load(Ordering::Relaxed) {
            return None;
        }
        match from.recv_timeout(LOOK_AGAIN) {
            Ok(next) => return Some(Ok(next)),
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => return Some(Err(RecvError)),
        }
    }
}

/// Do something that cannot be interrupted on a thread of its own, and leave
/// it to itself once `stop` is set.
fn unless<T: Send + 'static>(stop: &AtomicBool, what: impl FnOnce() -> Result<T> + Send + 'static) -> Result<T> {
    let (tell, told) = sync_channel(1);
    std::thread::Builder::new().name("asking".into()).spawn(move || {
        // Nobody may be there any more. Then it is dropped here.
        let _ = tell.send(what());
    })?;
    match next_unless(&told, stop) {
        Some(Ok(done)) => done,
        Some(Err(_)) => bail!("The song could not be fetched."),
        None => bail!(GIVEN_UP),
    }
}

/// The song cache as `song_with` needs it: its folder, its size in megabytes
/// and the files that must stay.
struct Cache<'a> {
    dir: &'a Path,
    limit_mb: u32,
    keep: &'a [PathBuf],
}

/// The name a song has in the song cache. `key` names the song. Its own file
/// is named by that alone; a copy by its format and bitrate as well, so that
/// each kind is kept apart from the others.
fn song_name(key: &str, copy: Option<Conversion>) -> String {
    match copy {
        None => format!("{:x}.audio", md5::compute(key)),
        Some(copy) => format!("{:x}.audio", md5::compute(format!("{key}\n{}\n{}", copy.codec.name(), copy.kbps))),
    }
}

/// `song`, with the fetching, the cache and the recent songs handed in.
///
/// Playing from a file in the cache keeps a whole track's audio out of
/// memory, and a track played again needs no download. The cache is looked
/// in for the song's own file first, also when a copy is wanted: it costs no
/// data and sounds better. Then for the copy, then the same among the songs
/// that were let go of a moment ago, and only then is one fetched.
/// `own` is what the library says of the song's own file. Once `stop` is set
/// nothing more is asked for or read.
#[allow(clippy::too_many_arguments)]
fn song_with(
    fetch: &dyn Fn(Option<Conversion>) -> Result<Incoming>,
    cache: Option<Cache>,
    recent: &Recent,
    key: &str,
    copy: Option<Conversion>,
    own: Own,
    stop: &AtomicBool,
) -> Result<Fetched> {
    let wanted = || if stop.load(Ordering::Relaxed) { Err(anyhow!(GIVEN_UP)) } else { Ok(()) };
    let kept_as = || [None, copy].into_iter().take(if copy.is_some() { 2 } else { 1 });
    if let Some(cache) = &cache {
        for kept_as in kept_as() {
            let path = cache.dir.join(song_name(key, kept_as));
            let Ok(meta) = std::fs::metadata(&path) else { continue };
            if !meta.is_file() {
                continue;
            }
            let mut head = [0u8; 64];
            let read = std::fs::File::open(&path).and_then(|mut file| std::io::Read::read(&mut file, &mut head)).unwrap_or(0);
            // Played again: it becomes the newest, so the last to be removed.
            if let Ok(file) = std::fs::OpenOptions::new().write(true).open(&path) {
                let _ = file.set_modified(std::time::SystemTime::now());
            }
            // Only a copy that was one is kept under a copy's name.
            let arrived =
                Arrived { codec: sniff(&head[..read]), bytes: meta.len(), converted: kept_as.is_some(), fell_back: false };
            return Ok(Fetched { song: Song::File(path), arrived });
        }
    }
    for kept_as in kept_as() {
        // The song's own file is not fetched on where the smaller copy is asked for.
        if let Some((song, arrived)) = recent.find(&song_name(key, kept_as), kept_as != copy) {
            return Ok(Fetched { song: Song::Arriving(song), arrived: Arrived { fell_back: false, ..arrived } });
        }
    }
    // What is coming, and its beginning: enough to tell what it is.
    let fetch = |copy: Option<Conversion>| -> Result<(Vec<u8>, Incoming)> {
        // A picture of some megabytes may come before the first sound.
        const AT_ONCE: usize = 64 * 1024;
        wanted()?;
        let mut incoming = fetch(copy)?;
        let mut head = Vec::new();
        loop {
            wanted()?;
            let enough = head_enough(&head);
            if head.len() >= enough {
                break;
            }
            let next = enough.min(head.len() + AT_ONCE);
            incoming.read_until(&mut head, next).map_err(|err| {
                log::warn!("a song stopped at its beginning: {err}");
                anyhow!("The connection to the server was lost.")
            })?;
            if head.len() < next {
                break;
            }
        }
        Ok((head, incoming))
    };
    let mut fell_back = false;
    let (mut head, incoming) = match copy {
        None => fetch(None)?,
        Some(asked) => match fetch(Some(asked)) {
            Ok(begun) if sniff(&begun.0).is_some() => begun,
            no_use => {
                wanted()?;
                match no_use {
                    Ok(_) => log::warn!("a copy asked for as {} was not audio; fetching the song itself", asked.codec.name()),
                    Err(err) => log::warn!("a copy asked for as {} did not come ({err:#}); fetching the song itself", asked.codec.name()),
                }
                fell_back = true;
                fetch(None)?
            }
        },
    };
    // An MP3 sent while it was still being converted has its tag put right:
    // roughly before it is played, and to the frame before it is kept.
    let guessed = guess_mp3_tag(&mut head, own.secs);
    let mend = move |bytes: &mut [u8]| {
        if let Some((at, was)) = guessed && let Some(tag) = bytes.get_mut(at..at + was.len()) {
            tag.copy_from_slice(&was);
            mend_mp3_tag(bytes);
        }
    };
    let codec = sniff(&head);
    // A server with no converter for the format sends the song's own file,
    // or a copy in a format it does have one for.
    let converted = !fell_back && copy.zip(codec).is_some_and(|(asked, arrived)| !is_own_file(arrived, incoming.length, asked, own));
    let arrived = Arrived { codec, bytes: incoming.length.unwrap_or(0), converted, fell_back };
    let check = {
        let arrived = arrived.clone();
        move |whole: &arriving::Whole| match own.secs {
            secs if secs > 0 && arrived.converted => is_whole(&arrived, whole, secs),
            _ => Ok(()),
        }
    };
    // What is the song's own file is kept as that, whatever was asked for.
    let name = song_name(key, copy.filter(|_| converted));
    let place = cache.map(|cache| {
        let path = cache.dir.join(&name);
        let mut staying = cache.keep.to_vec();
        staying.push(path.clone());
        (cache.dir.to_path_buf(), path, cache.limit_mb as u64 * 1024 * 1024, staying)
    });
    let keep = move |whole: &arriving::Whole| {
        let (dir, path, limit, staying) = place?;
        if let Err(err) = write_atomically(&path, whole.as_ref()) {
            // It plays from memory all the same.
            log::warn!("could not keep a song in the cache: {err:#}");
            return None;
        }
        trim_songs(&dir, limit, &staying);
        Some(path)
    };
    let ending = arriving::Ending { mend: Box::new(mend), check: Box::new(check), keep: Box::new(keep) };
    let expected = copy.filter(|_| converted && own.secs > 0).map(|copy| copy.kbps as u64 * 125 * own.secs as u64);
    let place = Place { recent: recent.clone(), name, arrived: arrived.clone(), expected };
    let song = Arriving::start(head, incoming, codec, MAX_SONG_BYTES, ending, Some(place))?;
    Ok(Fetched { song: Song::Arriving(song), arrived })
}

/// Whether a converted copy, now that it has come to its end, is the whole
/// song. One that cannot be opened is not.
fn is_whole(arrived: &Arrived, copy: &arriving::Whole, secs: u32) -> Result<(), Broken> {
    let why = match crate::player::Audio::from_bytes(copy.clone()) {
        Ok(audio) if arrived.whole(audio.total(), secs) => return Ok(()),
        Ok(_) => "The converted copy of this song is cut short.".to_string(),
        Err(err) => format!("{err:#}"),
    };
    Err(Broken { why, cut_short: true })
}

/// Delete the least recently played songs in `dir` until what is left fits
/// in `limit` bytes. Files in `keep`, and any the system won't let go of
/// (one being played, on Windows), stay. Returns the bytes still used.
fn trim_songs(dir: &Path, limit: u64, keep: &[PathBuf]) -> u64 {
    let Ok(entries) = std::fs::read_dir(dir) else { return 0 };
    let mut songs: Vec<(std::time::SystemTime, u64, PathBuf)> = entries
        .flatten()
        .filter_map(|entry| {
            let meta = entry.metadata().ok()?;
            let path = entry.path();
            // Half-written downloads are not songs yet.
            (meta.is_file() && path.extension().is_some_and(|e| e == "audio"))
                .then(|| (meta.modified().unwrap_or(std::time::UNIX_EPOCH), meta.len(), path))
        })
        .collect();
    songs.sort();
    let mut used: u64 = songs.iter().map(|(_, size, _)| size).sum();
    for (_, size, path) in &songs {
        if used <= limit {
            break;
        }
        if !keep.contains(path) && std::fs::remove_file(path).is_ok() {
            used -= size;
        }
    }
    used
}

/// How much the song cache holds now, in bytes.
pub fn song_cache_used() -> u64 {
    song_cache_dir().map(|dir| trim_songs(&dir, u64::MAX, &[])).unwrap_or(0)
}

/// Bring the song cache down to `limit_mb` (0 empties it), sparing `keep`.
pub fn shrink_song_cache(limit_mb: u32, keep: &[PathBuf]) {
    if let Ok(dir) = song_cache_dir() {
        trim_songs(&dir, limit_mb as u64 * 1024 * 1024, keep);
    }
}

/// Where the cover with this key is cached. The file may not exist yet.
pub fn cover_path(key: &str) -> Result<PathBuf> {
    let dir = crate::config::cache_dir()?.join("covers");
    std::fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
    Ok(dir.join(format!("{:x}", md5::compute(key.as_bytes()))))
}

/// Tidy a server address. The scheme must be explicit so we never guess
/// plain http for someone's credentials.
pub fn normalize_url(input: &str) -> Result<String> {
    let url = input.trim().trim_end_matches('/');
    if !(url.starts_with("https://") || url.starts_with("http://")) {
        bail!("Server address must start with https:// or http://");
    }
    if url.split_once("://").is_none_or(|(_, rest)| rest.is_empty()) {
        bail!("Server address is missing a host");
    }
    Ok(url.trim_end_matches("/rest").to_string())
}

/// Seconds since the Unix epoch for `YYYY-MM-DDTHH:MM:SS...` (taken as UTC).
pub(crate) fn parse_iso8601(s: &str) -> Option<i64> {
    let num = |range: std::ops::Range<usize>| s.get(range)?.parse::<i64>().ok();
    let (y, m, d) = (num(0..4)?, num(5..7)?, num(8..10)?);
    let (h, min, sec) = (num(11..13).unwrap_or(0), num(14..16).unwrap_or(0), num(17..19).unwrap_or(0));
    if !(1..=12).contains(&m) || !(1..=31).contains(&d) {
        return None;
    }
    // Days from civil date (Howard Hinnant's algorithm).
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400);
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146097 + doe - 719468;
    Some(days * 86400 + h * 3600 + min * 60 + sec)
}

/// A real, very small picture, for tests that need one on disk. Not only in
/// the library's own tests: the program's tests use it too, and they build
/// against the library without them.
#[doc(hidden)]
pub fn tiny_picture() -> Vec<u8> {
    let mut bytes = Vec::new();
    let pixel = image::RgbImage::new(1, 1);
    pixel.write_to(&mut std::io::Cursor::new(&mut bytes), image::ImageFormat::Png).unwrap();
    bytes
}

/// A stand-in server on this machine, for tests. It keeps what it was sent:
/// each request whole, head and body.
#[cfg(test)]
pub(crate) struct StandIn {
    pub base: String,
    asked: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
}

#[cfg(test)]
impl StandIn {
    /// One that gives every request the same answer, which is the whole
    /// reply, from its status line on.
    pub fn start(answer: String) -> Self {
        Self::answering(move |_| answer.clone())
    }

    /// One whose answer goes by the request.
    pub fn answering(answer: impl Fn(&str) -> String + Send + 'static) -> Self {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let asked = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let kept = asked.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { continue };
                let mut request = Vec::new();
                let mut buffer = [0u8; 4096];
                // The head, then as much of a body as the head says follows.
                loop {
                    let text = String::from_utf8_lossy(&request);
                    if let Some(head) = text.find("\r\n\r\n") {
                        let length = text[..head]
                            .lines()
                            .find_map(|line| line.to_ascii_lowercase().strip_prefix("content-length:")?.trim().parse().ok())
                            .unwrap_or(0usize);
                        if request.len() >= head + 4 + length {
                            break;
                        }
                    }
                    match stream.read(&mut buffer) {
                        Ok(0) | Err(_) => break,
                        Ok(read) => request.extend_from_slice(&buffer[..read]),
                    }
                }
                let request = String::from_utf8_lossy(&request).into_owned();
                let answer = answer(&request);
                kept.lock().unwrap().push(request);
                let _ = stream.write_all(answer.as_bytes());
            }
        });
        Self { base, asked }
    }

    /// A reply of JSON, as a Subsonic server gives.
    pub fn json(body: &str) -> String {
        format!(
            "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
            body.len()
        )
    }

    /// The requests so far, in the order they came.
    pub fn asked(&self) -> Vec<String> {
        self.asked.lock().unwrap().clone()
    }

    /// The first line of each request so far.
    pub fn asked_for(&self) -> Vec<String> {
        self.asked().iter().map(|request| request.lines().next().unwrap_or("").to_string()).collect()
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// Everyone who is told what asks them something. The desktop program was
    /// `symphh/` and its version to all of them before the engine was a
    /// library, and is to stay that.
    #[test]
    fn everyone_asked_is_told_the_programs_name_and_version() {
        let server = StandIn::start(StandIn::json(r#"{"User":{"Id":"u1"},"AccessToken":"t1"}"#));
        let ask_everyone = || {
            for agent in [crate::dictionary::agent(1), coverart::agent(), lrclib::agent(), translate::agent()] {
                // A proxy set on this machine must not come between.
                agent.get(&server.base).config().proxy(None).build().call().unwrap();
            }
            jellyfin::sign_in(&server.base, "src-1", "me", "pw").unwrap();
        };
        let held = crate::program::CLIENT.hold();
        ask_everyone();
        crate::program::set_client("symphh", "0.0.12-beta");
        ask_everyone();
        drop(held);
        let header = |request: &str, name: &str| {
            let mut lines = request.lines().filter_map(|line| line.split_once(": "));
            lines.find(|(key, _)| key.eq_ignore_ascii_case(name)).map(|(_, value)| value.to_string())
        };
        let asked = server.asked();
        assert_eq!(asked.len(), 10);
        for (requests, version) in asked.chunks(5).zip([env!("CARGO_PKG_VERSION"), "0.0.12-beta"]) {
            for request in &requests[..4] {
                assert_eq!(header(request, "user-agent"), Some(format!("symphh/{version}")), "{request}");
            }
            let told = format!(
                r#"MediaBrowser Client="symphh", Device="Desktop", DeviceId="src-1", Version="{version}""#
            );
            assert_eq!(header(&requests[4], "authorization"), Some(told));
        }
    }

    #[test]
    fn a_folder_has_no_biographies() {
        let folder = SourceConfig {
            id: "f".into(),
            kind: SourceKind::Local { path: "/nowhere".into() },
            enabled: true,
            hidden_libraries: Vec::new(),
        };
        assert_eq!(biography(&folder, "anyone").unwrap(), None);
    }

    #[test]
    fn normalizes_and_validates_urls() {
        assert_eq!(normalize_url(" https://m.example/ ").unwrap(), "https://m.example");
        assert_eq!(normalize_url("http://10.0.0.2:4533/rest").unwrap(), "http://10.0.0.2:4533");
        assert!(normalize_url("m.example").is_err());
        assert!(normalize_url("https://").is_err());
    }

    #[test]
    fn parses_dates() {
        assert_eq!(parse_iso8601("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(parse_iso8601("2000-02-29T00:00:00Z"), Some(951782400));
        assert_eq!(parse_iso8601("2024-03-01T12:00:00.0000000Z"), Some(1709294400));
        assert_eq!(parse_iso8601("garbage"), None);
    }

    #[test]
    fn missing_lyrics_are_asked_for_again_on_request() {
        let track: Track = serde_json::from_value(serde_json::json!({
            "source_id": format!("lyrics-test-{}", std::process::id()), "locator": {"Subsonic": "1"},
            "title": "", "artist": "", "album": "", "album_artist": "",
            "disc": 1, "number": 1, "secs": 0, "added": 0, "cover": null, "cover_id": null,
        }))
        .unwrap();
        let ask = |reply: Option<&str>| remembered(&track, "online", || Ok(reply.map(str::to_string))).unwrap();
        assert_eq!(ask(None), None);
        // Remembered as missing, though it is there by now.
        assert_eq!(ask(Some("made up")), None);
        forget_missing_lyrics(&track);
        assert_eq!(ask(Some("made up")).as_deref(), Some("made up"));
        // Found lyrics are not forgotten.
        forget_missing_lyrics(&track);
        assert_eq!(ask(None).as_deref(), Some("made up"));
        std::fs::remove_file(lyrics_cache(&track, "online").unwrap()).unwrap();
    }

    /// A song's own lyrics looked for with `ask`, and then once more, with a
    /// cache of its own. Tells whether there was an answer each time.
    pub(crate) fn asked_twice(ask: impl Fn() -> Result<Option<String>>) -> (bool, bool) {
        let root = std::env::temp_dir().join(format!("symphh-asked-twice-{}", std::process::id()));
        let _held = crate::config::GIVEN.hold();
        let _ = std::fs::remove_dir_all(&root);
        crate::config::set_dirs(crate::config::Dirs {
            config: root.join("config"),
            data: root.join("data"),
            cache: root.join("cache"),
        });
        let track = short_track("asked-twice", serde_json::json!({"Subsonic": "1"}));
        let answers = [(); 2].map(|()| remembered(&track, "own", &ask).is_ok());
        std::fs::remove_dir_all(&root).unwrap();
        answers.into()
    }

    #[test]
    fn a_failure_is_told_only_when_there_are_no_lyrics_from_elsewhere() {
        use crate::config::LyricsChoice::{Auto, Online, Provided};
        let failing = |why: &'static str| move || -> Result<Option<String>> { Err(anyhow!(why)) };
        let some = |text: &'static str| move || -> Result<Option<String>> { Ok(Some(text.to_string())) };
        let none = || -> Result<Option<String>> { Ok(None) };
        let text = |found: Result<Option<FoundLyrics>>| found.unwrap().map(|found| (found.text, found.origin));
        let why = |found: Result<Option<FoundLyrics>>| found.err().expect("a failure").to_string();
        for choice in [Auto, Provided, Online] {
            let found = either_lyrics(failing("server")(), some("theirs"), true, choice);
            assert_eq!(text(found), Some(("theirs".into(), LyricsOrigin::Online)), "{choice:?}");
            assert_eq!(why(either_lyrics(failing("server")(), none, true, choice)), "server", "{choice:?}");
            assert_eq!(why(either_lyrics(failing("server")(), failing("lrclib"), true, choice)), "server", "{choice:?}");
            // The server has none, and online could not be asked.
            assert_eq!(why(either_lyrics(none(), failing("lrclib"), true, choice)), "lrclib", "{choice:?}");
            assert_eq!(text(either_lyrics(none(), none, true, choice)), None, "{choice:?}");
            // What the track has is shown, whatever became of the rest.
            let found = either_lyrics(some("mine")(), failing("lrclib"), true, choice);
            assert_eq!(text(found), Some(("mine".into(), LyricsOrigin::Provided)), "{choice:?}");
        }
        // Nobody is asked online when that is off.
        let asked = std::cell::Cell::new(false);
        let look = || {
            asked.set(true);
            Ok(Some("theirs".to_string()))
        };
        assert_eq!(why(either_lyrics(failing("server")(), look, false, Auto)), "server");
        assert!(!asked.get());
    }

    /// Timed to a song of over four minutes.
    const LONGER: &str = "[00:10.00]one\n[02:00.00]two\n[04:05.79]three";

    fn short_track(name: &str, locator: serde_json::Value) -> Track {
        serde_json::from_value(serde_json::json!({
            "source_id": format!("{name}-{}", std::process::id()), "locator": locator,
            "title": "Song", "artist": "First", "album": "", "album_artist": "",
            "disc": 1, "number": 1, "secs": 98, "added": 0, "cover": null, "cover_id": null,
        }))
        .unwrap()
    }

    /// Remove every file kept for a track's online lyrics.
    fn forget_online(track: &Track) {
        let path = lyrics_cache(track, "online").unwrap();
        let stem = path.file_stem().unwrap().to_string_lossy().into_owned();
        for entry in std::fs::read_dir(path.parent().unwrap()).unwrap().flatten() {
            if entry.file_name().to_string_lossy().starts_with(&stem) {
                std::fs::remove_file(entry.path()).unwrap();
            }
        }
    }

    #[test]
    fn saved_lyrics_of_a_longer_version_keep_their_times() {
        let track = short_track("lyrics-longer-test", serde_json::json!({"Subsonic": "1"}));
        let path = lyrics_cache(&track, "online").unwrap();
        std::fs::write(&path, LONGER).unwrap();
        // Saved under today's rules: they are what there is, times and all,
        // and nobody is asked again, online or not.
        let found = online_lyrics(&track, || Ok(Some(LONGER.to_string()))).unwrap();
        assert_eq!(found.as_deref(), Some(LONGER));
        let again = online_lyrics(&track, || anyhow::bail!("asked again"));
        forget_online(&track);
        assert_eq!(again.unwrap().as_deref(), Some(LONGER));
    }

    #[test]
    fn words_saved_when_times_were_taken_off_are_asked_for_again() {
        let track = short_track("lyrics-words-test", serde_json::json!({"Subsonic": "1"}));
        let path = lyrics_cache(&track, "online").unwrap();
        // As an earlier version left them: the words alone, marked as checked.
        std::fs::write(&path, "one\ntwo\nthree").unwrap();
        std::fs::write(path.with_extension("checked3"), b"").unwrap();
        // Offline: the words will do, and the next time asks again.
        let offline = online_lyrics(&track, || anyhow::bail!("offline")).unwrap();
        let ask = |reply: &str| online_lyrics(&track, || Ok(Some(reply.to_string()))).unwrap();
        let first = ask(LONGER);
        // Asked once, then remembered.
        let second = ask("something else");
        forget_online(&track);
        assert_eq!(offline.as_deref(), Some("one\ntwo\nthree"));
        assert_eq!(first.as_deref(), Some(LONGER));
        assert_eq!(second.as_deref(), Some(LONGER));
    }

    #[test]
    fn saved_lyrics_of_a_slowed_song_are_checked_once() {
        let mut track = short_track("lyrics-slowed-test", serde_json::json!({"Subsonic": "1"}));
        track.title = "Song (Slowed)".into();
        let path = lyrics_cache(&track, "online").unwrap();
        let saved = "[00:05.00]I walk alone\n[00:40.00]and you are in my mind";
        std::fs::write(&path, saved).unwrap();
        std::fs::write(path.with_extension("checked3"), b"").unwrap();
        let ask = |reply: &str| online_lyrics(&track, || Ok(Some(reply.to_string()))).unwrap();
        let first = ask("better");
        let second = ask("something else");
        for entry in std::fs::read_dir(path.parent().unwrap()).unwrap().flatten() {
            let stem = path.file_stem().unwrap().to_string_lossy().into_owned();
            if entry.file_name().to_string_lossy().starts_with(&stem) {
                std::fs::remove_file(entry.path()).unwrap();
            }
        }
        assert_eq!(first.as_deref(), Some("better"));
        assert_eq!(second.as_deref(), Some("better"));
    }

    #[test]
    fn a_files_own_lyrics_keep_times_that_outlast_it() {
        let dir = std::env::temp_dir().join(format!("symphh-longer-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("song.flac"), b"").unwrap();
        std::fs::write(dir.join("song.lrc"), LONGER).unwrap();
        let track = short_track("local", serde_json::json!({"File": dir.join("song.flac")}));
        let source: SourceConfig = serde_json::from_value(serde_json::json!({
            "id": track.source_id, "kind": {"type": "local", "path": dir},
        }))
        .unwrap();
        let found = lyrics(&source, &track, false, crate::config::LyricsChoice::Auto).unwrap().unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
        // Timed to a longer version: wrong as they stand, to be fitted by hand.
        assert_eq!(found.text, LONGER);
    }

    #[test]
    fn a_cover_inside_a_song_is_kept_no_larger_than_is_shown() {
        let dest = std::env::temp_dir().join(format!("symphh-embedded-test-{}", std::process::id()));
        let png = |width, height| {
            let mut bytes = Vec::new();
            let picture = image::RgbImage::new(width, height);
            picture.write_to(&mut std::io::Cursor::new(&mut bytes), image::ImageFormat::Png).unwrap();
            bytes
        };
        store_embedded_cover(&dest, &png(2400, 1200)).unwrap();
        let large = image::load_from_memory(&std::fs::read(&dest).unwrap()).unwrap();
        let small = png(600, 600);
        store_embedded_cover(&dest, &small).unwrap();
        let kept = std::fs::read(&dest).unwrap();
        std::fs::remove_file(&dest).unwrap();
        assert_eq!((large.width(), large.height()), (1000, 500), "and its shape is as it was");
        assert!(kept == small, "one that is small enough stays as it came");
        assert!(store_embedded_cover(&dest, b"no picture").is_err());
    }

    #[test]
    fn a_missing_cover_is_asked_for_again_after_a_week() {
        let dir = std::env::temp_dir().join(format!("symphh-covers-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("cover");
        assert!(wants_cover(&path));
        mark_no_cover(&path);
        assert!(!wants_cover(&path));
        let marker = std::fs::OpenOptions::new().write(true).open(path.with_extension(NO_COVER_MARK)).unwrap();
        marker.set_modified(std::time::SystemTime::now() - NO_COVER_FOR * 2).unwrap();
        assert!(wants_cover(&path));
        std::fs::write(&path, tiny_picture()).unwrap();
        assert!(!wants_cover(&path));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// A folder of its own for a test's files.
    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("symphh-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn a_damaged_cover_is_asked_for_again() {
        let dir = scratch("damaged-cover");
        let path = dir.join("cover");
        assert!(!is_picture(&path), "not there at all");
        // As a write cut short by a crash leaves it: the right length, with
        // nothing where its beginning should be.
        let mut damaged = vec![0u8; 4096];
        damaged.extend(tiny_picture());
        std::fs::write(&path, damaged).unwrap();
        assert!(!is_picture(&path));
        assert!(wants_cover(&path));
        std::fs::write(&path, tiny_picture()).unwrap();
        assert!(is_picture(&path));
        assert!(!wants_cover(&path));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn only_a_picture_is_kept_as_a_cover() {
        let dir = scratch("kept-cover");
        let path = dir.join("cover");
        // What a proxy in front of the server may send instead.
        assert!(store_cover(&path, b"<html>502 Bad Gateway</html>").is_err());
        assert!(!path.exists());
        assert!(wants_cover(&path), "it is asked for again the next time");
        store_cover(&path, &tiny_picture()).unwrap();
        assert!(is_picture(&path));
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1, "nothing else is left behind");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn covers_nothing_uses_any_more_are_cleared_out() {
        let dir = scratch("unused-covers");
        let put = |name: &str, bytes: &[u8]| {
            let path = dir.join(name);
            std::fs::write(&path, bytes).unwrap();
            path
        };
        let aged = |path: &Path| {
            let file = std::fs::OpenOptions::new().write(true).open(path).unwrap();
            file.set_modified(std::time::SystemTime::now() - std::time::Duration::from_secs(2 * 24 * 3600)).unwrap();
        };
        let (used, unused) = (put("aaaa", &tiny_picture()), put("bbbb", &tiny_picture()));
        // In use, and known to have no cover: it must not be asked for again.
        let missing = dir.join("cccc");
        let missing_mark = put(&format!("cccc.{NO_COVER_MARK}"), b"");
        let unused_mark = put(&format!("dddd.{NO_COVER_MARK}"), b"");
        // From before the lookup got better: it means nothing now.
        let old_mark = put("cccc.none2", b"");
        let being_written = put("aaaa.123-0.tmp", b"half");
        let abandoned = put("eeee.tmp", b"half");
        aged(&abandoned);
        // Even an old cover stays while something uses it.
        aged(&used);
        let other = put("notes.txt", b"not ours");

        let keep: std::collections::HashSet<PathBuf> = [used.clone(), missing].into();
        assert_eq!(prune_covers_in(&dir, &keep), 4);
        for kept in [&used, &missing_mark, &being_written, &other] {
            assert!(kept.exists(), "{}", kept.display());
        }
        for removed in [&unused, &unused_mark, &old_mark, &abandoned] {
            assert!(!removed.exists(), "{}", removed.display());
        }
        // Nothing more to do the second time.
        assert_eq!(prune_covers_in(&dir, &keep), 0);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn several_writers_of_one_file_do_not_trip_each_other_up() {
        let dir = scratch("writers");
        let path = dir.join("cover");
        let bytes = vec![7u8; 64 * 1024];
        std::thread::scope(|scope| {
            for _ in 0..8 {
                scope.spawn(|| {
                    for _ in 0..20 {
                        write_atomically(&path, &bytes).unwrap();
                        assert_eq!(std::fs::read(&path).unwrap(), bytes, "never seen half-written");
                    }
                });
            }
        });
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1, "nothing else is left behind");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn only_the_exact_placeholder_is_rejected() {
        assert!(!is_placeholder(b""));
        // The right size alone is not enough.
        assert!(!is_placeholder(&vec![0u8; PLACEHOLDERS[0].0]));
    }

    /// Needs Navidrome's own files: put them in a folder and name it in
    /// SYMPHH_PLACEHOLDERS, then run with `--ignored`.
    #[test]
    #[ignore]
    fn recognises_navidromes_placeholders() {
        let dir = std::env::var("SYMPHH_PLACEHOLDERS").unwrap();
        let cached = std::env::temp_dir().join(format!("symphh-placeholder-test-{}", std::process::id()));
        for file in std::fs::read_dir(dir).unwrap() {
            let path = file.unwrap().path();
            assert!(is_placeholder(&std::fs::read(&path).unwrap()), "{}", path.display());
            // One cached earlier is removed and not asked for again.
            std::fs::copy(&path, &cached).unwrap();
            drop_cached_placeholders([cached.as_path()].into());
            assert!(!cached.exists() && !wants_cover(&cached));
            std::fs::remove_file(cached.with_extension(NO_COVER_MARK)).unwrap();
        }
    }

    const OPUS: &[u8] = include_bytes!("../testdata/opus-stereo.opus");
    /// What stands for a song's own file, and how the tests name the song.
    const OWN: &[u8] = b"fLaC original";
    const KEY: &str = "src\nSubsonic(\"1\")";
    /// What the library says of the tests' song: a FLAC, of a length it does not know.
    const FLAC: Own = Own { codec: Some(Codec::Flac), kbps: Some(1000), secs: 0 };

    fn as_opus(kbps: u32) -> Option<Conversion> {
        Some(Conversion { codec: Codec::Opus, kbps })
    }

    /// A song as it was fetched, once all of it has come.
    struct Got {
        arrived: Arrived,
        file: Option<PathBuf>,
        bytes: Vec<u8>,
    }

    /// `song_with`, from a server that sends all it has at once and says how
    /// much that is, and waited for.
    fn fetched(
        fetch: &dyn Fn(Option<Conversion>) -> Result<Vec<u8>>,
        cache: Option<Cache>,
        key: &str,
        copy: Option<Conversion>,
        own: Own,
    ) -> Result<Got> {
        let fetch = |copy: Option<Conversion>| {
            let bytes = fetch(copy)?;
            let length = Some(bytes.len() as u64);
            Ok(Incoming { body: Box::new(std::io::Cursor::new(bytes)), length, part: None })
        };
        let Fetched { song, arrived } = song_with(&fetch, cache, &Recent::default(), key, copy, own, &AtomicBool::new(false))?;
        let bytes = match &song {
            Song::File(path) => std::fs::read(path)?,
            Song::Arriving(song) => {
                song.wait().map_err(|broken| anyhow!(broken.why))?;
                let mut bytes = Vec::new();
                std::io::Read::read_to_end(&mut song.reader(Default::default()), &mut bytes)?;
                bytes
            }
        };
        Ok(Got { arrived, file: song.file(), bytes })
    }

    /// The song files in a cache folder.
    fn songs_in(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> =
            std::fs::read_dir(dir).unwrap().flatten().map(|entry| entry.file_name().to_string_lossy().into_owned()).collect();
        names.sort();
        names
    }

    #[test]
    fn each_format_is_told_from_its_first_bytes() {
        let head = |bytes: &[u8]| sniff(&bytes[..bytes.len().min(64)]);
        assert_eq!(head(OPUS), Some(Codec::Opus));
        assert_eq!(head(include_bytes!("../testdata/aac-5.1-fdk.aac")), Some(Codec::Aac), "raw AAC");
        assert_eq!(head(include_bytes!("../testdata/aac-5.1.m4a")), Some(Codec::Aac), "AAC in M4A");
        assert_eq!(sniff(b"fLaC\0\0\0\x22"), Some(Codec::Flac));
        assert_eq!(sniff(b"ID3\x04\0\0\0\0\0\0"), Some(Codec::Mp3), "MP3 behind a tag");
        assert_eq!(sniff(&[0xFF, 0xFB, 0x90, 0x00]), Some(Codec::Mp3), "MP3 from its first frame");
        assert_eq!(sniff(b"RIFF\0\0\0\0WAVEfmt "), Some(Codec::Wav));
        // An Ogg page of one piece whose packet is Vorbis's first header.
        let mut vorbis = b"OggS".to_vec();
        vorbis.extend([0u8; 22]);
        vorbis.extend([1, 30]);
        vorbis.extend(b"\x01vorbis");
        assert_eq!(sniff(&vorbis), Some(Codec::Vorbis));
        let unknown: [&[u8]; 5] =
            [br#"{"subsonic-response":{"status":"failed"}}"#, b"", b"fLa", b"<html><body>502</body></html>", &vorbis[..30]];
        for bytes in unknown {
            assert_eq!(sniff(bytes), None, "{:?}", String::from_utf8_lossy(bytes));
        }
    }

    /// Two MP3s of a second each, as ffmpeg leaves them when it is done: mono
    /// at a constant bitrate with an "Info" tag, and stereo with frames of
    /// every size (quiet, then loud) and a "Xing" tag.
    const MP3: &[u8] = include_bytes!("../testdata/mp3-info.mp3");
    const MP3_VARYING: &[u8] = include_bytes!("../testdata/mp3-vbr.mp3");

    /// An MP3 as a server sends it while it is still converting (Jellyfin
    /// does): the tag in its first frame was written before the song was,
    /// and its counts of frames and of bytes are still nothing.
    fn sent_early(whole: &[u8]) -> Vec<u8> {
        let mut early = whole.to_vec();
        let tag = early.windows(4).position(|four| four == b"Info" || four == b"Xing").unwrap();
        early[tag + 8..tag + 16].fill(0);
        early
    }

    fn mp3_sent_early() -> Vec<u8> {
        sent_early(MP3)
    }

    #[test]
    fn an_mp3_tag_written_before_its_song_is_filled_in() {
        let says = |bytes: &[u8]| crate::player::Audio::from_bytes(bytes.to_vec()).unwrap().total();
        for (name, whole) in [("constant", MP3), ("varying", MP3_VARYING)] {
            // Written to its end, the tag is true and stays.
            let mut kept = whole.to_vec();
            assert!(!mend_mp3_tag(&mut kept), "{name}");
            assert!(kept == whole, "{name}");
            // Sent early, it is given the count of the frames that are there
            // and of the bytes: what the encoder would have written at the end.
            let mut mended = sent_early(whole);
            assert!(mend_mp3_tag(&mut mended), "{name}");
            assert!(mended == whole, "{name}: as the encoder leaves it when it is done");
            // So it says how long it is, to the frame, also where the frames are of every size.
            let length = says(&mended).expect("a length");
            assert!(length.abs_diff(std::time::Duration::from_secs(1)) < std::time::Duration::from_millis(100), "{name}: {length:?}");
            // Once is enough.
            assert!(!mend_mp3_tag(&mut mended), "{name}");
        }
        // Where the frames cannot be counted to the end (the copy stops inside
        // one, half-way through the song here), the frame that holds the tag
        // loses the tag's name, and the length is then worked out from the
        // size: about half a second.
        let mut cut = sent_early(MP3);
        cut.truncate(cut.len() / 2 + 7);
        let before = cut.clone();
        assert!(mend_mp3_tag(&mut cut));
        let changed: Vec<usize> = (0..cut.len()).filter(|at| cut[*at] != before[*at]).collect();
        assert!(changed.len() == 4 && before[changed[0]..].starts_with(b"Info"), "{changed:?}");
        assert!(cut.len() == before.len() && sniff(&cut[..64]) == Some(Codec::Mp3));
        let length = says(&cut).expect("a length");
        assert!(length.abs_diff(std::time::Duration::from_millis(500)) < std::time::Duration::from_millis(100), "{length:?}");
        // Nothing else is touched.
        for other in [OPUS.to_vec(), OWN.to_vec(), b"ID3".to_vec(), b"ID3\x03\0\0\x7f\x7f\x7f\x7f".to_vec(), vec![0xFF, 0xFB], Vec::new()] {
            let mut same = other.clone();
            assert!(!mend_mp3_tag(&mut same) && same == other);
        }
        // Without the ID3 tag before it, too.
        let mut bare = sent_early(MP3)[68..].to_vec();
        assert!(mend_mp3_tag(&mut bare));
        assert!(bare == MP3[68..]);
    }

    #[test]
    fn an_mp3_sent_early_is_kept_mended() {
        let mp3 = Some(Conversion { codec: Codec::Mp3, kbps: 64 });
        let mut mended = mp3_sent_early();
        mend_mp3_tag(&mut mended);
        let got = fetched(&|_| Ok(mp3_sent_early()), None, KEY, mp3, FLAC).unwrap();
        assert!(got.file.is_none() && got.bytes == mended);
        assert_eq!(got.arrived, Arrived { codec: Some(Codec::Mp3), bytes: mended.len() as u64, converted: true, fell_back: false });
        let dir = scratch("songs-mp3-early-test");
        let got = fetched(&|_| Ok(mp3_sent_early()), Some(Cache { dir: &dir, limit_mb: 100, keep: &[] }), KEY, mp3, FLAC).unwrap();
        assert!(std::fs::read(got.file.unwrap()).unwrap() == mended);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn an_mp3_sent_early_can_be_played_before_it_is_whole() {
        let all = |audio: crate::player::Audio| audio.samples().collect::<Vec<f32>>();
        for (name, whole) in [("constant", MP3), ("varying", MP3_VARYING)] {
            let right = all(crate::player::Audio::from_bytes(whole.to_vec()).unwrap());
            for secs in [1, 0] {
                let mut early = sent_early(whole);
                let enough = head_enough(&early[..64]);
                assert!((68 + 192..4096).contains(&enough), "{name}: {enough}");
                let before = early.clone();
                let (at, was) = guess_mp3_tag(&mut early[..enough], secs).expect("an empty tag");
                assert!(guess_mp3_tag(&mut early.clone(), secs).is_none(), "{name}: once is enough");
                // As it is played: every sound of the song, and with its
                // length known the encoder's lead-in is left out too.
                let played = all(crate::player::Audio::from_bytes(early.clone()).unwrap());
                assert!(played.len() >= right.len(), "{name}, {secs}");
                assert!(secs == 0 || played[..right.len()] == right[..], "{name}: the same sound");
                // What it was comes back, to be put right for good.
                early[at..at + 16].copy_from_slice(&was);
                assert!(early == before && mend_mp3_tag(&mut early) && early == whole, "{name}");
            }
        }
    }

    #[test]
    fn a_copy_that_stops_short_is_told_and_not_kept() {
        let dir = scratch("songs-short-test");
        let cache = || Some(Cache { dir: &dir, limit_mb: 100, keep: &[] });
        // Opus of a second or two, of a song that is said to have a minute.
        let own = Own { secs: 60, ..FLAC };
        let begin = |bytes: &[u8]| {
            let bytes = bytes.to_vec();
            move |_: Option<Conversion>| {
                Ok(Incoming { body: Box::new(std::io::Cursor::new(bytes.clone())), length: None, part: None })
            }
        };
        let Song::Arriving(song) = song_with(&begin(OPUS), cache(), &Recent::default(), KEY, as_opus(160), own, &AtomicBool::new(false)).unwrap().song else { panic!() };
        assert!(song.wait().unwrap_err().cut_short);
        assert_eq!((song.file(), songs_in(&dir)), (None, Vec::new()));
        assert!(crate::player::Audio::arriving(&song).is_err());
        // The song's own file is taken as it is.
        let Song::Arriving(song) = song_with(&begin(OPUS), cache(), &Recent::default(), KEY, None, own, &AtomicBool::new(false)).unwrap().song else { panic!() };
        assert_eq!(song.wait(), Ok(()));
        assert_eq!(songs_in(&dir).len(), 1);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_song_nobody_waits_for_is_given_up() {
        // While the server has yet to answer.
        let (waiting, began) = (Waiting::default(), std::time::Instant::now());
        let stop = waiting.stop();
        let asks = std::thread::spawn(move || {
            unless(&stop, || {
                std::thread::sleep(Duration::from_secs(3));
                Ok(())
            })
        });
        std::thread::sleep(Duration::from_millis(30));
        drop(waiting);
        assert_eq!(asks.join().unwrap().unwrap_err().to_string(), GIVEN_UP);
        assert!(began.elapsed() < Duration::from_secs(2), "{:?}", began.elapsed());

        // When it answers after that: the connection goes, and the song's own
        // file is not asked for in place of the copy.
        let waiting = Waiting::default();
        let stop = waiting.stop();
        let waiting = std::cell::Cell::new(Some(waiting));
        let (asked, line) = (std::cell::Cell::new(0), std::cell::RefCell::new(None));
        let begin = |_: Option<Conversion>| {
            asked.set(asked.get() + 1);
            drop(waiting.take());
            let (server, body) = arriving::tests::fed();
            *line.borrow_mut() = Some(server);
            Ok(Incoming { body, length: None, part: None })
        };
        let recent = Recent::default();
        let got = song_with(&begin, None, &recent, KEY, as_opus(160), FLAC, &stop);
        assert_eq!(got.err().unwrap().to_string(), GIVEN_UP);
        assert_eq!((asked.get(), recent.len()), (1, 0));
        assert!(line.borrow().as_ref().unwrap().send(None).is_err(), "it holds on to the connection");
    }

    #[test]
    fn a_reply_that_never_says_its_length_has_no_bitrate_yet() {
        let begin = |_: Option<Conversion>| {
            Ok(Incoming { body: Box::new(std::io::Cursor::new(OPUS.to_vec())), length: None, part: None })
        };
        let got = song_with(&begin, None, &Recent::default(), KEY, as_opus(160), FLAC, &AtomicBool::new(false)).unwrap();
        assert!(got.arrived.converted && got.arrived.kbps(60).is_none());
        let Song::Arriving(song) = got.song else { panic!() };
        song.wait().unwrap();
        assert_eq!(song.size(), Some(OPUS.len() as u64));
    }

    #[test]
    fn the_bitrate_is_measured() {
        let arrived = Arrived { codec: Some(Codec::Opus), bytes: 3_532_500, converted: true, fell_back: false };
        assert_eq!(arrived.kbps(180), Some(157));
        // A song of unknown length has no bitrate to show, and nothing is divided by nothing.
        assert_eq!(arrived.kbps(0), None);
    }

    #[test]
    fn a_copy_has_a_cache_name_of_its_own() {
        let dir = scratch("songs-names-test");
        let cache = || Some(Cache { dir: &dir, limit_mb: 100, keep: &[] });
        let fetch = |copy: Option<Conversion>| -> Result<Vec<u8>> {
            Ok(match copy.map(|copy| copy.codec) {
                None => OWN.to_vec(),
                Some(Codec::Mp3) => b"ID3\x04 a copy".to_vec(),
                Some(_) => OPUS.to_vec(),
            })
        };
        let mp3 = Some(Conversion { codec: Codec::Mp3, kbps: 160 });
        for copy in [as_opus(160), as_opus(224), mp3] {
            let fetched = fetched(&fetch, cache(), KEY, copy, FLAC).unwrap();
            assert!(fetched.arrived.converted, "{copy:?}");
        }
        // Each copy is found again under its own name, and nothing is fetched for it.
        let none = |_: Option<Conversion>| -> Result<Vec<u8>> { bail!("nothing should be fetched") };
        let again = fetched(&none, cache(), KEY, as_opus(224), FLAC).unwrap();
        assert_eq!(again.arrived, Arrived { codec: Some(Codec::Opus), bytes: OPUS.len() as u64, converted: true, fell_back: false });
        // The song's own file is kept beside them, named as it always was.
        let own = format!("{:x}.audio", md5::compute(KEY));
        let first = fetched(&fetch, cache(), KEY, None, FLAC).unwrap();
        assert!(first.file == Some(dir.join(&own)));
        let names = songs_in(&dir);
        assert_eq!(names.len(), 4, "{names:?}");
        // With both kept, it is the song's own file that plays, also where a copy is wanted.
        for copy in [None, as_opus(224), mp3] {
            let again = fetched(&none, cache(), KEY, copy, FLAC).unwrap();
            assert!(again.file == Some(dir.join(&own)), "{copy:?}");
            let own = Arrived { codec: Some(Codec::Flac), bytes: OWN.len() as u64, converted: false, fell_back: false };
            assert_eq!(again.arrived, own, "{copy:?}");
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn another_format_than_the_one_asked_for_is_a_copy_all_the_same() {
        // Asked for AAC, a server that has no converter for it sends Opus (gonic does).
        let aac = Some(Conversion { codec: Codec::Aac, kbps: 160 });
        let asked = std::cell::RefCell::new(Vec::new());
        let fetch = |copy: Option<Conversion>| -> Result<Vec<u8>> {
            asked.borrow_mut().push(copy);
            Ok(if copy.is_some() { OPUS.to_vec() } else { OWN.to_vec() })
        };
        let got = fetched(&fetch, None, KEY, aac, FLAC).unwrap();
        assert_eq!(got.arrived, Arrived { codec: Some(Codec::Opus), bytes: OPUS.len() as u64, converted: true, fell_back: false });
        // Kept, it is kept as a copy: the song's own file is still to be fetched when that is wanted.
        let dir = scratch("songs-other-format-test");
        let cache = || Some(Cache { dir: &dir, limit_mb: 100, keep: &[] });
        fetched(&fetch, cache(), KEY, aac, FLAC).unwrap();
        assert!(!songs_in(&dir).contains(&format!("{:x}.audio", md5::compute(KEY))), "not under the name of the song's own file");
        asked.borrow_mut().clear();
        let own = fetched(&fetch, cache(), KEY, None, FLAC).unwrap();
        assert_eq!(*asked.borrow(), [None]);
        assert_eq!(own.arrived, Arrived { codec: Some(Codec::Flac), bytes: OWN.len() as u64, converted: false, fell_back: false });
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_song_of_the_format_asked_for_is_told_from_its_copy_by_its_size() {
        let mp3 = Conversion { codec: Codec::Mp3, kbps: 160 };
        // An MP3 at 320 kbps, a hundred seconds long: four million bytes.
        let own = Own { codec: Some(Codec::Mp3), kbps: Some(320), secs: 100 };
        assert!(is_own_file(Codec::Mp3, Some(4_000_000), mp3, own), "as large as the song itself: nothing was converted");
        assert!(!is_own_file(Codec::Mp3, Some(2_000_000), mp3, own), "as large as the copy asked for");
        // One of a length the server does not know is still being made.
        assert!(!is_own_file(Codec::Mp3, None, mp3, own));
        // Where the library does not say how long or how large the song is, what came as asked is taken for the copy.
        assert!(!is_own_file(Codec::Mp3, Some(4_000_000), mp3, Own { secs: 0, ..own }));
        assert!(!is_own_file(Codec::Mp3, Some(4_000_000), mp3, Own { kbps: None, ..own }));
        // The format alone settles it where the song's own is another.
        let flac = Own { codec: Some(Codec::Flac), kbps: Some(1000), secs: 100 };
        assert!(!is_own_file(Codec::Mp3, Some(12_500_000), mp3, flac), "an MP3 of a FLAC is a copy, however large");
        assert!(!is_own_file(Codec::Opus, Some(2_000_000), mp3, flac), "and so is anything else that is not FLAC");
        assert!(is_own_file(Codec::Flac, Some(12_500_000), mp3, flac));
        // A file type that can hold several formats (OGG) says nothing: the size decides.
        let ogg = Own { codec: None, kbps: Some(500), secs: 100 };
        assert!(is_own_file(Codec::Vorbis, Some(6_250_000), mp3, ogg));
        assert!(!is_own_file(Codec::Opus, Some(2_000_000), mp3, ogg));
    }

    #[test]
    fn the_library_says_what_a_songs_own_file_is() {
        let mut track = short_track("own-file-test", serde_json::json!({"Subsonic": "1"}));
        let mut own = |format: Option<&str>| {
            track.format = format.map(str::to_string);
            Own::of(&track).codec
        };
        assert_eq!(own(Some("FLAC")), Some(Codec::Flac));
        assert_eq!(own(Some("MP3")), Some(Codec::Mp3));
        assert_eq!(own(Some("OPUS")), Some(Codec::Opus));
        assert_eq!((own(Some("M4A")), own(Some("AAC"))), (Some(Codec::Aac), Some(Codec::Aac)));
        assert_eq!(own(Some("WAV")), Some(Codec::Wav));
        // An Ogg file holds Vorbis, Opus or FLAC; its type does not say which.
        assert_eq!((own(Some("OGG")), own(Some("WV")), own(None)), (None, None, None));
        track.bitrate = Some(0);
        assert_eq!(Own::of(&track), Own { codec: None, kbps: None, secs: 98 });
    }

    #[test]
    fn a_copy_that_stops_short_of_the_song_is_no_use() {
        let secs = |s: f64| Some(std::time::Duration::from_secs_f64(s));
        let copy = |codec| Arrived { codec: Some(codec), bytes: 1_000_000, converted: true, fell_back: false };
        // Opus says exactly how long it is, and a file cut off before its end says nothing.
        assert!(copy(Codec::Opus).whole(secs(60.0065), 60));
        assert!(!copy(Codec::Opus).whole(None, 60));
        assert!(!copy(Codec::Opus).whole(secs(34.), 60));
        // MP3 and AAC give a length worked out from their size, which a cut makes shorter.
        assert!(copy(Codec::Mp3).whole(secs(60.), 60) && !copy(Codec::Mp3).whole(secs(36.), 60));
        assert!(copy(Codec::Aac).whole(secs(59.77), 60) && !copy(Codec::Aac).whole(secs(35.9), 60));
        // For AAC that length is a rough one: a tenth is allowed for.
        assert!(copy(Codec::Aac).whole(secs(210.), 229) && !copy(Codec::Aac).whole(secs(200.), 229));
        assert!(copy(Codec::Mp3).whole(secs(226.), 229) && !copy(Codec::Mp3).whole(secs(222.), 229));
        // Where nothing can be told, the copy is taken to be whole.
        assert!(copy(Codec::Mp3).whole(None, 60) && copy(Codec::Aac).whole(None, 60));
        assert!(copy(Codec::Opus).whole(None, 0) && copy(Codec::Opus).whole(secs(3.), 0), "a song of unknown length");
        // The song's own file is played as it is, whatever its length.
        let own = Arrived { converted: false, ..copy(Codec::Flac) };
        assert!(own.whole(secs(10.), 60) && own.whole(None, 60));
    }

    #[test]
    fn a_copy_is_called_converted_only_when_it_is_one() {
        let got = fetched(&|_| Ok(OPUS.to_vec()), None, KEY, as_opus(160), FLAC).unwrap();
        assert_eq!(got.arrived, Arrived { codec: Some(Codec::Opus), bytes: OPUS.len() as u64, converted: true, fell_back: false });
        assert!(got.file.is_none() && got.bytes == OPUS);
        // A server with no converter sends the song's own file, whatever it was asked for.
        let got = fetched(&|_| Ok(OWN.to_vec()), None, KEY, as_opus(160), FLAC).unwrap();
        assert_eq!(got.arrived, Arrived { codec: Some(Codec::Flac), bytes: OWN.len() as u64, converted: false, fell_back: false });
        // Kept, it is kept as the song's own file.
        let dir = scratch("songs-unconverted-test");
        fetched(&|_| Ok(OWN.to_vec()), Some(Cache { dir: &dir, limit_mb: 100, keep: &[] }), KEY, as_opus(160), FLAC).unwrap();
        assert_eq!(songs_in(&dir), [format!("{:x}.audio", md5::compute(KEY))]);
        std::fs::remove_dir_all(&dir).unwrap();
        // A song's own file is never a conversion, also when it is Opus.
        let got = fetched(&|_| Ok(OPUS.to_vec()), None, KEY, None, FLAC).unwrap();
        assert_eq!(got.arrived, Arrived { codec: Some(Codec::Opus), bytes: OPUS.len() as u64, converted: false, fell_back: false });
    }

    #[test]
    fn an_original_in_the_cache_is_played_and_no_copy_asked_for() {
        let dir = scratch("songs-original-kept-test");
        let cache = || Some(Cache { dir: &dir, limit_mb: 100, keep: &[] });
        let asked = std::cell::RefCell::new(Vec::new());
        let fetch = |copy: Option<Conversion>| -> Result<Vec<u8>> {
            asked.borrow_mut().push(copy);
            Ok(if copy.is_some() { OPUS.to_vec() } else { OWN.to_vec() })
        };
        let first = fetched(&fetch, cache(), KEY, None, FLAC).unwrap();
        let again = fetched(&fetch, cache(), KEY, as_opus(160), FLAC).unwrap();
        assert_eq!(*asked.borrow(), [None], "the copy is not asked for");
        assert!(first.file.is_some() && first.file == again.file);
        assert_eq!(again.arrived, Arrived { codec: Some(Codec::Flac), bytes: OWN.len() as u64, converted: false, fell_back: false });
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_copy_that_is_no_use_gives_way_to_the_original() {
        for (kept, bad) in [(false, "an error"), (false, "no audio"), (true, "an error"), (true, "no audio")] {
            let dir = scratch("songs-fallback-test");
            let asked = std::cell::RefCell::new(Vec::new());
            let fetch = |copy: Option<Conversion>| -> Result<Vec<u8>> {
                asked.borrow_mut().push(copy);
                match (copy, bad) {
                    (None, _) => Ok(OWN.to_vec()),
                    (Some(_), "an error") => bail!("the server said no"),
                    (Some(_), _) => Ok(br#"{"subsonic-response":{"status":"failed"}}"#.to_vec()),
                }
            };
            let cache = kept.then_some(Cache { dir: &dir, limit_mb: 100, keep: &[] });
            let got = fetched(&fetch, cache, KEY, as_opus(160), FLAC).unwrap();
            assert_eq!(*asked.borrow(), [as_opus(160), None], "{bad}, kept: {kept}");
            let own = Arrived { codec: Some(Codec::Flac), bytes: OWN.len() as u64, converted: false, fell_back: true };
            assert_eq!(got.arrived, own, "{bad}, kept: {kept}");
            if kept {
                // Nothing is left under the copy's name.
                assert_eq!(songs_in(&dir), [format!("{:x}.audio", md5::compute(KEY))], "{bad}");
                assert!(std::fs::read(got.file.unwrap()).unwrap() == OWN);
            } else {
                assert!(got.file.is_none() && got.bytes == OWN, "{bad}");
            }
            std::fs::remove_dir_all(&dir).unwrap();
        }
        // When the song's own file cannot be had either, that is the error.
        assert!(fetched(&|_| bail!("the server is down"), None, KEY, as_opus(160), FLAC).is_err());
    }

    #[test]
    fn a_small_song_needs_no_copy() {
        let copy = Conversion { codec: Codec::Opus, kbps: 160 };
        let song = |format: &str, kbps: Option<u32>, secs: u32| {
            let mut track = short_track("small-song-test", serde_json::json!({"Subsonic": "1"}));
            (track.format, track.bitrate, track.secs) = (Some(format.into()), kbps, secs);
            track
        };
        for format in ["MP3", "FLAC", "OPUS"] {
            assert!(!copy.wanted_for(&song(format, Some(128), 200)), "{format} at 128");
            assert!(!copy.wanted_for(&song(format, Some(160), 200)), "{format} at 160");
            assert!(copy.wanted_for(&song(format, Some(161), 200)), "{format} at 161");
            assert!(copy.wanted_for(&song(format, None, 200)), "{format} of unknown bitrate");
            // A song of unknown length is judged the same way.
            assert!(!copy.wanted_for(&song(format, Some(128), 0)), "{format} at 128, no length");
            assert!(copy.wanted_for(&song(format, None, 0)), "{format} of unknown bitrate and length");
        }
    }

    #[test]
    fn connect_validates_before_touching_the_network() {
        let err = |url, user, pass| connect(ServerKind::Jellyfin, "id", url, user, pass).err().unwrap().to_string();
        assert!(err("example.org", "u", "p").contains("https://"));
        assert_eq!(err("https://example.org", " ", "p"), "Enter a username");
        assert_eq!(err("https://example.org", "u", ""), "Enter a password");
    }

    #[test]
    fn the_song_cache_drops_the_oldest_first_and_spares_what_is_kept() {
        let dir = std::env::temp_dir().join(format!("symphh-songs-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let start = std::time::SystemTime::now() - std::time::Duration::from_secs(1000);
        let song = |name: &str, age: u64| {
            let path = dir.join(name);
            std::fs::write(&path, vec![0u8; 1000]).unwrap();
            let file = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
            file.set_modified(start + std::time::Duration::from_secs(age)).unwrap();
            path
        };
        let (oldest, old, new, newest) =
            (song("a.audio", 1), song("b.audio", 2), song("c.audio", 3), song("d.audio", 4));
        let partial = song("e.tmp", 0);
        // Room for two songs; the oldest is being played, so it stays and the next oldest go.
        let used = trim_songs(&dir, 2500, &[oldest.clone()]);
        assert_eq!(used, 2000);
        assert!(oldest.exists() && newest.exists());
        assert!(!old.exists() && !new.exists());
        assert!(partial.exists(), "a download in progress is left alone");
        // Nothing to do when it already fits.
        assert_eq!(trim_songs(&dir, 5000, &[]), 2000);
        // Emptying it.
        assert_eq!(trim_songs(&dir, 0, &[]), 0);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
