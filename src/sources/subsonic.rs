//! Subsonic / OpenSubsonic servers: Navidrome, Gonic, Airsonic and others.
//!
//! Auth uses the token scheme: `t = md5(password + salt)`. We keep only the
//! salt and token, so the password itself is never stored.

use std::collections::BTreeMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result, anyhow, bail};

use super::{Codec, Conversion, Incoming, Listener, PlayReport, parse_iso8601};
use serde::Deserialize;

use crate::library::{Locator, SourceArtist, Track};

const API_VERSION: &str = "1.16.1";
const CLIENT_NAME: &str = "symphh";
const PAGE: usize = 500;
/// More than any reply takes that says why there is no song.
const MAX_COMPLAINT_BYTES: u64 = 1024 * 1024;
/// Whether a server answers in JSON: it does so, with a 200 status, where it
/// has no file to send.
fn is_json(response: &ureq::http::Response<ureq::Body>) -> bool {
    super::said(response, "content-type").is_some_and(|kind| kind.contains("json"))
}

/// How long the body of one JSON reply may take. Without a limit, a connection
/// that goes silent part-way would be waited for without end.
const JSON_BODY_TIME: Duration = Duration::from_secs(3 * 60);

/// What is known of the extensions a server has of OpenSubsonic.
#[derive(Clone, Default)]
struct Extensions {
    /// The list it last gave, and when. `None` in it is for a server that
    /// answered without one.
    list: Option<(Option<Vec<String>>, Instant)>,
    /// When it last gave no answer, if that was since.
    silent: Option<Instant>,
}

impl Extensions {
    fn has(&self, extension: &str) -> bool {
        matches!(&self.list, Some((Some(list), _)) if list.iter().any(|has| has == extension))
    }
}

/// The extensions of the servers asked so far, by address.
static EXTENSIONS: Mutex<BTreeMap<String, Extensions>> = Mutex::new(BTreeMap::new());

/// A server without an extension may be a newer one the next time it is asked;
/// one that did not answer may have been out of reach.
const ASK_AGAIN: Duration = Duration::from_secs(5 * 60);
const ASK_AGAIN_SOON: Duration = Duration::from_secs(60);

#[derive(Clone, Debug, PartialEq)]
pub struct Credentials {
    pub salt: String,
    pub token: String,
}

impl Credentials {
    pub fn from_password(password: &str) -> Self {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let salt = format!("{:x}", md5::compute(format!("{nanos}-{}", std::process::id())));
        Self::with_salt(password, &salt[..16])
    }

    fn with_salt(password: &str, salt: &str) -> Self {
        Self { salt: salt.to_string(), token: format!("{:x}", md5::compute(format!("{password}{salt}"))) }
    }

    pub fn to_secret(&self) -> String {
        format!("{}:{}", self.salt, self.token)
    }

    pub fn from_secret(secret: &str) -> Result<Self> {
        let (salt, token) = secret.split_once(':').context("stored Subsonic secret is malformed")?;
        Ok(Self { salt: salt.to_string(), token: token.to_string() })
    }
}

pub(super) fn encode(value: &str) -> String {
    let mut out = String::new();
    for b in value.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => out.push(b as char),
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

/// One of the playlists a server keeps.
#[derive(Clone, Debug, PartialEq, serde::Serialize, Deserialize)]
pub struct PlaylistInfo {
    pub id: String,
    pub name: String,
    /// How many songs the server says it has.
    pub songs: usize,
    /// Filled by the server from rules, as Navidrome's smart playlists are.
    pub smart: bool,
}

/// One of the libraries (music folders) a server keeps its songs in.
#[derive(Clone, Debug, PartialEq)]
pub struct ServerLibrary {
    pub id: String,
    pub name: String,
}

/// The server has no such thing any more (error 70), which is not a failure to reach it.
#[derive(Debug)]
pub struct Missing;

impl std::fmt::Display for Missing {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("The server no longer has this.")
    }
}

impl std::error::Error for Missing {}

/// What a server says to a call it does not have, as an older one does not have
/// the newer ones.
#[derive(Debug)]
struct NoSuchCall {
    /// What is said about it.
    said: String,
    /// Whether nothing else can be meant.
    sure: bool,
}

impl std::fmt::Display for NoSuchCall {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.said)
    }
}

impl std::error::Error for NoSuchCall {}

/// A format's name in `stream`'s `format` parameter.
fn asked_as(codec: Codec) -> &'static str {
    match codec {
        Codec::Opus => "opus",
        Codec::Aac => "aac",
        Codec::Mp3 => "mp3",
        // No copy is asked for in these; they are named as servers name them.
        Codec::Vorbis => "ogg",
        Codec::Flac => "flac",
        Codec::Wav => "wav",
    }
}

pub struct Client {
    base: String,
    username: String,
    credentials: Credentials,
    agent: ureq::Agent,
}

impl Client {
    pub fn new(base: &str, username: &str, credentials: Credentials) -> Self {
        Self { base: base.to_string(), username: username.to_string(), credentials, agent: super::agent() }
    }

    /// Client for a saved source, using its stored secret.
    pub fn for_source(source_id: &str, base: &str, username: &str) -> Result<Self> {
        let secret = crate::secrets::get(source_id)?
            .context("No saved sign-in for this server. Remove the source and add it again.")?;
        Ok(Self::new(base, username, Credentials::from_secret(&secret)?))
    }

    pub fn url(&self, endpoint: &str, params: &[(&str, &str)]) -> String {
        let mut url = format!(
            "{}/rest/{endpoint}.view?u={}&t={}&s={}&v={API_VERSION}&c={CLIENT_NAME}&f=json",
            self.base,
            encode(&self.username),
            encode(&self.credentials.token),
            encode(&self.credentials.salt),
        );
        for (k, v) in params {
            url.push_str(&format!("&{k}={}", encode(v)));
        }
        url
    }

    fn get_json(&self, endpoint: &str, params: &[(&str, &str)]) -> Result<Response> {
        let text = self
            .agent
            .get(&self.url(endpoint, params))
            .config()
            .timeout_recv_body(Some(JSON_BODY_TIME))
            .build()
            .call()
            .map_err(|e| {
                let said = format!("Could not reach {}: {e}", self.base);
                match e {
                    ureq::Error::StatusCode(404 | 410 | 501) => anyhow::Error::new(NoSuchCall { said, sure: true }),
                    _ => anyhow!(said),
                }
            })?
            .body_mut()
            .with_config()
            .limit(64 * 1024 * 1024)
            .read_to_string()
            .map_err(|e| anyhow!("Reading the reply from {} failed: {e}", self.base))?;
        parse_response(&text)
    }

    /// Check the address and sign-in.
    pub fn ping(&self) -> Result<()> {
        self.get_json("ping", &[]).map(|_| ())
    }

    /// The libraries this user can see on the server.
    pub fn libraries(&self) -> Result<Vec<ServerLibrary>> {
        self.get_json("getMusicFolders", &[]).map(libraries_from)
    }

    /// Every song on the server, but for those in the libraries with the ids
    /// in `hidden`.
    pub fn all_tracks(&self, source_id: &str, hidden: &[String]) -> Result<Vec<Track>> {
        if hidden.is_empty() {
            return self.tracks_in(None, source_id);
        }
        let mut tracks = Vec::new();
        let mut seen = std::collections::HashSet::new();
        for library in self.libraries()?.iter().filter(|library| !hidden.contains(&library.id)) {
            let found = self.tracks_in(Some(&library.id), source_id)?;
            tracks.extend(found.into_iter().filter(|track| seen.insert(track.locator.clone())));
        }
        Ok(tracks)
    }

    /// Every song in one library, or on the whole server, via paged `search3`
    /// with an empty query.
    fn tracks_in(&self, library: Option<&str>, source_id: &str) -> Result<Vec<Track>> {
        let mut tracks = Vec::new();
        let mut offset = 0usize;
        let page = PAGE.to_string();
        loop {
            let from = offset.to_string();
            let mut params = vec![
                ("query", "\"\""),
                ("artistCount", "0"),
                ("albumCount", "0"),
                ("songCount", page.as_str()),
                ("songOffset", from.as_str()),
            ];
            params.extend(library.map(|id| ("musicFolderId", id)));
            let response = self.get_json("search3", &params)?;
            let songs = response.search_result3.map(|r| r.song).unwrap_or_default();
            let count = songs.len();
            tracks.extend(songs.into_iter().map(|s| s.into_track(source_id)));
            if count < PAGE {
                return Ok(tracks);
            }
            offset += count;
        }
    }

