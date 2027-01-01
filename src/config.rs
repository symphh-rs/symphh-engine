//! Which sources the user has added. Saved as JSON in the user's config
//! directory. Secrets are never written here; see `secrets`.

use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};

use anyhow::{Context as _, Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::dictionary::Dictionary;
use crate::given::Given;
use crate::history::History;
use crate::library::{LyricsTiming, Track};
use crate::stretch::{FASTEST, SLOWEST};

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum SourceKind {
    Local { path: PathBuf },
    Subsonic { url: String, username: String },
    Jellyfin { url: String, username: String, user_id: String },
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SourceConfig {
    /// Unique, never reused. Also the key for this source's secret.
    pub id: String,
    pub kind: SourceKind,
    /// Off hides its songs everywhere, without forgetting the source.
    #[serde(default = "on")]
    pub enabled: bool,
    /// Ids of the server's libraries whose songs are left out. The ones to
    /// leave out are kept, so that a library added on the server shows up.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub hidden_libraries: Vec<String>,
}

fn on() -> bool {
    true
}

impl SourceConfig {
    pub fn new(id: String, kind: SourceKind) -> Self {
        Self { id, kind, enabled: true, hidden_libraries: Vec::new() }
    }

    /// Whether it can be chosen which of its libraries to show.
    pub fn has_libraries(&self) -> bool {
        matches!(self.kind, SourceKind::Subsonic { .. })
    }

    pub fn label(&self) -> &'static str {
        match self.kind {
            SourceKind::Local { .. } => "Local",
            SourceKind::Subsonic { .. } => "Subsonic",
            SourceKind::Jellyfin { .. } => "Jellyfin",
        }
    }

    /// A server's address without the scheme, path or any sign-in typed into
    /// it, to name it briefly.
    pub fn host(&self) -> Option<String> {
        match &self.kind {
            SourceKind::Local { .. } => None,
            SourceKind::Subsonic { url, .. } | SourceKind::Jellyfin { url, .. } => {
                let address = url.split_once("://").map_or(url.as_str(), |(_, rest)| rest);
                let host = address.split('/').next()?;
                Some(host.rsplit_once('@').map_or(host, |(_, rest)| rest).to_string())
            }
        }
    }

    pub fn location(&self) -> String {
        match &self.kind {
            SourceKind::Local { path } => path.display().to_string(),
            SourceKind::Subsonic { url, username } | SourceKind::Jellyfin { url, username, .. } => {
                format!("{username} @ {url}")
            }
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ThemeChoice {
    #[default]
    System,
    Light,
    Dark,
    /// Dark with true-black surfaces, for OLED screens.
    Black,
}

/// How the now-playing visualiser draws the music.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Visualizer {
    /// A closed curve around the cover.
    #[default]
    Ring,
    /// Separate spokes around the cover.
    RingBands,
    /// Shapes in the cover's colours bursting out from behind it.
    Halo,
    Bars,
    Line,
    Fill,
    /// The sound's own waveform, vibrating around a centre line.
    Wave,
    /// Lines behind lines, the sound moving away into the distance.
    Ridges,
    /// A field of dots that swell with the sound.
    Dots,
    /// The lights of a hi-fi's level meter.
    Led,
    AsciiBars,
    AsciiWave,
}

/// A place from left to right.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Across {
    Left,
    Centre,
    Right,
}

/// Where the visualiser page shows the lyrics, seen from the drawing.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LyricPlace {
    Left,
    Right,
    Above,
    Below,
}

/// How the visualiser page is arranged.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct VisualLayout {
    /// The ring styles, with the cover in their middle.
    pub ring: Across,
    /// The small cover the other styles have along the top.
    pub cover: Across,
    pub lyrics: LyricPlace,
    /// How many lines of lyrics to show. Read it with `lines`.
    pub lyric_lines: u8,
}

impl Default for VisualLayout {
    fn default() -> Self {
        Self { ring: Across::Centre, cover: Across::Right, lyrics: LyricPlace::Below, lyric_lines: 1 }
    }
}

impl VisualLayout {
    /// How many lines of lyrics to show: 1, 3, 5 or 7, so that the one being
    /// sung has as many before it as after it.
    pub fn lines(&self) -> usize {
        (usize::from(self.lyric_lines).clamp(1, 7) - 1) / 2 * 2 + 1
    }
}

/// How strongly the palette colours the app (Material's scheme variants).
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ColorStyle {
    /// Calm, mostly neutral surfaces. Material's default.
    #[default]
    Tonal,
    Vibrant,
    Expressive,
    /// Stays closest to the source colour.
    Faithful,
    Mono,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LyricsSize {
    Small,
    #[default]
    Medium,
    Large,
    Huge,
}

impl LyricsSize {
    /// Text size in pixels.
    pub fn px(self) -> f32 {
        match self {
            LyricsSize::Small => 16.,
            LyricsSize::Medium => 20.,
            LyricsSize::Large => 26.,
            LyricsSize::Huge => 34.,
        }
    }
}

/// What sits beside the player on the now-playing page.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PlayerPanel {
    #[default]
    Queue,
    Lyrics,
    Visual,
    /// Nothing: the player alone, centred.
    None,
}

/// How the now-playing page is arranged.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PlayerLayout {
    /// The cover on top, the song's name and the controls under it.
    #[default]
    Stacked,
    /// The cover on the left, as high as the page allows, the rest beside it.
    Beside,
}

/// Evening out loudness between tracks, from ReplayGain data.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Levelling {
    #[default]
    Off,
    /// Every track at the same loudness.
    Track,
    /// Albums keep their own quiet and loud tracks.
    Album,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Repeat {
    #[default]
    Off,
    /// Start the queue again when it ends.
    All,
    /// Play the same track again and again.
    One,
}

/// How music is played. Saved with the other settings.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Playback {
    /// Equaliser, pre-amp, balance and mono.
    pub effects: crate::player::Effects,
    pub levelling: Levelling,
    /// Level albums as albums only while they play in order, and other songs
    /// by themselves. Read it with `levelling_for`.
    pub album_in_order_only: bool,
    /// Decibels added to songs that have ReplayGain data, while levelling.
    pub levelling_preamp: f32,
    /// The decibels songs without the data are played at, while levelling.
    pub unlevelled_gain: f32,
    /// Seconds one track overlaps the next; 0 turns crossfade off.
    pub crossfade: f32,
    /// Also crossfade when skipping by hand.
    pub crossfade_on_skip: bool,
    /// With crossfade off, join tracks with no gap.
    pub gapless: bool,
    /// 1.0 is normal speed.
    pub speed: f32,
    /// Keep the pitch at any speed. Off, it moves with the speed.
    pub keep_pitch: bool,
    /// How many semitones songs are moved from their own key, in halves; 0 is
    /// none.
    pub semitones: f32,
    /// Fade briefly when pausing and resuming instead of cutting.
    pub fade_on_pause: bool,
    pub repeat: Repeat,
    /// Seconds the arrow keys jump.
    pub seek_step: u32,
}

impl Default for Playback {
    fn default() -> Self {
        Self {
            effects: crate::player::Effects::default(),
            levelling: Levelling::Off,
            album_in_order_only: false,
            levelling_preamp: 0.,
            unlevelled_gain: 0.,
            crossfade: 0.,
            crossfade_on_skip: false,
            gapless: true,
            speed: 1.,
            keep_pitch: true,
            semitones: 0.,
            fade_on_pause: true,
            repeat: Repeat::Off,
            seek_step: 5,
        }
    }
}

/// A song's levelling: the decibels, and whether it has ReplayGain data.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Levelled {
    pub db: f32,
    pub data: bool,
    /// What it was levelled by.
    pub by: Levelling,
}

impl Playback {
    /// How far either levelling level goes, up or down, in decibels.
    pub const LEVEL_MOST: f32 = 15.;

    /// A levelling level in range; one that is not a number becomes 0.
    fn level(db: f32) -> f32 {
        if db.is_nan() { 0. } else { db.clamp(-Self::LEVEL_MOST, Self::LEVEL_MOST) }
    }

    /// What a click on Reset makes of these settings: as they came, with what
    /// they were kept for an Undo. Given what a reset kept, it is that again.
    pub fn reset(&self, kept: Option<Playback>) -> (Playback, Option<Playback>) {
        match kept {
            Some(before) => (before, None),
            None => (Playback::default(), Some(self.clone())),
        }
    }

    /// Settings read from the file, with what is out of range brought into it.
    pub fn tidied(mut self) -> Self {
        self.effects = self.effects.tidied();
        self.levelling_preamp = Self::level(self.levelling_preamp);
        self.unlevelled_gain = Self::level(self.unlevelled_gain);
        self.semitones = crate::stretch::tidy_key(self.semitones);
        // As the player does it. Servers are told this speed as well.
        self.speed = if self.speed.is_nan() { 1. } else { self.speed.clamp(SLOWEST, FASTEST) };
        self
    }

    /// What a song is levelled by under the current settings. `in_order` says
    /// whether it plays as part of its album: not shuffled, and next to a song
    /// that comes before or after it there.
    pub fn levelling_for(&self, in_order: bool) -> Levelling {
        match self.levelling {
            Levelling::Album if self.album_in_order_only && !in_order => Levelling::Track,
            levelling => levelling,
        }
    }

    /// The levelling of a song that plays in order, see `levelling_in`.
    pub fn levelling_of(&self, track: &Track) -> Levelled {
        self.levelling_in(track, true)
    }

