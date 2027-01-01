//! Jellyfin servers. Sign-in exchanges the password for an access token; only
//! the token is stored.

use std::collections::HashMap;
use std::time::Duration;

use anyhow::{Context as _, Result, anyhow};
use serde::Deserialize;

use super::subsonic::encode;
use super::{PlayReport, agent, parse_iso8601};
use crate::library::{Locator, SourceArtist, Track};

const PAGE: usize = 500;

/// The `Authorization` header Jellyfin expects. `device_id` is the source id.
fn auth_header(device_id: &str, token: Option<&str>) -> String {
    let (client, device) = (crate::program::client(), crate::program::device());
    let mut header = format!(
        r#"MediaBrowser Client="{}", Device="{device}", DeviceId="{device_id}", Version="{}""#,
        client.name, client.version
    );
    if let Some(token) = token {
        header.push_str(&format!(r#", Token="{token}""#));
    }
    header
}

fn describe(base: &str, err: ureq::Error) -> anyhow::Error {
    match err {
        ureq::Error::StatusCode(401) => anyhow!("Wrong username or password, or the sign-in has expired."),
        ureq::Error::StatusCode(404) => anyhow!("{base} did not answer like a Jellyfin server. Check the address."),
        ureq::Error::StatusCode(code) => anyhow!("{base} answered with error {code}."),
        other => anyhow!("Could not reach {base}: {other}"),
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct AuthResult {
    user: AuthUser,
    access_token: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct AuthUser {
    id: String,
}

/// Returns `(user id, access token)`.
pub fn sign_in(base: &str, device_id: &str, username: &str, password: &str) -> Result<(String, String)> {
    let body = serde_json::json!({ "Username": username, "Pw": password }).to_string();
    let text = agent()
        .post(&format!("{base}/Users/AuthenticateByName"))
        .header("Authorization", &auth_header(device_id, None))
        .header("Content-Type", "application/json")
        .send(body)
        .map_err(|e| describe(base, e))?
        .body_mut()
        .read_to_string()
        .map_err(|e| anyhow!("Reading the reply from {base} failed: {e}"))?;
    let auth: AuthResult = serde_json::from_str(&text)
        .map_err(|_| anyhow!("{base} did not answer like a Jellyfin server. Check the address."))?;
    Ok((auth.user.id, auth.access_token))
}

pub struct Client {
    base: String,
    user_id: String,
    /// What this device is called to the server: the source's id.
    device_id: String,
    auth: String,
    agent: ureq::Agent,
}

impl Client {
    /// Client for a saved source, using its stored token.
    pub fn for_source(source_id: &str, base: &str, user_id: &str) -> Result<Self> {
        let token = crate::secrets::get(source_id)?
            .context("No saved sign-in for this server. Remove the source and add it again.")?;
        Ok(Self {
            base: base.to_string(),
            user_id: user_id.to_string(),
            device_id: source_id.to_string(),
            auth: auth_header(source_id, Some(&token)),
            agent: agent(),
        })
    }

    fn get(&self, path_and_query: &str, limit: u64) -> Result<Vec<u8>> {
        self.get_if_there(path_and_query, limit)?.ok_or_else(|| describe(&self.base, ureq::Error::StatusCode(404)))
    }

    /// The same, or `None` when the server answers that there is no such thing.
    fn get_if_there(&self, path_and_query: &str, limit: u64) -> Result<Option<Vec<u8>>> {
        let asked =
            self.agent.get(&format!("{}{path_and_query}", self.base)).header("Authorization", &self.auth).call();
        let mut response = match asked {
            Err(ureq::Error::StatusCode(404)) => return Ok(None),
            asked => asked.map_err(|e| describe(&self.base, e))?,
        };
        let bytes = super::read_whole(response.body_mut(), limit)
            .map_err(|e| anyhow!("Download from {} failed: {e}", self.base))?;
        Ok(Some(bytes))
    }

    pub fn all_tracks(&self, source_id: &str) -> Result<Vec<Track>> {
        let mut tracks = Vec::new();
        // Each song's album, by its id.
        let mut albums = Vec::new();
        loop {
            let bytes = self.get(
                &format!(
                    "/Items?userId={}&IncludeItemTypes=Audio&Recursive=true&Fields=DateCreated,MediaSources\
                     &SortBy=SortName&StartIndex={}&Limit={PAGE}",
                    encode(&self.user_id),
                    tracks.len(),
                ),
                64 * 1024 * 1024,
            )?;
            let items = parse_items(&bytes)?;
            let count = items.len();
            for item in items {
                albums.push(item.album_id.clone());
                tracks.push(item.into_track(source_id));
            }
            if count < PAGE {
                break;
            }
        }
        // A newer server tells an album's loudness correction with each of its
        // songs, an older one only with the album. One that has none for any
        // song has not measured the albums either.
        let has = |gain: fn(&Track) -> Option<f32>| tracks.iter().any(|track| gain(track).is_some());
        if has(|track| track.gain_track) && !has(|track| track.gain_album) {
            match self.album_gains() {
                Ok(gains) => {
                    for (track, album) in tracks.iter_mut().zip(&albums) {
                        track.gain_album = album.as_ref().and_then(|id| gains.get(id)).copied();
                    }
                }
                Err(err) => log::warn!("could not ask for the loudness of the albums: {err:#}"),
            }
        }
        Ok(tracks)
    }

    /// The loudness correction of every album that has one, by the album's id.
    fn album_gains(&self) -> Result<HashMap<String, f32>> {
        let mut gains = HashMap::new();
        let mut asked = 0;
        loop {
            let bytes = self.get(
                &format!(
                    "/Items?userId={}&IncludeItemTypes=MusicAlbum&Recursive=true&EnableImages=false\
                     &EnableUserData=false&SortBy=SortName&StartIndex={asked}&Limit={PAGE}",
                    encode(&self.user_id),
                ),
                64 * 1024 * 1024,
            )?;
            let items = parse_items(&bytes)?;
            let count = items.len();
            gains.extend(items.into_iter().filter_map(|album| Some((album.id, in_range(album.normalization_gain)?))));
            asked += count;
            if count < PAGE {
                return Ok(gains);
            }
        }
    }

    /// The artists albums are credited to, each with the picture the server
    /// has of them, if any.
    pub fn artists(&self, source_id: &str) -> Result<Vec<SourceArtist>> {
        let mut artists = Vec::new();
        let mut asked = 0;
        loop {
            let bytes = self.get(
                &format!(
                    "/Artists/AlbumArtists?userId={}&SortBy=SortName&StartIndex={asked}&Limit={PAGE}",
                    encode(&self.user_id),
                ),
                64 * 1024 * 1024,
            )?;
            let items = parse_items(&bytes)?;
            let count = items.len();
            artists.extend(items.into_iter().filter_map(|i| i.into_artist(source_id)));
            if count < PAGE {
                return Ok(artists);
            }
            asked += count;
        }
    }

    /// What the server writes about the artist with this id, as plain text.
    /// `None` when it has nothing to say.
    pub fn biography(&self, item_id: &str) -> Result<Option<String>> {
        let bytes =
            self.get(&format!("/Users/{}/Items/{}", encode(&self.user_id), encode(item_id)), 4 * 1024 * 1024)?;
        let about: About = serde_json::from_slice(&bytes)
            .map_err(|_| anyhow!("The server did not answer like a Jellyfin server. Check the address."))?;
        Ok(about.overview.as_deref().and_then(super::biography::clean))
    }

    /// Ask for a song's audio: the original file, untranscoded, or the
    /// `copy` asked for, which the server converts it to. This returns when
    /// the reply begins.
    ///
    /// The copy is asked for from `universal`, the call by which a device
    /// says what it can play as it is (`container`), what the rest is to be
    /// converted to (`transcodingContainer`, `audioCodec`) and the most bits
    /// a second it wants. A song already in that container at no more than
    /// that bitrate comes as it is. With `transcodingProtocol=http` the copy
    /// comes as one answer, not as the pieces of an HLS stream. Seen on a
    /// Jellyfin server on 2026-12-30: Opus comes in Ogg, AAC raw, and MP3
    /// with a tag at its start that is not yet filled in, which `sources`
    /// mends.
    pub(crate) fn stream(&self, item_id: &str, copy: Option<super::Conversion>) -> Result<super::Incoming> {
        let Some(copy) = copy else {
            return self.audio(&format!("/Audio/{}/stream?static=true", encode(item_id)), true);
        };
        use super::Codec;
        // What the device plays as it is, and what the server is to convert into.
        let (container, into, codec) = match copy.codec {
            Codec::Opus => ("opus", "ogg", "opus"),
            Codec::Aac => ("aac", "aac", "aac"),
            Codec::Mp3 => ("mp3", "mp3", "mp3"),
            // No copy is asked for in these; they are named as the server names them.
            Codec::Vorbis => ("ogg", "ogg", "vorbis"),
            Codec::Flac => ("flac", "flac", "flac"),
            Codec::Wav => ("wav", "wav", "pcm_s16le"),
        };
        self.audio(&format!(
            "/Audio/{}/universal?userId={}&deviceId={}&container={container}&transcodingContainer={into}\
             &transcodingProtocol=http&audioCodec={codec}&maxStreamingBitrate={}",
            encode(item_id),
            encode(&self.user_id),
            encode(&self.device_id),
            copy.kbps * 1000,
        ), false)
    }

    fn audio(&self, path_and_query: &str, own: bool) -> Result<super::Incoming> {
        let (agent, base, auth) = (self.agent.clone(), self.base.clone(), self.auth.clone());
        let url = format!("{base}{path_and_query}");
        let ask = move |part: Option<&str>| {
            let request = agent.get(&url).header("Authorization", &auth);
            super::for_audio(request, own, part).call().map_err(|e| describe(&base, e))
        };
        Ok(super::incoming(ask(None)?, super::MAX_SONG_BYTES, ask))
    }

    /// Lyrics as LRC-style text (timed when the server has timings), or `None`
    /// when the server has none. Not to get an answer is an error.
    pub fn lyrics(&self, item_id: &str) -> Result<Option<String>> {
        // The server answers 404 when a track has no lyrics, and so does one
        // from before there was the call.
        let Some(bytes) = self.get_if_there(&format!("/Audio/{}/Lyrics", encode(item_id)), 8 * 1024 * 1024)? else {
            return Ok(None);
        };
        let page: LyricsPage = serde_json::from_slice(&bytes)
            .map_err(|_| anyhow!("The server did not answer like a Jellyfin server. Check the address."))?;
        let text: Vec<String> = page
            .lyrics
            .into_iter()
            .map(|line| match line.start {
                // One tick is 100 nanoseconds.
                Some(ticks) => {
                    let ms = ticks / 10_000;
                    format!("[{}:{:05.2}]{}", ms / 60_000, (ms % 60_000) as f32 / 1000., line.text)
                }
                None => line.text,
            })
            .collect();
        Ok((!text.is_empty()).then(|| text.join("\n")))
    }

    pub fn cover(&self, item_id: &str) -> Result<Vec<u8>> {
        self.get(&format!("/Items/{}/Images/Primary?maxWidth=400", encode(item_id)), 32 * 1024 * 1024)
    }

    /// Tell the server how a song is playing here: that it started, how it
    /// goes on, and where it stopped. From the last the server works out for
    /// itself whether the song was played, so it is not told that.
    pub fn report(&self, item_id: &str, what: PlayReport, converted: bool) -> Result<()> {
        // One tick is 100 nanoseconds.
        let ticks = |at: Duration| (at.as_nanos() / 100) as u64;
        let playing = |at: Duration, paused: bool| {
            serde_json::json!({
                "ItemId": item_id, "PositionTicks": ticks(at), "IsPaused": paused,
                // The file as it is, or a copy the server converts for
                // streaming. Either is here whole, and can be played from any point.
                "CanSeek": true, "PlayMethod": if converted { "Transcode" } else { "DirectPlay" },
            })
        };
        let (path, said) = match what {
            PlayReport::Started { at } => ("/Sessions/Playing", playing(at, false)),
            PlayReport::Paused { at, paused } | PlayReport::Still { at, paused } => {
                ("/Sessions/Playing/Progress", playing(at, paused))
            }
            PlayReport::Stopped { at } => {
                ("/Sessions/Playing/Stopped", serde_json::json!({ "ItemId": item_id, "PositionTicks": ticks(at) }))
            }
            PlayReport::Played { .. } => return Ok(()),
        };
        self.agent
            .post(&format!("{}{path}", self.base))
            .header("Authorization", &self.auth)
            .header("Content-Type", "application/json")
            .send(said.to_string())
            .map_err(|e| describe(&self.base, e))?;
        Ok(())
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct LyricsPage {
    #[serde(default)]
    lyrics: Vec<LyricsRow>,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct LyricsRow {
    #[serde(default)]
    text: String,
    start: Option<u64>,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct ItemsPage {
    #[serde(default)]
    items: Vec<Item>,
}

/// The part of an artist's item that tells about them.
#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct About {
    overview: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Item {
    id: String,
    #[serde(default)]
    name: String,
    album: Option<String>,
    album_id: Option<String>,
    album_artist: Option<String>,
    #[serde(default)]
    artists: Vec<String>,
    index_number: Option<u32>,
    parent_index_number: Option<u32>,
    run_time_ticks: Option<u64>,
    date_created: Option<String>,
    album_primary_image_tag: Option<String>,
    #[serde(default)]
    image_tags: HashMap<String, String>,
    #[serde(default)]
    media_sources: Vec<MediaSource>,
    /// The server's loudness correction for this track or album, in decibels.
    normalization_gain: Option<f32>,
    /// The one of this track's album, which only newer servers tell.
    album_normalization_gain: Option<f32>,
    #[serde(default, deserialize_with = "crate::sources::loose_year")]
    production_year: Option<u32>,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct MediaSource {
    /// Bits per second.
    bitrate: Option<u64>,
    /// File type, such as "flac".
    container: Option<String>,
    #[serde(default)]
    media_streams: Vec<MediaStream>,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct MediaStream {
    /// "Audio" for the stream we care about.
    #[serde(rename = "Type")]
    kind: Option<String>,
    bit_depth: Option<u8>,
    sample_rate: Option<u32>,
}

impl Item {
    fn into_track(self, source_id: &str) -> Track {
        let text = |v: Option<String>, fallback: &str| {
            v.map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).unwrap_or_else(|| fallback.to_string())
        };
        let artist = if self.artists.is_empty() { "Unknown artist".to_string() } else { self.artists.join(", ") };
        // Prefer the album's image, so one download covers the whole album.
        let cover_id = match (&self.album_id, &self.album_primary_image_tag) {
            (Some(album_id), Some(_)) => Some(album_id.clone()),
            _ if self.image_tags.contains_key("Primary") => Some(self.id.clone()),
            _ => None,
        };
        let source = self.media_sources.first();
        let audio = source.and_then(|s| s.media_streams.iter().find(|m| m.kind.as_deref() == Some("Audio")));
        let cover = cover_id
            .as_ref()
            .and_then(|id| super::cover_path(&format!("jellyfin\n{source_id}\n{id}")).ok());
        Track {
            source_id: source_id.to_string(),
            locator: Locator::Jellyfin(self.id),
            title: text(Some(self.name), "Untitled"),
            album: text(self.album, "Unknown album"),
            album_artist: text(self.album_artist, &artist),
            artist,
            disc: self.parent_index_number.unwrap_or(1),
            number: self.index_number.unwrap_or(0),
            // One tick is 100 nanoseconds.
            secs: (self.run_time_ticks.unwrap_or(0) / 10_000_000) as u32,
            added: self.date_created.as_deref().and_then(parse_iso8601).unwrap_or(0),
            cover,
            cover_id,
            bitrate: source.and_then(|s| s.bitrate).map(|b| (b / 1000) as u32).filter(|b| *b > 0),
            format: source.and_then(|s| s.container.clone()).map(|c| c.to_uppercase()).filter(|c| !c.is_empty()),
            bit_depth: audio.and_then(|a| a.bit_depth).filter(|b| *b > 0),
            sample_rate: audio.and_then(|a| a.sample_rate).filter(|r| *r > 0),
            gain_track: self.normalization_gain,
            gain_album: in_range(self.album_normalization_gain),
            year: self.production_year,
        }
    }
}

impl Item {
    /// This item as an artist, or `None` if it has no name.
    fn into_artist(self, source_id: &str) -> Option<SourceArtist> {
        let name = self.name.trim();
        let picture_id = self.image_tags.contains_key("Primary").then(|| self.id.clone());
        let picture =
            picture_id.as_ref().and_then(|id| super::cover_path(&format!("jellyfin\n{source_id}\n{id}")).ok());
        (!name.is_empty()).then(|| SourceArtist { name: name.to_string(), id: Some(self.id), picture_id, picture })
    }
}

/// An album's loudness correction, if it is one that can be meant.
fn in_range(gain: Option<f32>) -> Option<f32> {
    gain.filter(|gain| gain.abs() <= 40.)
}

fn parse_items(bytes: &[u8]) -> Result<Vec<Item>> {
    let page: ItemsPage = serde_json::from_slice(bytes)
        .map_err(|_| anyhow!("The server did not answer like a Jellyfin server. Check the address."))?;
    Ok(page.items)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sources::StandIn;
    use crate::sources::arriving::tests::{FileServer, all_of};

    fn client_of(base: &str) -> Client {
        Client {
            base: base.to_string(),
            user_id: "u1".to_string(),
            device_id: "src-1".to_string(),
            auth: auth_header("src-1", Some("tok")),
            agent: agent(),
        }
    }

    #[test]
    fn a_part_of_a_song_is_asked_for_with_the_sign_in() {
        let server = FileServer::start(vec![7; 5000], true, None);
        let reply = client_of(&server.base).stream("i1", None).unwrap();
        assert!(reply.part.expect("parts")(4000..5000).unwrap().is_some());
        let asked = server.asked();
        assert_eq!(asked.len(), 2);
        assert!(asked.iter().all(|request| request.contains("Token=\"tok\"")), "{asked:?}");
        assert!(asked[1].contains("bytes=4000-4999"), "{}", asked[1]);
    }

    #[test]
    fn a_copy_is_asked_for_in_its_codec_and_bitrate() {
        use crate::sources::{Codec, Conversion};
        let server = StandIn::start(
            "HTTP/1.1 200 OK\r\ncontent-type: audio/ogg\r\ncontent-length: 4\r\nconnection: close\r\n\r\nOggS".into(),
        );
        let client = client_of(&server.base);
        let copy = |codec, kbps| Some(Conversion { codec, kbps });
        for wanted in [None, copy(Codec::Opus, 160), copy(Codec::Aac, 224), copy(Codec::Mp3, 64)] {
            assert_eq!(all_of(client.stream("i 1", wanted).unwrap()), b"OggS", "{wanted:?}");
        }
        let asked = server.asked_for();
        // The song's own file, as before there were copies.
        assert_eq!(asked[0], "GET /Audio/i%201/stream?static=true HTTP/1.1");
        // A copy: what this device can play as it is, what to convert to otherwise, and the most bits a second.
        let universal = |container: &str, into: &str, codec: &str, bits: u32| {
            format!(
                "GET /Audio/i%201/universal?userId=u1&deviceId=src-1&container={container}&transcodingContainer={into}\
                 &transcodingProtocol=http&audioCodec={codec}&maxStreamingBitrate={bits} HTTP/1.1"
            )
        };
        assert_eq!(asked[1], universal("opus", "ogg", "opus", 160_000));
        assert_eq!(asked[2], universal("aac", "aac", "aac", 224_000));
        assert_eq!(asked[3], universal("mp3", "mp3", "mp3", 64_000));
    }

    #[test]
    fn the_server_is_asked_for_a_biography() {
        let server = StandIn::start(StandIn::json(
            r#"{"Id":"it-1","Name":"Ado","Overview":"A <i>singer</i>.<br>From Tokyo."}"#,
        ));
        assert_eq!(client_of(&server.base).biography("it-1").unwrap().as_deref(), Some("A singer. From Tokyo."));
        assert_eq!(server.asked_for(), ["GET /Users/u1/Items/it-1 HTTP/1.1"]);
        let none = StandIn::start(StandIn::json(r#"{"Id":"it-1","Name":"Ado"}"#));
        assert_eq!(client_of(&none.base).biography("it-1").unwrap(), None);
    }

    #[test]
    fn lyrics_that_could_not_be_asked_for_are_not_none() {
        let status = |line: &str| format!("HTTP/1.1 {line}\r\ncontent-length: 0\r\nconnection: close\r\n\r\n");
        for failure in [status("500 Internal Server Error"), status("401 Unauthorized"), StandIn::json("<html>")] {
            let server = StandIn::start(failure.clone());
            assert!(client_of(&server.base).lyrics("i1").is_err(), "{failure}");
        }
        let silent = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap();
        assert!(client_of(&format!("http://{silent}")).lyrics("i1").is_err(), "nobody is there");
        for none in [status("404 Not Found"), StandIn::json(r#"{"Metadata":{},"Lyrics":[]}"#)] {
            let server = StandIn::start(none.clone());
            assert_eq!(client_of(&server.base).lyrics("i1").unwrap(), None, "{none}");
        }
        let server = StandIn::start(StandIn::json(r#"{"Lyrics":[{"Text":"one","Start":15000000},{"Text":"two"}]}"#));
        assert_eq!(client_of(&server.base).lyrics("i 1").unwrap().as_deref(), Some("[0:01.50]one\ntwo"));
        assert_eq!(server.asked_for(), ["GET /Audio/i%201/Lyrics HTTP/1.1"]);
    }

    #[test]
    fn only_a_song_without_lyrics_is_remembered_as_one() {
        for (status, times) in [("503 Service Unavailable", 2), ("404 Not Found", 1)] {
            let server =
                StandIn::start(format!("HTTP/1.1 {status}\r\ncontent-length: 0\r\nconnection: close\r\n\r\n"));
            let ask = || client_of(&server.base).lyrics("i1");
            assert_eq!(crate::sources::tests::asked_twice(ask).0, times == 1);
            assert_eq!(server.asked_for().len(), times, "{status}");
        }
    }

    /// A song's own gain and its album's.
    type Gains = (Option<f32>, Option<f32>);

    /// The gains of the songs in `songs`, from a server that answers with
    /// `albums` when it is asked for those, and what it was asked for.
    fn gains_of(songs: &str, albums: String) -> (Vec<Gains>, Vec<String>) {
        let songs = StandIn::json(&format!(r#"{{"Items":[{songs}]}}"#));
        let server = StandIn::answering(move |request| {
            if request.contains("IncludeItemTypes=MusicAlbum") { albums.clone() } else { songs.clone() }
        });
        let tracks = client_of(&server.base).all_tracks("src").unwrap();
        (tracks.iter().map(|track| (track.gain_track, track.gain_album)).collect(), server.asked_for())
    }

    #[test]
    fn an_albums_loudness_is_taken_from_the_song_or_asked_for() {
        // Told with the songs: nothing more is asked.
        let songs = r#"{"Id":"i1","AlbumId":"a1","NormalizationGain":-7.5,"AlbumNormalizationGain":-6.25},
            {"Id":"i2","AlbumId":"a2","NormalizationGain":-3},{"Id":"i3","AlbumNormalizationGain":900}"#;
        let (gains, asked) = gains_of(songs, StandIn::json("{}"));
        assert_eq!(gains, [(Some(-7.5), Some(-6.25)), (Some(-3.), None), (None, None)]);
        assert_eq!(asked.len(), 1);

        // Told only with the albums: they are asked for once.
        let songs = r#"{"Id":"i1","AlbumId":"a1","NormalizationGain":-7.5},{"Id":"i2","AlbumId":"a1"},
            {"Id":"i3","AlbumId":"a2","NormalizationGain":-3},{"Id":"i4","AlbumId":"a3"},{"Id":"i5"}"#;
        let albums = r#"{"Items":[{"Id":"a1","Name":"One","NormalizationGain":-6.25},{"Id":"a2","Name":"Two"},
            {"Id":"a3","Name":"Three","NormalizationGain":-900}]}"#;
        let (gains, asked) = gains_of(songs, StandIn::json(albums));
        assert_eq!(
            gains,
            [(Some(-7.5), Some(-6.25)), (None, Some(-6.25)), (Some(-3.), None), (None, None), (None, None)]
        );
        assert_eq!(asked.len(), 2);
        let wanted = "GET /Items?userId=u1&IncludeItemTypes=MusicAlbum&Recursive=true&EnableImages=false\
                      &EnableUserData=false&SortBy=SortName&StartIndex=0&Limit=500 HTTP/1.1";
        assert_eq!(asked[1], wanted);

        // Without an answer the songs are as they came.
        let refused = "HTTP/1.1 500 Internal Server Error\r\ncontent-length: 0\r\nconnection: close\r\n\r\n";
        for failure in [refused.to_string(), StandIn::json("<html>")] {
            let (gains, asked) = gains_of(songs, failure);
            assert_eq!(gains, [(Some(-7.5), None), (None, None), (Some(-3.), None), (None, None), (None, None)]);
            assert_eq!(asked.len(), 2);
        }

        // A server that has measured nothing is not asked again.
        let (gains, asked) = gains_of(r#"{"Id":"i1","AlbumId":"a1"}"#, StandIn::json(albums));
        assert_eq!((gains, asked.len()), (vec![(None, None)], 1));
    }

    #[test]
    fn an_item_has_its_production_year() {
        let sent = br#"{"Items":[{"Id":"a","Name":"With","ProductionYear":2025},
            {"Id":"b","Name":"Zero","ProductionYear":0},{"Id":"c","Name":"Without"}]}"#;
        let years: Vec<Option<u32>> =
            parse_items(sent).unwrap().into_iter().map(|item| item.into_track("src").year).collect();
        assert_eq!(years, [Some(2025), None, None]);
        let loose = br#"{"Items":[{"Id":"a","Name":"Text","ProductionYear":"2025"},{"Id":"b","Name":"Odd","ProductionYear":[1]}]}"#;
        let years: Vec<Option<u32>> =
            parse_items(loose).unwrap().into_iter().map(|item| item.into_track("src").year).collect();
        assert_eq!(years, [Some(2025), None], "a year that is not a number never costs the songs");
    }

    fn secs(secs: u64) -> Duration {
        Duration::from_secs(secs)
    }

    #[test]
    fn tells_the_server_how_a_song_is_playing() {
        let server = StandIn::start("HTTP/1.1 204 No Content\r\nconnection: close\r\n\r\n".to_string());
        let client = client_of(&server.base);
        client.report("i1", PlayReport::Started { at: secs(0) }, false).unwrap();
        client.report("i1", PlayReport::Paused { at: secs(12), paused: true }, false).unwrap();
        client.report("i1", PlayReport::Paused { at: secs(12), paused: false }, false).unwrap();
        client.report("i1", PlayReport::Still { at: secs(40), paused: false }, false).unwrap();
        client.report("i1", PlayReport::Played { started: 1_766_900_000_000 }, false).unwrap();
        client.report("i1", PlayReport::Stopped { at: secs(215) }, false).unwrap();
        // Nothing for "played": the server works that out from where the song stopped.
        assert_eq!(
            server.asked_for(),
            [
                "POST /Sessions/Playing HTTP/1.1",
                "POST /Sessions/Playing/Progress HTTP/1.1",
                "POST /Sessions/Playing/Progress HTTP/1.1",
                "POST /Sessions/Playing/Progress HTTP/1.1",
                "POST /Sessions/Playing/Stopped HTTP/1.1",
            ]
        );
        let asked = server.asked();
        let said = |n: usize| -> serde_json::Value {
            serde_json::from_str(asked[n].split_once("\r\n\r\n").expect("a body").1).expect("JSON")
        };
        let playing = |ticks: u64, paused: bool| {
            serde_json::json!({
                "ItemId": "i1", "PositionTicks": ticks, "IsPaused": paused, "CanSeek": true, "PlayMethod": "DirectPlay"
            })
        };
        // One tick is 100 nanoseconds.
        assert_eq!(said(0), playing(0, false));
        assert_eq!(said(1), playing(120_000_000, true));
        assert_eq!(said(2), playing(120_000_000, false));
        assert_eq!(said(3), playing(400_000_000, false));
        assert_eq!(said(4), serde_json::json!({ "ItemId": "i1", "PositionTicks": 2_150_000_000u64 }));
        for request in &asked {
            let head = request.to_lowercase();
            assert!(head.contains("authorization: mediabrowser client=\"symphh\""), "{request}");
            assert!(request.contains(r#"Token="tok""#) && head.contains("content-type: application/json"), "{request}");
        }
        // A song the server converts for streaming is said to be one.
        let server = StandIn::start("HTTP/1.1 204 No Content\r\nconnection: close\r\n\r\n".to_string());
        let client = client_of(&server.base);
        client.report("i1", PlayReport::Started { at: secs(0) }, true).unwrap();
        client.report("i1", PlayReport::Still { at: secs(40), paused: false }, true).unwrap();
        let asked = server.asked();
        assert_eq!(asked.len(), 2);
        for request in &asked {
            let said: serde_json::Value = serde_json::from_str(request.split_once("\r\n\r\n").expect("a body").1).expect("JSON");
            assert_eq!(said["PlayMethod"], "Transcode", "{request}");
        }
    }

    #[test]
    fn a_report_the_server_refuses_is_an_error() {
        let server = StandIn::start(
            "HTTP/1.1 401 Unauthorized\r\ncontent-length: 0\r\nconnection: close\r\n\r\n".to_string(),
        );
        let err = client_of(&server.base).report("i1", PlayReport::Started { at: secs(0) }, false).err().expect("an error");
        assert_eq!(err.to_string(), "Wrong username or password, or the sign-in has expired.");
    }

    #[test]
    fn builds_the_auth_header() {
        let h = auth_header("src-1", Some("tok"));
        assert!(h.starts_with(r#"MediaBrowser Client="symphh", Device="Desktop", DeviceId="src-1""#));
        assert!(h.ends_with(r#", Token="tok""#));
        assert!(!auth_header("src-1", None).contains("Token"));
    }

    #[test]
    fn the_server_is_told_what_kind_of_device_this_is() {
        let server = StandIn::start(StandIn::json(r#"{"User":{"Id":"u1"},"AccessToken":"t1"}"#));
        let held = crate::program::DEVICE.hold();
        sign_in(&server.base, "src-1", "me", "pw").unwrap();
        crate::sources::set_device("Phone");
        sign_in(&server.base, "src-1", "me", "pw").unwrap();
        // What is asked after signing in names it too.
        client_of(&server.base).report("i1", PlayReport::Started { at: secs(0) }, false).unwrap();
        drop(held);
        let asked = server.asked();
        for (request, device) in asked.iter().zip(["Desktop", "Phone", "Phone"]) {
            assert!(request.contains(&format!(r#"Device="{device}", DeviceId="src-1""#)), "{request}");
        }
        assert_eq!(asked.len(), 3);
    }

    #[test]
    fn a_device_name_of_any_letters_does_not_stop_sign_in() {
        let server = StandIn::start(StandIn::json(r#"{"User":{"Id":"u1"},"AccessToken":"t1"}"#));
        let _held = crate::program::DEVICE.hold();
        for (name, told) in [("7\" tablet\n", "7 tablet"), ("Aimer\u{2019}s iPhone", "Aimers iPhone")] {
            crate::program::set_device(name);
            sign_in(&server.base, "src-1", "me", "pw").unwrap();
            let request = server.asked().pop().unwrap();
            assert!(request.contains(&format!(r#"Device="{told}", DeviceId="src-1""#)), "{request}");
        }
    }

    #[test]
    fn parses_sign_in() {
        let auth: AuthResult =
            serde_json::from_str(r#"{"User":{"Id":"u1","Name":"x"},"AccessToken":"t1","ServerId":"s"}"#).unwrap();
        assert_eq!((auth.user.id.as_str(), auth.access_token.as_str()), ("u1", "t1"));
    }

    #[test]
    fn parses_items() {
        let json = br#"{"Items":[
            {"Id":"i1","Name":"Song","Album":"Alb","AlbumId":"a1","AlbumArtist":"AA","Artists":["One","Two"],
             "IndexNumber":4,"ParentIndexNumber":2,"RunTimeTicks":2150000000,
             "DateCreated":"2024-03-01T12:00:00.0000000Z","AlbumPrimaryImageTag":"x","ImageTags":{},
             "MediaSources":[{"Bitrate":900000,"Container":"flac","MediaStreams":[
                {"Type":"EmbeddedImage"},{"Type":"Audio","BitDepth":24,"SampleRate":96000}]}]},
            {"Id":"i2","Name":"Solo","ImageTags":{"Primary":"y"}},
            {"Id":"i3"}
        ],"TotalRecordCount":3}"#;
        let mut items = parse_items(json).unwrap().into_iter();
        let t = items.next().unwrap().into_track("src");
        assert_eq!(t.locator, Locator::Jellyfin("i1".into()));
        assert_eq!((t.title.as_str(), t.artist.as_str(), t.album_artist.as_str()), ("Song", "One, Two", "AA"));
        assert_eq!((t.disc, t.number, t.secs, t.added), (2, 4, 215, 1709294400));
        assert_eq!(t.cover_id.as_deref(), Some("a1"));
        assert_eq!(t.quality(None).as_deref(), Some("FLAC / 24 bit / 900 kbps / 96 kHz"));
        let solo = items.next().unwrap().into_track("src");
        assert_eq!(solo.cover_id.as_deref(), Some("i2"));
        assert_eq!(solo.album_artist, "Unknown artist");
        let bare = items.next().unwrap().into_track("src");
        assert_eq!((bare.title.as_str(), bare.cover_id), ("Untitled", None));
        assert!(parse_items(b"<html>").is_err());
    }

    #[test]
    fn lists_artists_and_the_pictures_the_server_has() {
        let json = br#"{"Items":[
            {"Id":"ar1","Name":"Ado","Type":"MusicArtist","ImageTags":{"Primary":"t1","Logo":"t2"}},
            {"Id":"ar2","Name":" Aimer ","ImageTags":{}},
            {"Id":"ar3","Name":"  ","ImageTags":{"Primary":"t3"}},
            {"Id":"ar4","Name":"Eve","ImageTags":{"Backdrop":"t4"}}
        ],"TotalRecordCount":4}"#;
        let artists: Vec<_> = parse_items(json).unwrap().into_iter().filter_map(|i| i.into_artist("src")).collect();
        let names: Vec<_> = artists.iter().map(|a| a.name.as_str()).collect();
        assert_eq!(names, ["Ado", "Aimer", "Eve"], "one without a name is left out");
        assert_eq!(artists[0].picture_id.as_deref(), Some("ar1"));
        let ids: Vec<_> = artists.iter().map(|a| a.id.as_deref()).collect();
        assert_eq!(ids, [Some("ar1"), Some("ar2"), Some("ar4")], "also of those without a picture");
        assert_eq!(artists[0].picture, crate::sources::cover_path("jellyfin\nsrc\nar1").ok());
        // Only a primary image is a picture of the artist.
        assert!(artists[1..].iter().all(|a| a.picture_id.is_none() && a.picture.is_none()));
    }
}