    /// The playlists this user can see on the server.
    pub fn playlists(&self) -> Result<Vec<PlaylistInfo>> {
        self.get_json("getPlaylists", &[]).map(playlists_from)
    }

    /// One playlist and its songs in the server's order, or `None` when the
    /// server no longer has it.
    pub fn playlist(&self, id: &str, source_id: &str) -> Result<Option<(PlaylistInfo, Vec<Track>)>> {
        match self.get_json("getPlaylist", &[("id", id)]) {
            Ok(response) => Ok(playlist_from(response, source_id)),
            Err(err) if err.is::<Missing>() => Ok(None),
            Err(err) => Err(err),
        }
    }

    /// The server's artists, each with the picture it has of them, if any.
    /// A paged `search3` with an empty query names them all, also those only
    /// credited on songs, whom `getArtists` leaves out. A server that finds
    /// nobody that way is asked for `getArtists` instead.
    pub fn artists(&self, source_id: &str) -> Result<Vec<SourceArtist>> {
        let mut artists = Vec::new();
        let mut offset = 0usize;
        loop {
            let response = self.get_json(
                "search3",
                &[
                    ("query", "\"\""),
                    ("artistCount", &PAGE.to_string()),
                    ("artistOffset", &offset.to_string()),
                    ("albumCount", "0"),
                    ("songCount", "0"),
                ],
            )?;
            let found = response.search_result3.map(|r| r.artist).unwrap_or_default();
            let count = found.len();
            artists.extend(found.into_iter().filter_map(|artist| artist.into_artist(source_id)));
            if count < PAGE {
                break;
            }
            offset += count;
        }
        if artists.is_empty() {
            artists = artists_from(self.get_json("getArtists", &[])?, source_id);
        }
        Ok(artists)
    }

    /// What the server writes about the artist with this id, as plain text.
    /// `None` when it has nothing to say.
    pub fn biography(&self, artist_id: &str) -> Result<Option<String>> {
        // No similar artists: only the text is wanted.
        let response = self.get_json("getArtistInfo2", &[("id", artist_id), ("count", "0")])?;
        let sent = response.artist_info2.and_then(|info| info.biography);
        Ok(sent.as_deref().and_then(super::biography::clean))
    }

    fn get_bytes(&self, endpoint: &str, params: &[(&str, &str)], limit: u64) -> Result<Vec<u8>> {
        let mut response = self
            .agent
            .get(&self.url(endpoint, params))
            .call()
            .map_err(|e| anyhow!("Could not reach {}: {e}", self.base))?;
        let is_json = is_json(&response);
        let bytes = super::read_whole(response.body_mut(), limit)
            .map_err(|e| anyhow!("Download from {} failed: {e}", self.base))?;
        if is_json {
            parse_response(&String::from_utf8_lossy(&bytes))?;
            bail!("{} sent no data", self.base);
        }
        Ok(bytes)
    }

    /// Ask for a song's audio: in its original format, or as the `copy`
    /// asked for, which the server makes with its converter. A server that
    /// has no converter for the format sends what it has instead, so what
    /// comes back is not always what was asked for. This returns when the
    /// reply begins.
    pub(crate) fn stream(&self, song_id: &str, copy: Option<Conversion>) -> Result<Incoming> {
        let url = match copy {
            None => self.url("stream", &[("id", song_id), ("format", "raw")]),
            Some(copy) => {
                let kbps = copy.kbps.to_string();
                self.url("stream", &[("id", song_id), ("format", asked_as(copy.codec)), ("maxBitRate", kbps.as_str())])
            }
        };
        let (agent, base) = (self.agent.clone(), self.base.clone());
        let ask = move |part: Option<&str>| {
            super::for_audio(agent.get(&url), copy.is_none(), part).call().map_err(|e| anyhow!("Could not reach {base}: {e}"))
        };
        let mut response = ask(None)?;
        if is_json(&response) {
            let said = super::read_whole(response.body_mut(), MAX_COMPLAINT_BYTES)
                .map_err(|e| anyhow!("Download from {} failed: {e}", self.base))?;
            parse_response(&String::from_utf8_lossy(&said))?;
            bail!("{} sent no data", self.base);
        }
        Ok(super::incoming(response, super::MAX_SONG_BYTES, ask))
    }

    /// Lyrics as LRC-style text (timed when the server has timings), or `None`
    /// when the server has none. Not to get an answer is an error.
    /// Uses OpenSubsonic's `getLyricsBySongId`; servers without it have no lyrics.
    pub fn lyrics(&self, song_id: &str) -> Result<Option<String>> {
        let without = |no: &NoSuchCall| no.sure || self.does_without("songLyrics");
        let response = match self.get_json("getLyricsBySongId", &[("id", song_id)]) {
            Err(err) if err.is::<Missing>() || err.downcast_ref().is_some_and(without) => return Ok(None),
            answer => answer?,
        };
        // A song can have several, in other languages or without times.
        let mut all = response.lyrics_list.map(|list| list.structured_lyrics).unwrap_or_default();
        all.retain(|lyrics| !lyrics.line.is_empty());
        if all.is_empty() {
            return Ok(None);
        }
        let lyrics = all.swap_remove(all.iter().position(StructuredLyrics::timed).unwrap_or(0));
        let offset = lyrics.offset.as_f64().unwrap_or(0.);
        let text: Vec<String> = lyrics
            .line
            .into_iter()
            .map(|line| match line.start {
                Some(ms) => {
                    let ms = (ms as f64 - offset).max(0.) as u64;
                    format!("[{}:{:05.2}]{}", ms / 60_000, (ms % 60_000) as f32 / 1000., line.value)
                }
                None => line.value,
            })
            .collect();
        Ok(Some(text.join("\n")))
    }

    /// Whether the server's list of what it has of OpenSubsonic is without this
    /// extension. False if it gives no such list.
    fn does_without(&self, extension: &str) -> bool {
        // A call has just failed, and a song may be remembered by this as one
        // without lyrics: only a list from just now is good enough.
        let list = self.extensions(ASK_AGAIN_SOON).ok().flatten();
        list.is_some_and(|list| !list.iter().any(|has| has == extension))
    }

    fn known_extensions(&self) -> Extensions {
        let all = EXTENSIONS.lock().unwrap_or_else(|held| held.into_inner());
        all.get(&self.base).cloned().unwrap_or_default()
    }

    /// The server's list of what it has of OpenSubsonic, no older than this.
    /// `None` if it answers without one. One that gives no answer is not asked
    /// again at once, and what it said before is kept.
    fn extensions(&self, no_older: Duration) -> Result<Option<Vec<String>>> {
        let known = self.known_extensions();
        if let Some((list, when)) = known.list
            && when.elapsed() < no_older
        {
            return Ok(list);
        }
        if known.silent.is_some_and(|when| when.elapsed() < ASK_AGAIN_SOON) {
            bail!("{} did not say what it can do.", self.base);
        }
        let answer = self
            .get_json("getOpenSubsonicExtensions", &[])
            .map(|response| response.extensions.map(|list| list.into_iter().map(|has| has.name).collect::<Vec<_>>()));
        let mut all = EXTENSIONS.lock().unwrap_or_else(|held| held.into_inner());
        let known = all.entry(self.base.clone()).or_default();
        match &answer {
            Ok(list) => *known = Extensions { list: Some((list.clone(), Instant::now())), silent: None },
            Err(_) => known.silent = Some(Instant::now()),
        }
        answer
    }

    pub fn cover(&self, cover_id: &str) -> Result<Vec<u8>> {
        self.get_bytes("getCoverArt", &[("id", cover_id), ("size", "400")], 32 * 1024 * 1024)
    }

    /// Whether the server takes `reportPlayback`, which says all there is to
    /// say about a song's playing, and so can tell the same of others. An
    /// OpenSubsonic extension (`playbackReport`); Navidrome has it since 0.62.
    pub fn takes_reports(&self) -> Result<bool> {
        const REPORTS: &str = "playbackReport";
        if self.known_extensions().has(REPORTS) {
            return Ok(true);
        }
        Ok(self.extensions(ASK_AGAIN)?.is_some_and(|list| list.iter().any(|has| has == REPORTS)))
    }

    /// Who else has a song of this server on, and how far in they are.
    pub fn listeners(&self, source_id: &str) -> Result<Vec<Listener>> {
        let asked = Instant::now();
        let response = self.get_json("getNowPlaying", &[])?;
        Ok(listeners_from(response, source_id, &self.username, asked, Instant::now()))
    }