    /// The levelling of a song under the current settings, where it plays
    /// `in_order` or not (see `levelling_for`).
    pub fn levelling_in(&self, track: &Track, in_order: bool) -> Levelled {
        let by = self.levelling_for(in_order);
        // Album levelling falls back to the song's own tag, and the other way round.
        let tag = match by {
            Levelling::Album => track.gain_album.or(track.gain_track),
            Levelling::Off | Levelling::Track => track.gain_track.or(track.gain_album),
        };
        let db = match (by, tag) {
            (Levelling::Off, _) => 0.,
            (_, Some(tag)) => tag.clamp(-18., 12.) + Self::level(self.levelling_preamp),
            (_, None) => Self::level(self.unlevelled_gain),
        };
        Levelled { db, data: tag.is_some(), by }
    }
}

/// The user's preferences. Unknown or missing fields fall back to defaults.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub theme: ThemeChoice,
    pub playback: Playback,
    /// Tint the app from the playing album's cover.
    pub cover_color: bool,
    /// Source colour (0xRRGGBB) used when not tinting from a cover.
    pub palette: u32,
    pub color_style: ColorStyle,
    pub player_panel: PlayerPanel,
    /// Where the cover is on the now-playing page.
    pub player_layout: PlayerLayout,
    /// Show the names of the now-playing page's panels beside their icons.
    pub player_names: bool,
    /// Fetch lyrics and album covers online when a track's own source has none.
    pub auto_fetch: bool,
    /// Tell a song's server that the song is on and when it counts as played
    /// (scrobbling). Off: servers are only asked for things, never told.
    pub scrobble: bool,
    /// Look for a newer release when symphh starts, and download it.
    pub auto_update: bool,
    /// Keep songs from servers on disk after playing them. Off: they are held
    /// in memory only while they play.
    pub song_cache: bool,
    /// How much disk the cache of songs from servers may use, in megabytes.
    pub song_cache_mb: u32,
    /// What a song from a server is fetched as: its own file, or a smaller
    /// copy the server makes. Read it with `conversion`.
    #[serde(deserialize_with = "streaming_format")]
    pub streaming_format: StreamingFormat,
    /// The bitrate of such a copy in kbps: one of `STREAMING_BITRATES`.
    #[serde(deserialize_with = "streaming_bitrate")]
    pub streaming_bitrate: u32,
    pub visualizer: Visualizer,
    /// In the visualiser: show the track's name, file type and bitrate.
    pub visual_info: bool,
    /// Show the track's quality as separate pills instead of one line of type.
    pub visual_info_pills: bool,
    /// In the visualiser: show the symphh mark in the corner while the controls are hidden.
    pub visual_logo: bool,
    /// In the visualiser: show the line being sung, for timed lyrics.
    pub visual_lyrics: bool,
    /// In the visualiser: show the English translation under the lyric line.
    pub visual_translation: bool,
    /// Draw the visualisers that can in colours that flow along them. Off: in
    /// the theme's one colour.
    pub visual_gradient: bool,
    /// Let the styles drawn around the cover (Ring, Spokes, Halo) turn slowly
    /// while music plays. Off: they stand upright.
    pub visual_rotate: bool,
    /// Behind the visualiser: the cover, blurred. Read it with `backdrop`.
    pub visual_backdrop: Option<bool>,
    /// Where the cover and the lyrics stand in the visualiser.
    pub visual_layout: VisualLayout,
    pub lyrics_size: LyricsSize,
    /// Show a Latin-script reading under Chinese, Japanese and Korean lyrics.
    pub romanize_lyrics: bool,
    /// Print the hiragana reading above kanji in Japanese lyrics.
    pub furigana: bool,
    /// The dictionary kanji in Japanese lyrics are read with. `None`: kana
    /// are still read, kanji are left as they are. It may name one that has
    /// not arrived yet.
    pub japanese_dictionary: Option<Dictionary>,
    /// The dictionaries to keep on this computer. One that is missing at
    /// start is fetched again.
    pub dictionaries_wanted: Vec<Dictionary>,
    /// Whether the question on first start, which dictionary to get, has
    /// been answered. Settings from before there was a choice say no.
    pub dictionary_asked: bool,
    /// Fade lyrics out at the top and bottom edges of their panel.
    pub lyrics_fade: bool,
    /// Draw the played part of the seek bar as a wave.
    pub wavy_seek: bool,
    /// Let the progress bar's colours flow along it while music plays.
    pub animate_progress: bool,
    /// Show albums as a grid (otherwise a list).
    pub albums_grid: bool,
    /// How large the interface is drawn, in percent of the screen's own
    /// scale. Read it with `interface_scale`.
    #[serde(deserialize_with = "percent")]
    pub interface_size: u32,
    /// Home's sections in the user's order, and which are shown. Read it
    /// with `home::arranged`, which makes it whole.
    #[serde(deserialize_with = "crate::home::lenient")]
    pub home: Vec<crate::home::Saved>,
}

/// A percentage as someone might write it by hand: 90, "90" or "90%". What
/// is none of these is 100, and never an error that costs the other settings.
fn percent<'de, D: serde::Deserializer<'de>>(from: D) -> std::result::Result<u32, D::Error> {
    let written = match serde_json::Value::deserialize(from)? {
        serde_json::Value::Number(number) => number.as_f64(),
        serde_json::Value::String(text) => text.trim().trim_end_matches('%').trim().parse().ok(),
        _ => None,
    };
    Ok(written.filter(|percent| (1. ..=1000.).contains(percent)).map_or(100, |percent| percent.round() as u32))
}

/// The sizes the interface can be drawn at, in percent.
pub const INTERFACE_SIZES: [u32; 5] = [80, 90, 100, 110, 125];

/// What a song from a server is fetched as.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum StreamingFormat {
    /// The song's own file.
    #[default]
    Original,
    Opus,
    Aac,
    Mp3,
}

/// The bitrates a converted copy can be asked for at, in kbps.
pub const STREAMING_BITRATES: [u32; 8] = [64, 96, 128, 160, 192, 224, 256, 320];

/// A streaming format this version does not know is Original, and never an
/// error that costs the other settings.
fn streaming_format<'de, D: serde::Deserializer<'de>>(from: D) -> std::result::Result<StreamingFormat, D::Error> {
    Ok(serde_json::from_value(serde_json::Value::deserialize(from)?).unwrap_or_default())
}

/// A bitrate as someone might write it by hand: the nearest of
/// `STREAMING_BITRATES`, the lower of two that are as near. What is no number
/// is 160.
fn streaming_bitrate<'de, D: serde::Deserializer<'de>>(from: D) -> std::result::Result<u32, D::Error> {
    let written: Option<f64> = match serde_json::Value::deserialize(from)? {
        serde_json::Value::Number(number) => number.as_f64(),
        serde_json::Value::String(text) => text.trim().parse().ok(),
        _ => None,
    };
    let nearest = |kbps: f64| {
        let away = |stop: &u32| (*stop as f64 - kbps).abs();
        // The first of equals is kept, which is the lower.
        STREAMING_BITRATES.into_iter().min_by(|a, b| away(a).total_cmp(&away(b))).unwrap_or(160)
    };
    Ok(written.filter(|kbps| kbps.is_finite()).map_or(160, nearest))
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            theme: ThemeChoice::System,
            playback: Playback::default(),
            cover_color: true,
            palette: 0x6750A4,
            color_style: ColorStyle::Tonal,
            player_panel: PlayerPanel::Queue,
            player_layout: PlayerLayout::Stacked,
            player_names: false,
            auto_fetch: true,
            scrobble: true,
            auto_update: true,
            song_cache: false,
            song_cache_mb: 1024,
            streaming_format: StreamingFormat::Original,
            streaming_bitrate: 160,
            visualizer: Visualizer::Ring,
            visual_info: true,
            visual_info_pills: false,
            visual_logo: true,
            visual_lyrics: true,
            visual_translation: false,
            visual_gradient: true,
            visual_rotate: false,
            visual_backdrop: None,
            visual_layout: VisualLayout::default(),
            lyrics_size: LyricsSize::Medium,
            romanize_lyrics: true,
            furigana: true,
            japanese_dictionary: None,
            dictionaries_wanted: Vec::new(),
            dictionary_asked: false,
            lyrics_fade: true,
            wavy_seek: true,
            animate_progress: true,
            albums_grid: true,
            interface_size: 100,
            home: Vec::new(),
        }
    }
}

impl Settings {
    /// The copy a server is asked for in place of a song's own file, or
    /// `None` when songs are fetched as they are.
    pub fn conversion(&self) -> Option<crate::sources::Conversion> {
        use crate::sources::Codec;
        let codec = match self.streaming_format {
            StreamingFormat::Original => return None,
            StreamingFormat::Opus => Codec::Opus,
            StreamingFormat::Aac => Codec::Aac,
            StreamingFormat::Mp3 => Codec::Mp3,
        };
        Some(crate::sources::Conversion { codec, kbps: self.streaming_bitrate })
    }

    /// Put the visualiser's cover and lyrics back where they start out. The
    /// style and what else is shown stay as they are.
    pub fn reset_visual_layout(&mut self) {
        self.visual_layout = VisualLayout::default();
        self.visual_lyrics = true;
    }

    /// Whether the visualiser has the blurred cover behind it. Until that is
    /// chosen, it does, but not in the true-black theme, which is for black.
    pub fn backdrop(&self) -> bool {
        self.visual_backdrop.unwrap_or(self.theme != ThemeChoice::Black)
    }

    /// What to multiply the screen's scale by, or `None` to leave it alone:
    /// at full size, and for a size that is not one of the choices.
    pub fn interface_scale(&self) -> Option<f32> {
        let chosen = self.interface_size != 100 && INTERFACE_SIZES.contains(&self.interface_size);
        chosen.then(|| self.interface_size as f32 / 100.)
    }

    pub fn visual_layout_is_default(&self) -> bool {
        self.visual_layout == VisualLayout::default() && self.visual_lyrics
    }
}

/// The settings as saved. What cannot be read of them has its default, and
/// the file as it was is kept under another name (see `set_aside`), which
/// `unread_files` tells.
pub fn load_settings() -> Settings {
    let Ok(dir) = config_dir() else { return Settings::default() };
    let path = dir.join("settings.json");
    let bytes = match read(&path) {
        Ok(Some(bytes)) => bytes,
        Ok(None) => return Settings::default(),
        Err(err) => {
            tell(Unread { path, partly: false, kept: Err(format!("{err:#}")) });
            return Settings::default();
        }
    };
    // What is no text has no settings in it either.
    let text = std::str::from_utf8(&bytes).unwrap_or_default();
    let (settings, left_out) = settings_from(text);
    if left_out {
        // Where some could be read the file stays, as it still holds those.
        let partly = fields(text).is_some();
        let kept = if partly { copy_aside(&path, &bytes) } else { set_aside(&path) };
        if kept.is_err() {
            note(&path, false);
        }
        tell(Unread { path, partly, kept: kept.map_err(|err| err.to_string()) });
    }
    settings
}

/// The settings in the text of their file, and whether anything was left out.
/// What cannot be read, such as a choice only a later version knows, costs
/// itself alone and has its default. Names that are not known do not count.
pub fn settings_from(text: &str) -> (Settings, bool) {
    let Some(written) = fields(text) else { return (Settings::default(), true) };
    let (read, left_out) = match serde_json::from_str::<Settings>(text) {
        Ok(read) => (read, false),
        Err(_) => {
            let defaults = serde_json::to_value(Settings::default()).unwrap_or_default();
            let reads = |value: &Value| Settings::deserialize(value).is_ok();
            let read = as_far_as_it_reads(&defaults, &Value::Object(written), &reads);
            (Settings::deserialize(&read).unwrap_or_default(), true)
        }
    };
    (Settings { playback: read.playback.clone().tidied(), ..read }, left_out)
}

/// What a file of settings says, or `None` when it is not such a file at all.
fn fields(text: &str) -> Option<serde_json::Map<String, Value>> {
    serde_json::from_str(text).ok()
}

/// What is `written`, if it `reads`. If not, its fields one by one, with the
/// `default` in place of each that is at fault, and of a list the items that
/// can be read.
fn as_far_as_it_reads(default: &Value, written: &Value, reads: &dyn Fn(&Value) -> bool) -> Value {
    if reads(written) {
        return written.clone();
    }
    match (default, written) {
        (Value::Object(default), Value::Object(written)) => {
            let mut whole = default.clone();
            for (name, field) in written {
                let with = |field: &Value| {
                    let mut whole = whole.clone();
                    whole.insert(name.clone(), field.clone());
                    Value::Object(whole)
                };
                let default = whole.get(name).unwrap_or(&Value::Null);
                let read = as_far_as_it_reads(default, field, &|field| reads(&with(field)));
                // Left out when it does not read and the defaults have nothing under its name.
                if reads(&with(&read)) {
                    whole.insert(name.clone(), read);
                }
            }
            Value::Object(whole)
        }
        (Value::Array(_), Value::Array(written)) => {
            let alone = |item: &&Value| reads(&Value::Array(vec![(*item).clone()]));
            let list = Value::Array(written.iter().filter(alone).cloned().collect());
            // A list of a set length does not read with items left out.
            if reads(&list) { list } else { default.clone() }
        }
        _ => default.clone(),
    }
}

/// Our files that were there and could not be read, or not made sense of, the
/// last time. What is saved then does not come out of them, and saved over
/// them it would cost all that is in them.
static UNREAD: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());

/// Remember whether a file could be read.
fn note(path: &Path, read: bool) {
    let mut unread = UNREAD.lock().unwrap_or_else(PoisonError::into_inner);
    unread.retain(|other| other != path);
    if !read {
        unread.push(path.to_path_buf());
    }
}

/// One of our files that could not be read, or not all of it.
#[derive(Clone, Debug, PartialEq)]
pub struct Unread {
    /// Where it was looked for.
    pub path: PathBuf,
    /// Some of it was read, and is used.
    pub partly: bool,
    /// Where the file as it was is kept. Or why it is not: it is then still
    /// in its own place, and nothing is saved over it.
    pub kept: Result<PathBuf, String>,
}

/// Those that `unread_files` has yet to tell.
static TO_TELL: Mutex<Vec<Unread>> = Mutex::new(Vec::new());

/// Which files `load_settings`, `load_session` and `load_history` could not
/// read, each once, since this was last asked: so that an app can tell the
/// person, as these give no error themselves.
pub fn unread_files() -> Vec<Unread> {
    std::mem::take(&mut TO_TELL.lock().unwrap_or_else(PoisonError::into_inner))
}

/// Log it, and keep it for `unread_files`.
fn tell(unread: Unread) {
    let what = if unread.partly { "not all of it could be read" } else { "it could not be read" };
    match &unread.kept {
        Ok(kept) => log::warn!("{}: {what}; as it was it is {}", unread.path.display(), kept.display()),
        Err(why) => log::warn!("{}: {what}, and nothing is saved over it: {why}", unread.path.display()),
    }
    let mut to_tell = TO_TELL.lock().unwrap_or_else(PoisonError::into_inner);
    // Read once more before anyone asked, it is still one thing to tell.
    to_tell.retain(|other| other.path != unread.path);
    to_tell.push(unread);
}

/// What is in one of our files, or `None` when there is none yet.
fn read(path: &Path) -> Result<Option<Vec<u8>>> {
    let read = match std::fs::read(path) {
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        read => read.map(Some),
    };
    note(path, read.is_ok());
    read.with_context(|| format!("reading {}", path.display()))
}

/// The error of `load_sources` and `load_collections` for a file that was read
/// and is not what it should be: damaged, or written by a later version. Call
/// `set_aside` with its path: until then nothing is saved in its place.
///
/// It tells where the fault is and not what is there, which may be private.
#[derive(Clone, Debug, PartialEq)]
pub struct Broken {
    pub path: PathBuf,
    pub line: usize,
    pub column: usize,
}

impl std::fmt::Display for Broken {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let Self { path, line, column } = self;
        write!(f, "{} is damaged or from a later version (line {line}, column {column})", path.display())
    }
}

impl std::error::Error for Broken {}

/// One of our files, or an empty one when there is none yet.
fn load<T: serde::de::DeserializeOwned + Default>(path: &Path) -> Result<T> {
    let Some(bytes) = read(path)? else { return Ok(T::default()) };
    serde_json::from_slice(&bytes).map_err(|err| {
        note(path, false);
        Broken { path: path.to_path_buf(), line: err.line(), column: err.column() }.into()
    })
}

/// The same for a file the app can begin without: one that cannot be read is
/// an empty one, and is not saved over. A damaged one is set aside at once.
fn load_or_begin<T: serde::de::DeserializeOwned + Default>(name: &str) -> T {
    let Ok(dir) = config_dir() else { return T::default() };
    let path = dir.join(name);
    load(&path).unwrap_or_else(|err| {
        let kept = match err.is::<Broken>() {
            true => set_aside(&path).map_err(|err| err.to_string()),
            false => Err(format!("{err:#}")),
        };
        tell(Unread { path, partly: false, kept });
        T::default()
    })
}

/// Write a file so that it is whole or as it was before, also when the power
/// goes: a phone may be out of battery at any moment. One that is there but
/// could not be read is left alone.
fn put(path: &Path, text: &str) -> Result<()> {
    let unread = UNREAD.lock().unwrap_or_else(PoisonError::into_inner).iter().any(|other| other == path);
    if unread && path.try_exists().unwrap_or(true) {
        bail!("{} could not be read, so nothing is saved in its place", path.display());
    }
    note(path, true);
    crate::sources::write_atomically(path, text.as_bytes()).with_context(|| format!("writing {}", path.display()))
}

/// Move a file that could not be made sense of out of the way, so that it is
/// still there when a new one is saved: `sources.json` becomes
/// `sources.json.broken`, or `.broken-2` and so on where there is one already.
/// Returns where it is now.
pub fn set_aside(path: &Path) -> std::io::Result<PathBuf> {
    let aside = aside(path, is_there);
    std::fs::rename(path, &aside)?;
    Ok(aside)
}

/// The same, with the file left where it is. One with these `bytes` that was
/// set aside before will do.
fn copy_aside(path: &Path, bytes: &[u8]) -> std::io::Result<PathBuf> {
    let the_same = |aside: &Path| std::fs::read(aside).is_ok_and(|kept| kept == bytes);
    let aside = aside(path, |aside| is_there(aside) && !the_same(aside));
    if !is_there(&aside) {
        // The copy is as private as the file is.
        std::fs::copy(path, &aside)?;
    }
    Ok(aside)
}

/// The first name to set `path` aside under that is not `taken`.
fn aside(path: &Path, taken: impl Fn(&Path) -> bool) -> PathBuf {
    let named = |ending: &str| {
        let mut name = path.file_name().unwrap_or_default().to_os_string();
        name.push(ending);
        path.with_file_name(name)
    };
    let mut aside = named(".broken");
    let mut nth = 2;
    while taken(&aside) {
        aside = named(&format!(".broken-{nth}"));
        nth += 1;
    }
    aside
}

/// Whether anything has this name, also a link that leads nowhere.
fn is_there(path: &Path) -> bool {
    path.symlink_metadata().is_ok()
}

pub fn save_settings(settings: &Settings) -> Result<()> {
    let path = config_dir()?.join("settings.json");
    put(&path, &serde_json::to_string_pretty(settings)?)
}