    /// Tell the server how a song is playing here, at this speed. One that
    /// takes reports is told all of it. Any other has a place for two things:
    /// that the song is on, which it shows and counts as nothing, and that it
    /// was played, which it counts and may pass on to Last.fm or ListenBrainz.
    /// That it was played is said in the same way to both.
    pub fn report(&self, song_id: &str, what: PlayReport, speed: f32) -> Result<()> {
        let state = match what {
            PlayReport::Started { at } => Some(("playing", at)),
            PlayReport::Paused { at, paused } | PlayReport::Still { at, paused } => {
                Some((if paused { "paused" } else { "playing" }, at))
            }
            PlayReport::Stopped { at } => Some(("stopped", at)),
            PlayReport::Played { .. } => None,
        };
        if let Some((state, at)) = state
            && self.takes_reports().unwrap_or(false)
        {
            let (at, speed) = (at.as_millis().to_string(), speed.to_string());
            return self
                .get_json(
                    "reportPlayback",
                    &[
                        ("mediaId", song_id),
                        ("mediaType", "song"),
                        ("positionMs", at.as_str()),
                        ("state", state),
                        ("playbackRate", speed.as_str()),
                        // Or the server would count the song as played by itself,
                        // and so count it twice.
                        ("ignoreScrobble", "true"),
                    ],
                )
                .map(|_| ());
        }
        let number;
        let params = match what {
            // `position`, seconds into the song, is Navidrome's own: with it
            // the song is shown until it runs out. Other servers ignore it.
            PlayReport::Started { at } | PlayReport::Paused { at, paused: false } => {
                number = at.as_secs().to_string();
                [("id", song_id), ("submission", "false"), ("position", number.as_str())]
            }
            PlayReport::Played { started } => {
                number = started.to_string();
                [("id", song_id), ("time", number.as_str()), ("submission", "true")]
            }
            PlayReport::Paused { .. } | PlayReport::Still { .. } | PlayReport::Stopped { .. } => return Ok(()),
        };
        self.get_json("scrobble", &params).map(|_| ())
    }
}

#[derive(Deserialize)]
struct Envelope {
    #[serde(rename = "subsonic-response")]
    response: Response,
}

#[derive(Deserialize)]
struct Response {
    status: String,
    error: Option<ApiError>,
    /// `true` from every server that has any of the calls OpenSubsonic added.
    /// Taken as it comes, as all answers are read with this.
    #[serde(rename = "openSubsonic", default)]
    open_subsonic: serde_json::Value,
    #[serde(rename = "searchResult3")]
    search_result3: Option<SearchResult>,
    #[serde(rename = "lyricsList")]
    lyrics_list: Option<LyricsList>,
    playlists: Option<Playlists>,
    playlist: Option<PlaylistReply>,
    artists: Option<Artists>,
    #[serde(rename = "musicFolders")]
    music_folders: Option<MusicFolders>,
    #[serde(rename = "artistInfo2")]
    artist_info2: Option<ArtistInfo>,
    #[serde(rename = "openSubsonicExtensions")]
    extensions: Option<Vec<Extension>>,
    #[serde(rename = "nowPlaying")]
    now_playing: Option<NowPlaying>,
}

/// Something a server can do beyond the original Subsonic calls.
#[derive(Deserialize)]
struct Extension {
    #[serde(default)]
    name: String,
}

#[derive(Deserialize)]
struct NowPlaying {
    #[serde(default)]
    entry: Vec<NowPlayingEntry>,
}

/// A song that somebody has on.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct NowPlayingEntry {
    #[serde(flatten)]
    song: Song,
    #[serde(default)]
    username: String,
    #[serde(default)]
    player_name: String,
    #[serde(default)]
    state: String,
    #[serde(default)]
    position_ms: i64,
    playback_rate: Option<f32>,
}