/// What was playing, kept between launches.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Session {
    pub queue: Vec<crate::library::Track>,
    pub position: usize,
    /// Seconds into the current track.
    pub elapsed: u32,
    pub shuffle: bool,
    pub repeat: bool,
    /// Volume slider position, 0.0..=1.0.
    pub volume: Option<f32>,
}

/// What was playing, or nothing where that cannot be read. Then nothing is
/// saved over the file, and a damaged one is set aside, which `unread_files`
/// tells.
pub fn load_session() -> Session {
    load_or_begin("session.json")
}

pub fn save_session(session: &Session) -> Result<()> {
    let path = config_dir()?.join("session.json");
    put(&path, &serde_json::to_string(session)?)
}

/// A user-made list of tracks.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Playlist {
    pub id: String,
    pub name: String,
    pub tracks: Vec<crate::library::TrackKey>,
}

/// Liked songs and playlists. Kept on this computer, not on any server.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Collections {
    /// Newest like last.
    pub liked: Vec<crate::library::TrackKey>,
    pub playlists: Vec<Playlist>,
    /// Tracks whose lyrics the user chose a source for.
    pub lyrics: Vec<LyricsPick>,
    /// Lyrics the user moved to fit their song.
    #[serde(deserialize_with = "lenient_timings")]
    pub lyric_timings: Vec<LyricsTimed>,
}

/// A delay and a speed kept for one text of a track's lyrics.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct LyricsTimed {
    pub track: crate::library::TrackKey,
    /// The lyrics found online, not the track's own: two texts, two timings.
    pub online: bool,
    pub delay: f32,
    pub speed: f32,
}

/// The kept timings as the file has them. Whatever in it is not a timing of
/// a track is passed over, and what is out of range is brought in: this list
/// lives with the liked songs and the playlists, and must never cost them.
fn lenient_timings<'de, D: serde::Deserializer<'de>>(from: D) -> Result<Vec<LyricsTimed>, D::Error> {
    use serde_json::Value;
    let Value::Array(items) = Value::deserialize(from)? else { return Ok(Vec::new()) };
    let timed = items.into_iter().filter_map(|item| {
        let track = serde_json::from_value(item.get("track")?.clone()).ok()?;
        let number = |name: &str, rest: f32| item.get(name).and_then(Value::as_f64).map_or(rest, |n| n as f32);
        let timing = LyricsTiming { delay: number("delay", 0.), speed: number("speed", 1.) }.tidied();
        let online = item.get("online").and_then(Value::as_bool).unwrap_or(false);
        timing.is_set().then_some(LyricsTimed { track, online, delay: timing.delay, speed: timing.speed })
    });
    Ok(timed.collect())
}

impl Collections {
    /// How a track's lyrics are moved to fit it: its own, or the ones found
    /// `online`. At rest when the user never moved them.
    pub fn lyric_timing(&self, track: &crate::library::TrackKey, online: bool) -> LyricsTiming {
        self.lyric_timings
            .iter()
            .find(|timed| &timed.track == track && timed.online == online)
            .map_or_else(LyricsTiming::default, |timed| LyricsTiming { delay: timed.delay, speed: timed.speed })
    }

    /// Keep `timing` for those lyrics; at rest, keep nothing.
    pub fn set_lyric_timing(&mut self, track: crate::library::TrackKey, online: bool, timing: LyricsTiming) {
        let timing = timing.tidied();
        self.lyric_timings.retain(|timed| !(timed.track == track && timed.online == online));
        if timing.is_set() {
            self.lyric_timings.push(LyricsTimed { track, online, delay: timing.delay, speed: timing.speed });
        }
    }
}

/// Which lyrics to show for a track that may have them in two places.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LyricsChoice {
    /// The track's own, unless only the online ones are timed.
    #[default]
    Auto,
    /// The ones in the file or on its server.
    Provided,
    /// The ones found online.
    Online,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct LyricsPick {
    pub track: crate::library::TrackKey,
    pub choice: LyricsChoice,
}

/// The liked songs and playlists. After an error nothing is saved over the
/// file, unless it was `Broken` and has been set aside.
pub fn load_collections() -> Result<Collections> {
    load(&config_dir()?.join("collections.json"))
}

pub fn save_collections(collections: &Collections) -> Result<()> {
    let path = config_dir()?.join("collections.json");
    put(&path, &serde_json::to_string_pretty(collections)?)
}

/// What was played on this computer, or an empty record where that cannot be
/// read. Then nothing is saved over the file, and a damaged one is set aside,
/// which `unread_files` tells.
pub fn load_history() -> History {
    load_or_begin("history.json")
}

pub fn save_history(history: &History) -> Result<()> {
    let path = config_dir()?.join("history.json");
    put(&path, &serde_json::to_string(history)?)
}

pub fn new_id() -> String {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    format!("src-{nanos:x}")
}

/// The three folders sympHH keeps its files in, for a system that has its own
/// places for them, as a phone does. They are used as they are, with no folder
/// of ours added inside.
#[derive(Clone, Debug, PartialEq)]
pub struct Dirs {
    /// Settings, sources and what was listened to.
    pub config: PathBuf,
    /// What was fetched for good, such as dictionaries.
    pub data: PathBuf,
    /// What may be fetched again, such as covers and songs.
    pub cache: PathBuf,
}

pub(crate) static GIVEN: Given<Dirs> = Given::new();

/// Name the folders to keep files in, instead of the system's usual ones. The
/// phone app does this; the desktop program never does.
///
/// To be called once, before anything else of the engine is used. After a
/// late call what is asked for next comes from the new folders, but nothing
/// is moved into them, and paths already handed out are not rewritten: a
/// song's cover, for one, still names the folder there was.
pub fn set_dirs(dirs: Dirs) {
    GIVEN.set(dirs);
}

/// The folder that was given, or else ours inside the system's one, made if it
/// is not there yet.
fn folder(given: Option<PathBuf>, system: Option<PathBuf>, kind: &str) -> Result<PathBuf> {
    let dir = match given {
        Some(dir) => dir,
        None => system.with_context(|| format!("no {kind} directory on this system"))?.join("symphh"),
    };
    std::fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
    Ok(dir)
}

pub fn config_dir() -> Result<PathBuf> {
    folder(GIVEN.get().map(|dirs| dirs.config), dirs::config_dir(), "config")
}

/// Where sympHH keeps what it fetched for good, such as dictionaries: unlike
/// the cache, nothing here is expected to be cleared by anything else. It is
/// the folder for this computer only: on Windows the other one follows the
/// user from machine to machine, which hundreds of megabytes should not.
pub fn data_dir() -> Result<PathBuf> {
    folder(GIVEN.get().map(|dirs| dirs.data), dirs::data_local_dir(), "data")
}

pub fn cache_dir() -> Result<PathBuf> {
    folder(GIVEN.get().map(|dirs| dirs.cache), dirs::cache_dir(), "cache")
}

fn sources_file() -> Result<PathBuf> {
    Ok(config_dir()?.join("sources.json"))
}

/// The sources that were added. After an error nothing is saved over the
/// file, unless it was `Broken` and has been set aside.
pub fn load_sources() -> Result<Vec<SourceConfig>> {
    load(&sources_file()?)
}