/// What the server knows about an artist from elsewhere (Navidrome asks Last.fm).
#[derive(Deserialize)]
struct ArtistInfo {
    /// As a web page would have it: tags, entities, a link to read on.
    biography: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct MusicFolders {
    #[serde(default)]
    music_folder: Vec<MusicFolder>,
}

#[derive(Deserialize)]
struct MusicFolder {
    /// A number on most servers, text on some.
    id: serde_json::Value,
    #[serde(default)]
    name: String,
}

/// The artists as sent: in groups by first letter.
#[derive(Deserialize)]
struct Artists {
    #[serde(default)]
    index: Vec<ArtistIndex>,
}

#[derive(Deserialize)]
struct ArtistIndex {
    #[serde(default)]
    artist: Vec<ArtistReply>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ArtistReply {
    #[serde(default, deserialize_with = "crate::sources::loose_id")]
    id: Option<String>,
    #[serde(default)]
    name: String,
    /// Only sent when the server has a picture of the artist.
    cover_art: Option<String>,
}

#[derive(Deserialize)]
struct Playlists {
    #[serde(default)]
    playlist: Vec<PlaylistReply>,
}

/// A playlist as sent: `getPlaylists` leaves out the songs.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PlaylistReply {
    id: String,
    #[serde(default)]
    name: String,
    #[serde(default)]
    song_count: usize,
    /// Only sent for playlists the server fills from rules.
    valid_until: Option<String>,
    #[serde(default)]
    entry: Vec<Song>,
}

impl PlaylistReply {
    fn info(&self) -> PlaylistInfo {
        let name = self.name.trim();
        PlaylistInfo {
            id: self.id.clone(),
            name: if name.is_empty() { "Untitled playlist" } else { name }.to_string(),
            songs: self.song_count,
            smart: self.valid_until.is_some(),
        }
    }
}

#[derive(Deserialize)]
struct LyricsList {
    #[serde(rename = "structuredLyrics", default)]
    structured_lyrics: Vec<StructuredLyrics>,
}

#[derive(Deserialize)]
struct StructuredLyrics {
    /// Whether the lines have times. This and the offset are taken as they
    /// come, as an odd one must not cost a song its lyrics.
    #[serde(default)]
    synced: serde_json::Value,
    /// Milliseconds all times are moved by. OpenSubsonic's description of
    /// `structuredLyrics` says which way: above 0 the lines come sooner, as
    /// with the `[offset:...]` of an LRC file.
    #[serde(default)]
    offset: serde_json::Value,
    #[serde(default)]
    line: Vec<LyricsLine>,
}

impl StructuredLyrics {
    fn timed(&self) -> bool {
        self.synced != false && self.line.iter().any(|line| line.start.is_some())
    }
}

#[derive(Deserialize)]
struct LyricsLine {
    /// Milliseconds from the start, when the lyrics are synced.
    start: Option<u64>,
    #[serde(default)]
    value: String,
}

#[derive(Deserialize)]
struct ApiError {
    #[serde(default)]
    code: i64,
    #[serde(default)]
    message: String,
}

#[derive(Deserialize)]
struct SearchResult {
    #[serde(default)]
    song: Vec<Song>,
    #[serde(default)]
    artist: Vec<ArtistReply>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Song {
    id: String,
    #[serde(default)]
    title: String,
    artist: Option<String>,
    album: Option<String>,
    display_album_artist: Option<String>,
    track: Option<u32>,
    disc_number: Option<u32>,
    duration: Option<u32>,
    created: Option<String>,
    cover_art: Option<String>,
    /// kbit/s.
    bit_rate: Option<u32>,
    /// File extension, such as "flac".
    suffix: Option<String>,
    /// Bits per sample and samples per second (OpenSubsonic servers).
    bit_depth: Option<u8>,
    sampling_rate: Option<u32>,
    replay_gain: Option<ReplayGain>,
    /// Servers that do not know it send 0, or leave it out.
    #[serde(default, deserialize_with = "crate::sources::loose_year")]
    year: Option<u32>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ReplayGain {
    track_gain: Option<f32>,
    album_gain: Option<f32>,
}

impl Song {
    fn into_track(self, source_id: &str) -> Track {
        let text = |v: Option<String>, fallback: &str| {
            v.map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).unwrap_or_else(|| fallback.to_string())
        };
        let artist = text(self.artist, "Unknown artist");
        let cover = self
            .cover_art
            .as_ref()
            .and_then(|id| crate::sources::cover_path(&format!("subsonic\n{source_id}\n{id}")).ok());
        Track {
            source_id: source_id.to_string(),
            locator: Locator::Subsonic(self.id),
            title: text(Some(self.title), "Untitled"),
            album: text(self.album, "Unknown album"),
            album_artist: text(self.display_album_artist, &artist),
            artist,
            disc: self.disc_number.unwrap_or(1),
            number: self.track.unwrap_or(0),
            secs: self.duration.unwrap_or(0),
            added: self.created.as_deref().and_then(parse_iso8601).unwrap_or(0),
            cover,
            cover_id: self.cover_art,
            bitrate: self.bit_rate.filter(|b| *b > 0),
            format: self.suffix.map(|s| s.to_uppercase()).filter(|s| !s.is_empty()),
            bit_depth: self.bit_depth.filter(|b| *b > 0),
            sample_rate: self.sampling_rate.filter(|r| *r > 0),
            gain_track: self.replay_gain.as_ref().and_then(|g| g.track_gain),
            gain_album: self.replay_gain.as_ref().and_then(|g| g.album_gain),
            year: self.year,
        }
    }
}

impl ArtistReply {
    /// This artist, or `None` if it has no name.
    fn into_artist(self, source_id: &str) -> Option<SourceArtist> {
        let name = self.name.trim();
        let picture_id = self.cover_art.filter(|id| !id.is_empty());
        // The same place a track's cover with this id would be kept.
        let picture = picture_id
            .as_ref()
            .and_then(|id| crate::sources::cover_path(&format!("subsonic\n{source_id}\n{id}")).ok());
        (!name.is_empty()).then(|| SourceArtist { name: name.to_string(), id: self.id, picture_id, picture })
    }
}

fn artists_from(response: Response, source_id: &str) -> Vec<SourceArtist> {
    let listed = response.artists.into_iter().flat_map(|a| a.index).flat_map(|i| i.artist);
    listed.filter_map(|artist| artist.into_artist(source_id)).collect()
}

fn libraries_from(response: Response) -> Vec<ServerLibrary> {
    let folders = response.music_folders.into_iter().flat_map(|f| f.music_folder);
    folders
        .map(|folder| {
            let id = folder.id.as_str().map_or_else(|| folder.id.to_string(), str::to_string);
            let name = folder.name.trim();
            let name = if name.is_empty() { format!("Library {id}") } else { name.to_string() };
            ServerLibrary { id, name }
        })
        .collect()
}

/// Everybody but `me` in an answer that was asked for and came at these moments.
fn listeners_from(response: Response, source_id: &str, me: &str, asked: Instant, came: Instant) -> Vec<Listener> {
    // The server looked somewhere in between, and nobody knows when.
    let unsure = came.saturating_duration_since(asked) / 2;
    let entries = response.now_playing.into_iter().flat_map(|now| now.entry);
    entries
        .filter(|entry| !entry.username.is_empty() && !entry.username.eq_ignore_ascii_case(me))
        .map(|entry| {
            // "starting" is a song that is on its way there, and does not move yet.
            let paused = entry.state != "playing";
            let speed = entry.playback_rate.filter(|rate| (0.1..=10.).contains(rate)).unwrap_or(1.);
            let at = Duration::from_millis(entry.position_ms.max(0) as u64);
            Listener {
                source_id: source_id.to_string(),
                user: entry.username,
                player: entry.player_name,
                track: entry.song.into_track(source_id),
                paused,
                at: if paused { at } else { at + unsure.mul_f32(speed) },
                speed,
                seen: came,
                unsure,
            }
        })
        .collect()
}

fn playlists_from(response: Response) -> Vec<PlaylistInfo> {
    response.playlists.map(|p| p.playlist.iter().map(PlaylistReply::info).collect()).unwrap_or_default()
}

fn playlist_from(response: Response, source_id: &str) -> Option<(PlaylistInfo, Vec<Track>)> {
    let playlist = response.playlist?;
    let info = playlist.info();
    Some((info, playlist.entry.into_iter().map(|s| s.into_track(source_id)).collect()))
}

fn parse_response(text: &str) -> Result<Response> {
    let envelope: Envelope = serde_json::from_str(text)
        .map_err(|_| anyhow!("The server did not answer like a Subsonic server. Check the address."))?;
    let response = envelope.response;
    if response.status != "ok" {
        let (code, message) = response.error.map(|e| (e.code, e.message)).unwrap_or((0, String::new()));
        let said = match message.as_str() {
            "" => format!("The server refused the request (code {code})."),
            message => format!("Server error: {message}"),
        };
        return Err(match code {
            40 | 41 => anyhow!("Wrong username or password."),
            70 => anyhow::Error::new(Missing),
            // There is no code for a call it does not know: it is "a generic
            // error" to some, and "server must upgrade" to others. A server
            // with calls of OpenSubsonic can mean any trouble by the first.
            0 | 30 => anyhow::Error::new(NoSuchCall { said, sure: code == 30 || response.open_subsonic != true }),
            _ => anyhow!(said),
        });
    }
    Ok(response)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sources::StandIn;
    use crate::sources::arriving::tests::{FileServer, all_of};
    use std::io::Read as _;

    #[test]
    fn token_matches_the_subsonic_spec_example() {
        // From the Subsonic API docs: password "sesame", salt "c19b2d".
        let c = Credentials::with_salt("sesame", "c19b2d");
        assert_eq!(c.token, "26719a1196d2a940705a59634eb18eab");
        assert_eq!(Credentials::from_secret(&c.to_secret()).unwrap(), c);
    }

    #[test]
    fn builds_encoded_urls() {
        let client = Client::new("https://m.example", "a b", Credentials { salt: "s".into(), token: "t".into() });
        assert_eq!(
            client.url("stream", &[("id", "x/1&y")]),
            "https://m.example/rest/stream.view?u=a%20b&t=t&s=s&v=1.16.1&c=symphh&f=json&id=x%2F1%26y"
        );
    }

    #[test]
    fn parses_songs() {
        let json = r#"{"subsonic-response":{"status":"ok","version":"1.16.1","searchResult3":{"song":[
            {"id":"42","title":"Song","artist":"Art","album":"Alb","track":3,"discNumber":2,
             "duration":215,"created":"2024-03-01T12:00:00.000Z","coverArt":"al-7","isDir":false,
             "bitRate":1411,"suffix":"flac","bitDepth":16,"samplingRate":44100,
             "replayGain":{"trackGain":-7.2,"albumGain":-6.1,"trackPeak":0.98},"year":2024},
            {"id":"43","title":"","year":0}
        ]}}}"#;
        let songs = parse_response(json).unwrap().search_result3.unwrap().song;
        assert_eq!(songs.len(), 2);
        let mut it = songs.into_iter();
        let t = it.next().unwrap().into_track("src");
        assert_eq!(t.locator, Locator::Subsonic("42".into()));
        assert_eq!((t.title.as_str(), t.artist.as_str(), t.album.as_str()), ("Song", "Art", "Alb"));
        assert_eq!((t.disc, t.number, t.secs), (2, 3, 215));
        assert_eq!(t.album_artist, "Art");
        assert_eq!(t.added, 1709294400);
        assert_eq!(t.cover_id.as_deref(), Some("al-7"));
        assert_eq!((t.bitrate, t.format.as_deref()), (Some(1411), Some("FLAC")));
        assert_eq!(t.quality(None).as_deref(), Some("FLAC / 16 bit / 1411 kbps / 44.1 kHz"));
        assert_eq!((t.gain_track, t.gain_album), (Some(-7.2), Some(-6.1)));
        assert_eq!(t.year, Some(2024));
        let bare = it.next().unwrap().into_track("src");
        assert_eq!((bare.title.as_str(), bare.artist.as_str()), ("Untitled", "Unknown artist"));
        assert_eq!(bare.year, None, "a year of 0 is no year");
        // A year that is not a number as it should be never costs the songs.
        let loose = r#"{"subsonic-response":{"status":"ok","searchResult3":{"song":[
            {"id":"1","title":"a","year":"2024"},{"id":"2","title":"b","year":"n/a"},
            {"id":"3","title":"c","year":null},{"id":"4","title":"d","year":2024.5},{"id":"5","title":"e","year":-3}
        ]}}}"#;
        let years: Vec<Option<u32>> = parse_response(loose)
            .unwrap()
            .search_result3
            .unwrap()
            .song
            .into_iter()
            .map(|song| song.into_track("src").year)
            .collect();
        assert_eq!(years, [Some(2024), None, None, None, None]);
    }

    #[test]
    fn empty_result_and_errors() {
        let empty = r#"{"subsonic-response":{"status":"ok","searchResult3":{}}}"#;
        assert!(parse_response(empty).unwrap().search_result3.unwrap().song.is_empty());
        let wrong = r#"{"subsonic-response":{"status":"failed","error":{"code":40,"message":"Wrong username or password"}}}"#;
        assert_eq!(parse_response(wrong).err().unwrap().to_string(), "Wrong username or password.");
        assert!(parse_response("<html>").is_err());
    }

    #[test]
    fn parses_the_list_of_playlists() {
        let json = r#"{"subsonic-response":{"status":"ok","playlists":{"playlist":[
            {"id":"p1","name":"Recently added","songCount":50,"duration":12000,"readonly":true,
             "validUntil":"2026-12-26T10:00:05Z"},
            {"id":"p2","name":"Road trip","songCount":41,"owner":"someone","public":true,"readonly":false},
            {"id":"p3"}
        ]}}}"#;
        let info = |id: &str, name: &str, songs, smart| PlaylistInfo { id: id.into(), name: name.into(), songs, smart };
        assert_eq!(
            playlists_from(parse_response(json).unwrap()),
            vec![
                info("p1", "Recently added", 50, true),
                info("p2", "Road trip", 41, false),
                info("p3", "Untitled playlist", 0, false),
            ]
        );
        let none = r#"{"subsonic-response":{"status":"ok","playlists":{}}}"#;
        assert!(playlists_from(parse_response(none).unwrap()).is_empty());
        let absent = r#"{"subsonic-response":{"status":"ok"}}"#;
        assert!(playlists_from(parse_response(absent).unwrap()).is_empty());
    }

    #[test]
    fn lists_a_servers_artists_and_the_pictures_it_has() {
        let json = r#"{"subsonic-response":{"status":"ok","artists":{"ignoredArticles":"The","index":[
            {"name":"A","artist":[
                {"id":"a1","name":"Ado","coverArt":"ar-a1_0","albumCount":3,"artistImageUrl":"https://m.example/x"},
                {"id":"a2","name":" Aimer "}]},
            {"name":"0-9","artist":[{"id":"a3","name":"7!!","coverArt":""}, {"id":"a4"}]}
        ]}}}"#;
        let artists = artists_from(parse_response(json).unwrap(), "src");
        let names: Vec<_> = artists.iter().map(|a| a.name.as_str()).collect();
        assert_eq!(names, ["Ado", "Aimer", "7!!"], "one without a name is left out");
        assert_eq!(artists[0].picture_id.as_deref(), Some("ar-a1_0"));
        let ids: Vec<_> = artists.iter().map(|a| a.id.as_deref()).collect();
        assert_eq!(ids, [Some("a1"), Some("a2"), Some("a3")], "also of those without a picture");
        // Kept where a track's cover with that id would be.
        assert_eq!(artists[0].picture, crate::sources::cover_path("subsonic\nsrc\nar-a1_0").ok());
        assert!(artists[1..].iter().all(|a| a.picture_id.is_none() && a.picture.is_none()));
        let absent = r#"{"subsonic-response":{"status":"ok"}}"#;
        assert!(artists_from(parse_response(absent).unwrap(), "src").is_empty());
        // An id sent as a number is an id all the same.
        let numbered = r#"{"subsonic-response":{"status":"ok","artists":{"index":[{"name":"A","artist":[
            {"id":17,"name":"Ado"},{"id":null,"name":"Eve"}]}]}}}"#;
        let ids: Vec<_> = artists_from(parse_response(numbered).unwrap(), "src").into_iter().map(|a| a.id).collect();
        assert_eq!(ids, [Some("17".to_string()), None]);
    }

    /// A stand-in server on this machine: it answers each request with the
    /// next reply. Returns its address and, once joined, what was asked.
    fn stand_in(replies: Vec<String>) -> (String, std::thread::JoinHandle<Vec<String>>) {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let server = std::thread::spawn(move || {
            let mut asked = Vec::new();
            for reply in replies {
                let (mut stream, _) = listener.accept().unwrap();
                let mut request = [0u8; 4096];
                let read = stream.read(&mut request).unwrap();
                asked.push(String::from_utf8_lossy(&request[..read]).lines().next().unwrap_or("").to_string());
                write!(
                    stream,
                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{reply}",
                    reply.len()
                )
                .unwrap();
            }
            asked
        });
        (base, server)
    }

    /// A stand-in server that answers one request with exactly these bytes.
    fn stand_in_sending(reply: Vec<u8>) -> String {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let _ = stream.read(&mut [0u8; 4096]);
            let _ = stream.write_all(&reply);
        });
        base
    }

    #[test]
    fn a_download_takes_the_room_it_fills_and_no_more() {
        let song: Vec<u8> = (0..300_000u32).map(|i| (i % 251) as u8).collect();
        let head = "HTTP/1.1 200 OK\r\ncontent-type: audio/flac\r\nconnection: close\r\n";
        // The length is said first, as it is for a file sent as it is.
        let mut whole = format!("{head}content-length: {}\r\n\r\n", song.len()).into_bytes();
        whole.extend(&song);
        // Or it is not, and the song comes in pieces.
        let mut pieces = format!("{head}transfer-encoding: chunked\r\n\r\n").into_bytes();
        for piece in song.chunks(70_000) {
            pieces.extend(format!("{:x}\r\n", piece.len()).into_bytes());
            pieces.extend(piece);
            pieces.extend(b"\r\n");
        }
        pieces.extend(b"0\r\n\r\n");
        for (reply, how) in [(whole, "its length said first"), (pieces, "in pieces")] {
            let bytes = client_of(&stand_in_sending(reply)).cover("c1").unwrap();
            assert!(bytes == song, "{how}");
            assert_eq!(bytes.capacity(), bytes.len(), "{how}");
        }
    }

    #[test]
    fn a_server_that_falls_silent_is_given_up() {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let (done, over) = std::sync::mpsc::channel::<()>();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let _ = stream.read(&mut [0u8; 4096]);
            let _ = stream.write_all(b"HTTP/1.1 200 OK\r\ncontent-type: audio/flac\r\ncontent-length: 90000\r\n\r\nhalf");
            // The line stays open, and nothing more comes.
            let _ = over.recv_timeout(Duration::from_secs(20));
        });
        let began = std::time::Instant::now();
        let mut reply = client_of(&base).stream("s1", None).unwrap();
        assert!(reply.body.read_to_end(&mut Vec::new()).is_err());
        assert!(began.elapsed() < Duration::from_secs(10), "{:?}", began.elapsed());
        drop(done);
        server.join().unwrap();
    }

    #[test]
    fn a_complaint_in_place_of_a_song_is_the_error() {
        let refused = r#"{"subsonic-response":{"status":"failed","error":{"code":50,"message":"not for you"}}}"#;
        let server = StandIn::start(StandIn::json(refused));
        let err = client_of(&server.base).stream("s1", None).err().expect("an error");
        assert!(format!("{err:#}").contains("not for you"), "{err:#}");
    }

    #[test]
    fn a_song_is_fetched_in_parts_where_the_server_gives_them() {
        let song: Vec<u8> = (0..2_000_000u32).map(|i| (i % 251) as u8).collect();
        let server = FileServer::start(song.clone(), true, None);
        let reply = client_of(&server.base).stream("s1", None).unwrap();
        assert_eq!(reply.length, Some(2_000_000));
        let mut middle = Vec::new();
        let part = reply.part.as_ref().expect("parts")(1_000_000..1_000_100).unwrap().expect("that part");
        std::io::BufReader::new(part).read_to_end(&mut middle).unwrap();
        assert!(middle == song[1_000_000..1_000_100]);
        assert_eq!(server.ranges(), [None, Some("bytes=1000000-1000099".to_string())]);
        // One that gives none says so by saying nothing.
        let server = FileServer::start(song, false, None);
        assert!(client_of(&server.base).stream("s1", None).unwrap().part.is_none());
    }

    #[test]
    fn a_copy_is_asked_for_in_its_format_and_bitrate() {
        use crate::sources::{Codec, Conversion};
        let server = StandIn::start(
            "HTTP/1.1 200 OK\r\ncontent-type: audio/ogg\r\ncontent-length: 4\r\nconnection: close\r\n\r\nOggS".into(),
        );
        let client = client_of(&server.base);
        let copy = |codec, kbps| Some(Conversion { codec, kbps });
        for wanted in [None, copy(Codec::Opus, 160), copy(Codec::Aac, 224), copy(Codec::Mp3, 64)] {
            assert_eq!(all_of(client.stream("s1", wanted).unwrap()), b"OggS", "{wanted:?}");
        }
        let asked = server.asked_for();
        assert_eq!(asked.len(), 4);
        assert!(asked.iter().all(|line| line.starts_with("GET /rest/stream.view?")), "{asked:?}");
        // The song's own file, as before there were copies.
        assert!(asked[0].contains("&id=s1&format=raw ") && !asked[0].contains("maxBitRate"), "{}", asked[0]);
        assert!(asked[1].contains("&id=s1&format=opus&maxBitRate=160 "), "{}", asked[1]);
        assert!(asked[2].contains("&id=s1&format=aac&maxBitRate=224 "), "{}", asked[2]);
        assert!(asked[3].contains("&id=s1&format=mp3&maxBitRate=64 "), "{}", asked[3]);
    }

    fn client_of(base: &str) -> Client {
        Client::new(base, "me", Credentials { salt: "s".into(), token: "t".into() })
    }

    #[test]
    fn the_server_is_asked_for_a_biography() {
        let server = StandIn::start(StandIn::json(
            r#"{"subsonic-response":{"status":"ok","artistInfo2":{"biography":"A <b>singer</b>. <a href=\"https://www.last.fm/music/x\">Read more on Last.fm</a>","lastFmUrl":"https://www.last.fm/music/x"}}}"#,
        ));
        assert_eq!(client_of(&server.base).biography("ar-1").unwrap().as_deref(), Some("A singer."));
        let asked = server.asked_for();
        assert_eq!(asked.len(), 1);
        assert!(asked[0].starts_with("GET /rest/getArtistInfo2.view?") && asked[0].contains("&id=ar-1"), "{asked:?}");
        // A server that knows nothing of them says so with an empty answer.
        let none = StandIn::start(StandIn::json(r#"{"subsonic-response":{"status":"ok","artistInfo2":{}}}"#));
        assert_eq!(client_of(&none.base).biography("ar-1").unwrap(), None);
        let absent = StandIn::start(StandIn::json(r#"{"subsonic-response":{"status":"ok"}}"#));
        assert_eq!(client_of(&absent.base).biography("ar-1").unwrap(), None);
    }

    #[test]
    fn lyrics_that_could_not_be_asked_for_are_not_none() {
        let status = |line: &str| format!("HTTP/1.1 {line}\r\ncontent-length: 0\r\nconnection: close\r\n\r\n");
        let error = |open: bool, code: u32| {
            StandIn::json(&format!(
                r#"{{"subsonic-response":{{"status":"failed","openSubsonic":{open},"error":{{"code":{code},"message":"no"}}}}}}"#
            ))
        };
        let says = |body: &str| StandIn::json(&format!(r#"{{"subsonic-response":{{"status":"ok"{body}}}}}"#));
        let cut_short = "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: 900\r\n\r\n{".to_string();
        let failures = [
            status("500 Internal Server Error"),
            status("502 Bad Gateway"),
            status("401 Unauthorized"),
            StandIn::json("<html>"),
            cut_short,
            error(true, 40),
            error(false, 40),
            error(true, 0),
        ];
        for failure in failures {
            let server = StandIn::start(failure.clone());
            assert!(client_of(&server.base).lyrics("s1").is_err(), "{failure}");
        }
        let silent = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap();
        assert!(client_of(&format!("http://{silent}")).lyrics("s1").is_err(), "nobody is there");
        // There are none: no such song, nothing on the list, or a server from before there was the call.
        let nones = [
            error(true, 70),
            error(false, 0),
            error(false, 30),
            says(""),
            says(r#","lyricsList":{}"#),
            says(r#","lyricsList":{"structuredLyrics":[]}"#),
            says(r#","lyricsList":{"structuredLyrics":[{"lang":"xxx","synced":false,"line":[]}]}"#),
            status("404 Not Found"),
            status("501 Not Implemented"),
        ];
        for none in nones {
            let server = StandIn::start(none.clone());
            assert_eq!(client_of(&server.base).lyrics("s1").unwrap(), None, "{none}");
        }
    }

    /// An OpenSubsonic server that does without the call for lyrics, which is
    /// one of its additions and not asked of every server.
    #[test]
    fn a_server_that_does_without_lyrics_has_none() {
        let refusal = |code: u32| {
            StandIn::json(&format!(
                r#"{{"subsonic-response":{{"status":"failed","openSubsonic":true,"error":{{"code":{code},"message":"no"}}}}}}"#
            ))
        };
        let serving = |code: u32, extensions: Option<&str>| {
            let extensions = extensions.map_or("HTTP/1.1 404 Not Found\r\ncontent-length: 0\r\nconnection: close\r\n\r\n".into(), |list| {
                StandIn::json(&format!(
                    r#"{{"subsonic-response":{{"status":"ok","openSubsonic":true,"openSubsonicExtensions":[{list}]}}}}"#
                ))
            });
            let refusal = refusal(code);
            StandIn::answering(move |request| if request.contains("getOpenSubsonicExtensions") { extensions.clone() } else { refusal.clone() })
        };
        let other = r#"{"name":"formPost","versions":[1]}"#;
        let lyrics = r#"{"name":"formPost","versions":[1]},{"name":"songLyrics","versions":[1]}"#;
        // It says so by asking for a newer server, or its list is without it.
        for server in [serving(30, None), serving(30, Some(other)), serving(0, Some(other)), serving(0, Some(""))] {
            assert_eq!(client_of(&server.base).lyrics("s1").unwrap(), None, "{:?}", server.asked_for());
        }
        // It has the call, or nobody knows: then it failed, and is asked again the next time.
        for server in [serving(0, Some(lyrics)), serving(0, None), serving(40, Some(other)), serving(10, Some(other))] {
            assert!(client_of(&server.base).lyrics("s1").is_err(), "{:?}", server.asked_for());
        }
    }

    #[test]
    fn only_a_song_without_lyrics_is_remembered_as_one() {
        let failing = "HTTP/1.1 503 Service Unavailable\r\ncontent-length: 0\r\nconnection: close\r\n\r\n".to_string();
        let gone = StandIn::json(r#"{"subsonic-response":{"status":"failed","error":{"code":70,"message":"no"}}}"#);
        for (answer, times) in [(failing, 2), (gone, 1)] {
            let server = StandIn::start(answer);
            let ask = || client_of(&server.base).lyrics("s1");
            assert_eq!(crate::sources::tests::asked_twice(ask).0, times == 1);
            assert_eq!(server.asked_for().len(), times);
        }
    }

    #[test]
    fn timed_lyrics_are_taken_before_others_and_moved_by_their_offset() {
        let lyrics = |list: &str| {
            let body = format!(r#"{{"subsonic-response":{{"status":"ok","lyricsList":{{"structuredLyrics":[{list}]}}}}}}"#);
            client_of(&StandIn::start(StandIn::json(&body)).base).lyrics("s1").unwrap().unwrap()
        };
        let plain = r#"{"lang":"eng","synced":false,"line":[{"value":"plain"}]}"#;
        let timed = |offset: &str| {
            format!(r#"{{"lang":"eng","synced":true{offset},"line":[{{"start":200,"value":"one"}},{{"start":61500,"value":"two"}}]}}"#)
        };
        let as_sent = "[0:00.20]one\n[1:01.50]two";
        assert_eq!(lyrics(&format!("{plain},{}", timed(""))), as_sent);
        assert_eq!(lyrics(&format!("{},{plain}", timed(r#","offset":0"#))), as_sent);
        assert_eq!(lyrics(plain), "plain", "untimed ones are better than none");
        let other = r#"{"lang":"deu","synced":false,"line":[{"value":"other"}]}"#;
        assert_eq!(lyrics(&format!("{plain},{other}")), "plain", "the first of equals");
        // Above nought the lines come sooner, though not before the song starts.
        assert_eq!(lyrics(&timed(r#","offset":500"#)), "[0:00.00]one\n[1:01.00]two");
        assert_eq!(lyrics(&timed(r#","offset":-500"#)), "[0:00.70]one\n[1:02.00]two");
        for odd in ["null", "\"soon\"", "[]"] {
            assert_eq!(lyrics(&timed(&format!(r#","offset":{odd}"#))), as_sent, "{odd}");
        }
    }

    #[test]
    fn lists_a_servers_libraries() {
        let json = r#"{"subsonic-response":{"status":"ok","musicFolders":{"musicFolder":[
            {"id":1,"name":"Music Library"},{"id":"b"}]}}}"#;
        let library = |id: &str, name: &str| ServerLibrary { id: id.into(), name: name.into() };
        assert_eq!(
            libraries_from(parse_response(json).unwrap()),
            [library("1", "Music Library"), library("b", "Library b")]
        );
        let absent = r#"{"subsonic-response":{"status":"ok"}}"#;
        assert!(libraries_from(parse_response(absent).unwrap()).is_empty());
    }

    #[test]
    fn leaves_out_the_songs_of_hidden_libraries() {
        let songs = |ids: &[&str]| {
            let songs: Vec<_> = ids.iter().map(|id| format!(r#"{{"id":"{id}"}}"#)).collect();
            format!(r#"{{"subsonic-response":{{"status":"ok","searchResult3":{{"song":[{}]}}}}}}"#, songs.join(","))
        };
        let folders = r#"{"subsonic-response":{"status":"ok","musicFolders":{"musicFolder":[
            {"id":1,"name":"Music"},{"id":2,"name":"Funk"},{"id":3,"name":"Live"}]}}}"#;
        let (base, server) = stand_in(vec![folders.to_string(), songs(&["a", "b"]), songs(&["b", "c"])]);
        let tracks = client_of(&base).all_tracks("src", &["2".to_string()]).unwrap();
        let ids: Vec<_> = tracks.into_iter().map(|t| t.locator).collect();
        assert_eq!(ids, ["a", "b", "c"].map(|id| Locator::Subsonic(id.into())), "each song once");
        let asked = server.join().unwrap();
        assert!(asked[0].starts_with("GET /rest/getMusicFolders.view?"), "{}", asked[0]);
        assert!(asked[1].contains("&musicFolderId=1 "), "{}", asked[1]);
        assert!(asked[2].contains("&musicFolderId=3 "), "{}", asked[2]);

        // With nothing hidden the server is asked for everything at once.
        let (base, server) = stand_in(vec![songs(&["a"])]);
        assert_eq!(client_of(&base).all_tracks("src", &[]).unwrap().len(), 1);
        assert!(!server.join().unwrap()[0].contains("musicFolderId"));

        // Not knowing the libraries is a failure, not a reason to show all.
        let (base, server) = stand_in(vec![
            r#"{"subsonic-response":{"status":"failed","error":{"code":0,"message":"no"}}}"#.to_string(),
        ]);
        assert!(client_of(&base).all_tracks("src", &["2".to_string()]).is_err());
        server.join().unwrap();
    }

    #[test]
    fn tells_the_server_what_is_playing_and_what_was_played() {
        let server = StandIn::start(StandIn::json(r#"{"subsonic-response":{"status":"ok"}}"#));
        let client = client_of(&server.base);
        for what in everything() {
            client.report("s 1", what, 1.).unwrap();
        }
        let mut asked = server.asked_for();
        // Asked once what it can do, which is nothing beyond the old calls.
        assert!(asked.remove(0).starts_with("GET /rest/getOpenSubsonicExtensions.view?"));
        // Only what such a server has a place for: the song is on, it is on
        // again after a pause, and it counts as played.
        assert_eq!(asked.len(), 3, "{asked:?}");
        assert!(asked.iter().all(|line| line.starts_with("GET /rest/scrobble.view?u=me&")), "{asked:?}");
        assert!(asked[0].contains("&id=s%201&submission=false&position=0 "), "{}", asked[0]);
        assert!(asked[1].contains("&id=s%201&submission=false&position=61 "), "{}", asked[1]);
        assert!(asked[2].contains("&id=s%201&time=1766900000000&submission=true "), "{}", asked[2]);
    }

    /// A song from its start to its end, with all there is to say about it.
    fn everything() -> [PlayReport; 6] {
        let at = Duration::from_millis;
        [
            PlayReport::Started { at: at(0) },
            PlayReport::Paused { at: at(61_250), paused: true },
            PlayReport::Paused { at: at(61_250), paused: false },
            PlayReport::Still { at: at(90_500), paused: false },
            PlayReport::Played { started: 1_766_900_000_000 },
            PlayReport::Stopped { at: at(200_000) },
        ]
    }

    #[test]
    fn a_server_that_takes_reports_is_told_all_of_it() {
        // Every answer names what the server can do; only the question about that reads it.
        let server = StandIn::start(StandIn::json(
            r#"{"subsonic-response":{"status":"ok","openSubsonicExtensions":[
                {"name":"formPost","versions":[1]},{"name":"playbackReport","versions":[1]}]}}"#,
        ));
        let client = client_of(&server.base);
        for what in everything() {
            client.report("s 1", what, 1.25).unwrap();
        }
        let mut asked = server.asked_for();
        assert!(asked.remove(0).starts_with("GET /rest/getOpenSubsonicExtensions.view?"));
        // That it was played is said as before, and by nothing else: the
        // server is not to count it by itself as well.
        assert!(asked.remove(4).contains("/rest/scrobble.view?"));
        let told = [("0", "playing"), ("61250", "paused"), ("61250", "playing"), ("90500", "playing"), ("200000", "stopped")];
        assert_eq!(asked.len(), told.len(), "{asked:?}");
        for (line, (at, state)) in asked.iter().zip(told) {
            let said = format!("&mediaId=s%201&mediaType=song&positionMs={at}&state={state}&playbackRate=1.25&ignoreScrobble=true ");
            assert!(line.starts_with("GET /rest/reportPlayback.view?") && line.contains(&said), "{line}");
        }
    }

    #[test]
    fn a_server_that_cannot_be_asked_is_told_what_any_server_understands() {
        let gone = StandIn::start("HTTP/1.1 404 Not Found\r\ncontent-length: 0\r\nconnection: close\r\n\r\n".into());
        let client = client_of(&gone.base);
        assert!(client.takes_reports().is_err());
        let _ = client.report("s1", PlayReport::Started { at: Duration::ZERO }, 1.);
        let asked = gone.asked_for();
        // Not asked again at once.
        assert_eq!(asked.len(), 2, "{asked:?}");
        assert!(asked[1].starts_with("GET /rest/scrobble.view?"), "{}", asked[1]);
    }

    /// All that is known of this server was learnt so long ago.
    fn age_extensions(base: &str, by: Duration) {
        let mut all = EXTENSIONS.lock().unwrap();
        let Extensions { list, silent } = all.get_mut(base).expect("it was asked");
        for when in list.iter_mut().map(|(_, when)| when).chain(silent) {
            *when = when.checked_sub(by).unwrap();
        }
    }

    /// Lyrics and reports go by the same list, and each needs it in its way.
    #[test]
    fn a_server_is_asked_once_for_what_lyrics_and_reports_go_by() {
        // Windows knows no time before it was started, which may be just now.
        if Instant::now().checked_sub(ASK_AGAIN).is_none() {
            return;
        }
        // What it says it has, `None` being no answer. It knows no other call.
        let has = std::sync::Arc::new(Mutex::new(Some("formPost")));
        let now = has.clone();
        let server = StandIn::answering(move |request| match *now.lock().unwrap() {
            _ if !request.contains("getOpenSubsonicExtensions") => StandIn::json(
                r#"{"subsonic-response":{"status":"failed","openSubsonic":true,"error":{"code":0,"message":"no"}}}"#,
            ),
            Some(name) => StandIn::json(&format!(
                r#"{{"subsonic-response":{{"status":"ok","openSubsonic":true,"openSubsonicExtensions":[{{"name":"{name}"}}]}}}}"#
            )),
            None => "HTTP/1.1 503 Service Unavailable\r\ncontent-length: 0\r\nconnection: close\r\n\r\n".into(),
        });
        let client = client_of(&server.base);
        let asked = || server.asked_for().iter().filter(|line| line.contains("getOpenSubsonicExtensions")).count();
        assert!(!client.takes_reports().unwrap());
        assert_eq!(client.lyrics("s1").unwrap(), None);
        assert_eq!(client_of(&server.base).lyrics("s2").unwrap(), None);
        assert_eq!(asked(), 1, "one list for both");

        // It was updated. A failed call for lyrics goes by no old list, and
        // what it brings to light counts for reports as well.
        *has.lock().unwrap() = Some("playbackReport");
        age_extensions(&server.base, ASK_AGAIN_SOON);
        assert!(!client.takes_reports().unwrap(), "not asked for that yet");
        assert_eq!(client.lyrics("s1").unwrap(), None);
        assert!(client.takes_reports().unwrap());
        assert_eq!(asked(), 2);

        // It is out of reach: nobody knows whether it has lyrics, but it still
        // takes reports, and it is not asked at every song.
        *has.lock().unwrap() = None;
        age_extensions(&server.base, ASK_AGAIN);
        for _ in 0..2 {
            assert!(client.lyrics("s1").is_err());
            assert!(client.takes_reports().unwrap());
        }
        assert_eq!(asked(), 3);
        // And back, without reports: what it says now is what counts.
        *has.lock().unwrap() = Some("songLyrics");
        age_extensions(&server.base, ASK_AGAIN_SOON);
        assert!(client.lyrics("s1").is_err(), "it has the call, which failed");
        assert!(!client.takes_reports().unwrap());
        assert_eq!(asked(), 4);
    }

    #[test]
    fn says_who_else_listens_to_what() {
        let json = r#"{"subsonic-response":{"status":"ok","nowPlaying":{"entry":[
            {"id":"42","title":"Song","artist":"Art","duration":215,"coverArt":"al-7","year":2024,"username":"sam",
             "minutesAgo":1,"playerId":1,"playerName":"symphh","state":"playing","positionMs":30000,"playbackRate":1.5},
            {"id":"43","title":"Other","username":"noor","playerName":"web","state":"paused","positionMs":5000,"playbackRate":1},
            {"id":"44","title":"Mine","username":"Me","playerName":"phone","state":"playing","positionMs":1,"playbackRate":1},
            {"id":"45","title":"New","username":"alex","playerName":"web","state":"starting","positionMs":0,"playbackRate":0}
        ]}}}"#;
        let asked = Instant::now();
        let came = asked + Duration::from_millis(400);
        let all = listeners_from(parse_response(json).unwrap(), "src", "me", asked, came);
        // Oneself is left out, on whatever else one listens with.
        assert_eq!(all.iter().map(|l| l.user.as_str()).collect::<Vec<_>>(), ["sam", "noor", "alex"]);
        let sam = &all[0];
        assert_eq!((sam.track.locator.clone(), sam.track.secs), (Locator::Subsonic("42".into()), 215));
        assert_eq!((sam.track.source_id.as_str(), sam.source_id.as_str(), sam.player.as_str()), ("src", "src", "symphh"));
        // Half of the time it took has passed since the server looked, at their speed.
        assert_eq!((sam.paused, sam.at, sam.speed), (false, Duration::from_millis(30_300), 1.5));
        assert_eq!((sam.seen, sam.unsure), (came, Duration::from_millis(200)));
        // What does not move is where it was.
        assert_eq!((all[1].paused, all[1].at), (true, Duration::from_secs(5)));
        assert_eq!((all[2].paused, all[2].at, all[2].speed), (true, Duration::ZERO, 1.));
        let nobody = parse_response(r#"{"subsonic-response":{"status":"ok","nowPlaying":{}}}"#).unwrap();
        assert!(listeners_from(nobody, "src", "me", asked, came).is_empty());
    }

    #[test]
    fn a_report_the_server_refuses_is_an_error() {
        let refusal = r#"{"subsonic-response":{"status":"failed","error":{"code":70,"message":"Song not found"}}}"#;
        let server = StandIn::start(StandIn::json(refusal));
        assert!(client_of(&server.base).report("gone", PlayReport::Started { at: Duration::ZERO }, 1.).is_err());
        assert!(client_of(&server.base).report("gone", PlayReport::Played { started: 1 }, 1.).is_err());
    }

    #[test]
    fn asks_for_every_artist_also_those_only_credited_on_songs() {
        // A full page, so there may be more, and then the rest.
        let named = |n: usize| format!(r#"{{"id":"a{n}","name":"Artist {n}","coverArt":"ar-a{n}"}}"#);
        let page = |artists: Vec<String>| {
            format!(r#"{{"subsonic-response":{{"status":"ok","searchResult3":{{"artist":[{}]}}}}}}"#, artists.join(","))
        };
        let (base, server) = stand_in(vec![page((0..PAGE).map(named).collect()), page(vec![named(PAGE)])]);
        let artists = client_of(&base).artists("src").unwrap();
        assert_eq!(artists.len(), PAGE + 1);
        assert_eq!(artists[PAGE].picture_id.as_deref(), Some(format!("ar-a{PAGE}").as_str()));
        let asked = server.join().unwrap();
        assert!(asked[0].starts_with("GET /rest/search3.view?") && asked[0].contains("&artistOffset=0"), "{}", asked[0]);
        assert!(asked[0].contains("&artistCount=500&") && asked[0].contains("&songCount=0"), "{}", asked[0]);
        assert!(asked[1].contains(&format!("&artistOffset={PAGE}")), "{}", asked[1]);
    }

    #[test]
    fn a_server_that_finds_no_artists_is_asked_for_its_list_of_them() {
        let (base, server) = stand_in(vec![
            r#"{"subsonic-response":{"status":"ok","searchResult3":{}}}"#.to_string(),
            r#"{"subsonic-response":{"status":"ok","artists":{"index":[{"name":"A","artist":[{"id":"a1","name":"Ado"}]}]}}}"#
                .to_string(),
        ]);
        assert_eq!(client_of(&base).artists("src").unwrap()[0].name, "Ado");
        let asked = server.join().unwrap();
        assert!(asked[0].starts_with("GET /rest/search3.view?"), "{}", asked[0]);
        assert!(asked[1].starts_with("GET /rest/getArtists.view?"), "{}", asked[1]);
    }

    #[test]
    fn a_playlist_keeps_the_servers_order_and_its_repeats() {
        let json = r#"{"subsonic-response":{"status":"ok","playlist":{"id":"p1","name":"Mix","songCount":3,
            "validUntil":"2026-12-26T10:00:05Z","entry":[
            {"id":"42","title":"One","artist":"Art","album":"Alb","duration":200},
            {"id":"43"},
            {"id":"42","title":"One","artist":"Art","album":"Alb","duration":200}
        ]}}}"#;
        let (info, tracks) = playlist_from(parse_response(json).unwrap(), "src").unwrap();
        assert_eq!(info, PlaylistInfo { id: "p1".into(), name: "Mix".into(), songs: 3, smart: true });
        let ids: Vec<_> = tracks.iter().map(|t| t.locator.clone()).collect();
        assert_eq!(ids, ["42", "43", "42"].map(|id| Locator::Subsonic(id.into())));
        assert_eq!(tracks[1].title, "Untitled");
        assert!(tracks.iter().all(|t| t.source_id == "src"));
    }

    #[test]
    fn an_empty_playlist_and_one_the_server_lost() {
        let empty = r#"{"subsonic-response":{"status":"ok","playlist":{"id":"p9","name":"Empty","songCount":0}}}"#;
        let (info, tracks) = playlist_from(parse_response(empty).unwrap(), "src").unwrap();
        assert_eq!((info.name.as_str(), info.smart, tracks.len()), ("Empty", false, 0));
        let gone = r#"{"subsonic-response":{"status":"failed","error":{"code":70,"message":"playlist not found"}}}"#;
        assert!(parse_response(gone).err().unwrap().is::<Missing>());
    }

    #[test]
    fn asks_a_server_for_its_playlists() {
        let (base, server) = stand_in(
            [
                r#"{"subsonic-response":{"status":"ok","playlists":{"playlist":[{"id":"p 1","name":"Mix","songCount":1}]}}}"#,
                r#"{"subsonic-response":{"status":"ok","playlist":{"id":"p 1","name":"Mix","songCount":1,"entry":[{"id":"42"}]}}}"#,
                r#"{"subsonic-response":{"status":"failed","error":{"code":70,"message":"not found"}}}"#,
            ]
            .map(str::to_string)
            .into(),
        );
        let client = client_of(&base);
        assert_eq!(client.playlists().unwrap().len(), 1);
        let (_, tracks) = client.playlist("p 1", "src").unwrap().unwrap();
        assert_eq!(tracks.len(), 1);
        assert!(client.playlist("gone", "src").unwrap().is_none());
        let asked = server.join().unwrap();
        assert!(asked[0].starts_with("GET /rest/getPlaylists.view?"), "{}", asked[0]);
        assert!(asked[1].starts_with("GET /rest/getPlaylist.view?") && asked[1].contains("&id=p%201"), "{}", asked[1]);
        assert!(asked.iter().all(|line| line.starts_with("GET ")));
    }
}