pub fn save_sources(sources: &[SourceConfig]) -> Result<()> {
    let path = sources_file()?;
    put(&path, &serde_json::to_string_pretty(sources)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn folders_given_are_the_folders_used() {
        let root = std::env::temp_dir().join(format!("symphh-given-folders-{}", std::process::id()));
        let given = Dirs { config: root.join("config"), data: root.join("data"), cache: root.join("cache") };
        let held = GIVEN.hold();
        set_dirs(given.clone());
        for (used, wanted) in [(config_dir(), &given.config), (data_dir(), &given.data), (cache_dir(), &given.cache)] {
            let used = used.unwrap();
            assert_eq!(&used, wanted);
            assert!(used.is_dir(), "{} was not made", used.display());
        }
        drop(held);
        std::fs::remove_dir_all(&root).unwrap();
    }

    /// A track of a made-up source.
    fn key(id: &str) -> crate::library::TrackKey {
        crate::library::TrackKey { source_id: "s".into(), locator: crate::library::Locator::Subsonic(id.into()) }
    }

    #[test]
    fn a_songs_lyrics_keep_their_delay_and_speed() {
        let mut kept = Collections::default();
        let moved = LyricsTiming { delay: 0.3, speed: 1.05 };
        kept.set_lyric_timing(key("a"), true, moved);
        assert_eq!(kept.lyric_timing(&key("a"), true), moved);
        // The track's own lyrics are another text, with a timing of their own.
        assert_eq!(kept.lyric_timing(&key("a"), false), LyricsTiming::default());
        assert_eq!(kept.lyric_timing(&key("b"), true), LyricsTiming::default());
        kept.set_lyric_timing(key("a"), false, LyricsTiming { delay: -1., speed: 1. });
        assert_eq!((kept.lyric_timing(&key("a"), true), kept.lyric_timings.len()), (moved, 2));
        // It survives the file.
        let json = serde_json::to_string(&kept).unwrap();
        assert_eq!(serde_json::from_str::<Collections>(&json).unwrap(), kept);
        // Set again: still one entry for that text, with the new value.
        kept.set_lyric_timing(key("a"), true, LyricsTiming { delay: 2., speed: 1. });
        assert_eq!((kept.lyric_timing(&key("a"), true).delay, kept.lyric_timings.len()), (2., 2));
        // Back at rest, nothing is kept for it.
        kept.set_lyric_timing(key("a"), true, LyricsTiming::default());
        kept.set_lyric_timing(key("a"), false, LyricsTiming::default());
        assert!(kept.lyric_timings.is_empty());
    }

    #[test]
    fn odd_lyric_timings_never_cost_the_likes() {
        let track = serde_json::to_string(&key("a")).unwrap();
        let odd = [
            "7".to_string(),
            "\"none\"".to_string(),
            "null".to_string(),
            "{}".to_string(),
            "[7, null, {\"online\": true}, {\"track\": 3}]".to_string(),
            format!("[{{\"track\": {track}, \"online\": \"yes\", \"delay\": \"soon\", \"speed\": 0}}]"),
        ];
        for timings in odd {
            let json = format!("{{\"liked\": [{track}], \"lyric_timings\": {timings}}}");
            let kept: Collections = serde_json::from_str(&json).unwrap_or_else(|err| panic!("{timings}: {err}"));
            assert_eq!(kept.liked, vec![key("a")], "{timings}");
            assert!(kept.lyric_timings.is_empty(), "{timings}");
        }
        // What can be made out of an entry is kept, brought into range.
        let json = format!(
            "{{\"lyric_timings\": [{{\"track\": {track}, \"online\": true, \"delay\": 99, \"speed\": 0}}, \
             {{\"track\": {track}, \"delay\": 0.5, \"later\": \"field\"}}]}}"
        );
        let kept: Collections = serde_json::from_str(&json).unwrap();
        assert_eq!(kept.lyric_timing(&key("a"), true), LyricsTiming { delay: 10., speed: 1. });
        assert_eq!(kept.lyric_timing(&key("a"), false), LyricsTiming { delay: 0.5, speed: 1. });
    }


    #[test]
    fn settings_tolerate_missing_and_unknown_fields() {
        let s: Settings = serde_json::from_str(r#"{"theme":"dark","future":1}"#).unwrap();
        assert_eq!(s, Settings { theme: ThemeChoice::Dark, ..Settings::default() });
        let round: Settings = serde_json::from_str(&serde_json::to_string(&s).unwrap()).unwrap();
        assert_eq!(round, s);
    }

    /// Runs `test` with a settings folder of its own, empty at first.
    fn in_a_folder(name: &str, test: impl FnOnce(&Path)) {
        let root = std::env::temp_dir().join(format!("symphh-{name}-{}", std::process::id()));
        let _held = GIVEN.hold();
        let _ = std::fs::remove_dir_all(&root);
        set_dirs(Dirs { config: root.join("config"), data: root.join("data"), cache: root.join("cache") });
        // Checked before anything is written, so that it is never the user's own.
        let dir = config_dir().unwrap();
        assert_eq!(dir, root.join("config"));
        test(&dir);
        std::fs::remove_dir_all(&root).unwrap();
    }

    /// The names in a folder, in order.
    fn names(dir: &Path) -> Vec<String> {
        let entries = std::fs::read_dir(dir).unwrap().map(|entry| entry.unwrap().file_name().into_string().unwrap());
        let mut names: Vec<String> = entries.collect();
        names.sort();
        names
    }

    /// Settings with one choice in each group that this version does not know.
    const PARTLY_ODD: &str = r#"{"theme":"dark","visualizer":"tunnel","scrobble":false,"palette":"blue",
        "dictionaries_wanted":["sudachi","klingon"],"visual_layout":{"ring":"left","cover":"behind","lyric_lines":5},
        "playback":{"crossfade":4.0,"repeat":"thrice","seek_step":30,"levelling_preamp":99,
            "effects":{"preamp":-3.0,"mono":"maybe","eq_on":true,"eq":[1,2,3],"parametric":true,
                "surround":{"level":"deafening","lfe":true},
                "bands":[{"shape":"notch","hz":50.0},{"hz":100.0,"gain":2.0}]}}}"#;

    #[test]
    fn a_choice_this_version_does_not_know_costs_only_itself() {
        in_a_folder("odd-settings", |dir| {
            let file = dir.join("settings.json");
            std::fs::write(&file, PARTLY_ODD).unwrap();
            #[cfg(unix)]
            std::fs::set_permissions(&file, std::os::unix::fs::PermissionsExt::from_mode(0o600)).unwrap();
            let read = load_settings();
            let mut wanted = Settings {
                theme: ThemeChoice::Dark,
                scrobble: false,
                dictionaries_wanted: vec![Dictionary::Sudachi],
                visual_layout: VisualLayout { ring: Across::Left, lyric_lines: 5, ..VisualLayout::default() },
                playback: Playback { crossfade: 4., seek_step: 30, levelling_preamp: 15., ..Playback::default() },
                ..Settings::default()
            };
            let effects = &mut wanted.playback.effects;
            (effects.preamp, effects.eq_on, effects.parametric, effects.surround.lfe) = (-3., true, true, true);
            effects.bands = vec![crate::equaliser::Band::peak(100., 2., 1.)];
            assert_eq!(read, wanted);
            // The file as it was is kept beside it, once, for as often as it is read.
            load_settings();
            assert_eq!(names(dir), ["settings.json", "settings.json.broken"]);
            assert_eq!(std::fs::read_to_string(dir.join("settings.json.broken")).unwrap(), PARTLY_ODD);
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt as _;
                let mode = std::fs::metadata(dir.join("settings.json.broken")).unwrap().permissions().mode();
                assert_eq!(mode & 0o777, 0o600, "it is as private as it was");
            }
            // What was read is saved as ever.
            save_settings(&read).unwrap();
            assert_eq!(load_settings(), read);
            assert_eq!(names(dir), ["settings.json", "settings.json.broken"]);
        });
    }

    #[test]
    fn a_file_with_no_settings_in_it_is_set_aside_and_never_an_older_one_lost() {
        in_a_folder("no-settings", |dir| {
            assert_eq!(load_settings(), Settings::default());
            assert_eq!(names(dir), [""; 0], "a missing file is nothing to set aside");
            let texts: [&[u8]; 6] =
                [b"", br#"{"theme":"dark","palette":12"#, b"null", b"[]", br#"["dark"]"#, b"{\"theme\":\"\xff\"}"];
            for text in texts {
                std::fs::write(dir.join("settings.json"), text).unwrap();
                assert_eq!(load_settings(), Settings::default(), "{text:?}");
                assert!(!dir.join("settings.json").exists(), "{text:?}");
            }
            let kept: Vec<Vec<u8>> = names(dir).iter().map(|name| std::fs::read(dir.join(name)).unwrap()).collect();
            assert_eq!(names(dir)[..2], ["settings.json.broken", "settings.json.broken-2"]);
            assert_eq!(kept, texts);
            save_settings(&Settings::default()).unwrap();
        });
    }

    #[test]
    fn settings_of_a_later_version_are_read_and_nothing_is_set_aside() {
        in_a_folder("later-settings", |dir| {
            let later = r#"{"theme":"dark","future":{"a":1},"playback":{"speed":1.5,"warp":[2],"effects":{"mono":true,"echo":3}}}"#;
            std::fs::write(dir.join("settings.json"), later).unwrap();
            let read = load_settings();
            assert_eq!((read.theme, read.playback.speed, read.playback.effects.mono), (ThemeChoice::Dark, 1.5, true));
            assert_eq!(names(dir), ["settings.json"]);
        });
    }

    #[test]
    fn nothing_is_saved_over_a_file_that_could_not_be_read() {
        in_a_folder("unread", |dir| {
            let files = ["settings.json", "collections.json", "sources.json", "session.json", "history.json"]
                .map(|name| dir.join(name));
            // A folder in its place cannot be read, no more than a file on a failing disk.
            for file in &files {
                std::fs::create_dir(file).unwrap();
            }
            assert_eq!(load_settings(), Settings::default());
            assert!(load_collections().is_err() && load_sources().is_err());
            assert!(load_session().queue.is_empty() && load_history().played.is_empty());
            // It is well again, but what is saved now does not come out of it.
            for file in &files {
                std::fs::remove_dir(file).unwrap();
                std::fs::write(file, "mine").unwrap();
            }
            let saved = [
                save_settings(&Settings::default()),
                save_collections(&Collections::default()),
                save_sources(&[]),
                save_session(&Session::default()),
                save_history(&History::default()),
            ];
            for (file, saved) in files.iter().zip(saved) {
                let err = format!("{:#}", saved.expect_err("it is not saved over"));
                assert!(err.contains(&*file.to_string_lossy()), "{err}");
                assert_eq!(std::fs::read_to_string(file).unwrap(), "mine");
            }
        });
    }

    #[test]
    fn a_damaged_list_is_not_saved_over_and_its_contents_are_not_told() {
        in_a_folder("damaged-lists", |dir| {
            let odd = r#"[{"id":"a","kind":{"type":"local","path":"/m"},"enabled":"https://me:hush@m.example"}]"#;
            for text in [odd, "", "[{", "null"] {
                std::fs::write(dir.join("sources.json"), text).unwrap();
                let err = format!("{:#}", load_sources().unwrap_err());
                assert!(!err.contains("hush"), "{err}");
                assert!(save_sources(&[]).is_err(), "{text:?}");
                assert_eq!(std::fs::read_to_string(dir.join("sources.json")).unwrap(), text);
                std::fs::write(dir.join("collections.json"), text).unwrap();
                assert!(load_collections().is_err(), "{text:?}");
                assert!(save_collections(&Collections::default()).is_err(), "{text:?}");
                assert_eq!(std::fs::read_to_string(dir.join("collections.json")).unwrap(), text);
            }
            // Out of the way, a new one can be saved.
            let err = load_sources().unwrap_err();
            let broken = err.downcast_ref::<Broken>().expect("it says that the file is at fault");
            assert_eq!(broken.path, dir.join("sources.json"));
            assert_eq!(set_aside(&broken.path).unwrap(), dir.join("sources.json.broken"));
            assert_eq!(load_sources().unwrap(), []);
            let mine = [SourceConfig::new("a".into(), SourceKind::Local { path: "/m".into() })];
            for _ in 0..2 {
                save_sources(&mine).unwrap();
            }
            assert_eq!(load_sources().unwrap(), mine);
            // So it can when the app has moved it by its own means.
            std::fs::rename(dir.join("collections.json"), dir.join("elsewhere")).unwrap();
            for _ in 0..2 {
                save_collections(&Collections::default()).unwrap();
            }
        });
    }

    #[test]
    fn a_damaged_queue_or_play_record_is_kept() {
        in_a_folder("damaged-records", |dir| {
            for name in ["session.json", "history.json"] {
                let file = dir.join(name);
                for (nth, damaged) in ["", "{", "[1, 2]", r#"{"played": "yes", "queue": "no"}"#].into_iter().enumerate() {
                    std::fs::write(&file, damaged).unwrap();
                    let empty = match name {
                        "session.json" => load_session().elapsed == 0,
                        _ => load_history().played.is_empty(),
                    };
                    assert!(empty, "{name}: {damaged:?}");
                    let ending = if nth == 0 { String::new() } else { format!("-{}", nth + 1) };
                    let kept = dir.join(format!("{name}.broken{ending}"));
                    assert_eq!(std::fs::read_to_string(kept).unwrap(), damaged, "{name}");
                    // A new one can be saved in its place, and is read again.
                    let mut history = History::default();
                    history.record(&key("a"), 100);
                    save_history(&history).unwrap();
                    save_session(&Session { elapsed: 7, ..Session::default() }).unwrap();
                    assert_eq!((load_history(), load_session().elapsed), (history, 7));
                }
            }
            assert_eq!(names(dir).len(), 2 + 2 * 4);
        });
    }

    /// What `unread_files` tells of those in `dir`, by their names there.
    fn told(dir: &Path) -> Vec<(String, bool, Option<String>)> {
        let name = |path: &Path| path.strip_prefix(dir).unwrap().to_str().unwrap().to_string();
        let of_ours = unread_files().into_iter().filter(|unread| unread.path.starts_with(dir));
        of_ours.map(|unread| (name(&unread.path), unread.partly, unread.kept.ok().map(|kept| name(&kept)))).collect()
    }

    #[test]
    fn a_file_that_could_not_be_read_is_told_of_once() {
        in_a_folder("told", |dir| {
            let load_all = || {
                // The apps read the settings more than once as they start.
                load_settings();
                load_settings();
                load_session();
                load_history();
            };
            // None there yet, and all well: nothing to tell.
            for _ in 0..2 {
                load_all();
                assert_eq!(told(dir), []);
                save_settings(&Settings::default()).unwrap();
                save_session(&Session::default()).unwrap();
                save_history(&History::default()).unwrap();
            }
            let kept = |name: &str| Some(format!("{name}.broken"));
            let all = ["settings.json", "session.json", "history.json"];
            for name in all {
                std::fs::write(dir.join(name), "{\"odd").unwrap();
            }
            load_all();
            assert_eq!(told(dir), all.map(|name| (name.to_string(), false, kept(name))));
            assert_eq!(told(dir), [], "it has been told");
            // Some of the settings are in use, and the file is still there.
            std::fs::write(dir.join("settings.json"), PARTLY_ODD).unwrap();
            load_all();
            assert_eq!(told(dir), [("settings.json".into(), true, Some("settings.json.broken-2".into()))]);
            // The disk would not give them: they are where they were, and it says why.
            for name in all {
                let _ = std::fs::remove_file(dir.join(name));
                std::fs::create_dir(dir.join(name)).unwrap();
            }
            load_all();
            let unread: Vec<Unread> = unread_files().into_iter().filter(|unread| unread.path.starts_with(dir)).collect();
            assert_eq!(unread.len(), 3);
            for (unread, name) in unread.into_iter().zip(all) {
                let why = unread.kept.unwrap_err();
                assert!(unread.path == dir.join(name) && why.contains(name) && !unread.partly, "{why}");
            }
        });
    }

    #[test]
    fn a_file_set_aside_keeps_its_contents_and_who_may_read_it() {
        in_a_folder("aside", |dir| {
            let file = dir.join("sources.json");
            for (text, ending) in [("one", "broken"), ("two", "broken-2"), ("two", "broken-3")] {
                std::fs::write(&file, text).unwrap();
                #[cfg(unix)]
                std::fs::set_permissions(&file, std::os::unix::fs::PermissionsExt::from_mode(0o600)).unwrap();
                let kept = set_aside(&file).unwrap();
                assert_eq!(kept, dir.join(format!("sources.json.{ending}")));
                assert_eq!(std::fs::read_to_string(&kept).unwrap(), text);
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt as _;
                    assert_eq!(std::fs::metadata(&kept).unwrap().permissions().mode() & 0o777, 0o600);
                }
            }
            assert_eq!(std::fs::read_to_string(dir.join("sources.json.broken")).unwrap(), "one");
            assert!(set_aside(&file).is_err(), "there is none any more");
        });
    }

    #[test]
    fn settings_tell_whether_anything_was_left_out() {
        for whole in ["{}", r#"{"theme":"dark","future":1}"#, r#"{"interface_size":"big","streaming_format":"ogg"}"#] {
            let read = settings_from(whole);
            assert_eq!(read, (serde_json::from_str(whole).unwrap(), false), "{whole}");
        }
        let (read, left_out) = settings_from(PARTLY_ODD);
        assert!(left_out);
        assert_eq!((read.theme, read.visualizer), (ThemeChoice::Dark, Visualizer::default()));
        for none in ["", "null", "[]", "7", r#"{"theme":"dark""#] {
            assert_eq!(settings_from(none), (Settings::default(), true), "{none:?}");
        }
        // A number that is none was written as nothing.
        let (read, left_out) = settings_from(r#"{"theme":"dark","playback":{"speed":null,"crossfade":2,"effects":null}}"#);
        assert!(left_out);
        assert_eq!((read.theme, read.playback), (ThemeChoice::Dark, Playback { crossfade: 2., ..Playback::default() }));
    }

    #[test]
    fn an_odd_value_under_a_name_the_defaults_do_not_have_costs_only_itself() {
        #[derive(Debug, Default, PartialEq, Serialize, Deserialize)]
        #[serde(default)]
        struct Saved {
            by_name: std::collections::BTreeMap<String, u32>,
            last: u32,
            #[serde(skip_serializing_if = "Option::is_none")]
            place: Option<u32>,
            zoom: u32,
        }
        let written = serde_json::json!({"by_name": {"a": "loud", "b": 2}, "last": 3, "place": "left", "zoom": 4});
        let defaults = serde_json::to_value(Saved::default()).unwrap();
        let read = as_far_as_it_reads(&defaults, &written, &|value| Saved::deserialize(value).is_ok());
        let wanted = Saved { by_name: [("b".to_string(), 2)].into(), last: 3, place: None, zoom: 4 };
        assert_eq!(Saved::deserialize(&read).unwrap(), wanted);
    }

    #[test]
    fn servers_are_told_what_plays_until_that_is_turned_off() {
        let before: Settings = serde_json::from_str(r#"{"theme":"dark","auto_fetch":false}"#).unwrap();
        assert!(before.scrobble, "settings from before there was a switch");
        let off = Settings { scrobble: false, ..before };
        let read: Settings = serde_json::from_str(&serde_json::to_string(&off).unwrap()).unwrap();
        assert!(!read.scrobble);
    }

    #[test]
    fn one_odd_setting_never_costs_the_others() {
        // The list of Home's sections, edited by hand or written by a later version.
        for home in [r#"[{"section":"explore"}]"#, r#"["explore"]"#, r#""all""#, r#"[{"section":7,"on":"yes"}]"#, "null", "{}"] {
            let read: Settings = serde_json::from_str(&format!(r#"{{"theme":"dark","home":{home}}}"#))
                .unwrap_or_else(|err| panic!("{home}: {err}"));
            assert_eq!(read.theme, ThemeChoice::Dark, "{home}");
        }
        let read: Settings =
            serde_json::from_str(r#"{"home":[{"section":"explore"},3,{"section":"artists","on":false},{"on":true}]}"#).unwrap();
        let kept: Vec<(&str, bool)> = read.home.iter().map(|item| (item.section.as_str(), item.on)).collect();
        assert_eq!(kept, [("explore", true), ("artists", false)], "what can be read is, shown unless it says not");
        // The interface's size, written as someone might.
        for (written, size) in [(r#""big""#, 100), (r#""90%""#, 90), ("80", 80), ("null", 100), ("-5", 100), ("90.0", 90), ("[80]", 100)] {
            let read: Settings = serde_json::from_str(&format!(r#"{{"theme":"dark","interface_size":{written}}}"#))
                .unwrap_or_else(|err| panic!("{written}: {err}"));
            assert_eq!((read.theme, read.interface_size), (ThemeChoice::Dark, size), "{written}");
        }
        // The streaming bitrate: the nearest of the eight, the lower one of two as near, and 160 for what is no number.
        for (written, kbps) in
            [("150", 160), (r#""160""#, 160), ("0", 64), ("9999", 320), ("null", 160), ("[64]", 160), ("144", 128), ("224", 224)]
        {
            let read: Settings = serde_json::from_str(&format!(r#"{{"theme":"dark","streaming_bitrate":{written}}}"#))
                .unwrap_or_else(|err| panic!("{written}: {err}"));
            assert_eq!((read.theme, read.streaming_bitrate), (ThemeChoice::Dark, kbps), "{written}");
        }
        // A streaming format this version does not know is Original.
        for written in [r#""ogg""#, "7", "null"] {
            let read: Settings = serde_json::from_str(&format!(r#"{{"theme":"dark","streaming_format":{written}}}"#))
                .unwrap_or_else(|err| panic!("{written}: {err}"));
            assert_eq!((read.theme, read.streaming_format), (ThemeChoice::Dark, StreamingFormat::Original), "{written}");
        }
    }

    #[test]
    fn settings_from_before_fetch_originals() {
        let read: Settings = serde_json::from_str("{}").unwrap();
        assert_eq!((read.streaming_format, read.streaming_bitrate), (StreamingFormat::Original, 160));
        assert_eq!(read.conversion(), None);
    }

    #[test]
    fn a_streaming_choice_is_remembered() {
        use crate::sources::{Codec, Conversion};
        for (format, codec) in
            [(StreamingFormat::Opus, Codec::Opus), (StreamingFormat::Aac, Codec::Aac), (StreamingFormat::Mp3, Codec::Mp3)]
        {
            let chosen = Settings { streaming_format: format, streaming_bitrate: 224, ..Settings::default() };
            let read: Settings = serde_json::from_str(&serde_json::to_string(&chosen).unwrap()).unwrap();
            assert_eq!(read.conversion(), Some(Conversion { codec, kbps: 224 }), "{format:?}");
        }
        // Under Original the bitrate is kept for when another format is chosen again.
        let original = Settings { streaming_bitrate: 224, ..Settings::default() };
        let read: Settings = serde_json::from_str(&serde_json::to_string(&original).unwrap()).unwrap();
        assert_eq!((read.conversion(), read.streaming_bitrate), (None, 224));
    }

    #[test]
    fn settings_from_before_have_the_cover_on_top() {
        let before: Settings = serde_json::from_str(r#"{"player_panel":"lyrics"}"#).unwrap();
        assert_eq!((before.player_layout, before.player_names), (PlayerLayout::Stacked, false));
        let chosen: Settings = serde_json::from_str(r#"{"player_layout":"beside","player_names":true}"#).unwrap();
        assert_eq!((chosen.player_layout, chosen.player_names), (PlayerLayout::Beside, true));
    }

    #[test]
    fn the_interface_is_full_size_unless_a_known_size_is_chosen() {
        let size = |percent: u32| Settings { interface_size: percent, ..Settings::default() }.interface_scale();
        assert_eq!(Settings::default().interface_size, 100);
        assert_eq!(size(100), None);
        assert_eq!((size(80), size(90), size(110), size(125)), (Some(0.8), Some(0.9), Some(1.1), Some(1.25)));
        // A file edited by hand, or damaged.
        assert_eq!((size(0), size(37), size(200)), (None, None, None));
        let before: Settings = serde_json::from_str(r#"{"theme":"dark"}"#).unwrap();
        assert_eq!(before.interface_size, 100, "settings saved before this choice existed");
        assert_eq!(INTERFACE_SIZES, [80, 90, 100, 110, 125]);
    }

    #[test]
    fn the_visualiser_is_multicoloured_until_turned_off() {
        let before: Settings = serde_json::from_str(r#"{"visualizer":"ring"}"#).unwrap();
        assert!(before.visual_gradient, "settings saved before this choice existed");
        let off = Settings { visual_gradient: false, ..Settings::default() };
        let read: Settings = serde_json::from_str(&serde_json::to_string(&off).unwrap()).unwrap();
        assert!(!read.visual_gradient);
    }

    #[test]
    fn settings_from_before_dictionaries_ask_which_to_get() {
        let before: Settings = serde_json::from_str(r#"{"theme":"dark","furigana":true}"#).unwrap();
        assert_eq!((before.japanese_dictionary, before.dictionary_asked), (None, false));
        assert!(before.dictionaries_wanted.is_empty());
        let chosen = Settings {
            japanese_dictionary: Some(Dictionary::Sudachi),
            dictionaries_wanted: vec![Dictionary::Ipadic, Dictionary::Sudachi],
            dictionary_asked: true,
            ..Settings::default()
        };
        let read: Settings = serde_json::from_str(&serde_json::to_string(&chosen).unwrap()).unwrap();
        assert_eq!(read, chosen);
    }

    #[test]
    fn the_ring_styles_stand_still_until_told_to_turn() {
        assert!(!Settings::default().visual_rotate);
        let before: Settings = serde_json::from_str(r#"{"visualizer":"ring"}"#).unwrap();
        assert!(!before.visual_rotate, "settings saved before this choice existed");
        let on = Settings { visual_rotate: true, ..Settings::default() };
        let read: Settings = serde_json::from_str(&serde_json::to_string(&on).unwrap()).unwrap();
        assert!(read.visual_rotate);
    }

    #[test]
    fn the_visualiser_starts_as_a_ring_but_keeps_a_saved_choice() {
        assert_eq!(Settings::default().visualizer, Visualizer::Ring);
        let unset: Settings = serde_json::from_str(r#"{"theme":"dark"}"#).unwrap();
        assert_eq!(unset.visualizer, Visualizer::Ring);
        let chosen: Settings = serde_json::from_str(r#"{"visualizer":"bars"}"#).unwrap();
        assert_eq!(chosen.visualizer, Visualizer::Bars);
    }

    #[test]
    fn the_visualiser_page_starts_in_the_layout_it_always_had() {
        let before: Settings = serde_json::from_str(r#"{"visualizer":"line","visual_lyrics":true}"#).unwrap();
        assert_eq!(before.visual_layout, VisualLayout::default(), "settings saved before there was a choice");
        let layout = VisualLayout::default();
        assert_eq!((layout.ring, layout.cover), (Across::Centre, Across::Right));
        assert_eq!((layout.lyrics, layout.lines()), (LyricPlace::Below, 1));
    }

    #[test]
    fn the_visualiser_layout_is_remembered() {
        let layout =
            VisualLayout { ring: Across::Left, cover: Across::Centre, lyrics: LyricPlace::Right, lyric_lines: 5 };
        let saved = Settings { visual_layout: layout, ..Settings::default() };
        let read: Settings = serde_json::from_str(&serde_json::to_string(&saved).unwrap()).unwrap();
        assert_eq!(read, saved);
    }

    #[test]
    fn the_backdrop_leaves_a_black_theme_black() {
        let with = |theme, visual_backdrop| Settings { theme, visual_backdrop, ..Settings::default() }.backdrop();
        assert!(with(ThemeChoice::Dark, None) && with(ThemeChoice::System, None));
        assert!(!with(ThemeChoice::Black, None));
        assert!(with(ThemeChoice::Black, Some(true)), "unless it is asked for");
        assert!(!with(ThemeChoice::Dark, Some(false)));
    }

    #[test]
    fn lyric_lines_always_have_a_middle_one() {
        let lines = |lyric_lines| VisualLayout { lyric_lines, ..VisualLayout::default() }.lines();
        assert_eq!([0, 1, 2, 3, 4, 5, 6, 7, 200].map(lines), [1, 1, 1, 3, 3, 5, 5, 7, 7]);
    }

    #[test]
    fn resetting_the_visualiser_layout_leaves_the_rest_alone() {
        let mut settings = Settings {
            visualizer: Visualizer::Line,
            visual_gradient: false,
            visual_logo: false,
            visual_translation: true,
            visual_lyrics: false,
            visual_layout: VisualLayout { ring: Across::Left, lyric_lines: 7, ..VisualLayout::default() },
            ..Settings::default()
        };
        assert!(!settings.visual_layout_is_default());
        settings.reset_visual_layout();
        assert!(settings.visual_layout_is_default());
        assert_eq!(
            settings,
            Settings {
                visualizer: Visualizer::Line,
                visual_gradient: false,
                visual_logo: false,
                visual_translation: true,
                ..Settings::default()
            },
        );
    }

    #[test]
    fn the_progress_bar_is_animated_until_turned_off() {
        let before: Settings = serde_json::from_str(r#"{"wavy_seek":false}"#).unwrap();
        assert!(before.animate_progress, "settings saved before this choice existed");
        let off = Settings { animate_progress: false, ..Settings::default() };
        let read: Settings = serde_json::from_str(&serde_json::to_string(&off).unwrap()).unwrap();
        assert!(!read.animate_progress);
    }

    #[test]
    fn collections_round_trip_as_json() {
        use crate::library::{Locator, TrackKey};
        let key = |id: &str| TrackKey { source_id: "s".into(), locator: Locator::Subsonic(id.into()) };
        let collections = Collections {
            liked: vec![key("a")],
            playlists: vec![Playlist { id: "p1".into(), name: "Road trip".into(), tracks: vec![key("a"), key("b")] }],
            lyrics: vec![LyricsPick { track: key("b"), choice: LyricsChoice::Online }],
            lyric_timings: vec![LyricsTimed { track: key("b"), online: true, delay: -0.4, speed: 1.02 }],
        };
        let json = serde_json::to_string(&collections).unwrap();
        assert_eq!(serde_json::from_str::<Collections>(&json).unwrap(), collections);
        assert_eq!(serde_json::from_str::<Collections>("{}").unwrap(), Collections::default());
    }

    #[test]
    fn sources_round_trip_as_json() {
        let sources = vec![
            SourceConfig::new("a".into(), SourceKind::Local { path: "/music".into() }),
            SourceConfig {
                id: "b".into(),
                kind: SourceKind::Subsonic { url: "https://m.example".into(), username: "alice".into() },
                enabled: false,
                hidden_libraries: vec!["2".into()],
            },
        ];
        let json = serde_json::to_string(&sources).unwrap();
        assert!(json.contains(r#""type":"subsonic""#));
        assert_eq!(serde_json::from_str::<Vec<SourceConfig>>(&json).unwrap(), sources);
    }

    #[test]
    fn sources_saved_before_the_switch_existed_are_on() {
        let json = r#"[{"id":"a","kind":{"type":"local","path":"/music"}}]"#;
        let sources: Vec<SourceConfig> = serde_json::from_str(json).unwrap();
        assert!(sources[0].enabled);
        assert!(sources[0].hidden_libraries.is_empty(), "nor is any library left out");
    }

    #[test]
    fn a_servers_host_is_its_address_without_scheme_or_path() {
        let server = |url: &str| {
            SourceConfig::new("s".into(), SourceKind::Subsonic { url: url.into(), username: "me".into() })
        };
        assert_eq!(server("https://music.example.org").host().as_deref(), Some("music.example.org"));
        assert_eq!(server("http://192.168.1.5:4533/navidrome").host().as_deref(), Some("192.168.1.5:4533"));
        assert_eq!(
            server("https://me:secret@music.example.org:4533/x").host().as_deref(),
            Some("music.example.org:4533"),
            "a sign-in in the address is not shown"
        );
        let folder = SourceConfig::new("f".into(), SourceKind::Local { path: "/music".into() });
        assert_eq!(folder.host(), None);
    }

    /// A song with these ReplayGain tags.
    fn tagged(gain_track: Option<f32>, gain_album: Option<f32>) -> Track {
        Track {
            source_id: "s".into(),
            locator: crate::library::Locator::Subsonic("a".into()),
            title: String::new(),
            artist: String::new(),
            album: String::new(),
            album_artist: String::new(),
            disc: 1,
            number: 1,
            secs: 60,
            added: 0,
            cover: None,
            cover_id: None,
            bitrate: None,
            format: None,
            bit_depth: None,
            sample_rate: None,
            gain_track,
            gain_album,
            year: None,
        }
    }

    #[test]
    fn levelling_follows_the_mode_the_data_and_both_levels() {
        let playback = |levelling, levelling_preamp, unlevelled_gain| Playback {
            levelling,
            levelling_preamp,
            unlevelled_gain,
            ..Playback::default()
        };
        let both = tagged(Some(-6.5), Some(-4.0));
        let of = |playback: Playback, track: &Track| {
            let Levelled { db, data, by } = playback.levelling_of(track);
            assert_eq!(by, playback.levelling);
            (db, data)
        };
        assert_eq!(of(playback(Levelling::Off, 3., 0.), &both), (0., true));
        assert_eq!(of(playback(Levelling::Track, 3., 0.), &both), (-3.5, true));
        assert_eq!(of(playback(Levelling::Album, 3., 0.), &both), (-1.0, true));
        // The other kind stands in for a missing one.
        let album_only = tagged(None, Some(-4.0));
        assert_eq!(of(playback(Levelling::Track, 0., 0.), &album_only), (-4.0, true));
        let track_only = tagged(Some(-6.5), None);
        assert_eq!(of(playback(Levelling::Album, 0., 0.), &track_only), (-6.5, true));
        let bare = tagged(None, None);
        assert_eq!(of(playback(Levelling::Track, 3., -6.), &bare), (-6., false));
        assert_eq!(of(playback(Levelling::Off, 3., -6.), &bare), (0., false));
        // A tag is kept within -18 to +12, and the pre-amp comes after.
        assert_eq!(of(playback(Levelling::Track, 0., 0.), &tagged(Some(-30.), None)).0, -18.);
        assert_eq!(of(playback(Levelling::Track, 3., 0.), &tagged(Some(30.), None)).0, 15.);
        // Both levels are read within range.
        assert_eq!(of(playback(Levelling::Track, 99., 0.), &both).0, -6.5 + 15.);
        assert_eq!(of(playback(Levelling::Track, f32::NAN, 0.), &both).0, -6.5);
        assert_eq!(of(playback(Levelling::Track, 0., -99.), &bare).0, -15.);
        assert_eq!(of(playback(Levelling::Track, 0., f32::NAN), &bare).0, 0.);
    }

    #[test]
    fn settings_from_before_load_with_both_levels_at_rest() {
        let settings: Settings = serde_json::from_str(r#"{"playback":{"levelling":"track"}}"#).unwrap();
        let playback = settings.playback.tidied();
        assert_eq!(playback.levelling, Levelling::Track);
        assert_eq!((playback.levelling_preamp, playback.unlevelled_gain), (0., 0.));
        assert_eq!(playback.effects.resampling, crate::resample::Resampling::default());
        assert_eq!(playback.effects.surround, crate::channels::Surround::default());
        assert_eq!((playback.effects.width, playback.effects.bass, playback.effects.treble), (1., 0., 0.));
        assert!(playback.keep_pitch && !playback.album_in_order_only);
        assert_eq!(playback.semitones, 0.);
    }

    #[test]
    fn a_speed_out_of_range_is_brought_into_it() {
        for (set, read) in [("0", SLOWEST), ("-1", SLOWEST), ("1e30", FASTEST), ("1.25", 1.25), ("1e999", 1.)] {
            let playback = settings_from(&format!(r#"{{"playback":{{"speed":{set}}}}}"#)).0.playback;
            assert_eq!(playback.speed, read, "{set}");
        }
        assert_eq!(Playback { speed: f32::NAN, ..Playback::default() }.tidied().speed, 1.);
    }

    #[test]
    fn the_key_is_saved_and_brought_into_range() {
        let playback = Playback { semitones: -2.5, ..Playback::default() };
        let text = serde_json::to_string(&Settings { playback: playback.clone(), ..Settings::default() }).unwrap();
        assert!(text.contains(r#""semitones":-2.5"#), "{text}");
        assert_eq!(serde_json::from_str::<Settings>(&text).unwrap().playback.tidied(), playback);
        assert_eq!(playback.reset(None).0.semitones, 0.);
        for (set, read) in [("40", 6.), ("-40", -6.), ("1.3", 1.5), ("1e999", 0.)] {
            let text = format!(r#"{{"playback":{{"semitones":{set}}}}}"#);
            assert_eq!(settings_from(&text).0.playback.tidied().semitones, read, "{set}");
        }
        assert_eq!(Playback { semitones: f32::NAN, ..Playback::default() }.tidied().semitones, 0.);
    }

    #[test]
    fn albums_out_of_order_can_be_levelled_song_by_song() {
        let track = tagged(Some(-6.5), Some(-4.0));
        let playback = |levelling, album_in_order_only| Playback { levelling, album_in_order_only, ..Playback::default() };
        // Switched off, and for the other modes, the order does not count.
        for (levelling, switched) in
            [(Levelling::Album, false), (Levelling::Track, true), (Levelling::Off, true), (Levelling::Off, false)]
        {
            let playback = playback(levelling, switched);
            assert_eq!(playback.levelling_in(&track, false), playback.levelling_of(&track));
            assert_eq!([true, false].map(|in_order| playback.levelling_for(in_order)), [levelling; 2]);
        }
        let playback = playback(Levelling::Album, true);
        assert_eq!(playback.levelling_in(&track, true), Levelled { db: -4., data: true, by: Levelling::Album });
        assert_eq!(playback.levelling_in(&track, false), Levelled { db: -6.5, data: true, by: Levelling::Track });
        // The album's data still stands in for a song that has none of its own.
        assert_eq!(playback.levelling_in(&tagged(None, Some(-4.)), false).db, -4.);
        // It is saved with the others, and goes with them in a reset.
        let text = serde_json::to_string(&Settings { playback: playback.clone(), ..Settings::default() }).unwrap();
        assert!(text.contains(r#""album_in_order_only":true"#), "{text}");
        assert_eq!(serde_json::from_str::<Settings>(&text).unwrap().playback, playback);
        assert!(!playback.reset(None).0.album_in_order_only);
    }

    #[test]
    fn a_reset_puts_playback_back_and_an_undo_brings_it_again() {
        let mut mine = Playback {
            levelling: Levelling::Album,
            levelling_preamp: 3.,
            crossfade: 4.,
            speed: 1.25,
            keep_pitch: false,
            gapless: false,
            repeat: Repeat::All,
            seek_step: 30,
            ..Playback::default()
        };
        mine.effects.eq_on = true;
        mine.effects.eq[3] = 6.;
        mine.effects.surround.lfe = true;
        (mine.effects.width, mine.effects.bass, mine.effects.treble) = (1.5, 3., -2.);
        // A click on Reset: everything as it came, and what was is kept.
        let (now, kept) = mine.reset(None);
        assert_eq!(now, Playback::default());
        assert_eq!(kept.as_ref(), Some(&mine));
        // A click on Undo: what was, and nothing more to undo.
        let (now, kept) = now.reset(kept);
        assert_eq!(now, mine);
        assert_eq!(kept, None);
    }

    #[test]
    fn settings_out_of_range_are_tidied_on_load() {
        let json = r#"{"playback":{"levelling_preamp":99,"unlevelled_gain":-40,
            "effects":{"resampling":{"cutoff":5.0},"width":7,"bass":40,"treble":-40}}}"#;
        let playback = serde_json::from_str::<Settings>(json).unwrap().playback.tidied();
        assert_eq!(playback.levelling_preamp, 15.);
        assert_eq!(playback.unlevelled_gain, -15.);
        assert_eq!(playback.effects.resampling.cutoff, Some(0.99));
        assert_eq!((playback.effects.width, playback.effects.bass, playback.effects.treble), (2., 12., -12.));
        assert!(!playback.effects.eq_on);
        assert!(playback.gapless);
    }
}
