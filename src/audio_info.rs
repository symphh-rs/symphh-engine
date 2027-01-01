//! The words of the Audio info panel: what each stage of the sound's way out
//! says, and what is changing the sound. Plain text worked out from the
//! song, the settings and what the player reports, apart from the drawing.

use crate::channels::{Crossfeed, Plan, paired, plan};
use crate::config::{Levelled, Levelling, Playback};
use crate::library::Track;
use crate::equaliser::Band;
use crate::player::{EQ_PRESETS, Snapshot, band_runs};
use crate::resample::Quality;
use crate::sources::{Arrived, Codec};
use crate::stretch::{TURNED_DOWN, key_at};

/// What the Processing and Volume stages work in.
const FLOAT: &str = "32-bit float";
/// Between the parts of one line.
const DOT: &str = " · ";
/// A setting that is not in use.
const OFF: &str = "Off";
/// What has nothing to do: a resampler between equal rates, dither on a float stream.
const NOT_NEEDED: &str = "Not needed";

/// One small line under a stage: what it is about and how it stands.
pub struct Line {
    pub name: &'static str,
    pub value: String,
    /// It is not changing the sound.
    pub dim: bool,
}

/// One of the five steps the sound goes through.
pub struct Stage {
    pub name: &'static str,
    /// The one thing shown large.
    pub value: String,
    /// A line of words under the name.
    pub hint: Option<String>,
    pub lines: Vec<Line>,
    /// The whole stage is doing nothing.
    pub dim: bool,
}

/// All the panel says.
pub struct Report {
    /// Decoder, Processing, Resampler, Volume and Output, in that order.
    pub stages: [Stage; 5],
    /// What is changing the samples just now.
    pub changed: Vec<&'static str>,
}

/// What a report is worked out from.
pub struct Facts<'a> {
    pub track: &'a Track,
    pub playback: &'a Playback,
    /// The sounding song's levelling under these settings, as it plays.
    pub levelled: Levelled,
    /// 0.0..=1.0 as heard: 0.0 when muted.
    pub volume: f32,
    pub snapshot: &'a Snapshot,
    /// The copy that plays in place of the song's own file, when its server
    /// converted it.
    pub converted: Option<Converted>,
}

/// A song as its server converted it for streaming: what is decoded in place
/// of the song's own file.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Converted {
    pub codec: Codec,
    /// Its bitrate as measured from what arrived. `None` when the song's
    /// length is not known, and then none is shown.
    pub kbps: Option<u32>,
}

impl Converted {
    /// The copy that arrived when a song of `secs` seconds was fetched, or
    /// `None` if what arrived is the song's own file.
    pub fn of(arrived: &Arrived, secs: u32) -> Option<Self> {
        let codec = arrived.codec.filter(|_| arrived.converted)?;
        Some(Self { codec, kbps: arrived.kbps(secs) })
    }

    /// The rate the copy plays at: the one it is decoded at once it sounds.
    /// Before that, Opus is known to come at 48 kHz, and any other format is
    /// taken to keep the song's own rate.
    fn rate(&self, decoded: Option<u32>, track: &Track) -> Option<u32> {
        let expected = if self.codec == Codec::Opus { Some(48_000) } else { track.sample_rate };
        decoded.or(expected).filter(|rate| *rate > 0)
    }
}

/// The panel's words for the song as it sounds now.
pub fn report(facts: &Facts) -> Report {
    let Facts { track, playback, levelled, volume, snapshot, converted } = *facts;
    let effects = &playback.effects;
    let output = &snapshot.output;
    // The song as decoded; before it sounds, what the track says of itself,
    // or what is known of the copy that will play in its place.
    let decoded_rate = snapshot.song.map(|(rate, _)| rate);
    let song_rate = match converted {
        Some(copy) => copy.rate(decoded_rate, track),
        None => decoded_rate.or(track.sample_rate).filter(|rate| *rate > 0),
    };
    let song_channels = snapshot.song.map(|(_, channels)| channels);
    let bit_depth = track.bit_depth.filter(|bits| *bits > 0);

    let gain = if levelled.by == Levelling::Off { 0. } else { levelled.db };
    // On with no band running a filter, it changes nothing.
    let equalising = !effects.running(song_rate).is_empty();
    // The treble is above what a song at a low rate holds.
    let tone_runs = |band: &Band| band_runs(band.hz, band.gain, song_rate);
    let tone = effects.tone().iter().any(tone_runs);
    let preamp = effects.preamp != 0.;
    // Balance, Mono, the stereo width and the crossfeed act on the left and
    // right a song ends up as, and a mono song is one sound already. A song of
    // unknown channels counts as touched.
    let pair = song_channels.is_none_or(|song| paired(song, output.channels));
    let balance = effects.balance != 0. && pair;
    let sides = pair && song_channels.is_none_or(|song| song > 1);
    let mono = effects.mono && sides;
    let width = effects.width != 1. && sides && !mono;
    let feeding = effects.crossfeed != Crossfeed::Off && sides && !mono && effects.width != 0.;
    let speed = playback.speed != 1.;
    // At a very high or low speed it is not moved as far as it is set to.
    let semitones = match playback.keep_pitch && snapshot.can_keep_pitch {
        true => key_at(playback.speed, playback.semitones),
        false => playback.semitones,
    };
    let key = semitones != 0. && snapshot.can_keep_pitch;
    let resampling = song_rate.is_some_and(|rate| rate != output.rate);
    // What sympHH does to bring the song's channels to the output's. A song
    // passed on channel for channel, or to the front pair, is not changed.
    let fitting = song_channels.map(|song| (song, plan(song, output.channels)));
    let mixing = fitting.is_some_and(|(_, plan)| plan.mixes());
    let quieter = volume < 1.;
    // It counts while it has acted within the last second, so that the panel
    // does not change its mind between one loud moment and the next.
    let limiting = snapshot.held_db > 0.;
    // rodio cuts to integers with no dither, so only a song known to fit them comes through whole.
    let cutting = !output.float && !bit_depth.is_some_and(|bits| u32::from(bits) <= output.bits);

    let changed = [
        (gain != 0., "levelling"),
        (equalising, "equaliser"),
        (tone, "bass and treble"),
        (preamp, "pre-amp"),
        (width, "stereo width"),
        (feeding, "crossfeed"),
        (balance, "balance"),
        (mono, "mono"),
        (speed, "speed"),
        (key, "key"),
        (resampling, "resampler"),
        (mixing, "channels"),
        (quieter, "volume"),
        (limiting, "limiter"),
        (cutting, "bit depth"),
    ]
    .into_iter()
    .filter_map(|(changes, name)| changes.then_some(name))
    .collect();

    // A copy has no bit depth, and its bitrate is the one measured.
    let decoder_parts: Vec<String> = [
        song_rate.map(|rate| format!("{} kHz", khz(rate))),
        song_channels.map(channel_words),
        bit_depth.filter(|_| converted.is_none()).map(|bits| format!("{bits} bit")),
        converted.map_or(track.bitrate, |copy| copy.kbps).map(|kbps| format!("{kbps} kbps")),
    ]
    .into_iter()
    .flatten()
    .collect();
    // What the server converted: the song's own file, as far as the library
    // knows it.
    let own_parts: Vec<String> = [
        track.format.clone(),
        bit_depth.map(|bits| format!("{bits} bit")),
        track.sample_rate.filter(|rate| *rate > 0).map(|rate| format!("{} kHz", khz(rate))),
    ]
    .into_iter()
    .flatten()
    .collect();
    let converted_from = converted
        .filter(|_| !own_parts.is_empty())
        .map(|_| Line { name: "Converted from", value: own_parts.join(DOT), dim: false });
    let decoder = Stage {
        name: "Decoder",
        value: match converted {
            Some(copy) => copy.codec.name().into(),
            None => track.format.clone().unwrap_or_else(|| "Unknown".into()),
        },
        hint: (!decoder_parts.is_empty()).then(|| decoder_parts.join(DOT)),
        lines: converted_from.into_iter().collect(),
        dim: false,
    };

    let levelling = match levelled.by {
        Levelling::Off => OFF.into(),
        mode => {
            let mode = if mode == Levelling::Album { "Album" } else { "Track" };
            let no_data = if levelled.data { None } else { Some("no data".into()) };
            let parts: Vec<String> = [Some(mode.into()), no_data, Some(decibels(gain))].into_iter().flatten().collect();
            parts.join(DOT)
        }
    };
    let equaliser = if !effects.eq_on {
        OFF.into()
    } else if effects.parametric {
        format!("Parametric{DOT}{}", crate::words::plural(effects.bands.len(), "band"))
    } else {
        EQ_PRESETS.iter().find(|(_, gains)| *gains == effects.eq).map_or("Custom", |(name, _)| name).to_string()
    };
    // Names what is switched on, whether or not it touches this song.
    let others: Vec<String> = [
        (effects.balance != 0.).then(|| {
            let side = if effects.balance < 0. { "Left" } else { "Right" };
            format!("{side} {}", percent(effects.balance.abs()))
        }),
        effects.mono.then(|| "Mono".into()),
        speed.then(|| {
            match playback.keep_pitch && snapshot.can_keep_pitch {
                true => format!("{:.2}×, pitch kept, −{TURNED_DOWN} dB", playback.speed),
                false => format!("{:.2}×, pitch moves", playback.speed),
            }
        }),
    ]
    .into_iter()
    .flatten()
    .collect();
    let channels = match fitting {
        None => "—".into(),
        Some((_, Plan::AsIs)) => "As in the song".into(),
        Some((_, Plan::MonoOnBoth)) => "Mono on both sides".into(),
        Some((_, Plan::FrontPair)) => "Stereo on the front pair".into(),
        Some((song, Plan::ToStereo)) => format!("{} mixed to stereo", headed(channel_words(song))),
        Some((song, Plan::ToMono)) => format!("{} mixed to mono", headed(channel_words(song))),
        Some((song, Plan::FirstTwo)) => format!("First two of {song} channels"),
    };
    let crossfeed = match effects.crossfeed {
        Crossfeed::Off => None,
        Crossfeed::Light => Some("Light"),
        Crossfeed::Medium => Some("Medium"),
        Crossfeed::Strong => Some("Strong"),
    };
    let limiter = match format!("{:.1}", snapshot.held_db) {
        _ if !limiting => "Idle".into(),
        // It has acted, so it never reads as nothing.
        held if held == "0.0" => "Holding back under 0.1 dB".into(),
        held => format!("Holding back {held} dB"),
    };
    let processing = Stage {
        name: "Processing",
        value: FLOAT.into(),
        hint: None,
        lines: [
            Some(Line { name: "Levelling", value: levelling, dim: gain == 0. }),
            Some(Line { name: "Equaliser", value: equaliser, dim: !equalising }),
            // This, the width and the crossfeed are only there when they are set.
            (effects.bass != 0. || effects.treble != 0.).then(|| Line {
                name: "Bass and treble",
                value: [effects.bass, effects.treble].map(decibels).join(DOT),
                dim: !tone,
            }),
            Some(Line { name: "Pre-amp", value: decibels(effects.preamp), dim: !preamp }),
            (effects.width != 1.).then(|| Line { name: "Stereo width", value: percent(effects.width), dim: !width }),
            crossfeed.map(|strength| Line { name: "Crossfeed", value: strength.into(), dim: !feeding }),
            Some(Line {
                name: "Balance, mono, speed",
                value: if others.is_empty() { OFF.into() } else { others.join(DOT) },
                dim: !(balance || mono || speed),
            }),
            // Only there when it is set, too.
            (playback.semitones != 0.).then(|| {
                let moved = crate::words::semitones(semitones);
                let value = if !snapshot.can_keep_pitch {
                    format!("{moved}{DOT}not possible with this output")
                } else if speed && playback.keep_pitch {
                    // The line above says it of both.
                    moved
                } else {
                    format!("{moved}, −{TURNED_DOWN} dB")
                };
                Line { name: "Key", value, dim: !key }
            }),
            Some(Line { name: "Channels", value: channels, dim: !mixing }),
            Some(Line { name: "Limiter", value: limiter, dim: !limiting }),
        ]
        .into_iter()
        .flatten()
        .collect(),
        dim: false,
    };

    let (value, hint) = match song_rate {
        None => ("—".into(), None),
        Some(rate) if rate == output.rate => {
            (NOT_NEEDED.into(), Some(format!("Song and output are both {} kHz", khz(rate))))
        }
        Some(rate) => {
            let quality = match effects.resampling.quality {
                Quality::Fast => "Fast",
                Quality::High => "High",
                Quality::Best => "Best",
            };
            let cutoff = match effects.resampling.cutoff {
                Some(cutoff) => format!("cutoff {}", percent(cutoff)),
                None => "automatic cutoff".into(),
            };
            (format!("{} → {} kHz", khz(rate), khz(output.rate)), Some(format!("{quality} quality{DOT}{cutoff}")))
        }
    };
    let resampler = Stage { name: "Resampler", value, hint, lines: Vec::new(), dim: !resampling };

    let volume = Stage {
        name: "Volume",
        // Short of full never reads as full.
        value: percent(if quieter { volume.min(0.99) } else { volume }),
        hint: Some(format!("Set in sympHH, in {FLOAT}")),
        lines: Vec::new(),
        dim: false,
    };

    let kind = if output.float { " float" } else { "" };
    let format = format!("{}-bit{kind}{DOT}{} kHz{DOT}{}", output.bits, khz(output.rate), channel_words(output.channels));
    let mut lines = vec![Line { name: "Format", value: format, dim: false }];
    if let Some(frames) = output.buffer_frames.filter(|_| output.rate > 0) {
        let millis = (f64::from(frames) * 1000. / f64::from(output.rate)).round();
        let value = format!("{} frames{DOT}{millis} ms", thousands(frames));
        lines.push(Line { name: "Buffer asked for", value, dim: false });
    }
    // Neither word changes the sound: nothing is dithered.
    let dither = if output.float { NOT_NEEDED } else { "None" };
    lines.push(Line { name: "Dither", value: dither.into(), dim: true });
    let output = Stage { name: "Output", value: output.host.clone(), hint: Some(output.device.clone()), lines, dim: false };

    Report { stages: [decoder, processing, resampler, volume, output], changed }
}

/// The line under the rule at the foot of the panel.
pub fn last_line(changed: &[&'static str]) -> String {
    if changed.is_empty() { "Untouched by sympHH".into() } else { format!("Changed by sympHH: {}", changed.join(", ")) }
}

/// The pieces of the playing song's quality, in order. For a song fetched as
/// it is they are `Track::quality_parts`: file type, bit depth, bitrate and
/// rate. For a copy its server converted: the file type with an arrow to the
/// format that plays ("FLAC → Opus"), then the bitrate and the rate that play.
pub fn playing_parts(track: &Track, song_rate: Option<u32>, converted: Option<&Converted>) -> Vec<String> {
    let Some(copy) = converted else { return track.quality_parts(song_rate) };
    let playing = copy.codec.name();
    [
        Some(track.format.as_ref().map_or_else(|| playing.into(), |own| format!("{own} → {playing}"))),
        copy.kbps.map(|kbps| format!("{kbps} kbps")),
        copy.rate(song_rate, track).map(|rate| format!("{} kHz", khz(rate))),
    ]
    .into_iter()
    .flatten()
    .collect()
}

/// The playing song's quality on one line: "MP3 · 320 kbps · 44.1 kHz", or
/// for a converted copy "FLAC → Opus · 157 kbps · 48 kHz".
pub fn quality_label(track: &Track, song_rate: Option<u32>, converted: Option<&Converted>) -> Option<String> {
    let parts = playing_parts(track, song_rate, converted);
    (!parts.is_empty()).then(|| parts.join(DOT))
}

/// A rate in kHz, rounded as `Track::quality_parts` does: 44100 reads as 44.1.
fn khz(hz: u32) -> String {
    format!("{}", (hz as f32 / 100.).round() / 10.)
}

/// "−6.5 dB", "0.0 dB", "+3.0 dB".
fn decibels(db: f32) -> String {
    // Rounded first, so that what reads as nothing has no sign.
    let tenths = (db * 10.).round() / 10.;
    let sign = if tenths > 0. {
        "+"
    } else if tenths < 0. {
        "−"
    } else {
        ""
    };
    format!("{sign}{:.1} dB", tenths.abs())
}

/// A share of 1.0 as a whole percent.
fn percent(share: f32) -> String {
    format!("{}%", (share * 100.).round())
}

/// A channel count by the name of its layout, where it has one.
fn channel_words(channels: u16) -> String {
    match channels {
        1 => "mono".into(),
        2 => "stereo".into(),
        6 => "5.1".into(),
        8 => "7.1".into(),
        other => format!("{other} channels"),
    }
}

/// With a capital to begin a line with.
fn headed(words: String) -> String {
    let mut letters = words.chars();
    letters.next().map_or(String::new(), |first| first.to_uppercase().chain(letters).collect())
}

/// A whole number with a comma between each three digits.
fn thousands(number: u32) -> String {
    let digits = number.to_string();
    let mut out = String::new();
    for (i, digit) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(digit);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::library::Locator;
    use crate::player::Output;

    /// Everything a report is made from, to be changed one way per case.
    struct Case {
        track: Track,
        playback: Playback,
        levelled: Levelled,
        volume: f32,
        snapshot: Snapshot,
        converted: Option<Converted>,
    }

    impl Case {
        fn report(&self) -> Report {
            report(&Facts {
                track: &self.track,
                playback: &self.playback,
                levelled: self.levelled,
                volume: self.volume,
                snapshot: &self.snapshot,
                converted: self.converted,
            })
        }
    }

    /// The base case's song as a FLAC that its server sends as Opus, decoded
    /// at 48 kHz; and what that copy is.
    fn a_copy() -> (Case, Converted) {
        let mut case = base();
        (case.track.format, case.track.bit_depth, case.track.bitrate) = (Some("FLAC".into()), Some(16), Some(1021));
        case.snapshot.song = Some((48_000, 2));
        (case, Converted { codec: Codec::Opus, kbps: Some(157) })
    }

    #[test]
    fn the_quality_label_shows_a_copy_with_an_arrow() {
        let (mut case, copy) = a_copy();
        let label = |case: &Case, rate, copy: Option<&Converted>| quality_label(&case.track, rate, copy);
        assert_eq!(label(&case, Some(48_000), Some(&copy)).as_deref(), Some("FLAC → Opus · 157 kbps · 48 kHz"));
        // Before it sounds: Opus is decoded at 48 kHz whatever the song's own rate.
        assert_eq!(label(&case, None, Some(&copy)).as_deref(), Some("FLAC → Opus · 157 kbps · 48 kHz"));
        // Another format before it sounds: the song's own rate is the best guess.
        let mp3 = Converted { codec: Codec::Mp3, kbps: Some(160) };
        assert_eq!(label(&case, None, Some(&mp3)).as_deref(), Some("FLAC → MP3 · 160 kbps · 44.1 kHz"));
        // A song of unknown length has no measured bitrate, and none is made up.
        let unmeasured = Converted { kbps: None, ..copy };
        assert_eq!(label(&case, Some(48_000), Some(&unmeasured)).as_deref(), Some("FLAC → Opus · 48 kHz"));
        // Fetched as it is, the label is as it always was.
        assert_eq!(label(&case, Some(48_000), None).as_deref(), Some("FLAC · 16 bit · 1021 kbps · 44.1 kHz"));
        case.track.format = None;
        assert_eq!(label(&case, Some(48_000), Some(&copy)).as_deref(), Some("Opus · 157 kbps · 48 kHz"));
    }

    #[test]
    fn a_converted_song_reads_from_what_arrived() {
        let (mut case, copy) = a_copy();
        // Fetched as it is, the Decoder stage names the file and has no line.
        let own = case.report();
        assert_eq!((own.stages[0].value.as_str(), own.stages[0].lines.len()), ("FLAC", 0));
        case.converted = Some(copy);
        let report = case.report();
        assert_eq!(head(&report.stages[0]), ("Decoder", "Opus", Some("48 kHz · stereo · 157 kbps"), false));
        assert_eq!(lines(&report.stages[0]), [("Converted from", "FLAC · 16 bit · 44.1 kHz", false)]);
        // The rest goes by what is decoded: 48 kHz into a 48 kHz output.
        assert!(!report.changed.contains(&"resampler"));
        // Not yet sounding, it is known all the same that Opus comes at 48 kHz.
        case.snapshot.song = None;
        let report = case.report();
        assert_eq!(report.stages[0].hint.as_deref(), Some("48 kHz · 157 kbps"));
        assert!(!report.changed.contains(&"resampler"));
        // What the library does not know of the song's own file is left out.
        (case.track.bit_depth, case.track.sample_rate) = (None, None);
        assert_eq!(lines(&case.report().stages[0]), [("Converted from", "FLAC", false)]);
        case.track.format = None;
        assert!(case.report().stages[0].lines.is_empty());
        // No bitrate is shown for a copy of a song of unknown length.
        case.converted = Some(Converted { kbps: None, ..copy });
        assert_eq!(case.report().stages[0].hint.as_deref(), Some("48 kHz"));
    }

    #[test]
    fn the_conversion_is_not_symphhs_doing() {
        let (mut case, copy) = a_copy();
        let as_it_is = case.report().changed;
        case.converted = Some(copy);
        assert_eq!(case.report().changed, as_it_is);
    }

    #[test]
    fn only_a_copy_counts_as_converted() {
        let arrived = |converted| crate::sources::Arrived { codec: Some(Codec::Opus), bytes: 3_532_500, converted, fell_back: false };
        assert_eq!(Converted::of(&arrived(true), 180), Some(Converted { codec: Codec::Opus, kbps: Some(157) }));
        assert_eq!(Converted::of(&arrived(true), 0), Some(Converted { codec: Codec::Opus, kbps: None }));
        assert_eq!(Converted::of(&arrived(false), 180), None);
    }

    fn preset(name: &str) -> [f32; 10] {
        EQ_PRESETS.iter().find(|(known, _)| *known == name).unwrap().1
    }

    fn base() -> Case {
        let track = Track {
            source_id: "s".into(),
            locator: Locator::Subsonic("t".into()),
            title: "t".into(),
            artist: "a".into(),
            album: "b".into(),
            album_artist: "a".into(),
            disc: 1,
            number: 1,
            secs: 60,
            added: 0,
            cover: None,
            cover_id: None,
            bitrate: Some(320),
            format: Some("MP3".into()),
            bit_depth: None,
            sample_rate: Some(44_100),
            gain_track: None,
            gain_album: None,
            year: None,
        };
        let mut playback = Playback { levelling: Levelling::Track, ..Playback::default() };
        playback.effects.eq_on = true;
        playback.effects.eq = preset("Rock");
        let output = Output {
            host: "ALSA".into(),
            device: "Default Audio Device".into(),
            float: true,
            bits: 32,
            rate: 48_000,
            channels: 2,
            buffer_frames: Some(2_048),
        };
        Case {
            track,
            playback,
            levelled: Levelled { db: -6.5, data: true, by: Levelling::Track },
            volume: 0.8,
            snapshot: Snapshot { song: Some((44_100, 2)), held_db: 0., can_keep_pitch: true, output },
            converted: None,
        }
    }

    /// The base with nothing in the way of the sound.
    fn untouched() -> Case {
        let mut case = base();
        case.track.format = Some("FLAC".into());
        case.track.sample_rate = Some(48_000);
        case.snapshot.song = Some((48_000, 2));
        case.playback = Playback::default();
        case.levelled = Levelled { db: 0., data: false, by: Levelling::Off };
        case.volume = 1.;
        case
    }

    fn line<'a>(stage: &'a Stage, name: &str) -> &'a Line {
        stage.lines.iter().find(|line| line.name == name).unwrap_or_else(|| panic!("no {name} line"))
    }

    fn says(stage: &Stage, name: &str) -> (String, bool) {
        let line = line(stage, name);
        (line.value.clone(), line.dim)
    }

    fn lit(value: &str) -> (String, bool) {
        (value.into(), false)
    }

    fn dim(value: &str) -> (String, bool) {
        (value.into(), true)
    }

    fn lines(stage: &Stage) -> Vec<(&str, &str, bool)> {
        stage.lines.iter().map(|line| (line.name, line.value.as_str(), line.dim)).collect()
    }

    fn head(stage: &Stage) -> (&str, &str, Option<&str>, bool) {
        (stage.name, &stage.value, stage.hint.as_deref(), stage.dim)
    }

    #[test]
    fn the_base_case_reads_as_the_mockup() {
        let report = base().report();
        let [decoder, processing, resampler, volume, output] = &report.stages;
        assert_eq!(head(decoder), ("Decoder", "MP3", Some("44.1 kHz · stereo · 320 kbps"), false));
        assert_eq!(head(processing), ("Processing", "32-bit float", None, false));
        assert_eq!(
            lines(processing),
            [
                ("Levelling", "Track · −6.5 dB", false),
                ("Equaliser", "Rock", false),
                ("Pre-amp", "0.0 dB", true),
                ("Balance, mono, speed", "Off", true),
                ("Channels", "As in the song", true),
                ("Limiter", "Idle", true),
            ]
        );
        assert_eq!(head(resampler), ("Resampler", "44.1 → 48 kHz", Some("High quality · automatic cutoff"), false));
        assert_eq!(head(volume), ("Volume", "80%", Some("Set in sympHH, in 32-bit float"), false));
        assert_eq!(head(output), ("Output", "ALSA", Some("Default Audio Device"), false));
        assert_eq!(
            lines(output),
            [
                ("Format", "32-bit float · 48 kHz · stereo", false),
                ("Buffer asked for", "2,048 frames · 43 ms", false),
                ("Dither", "Not needed", true),
            ]
        );
        assert!(decoder.lines.is_empty() && resampler.lines.is_empty() && volume.lines.is_empty());
        assert_eq!(report.changed, ["levelling", "equaliser", "resampler", "volume"]);
        assert_eq!(last_line(&report.changed), "Changed by sympHH: levelling, equaliser, resampler, volume");
    }

    #[test]
    fn each_line_follows_its_setting() {
        let mut case = base();
        case.levelled = Levelled { db: -6., data: false, by: Levelling::Track };
        assert_eq!(says(&case.report().stages[1], "Levelling"), lit("Track · no data · −6.0 dB"));
        // It names what is done, which for an album out of order need not be what is set.
        case.playback.levelling = Levelling::Album;
        case.levelled = Levelled { db: -5., data: true, by: Levelling::Track };
        assert_eq!(says(&case.report().stages[1], "Levelling"), lit("Track · −5.0 dB"));
        case.levelled = Levelled { db: 3., data: true, by: Levelling::Album };
        assert_eq!(says(&case.report().stages[1], "Levelling"), lit("Album · +3.0 dB"));
        // A gain of nothing changes nothing, and has no sign.
        case.levelled.db = 0.;
        assert_eq!(says(&case.report().stages[1], "Levelling"), dim("Album · 0.0 dB"));
        assert!(!case.report().changed.contains(&"levelling"));
        case.levelled.by = Levelling::Off;
        assert_eq!(says(&case.report().stages[1], "Levelling"), dim("Off"));
        assert!(!case.report().changed.contains(&"levelling"));

        let mut case = base();
        case.playback.effects.eq[0] += 1.;
        assert_eq!(says(&case.report().stages[1], "Equaliser"), lit("Custom"));
        case.playback.effects.eq = preset("Flat");
        assert_eq!(says(&case.report().stages[1], "Equaliser"), dim("Flat"));
        assert!(!case.report().changed.contains(&"equaliser"));
        case.playback.effects.eq_on = false;
        case.playback.effects.eq = preset("Rock");
        assert_eq!(says(&case.report().stages[1], "Equaliser"), dim("Off"));
        assert!(!case.report().changed.contains(&"equaliser"));

        let mut case = base();
        case.playback.effects.preamp = -2.5;
        assert_eq!(says(&case.report().stages[1], "Pre-amp"), lit("−2.5 dB"));
        assert!(case.report().changed.contains(&"pre-amp"));

        let mut case = base();
        case.playback.effects.mono = true;
        case.playback.speed = 1.25;
        let report = case.report();
        assert_eq!(says(&report.stages[1], "Balance, mono, speed"), lit("Mono · 1.25×, pitch kept, −3 dB"));
        assert!(report.changed.contains(&"mono") && report.changed.contains(&"speed"));
        // Switched off, and where the output's sound cannot be stretched.
        case.playback.keep_pitch = false;
        assert_eq!(says(&case.report().stages[1], "Balance, mono, speed"), lit("Mono · 1.25×, pitch moves"));
        case.playback.keep_pitch = true;
        case.snapshot.can_keep_pitch = false;
        assert_eq!(says(&case.report().stages[1], "Balance, mono, speed"), lit("Mono · 1.25×, pitch moves"));
        case.snapshot.can_keep_pitch = true;
        assert!(!report.changed.contains(&"balance"));

        let mut case = base();
        assert!(case.report().stages[1].lines.iter().all(|line| line.name != "Key"));
        case.playback.semitones = -2.;
        assert_eq!(says(&case.report().stages[1], "Key"), lit("−2 semitones, −3 dB"));
        assert!(case.report().changed.contains(&"key") && !case.report().changed.contains(&"speed"));
        // Both take the sound down by 3 dB, and together no more than that.
        case.playback.speed = 1.25;
        assert_eq!(says(&case.report().stages[1], "Balance, mono, speed"), lit("1.25×, pitch kept, −3 dB"));
        assert_eq!(says(&case.report().stages[1], "Key"), lit("−2 semitones"));
        case.playback.speed = 3.5;
        case.playback.semitones = -6.;
        assert_eq!(says(&case.report().stages[1], "Key"), lit("−2 semitones"), "as far as it goes");
        case.playback.speed = 4.;
        assert_eq!(says(&case.report().stages[1], "Key"), dim("Normal"));
        case.playback.keep_pitch = false;
        case.playback.semitones = -2.;
        assert_eq!(says(&case.report().stages[1], "Key"), lit("−2 semitones, −3 dB"));
        case.snapshot.can_keep_pitch = false;
        assert_eq!(says(&case.report().stages[1], "Key"), dim("−2 semitones · not possible with this output"));
        assert!(!case.report().changed.contains(&"key"));

        let mut case = base();
        case.playback.effects.balance = -0.3;
        let report = case.report();
        assert_eq!(says(&report.stages[1], "Balance, mono, speed"), lit("Left 30%"));
        assert!(report.changed.contains(&"balance"));
        case.playback.effects.balance = 0.3;
        case.playback.effects.mono = true;
        assert_eq!(says(&case.report().stages[1], "Balance, mono, speed"), lit("Right 30% · Mono"));

        let mut case = base();
        case.snapshot.held_db = 1.2;
        let report = case.report();
        assert_eq!(says(&report.stages[1], "Limiter"), lit("Holding back 1.2 dB"));
        assert!(report.changed.contains(&"limiter"));
        case.snapshot.held_db = 0.06;
        assert_eq!(says(&case.report().stages[1], "Limiter"), lit("Holding back 0.1 dB"));
        // Too little to put a figure to, and still acting.
        case.snapshot.held_db = 0.02;
        let report = case.report();
        assert_eq!(says(&report.stages[1], "Limiter"), lit("Holding back under 0.1 dB"));
        assert!(report.changed.contains(&"limiter"));

        let mut case = base();
        case.playback.effects.resampling.cutoff = Some(0.95);
        assert_eq!(case.report().stages[2].hint.as_deref(), Some("High quality · cutoff 95%"));
        case.playback.effects.resampling.quality = Quality::Best;
        assert_eq!(case.report().stages[2].hint.as_deref(), Some("Best quality · cutoff 95%"));
        case.playback.effects.resampling.quality = Quality::Fast;
        case.playback.effects.resampling.cutoff = None;
        assert_eq!(case.report().stages[2].hint.as_deref(), Some("Fast quality · automatic cutoff"));

        let mut case = base();
        case.track.sample_rate = Some(48_000);
        case.snapshot.song = Some((48_000, 2));
        let report = case.report();
        let said = head(&report.stages[2]);
        assert_eq!(said, ("Resampler", "Not needed", Some("Song and output are both 48 kHz"), true));
        assert!(!report.changed.contains(&"resampler"));

        let mut case = base();
        case.snapshot.output.buffer_frames = None;
        let report = case.report();
        let names: Vec<&str> = report.stages[4].lines.iter().map(|line| line.name).collect();
        assert_eq!(names, ["Format", "Dither"]);

        let mut case = base();
        case.track.format = None;
        case.track.bit_depth = Some(24);
        let report = case.report();
        assert_eq!(report.stages[0].value, "Unknown");
        assert_eq!(report.stages[0].hint.as_deref(), Some("44.1 kHz · stereo · 24 bit · 320 kbps"));
    }

    #[test]
    fn an_integer_output_says_so() {
        let mut case = base();
        case.snapshot.output.float = false;
        case.snapshot.output.bits = 16;
        let report = case.report();
        assert_eq!(says(&report.stages[4], "Format"), lit("16-bit · 48 kHz · stereo"));
        assert_eq!(says(&report.stages[4], "Dither"), dim("None"));
        assert!(report.changed.contains(&"bit depth"), "a lossy song");
        case.track.format = Some("FLAC".into());
        case.track.bit_depth = Some(24);
        assert!(case.report().changed.contains(&"bit depth"), "24 bits into 16");
        case.track.bit_depth = Some(16);
        assert!(!case.report().changed.contains(&"bit depth"), "16 bits into 16");
        // On a float stream, never.
        assert!(!base().report().changed.contains(&"bit depth"));
    }

    /// The Channels line, whether "channels" is in the list of what changes
    /// the sound, and how the Decoder names the song's channels.
    fn channels_of(song: u16, output: u16) -> ((String, bool), bool, String) {
        let mut case = base();
        case.snapshot.song = Some((44_100, song));
        case.snapshot.output.channels = output;
        let report = case.report();
        let named = report.stages[0].hint.clone().unwrap();
        let named = named.split(DOT).nth(1).unwrap().to_string();
        (says(&report.stages[1], "Channels"), report.changed.contains(&"channels"), named)
    }

    #[test]
    fn channels_count_only_when_sound_is_mixed() {
        // Every channel reaches the output as it is: dim, and not in the list.
        assert_eq!(channels_of(2, 2), (dim("As in the song"), false, "stereo".into()));
        assert_eq!(channels_of(1, 2), (dim("Mono on both sides"), false, "mono".into()));
        assert_eq!(channels_of(6, 6), (dim("As in the song"), false, "5.1".into()));
        assert_eq!(channels_of(1, 6), (dim("Mono on both sides"), false, "mono".into()));
        assert_eq!(channels_of(2, 6), (dim("Stereo on the front pair"), false, "stereo".into()));
        // Channels added together, or left out.
        assert_eq!(channels_of(6, 2), (lit("5.1 mixed to stereo"), true, "5.1".into()));
        assert_eq!(channels_of(8, 2), (lit("7.1 mixed to stereo"), true, "7.1".into()));
        assert_eq!(channels_of(4, 2), (lit("4 channels mixed to stereo"), true, "4 channels".into()));
        assert_eq!(channels_of(6, 8), (lit("5.1 mixed to stereo"), true, "5.1".into()));
        assert_eq!(channels_of(2, 1), (lit("Stereo mixed to mono"), true, "stereo".into()));
        assert_eq!(channels_of(6, 1), (lit("5.1 mixed to mono"), true, "5.1".into()));
        assert_eq!(channels_of(12, 2), (lit("First two of 12 channels"), true, "12 channels".into()));

        let report = base().report();
        assert!(!report.changed.contains(&"channels"));
        assert_eq!(report.stages[0].hint.as_deref(), Some("44.1 kHz · stereo · 320 kbps"));
        // The output's own channels are named the same way.
        let mut case = base();
        case.snapshot.output.channels = 6;
        assert_eq!(says(&case.report().stages[4], "Format"), lit("32-bit float · 48 kHz · 5.1"));
    }

    #[test]
    fn nothing_in_the_way_reads_untouched() {
        let report = untouched().report();
        assert!(report.changed.is_empty(), "{:?}", report.changed);
        assert_eq!(last_line(&report.changed), "Untouched by sympHH");
    }

    #[test]
    fn balance_and_mono_count_only_on_the_songs_they_touch() {
        // A mono song is one sound already, so Mono has nothing to do with it.
        let mut case = untouched();
        case.snapshot.song = Some((48_000, 1));
        case.playback.effects.mono = true;
        let report = case.report();
        assert_eq!(last_line(&report.changed), "Untouched by sympHH");
        assert_eq!(says(&report.stages[1], "Balance, mono, speed"), dim("Mono"));
        // Balance shifts it, as it is played on both sides.
        case.playback.effects.balance = -0.3;
        let report = case.report();
        assert_eq!(report.changed, ["balance"]);
        assert_eq!(says(&report.stages[1], "Balance, mono, speed"), lit("Left 30% · Mono"));
        // Speed touches any song.
        case.playback.effects.balance = 0.;
        case.playback.speed = 1.25;
        let report = case.report();
        assert_eq!(says(&report.stages[1], "Balance, mono, speed"), lit("Mono · 1.25×, pitch kept, −3 dB"));
        assert_eq!(report.changed, ["speed"]);

        // The mix of a surround song has a left and a right for both.
        let mut case = untouched();
        case.snapshot.song = Some((48_000, 6));
        case.playback.effects.balance = -0.3;
        assert_eq!(case.report().changed, ["balance", "channels"]);
        case.playback.effects.mono = true;
        let report = case.report();
        assert_eq!(report.changed, ["balance", "mono", "channels"]);
        assert_eq!(says(&report.stages[1], "Balance, mono, speed"), lit("Left 30% · Mono"));
        // Passed on channel for channel to as many channels, it has none.
        case.snapshot.output.channels = 6;
        let report = case.report();
        assert_eq!(last_line(&report.changed), "Untouched by sympHH");
        assert_eq!(says(&report.stages[1], "Balance, mono, speed"), dim("Left 30% · Mono"));
        // Nor has anything on an output of one channel.
        case.snapshot.song = Some((48_000, 2));
        case.snapshot.output.channels = 1;
        assert_eq!(case.report().changed, ["channels"]);

        // Stereo, and a song not yet sounding, whose channels are not known.
        let mut case = untouched();
        case.playback.effects.balance = -0.3;
        case.playback.effects.mono = true;
        for song in [Some((48_000, 2)), None] {
            case.snapshot.song = song;
            let report = case.report();
            assert!(report.changed.contains(&"balance") && report.changed.contains(&"mono"), "{song:?}");
            assert_eq!(says(&report.stages[1], "Balance, mono, speed"), lit("Left 30% · Mono"));
        }
    }

    #[test]
    fn bass_and_treble_are_told_of_when_they_are_set() {
        let mut case = untouched();
        assert!(case.report().stages[1].lines.iter().all(|line| line.name != "Bass and treble"));
        // The equaliser is off, and not said to do anything.
        case.playback.effects.bass = 3.5;
        let report = case.report();
        assert_eq!(report.changed, ["bass and treble"]);
        assert_eq!(says(&report.stages[1], "Bass and treble"), lit("+3.5 dB · 0.0 dB"));
        assert_eq!(says(&report.stages[1], "Equaliser"), dim("Off"));
        // A song at a low rate has nothing where the treble is.
        (case.playback.effects.bass, case.playback.effects.treble) = (0., -2.);
        assert_eq!(says(&case.report().stages[1], "Bass and treble"), lit("0.0 dB · −2.0 dB"));
        case.snapshot.song = Some((16_000, 2));
        let report = case.report();
        assert_eq!(report.changed, ["resampler"]);
        assert_eq!(says(&report.stages[1], "Bass and treble"), dim("0.0 dB · −2.0 dB"));
    }

    #[test]
    fn the_stereo_width_is_told_of_when_it_is_set() {
        let mut case = untouched();
        assert!(case.report().stages[1].lines.iter().all(|line| line.name != "Stereo width"));
        case.playback.effects.width = 1.35;
        let report = case.report();
        assert_eq!(report.changed, ["stereo width"]);
        assert_eq!(says(&report.stages[1], "Stereo width"), lit("135%"));
        // Mono, a mono song, and channels passed on as they are leave it nothing to do.
        case.playback.effects.mono = true;
        let report = case.report();
        assert_eq!(report.changed, ["mono"]);
        assert_eq!(says(&report.stages[1], "Stereo width"), dim("135%"));
        case.playback.effects.mono = false;
        for (song, output) in [(1, 2), (6, 6)] {
            case.snapshot.song = Some((48_000, song));
            case.snapshot.output.channels = output;
            let report = case.report();
            assert!(report.changed.is_empty(), "{song} on {output}: {:?}", report.changed);
            assert_eq!(says(&report.stages[1], "Stereo width"), dim("135%"));
        }
        case.snapshot.output.channels = 2;
        assert_eq!(case.report().changed, ["stereo width", "channels"]);
    }

    #[test]
    fn the_crossfeed_is_told_of_when_it_is_set() {
        let mut case = untouched();
        assert!(case.report().stages[1].lines.iter().all(|line| line.name != "Crossfeed"));
        for (crossfeed, word) in
            [(Crossfeed::Light, "Light"), (Crossfeed::Medium, "Medium"), (Crossfeed::Strong, "Strong")]
        {
            case.playback.effects.crossfeed = crossfeed;
            let report = case.report();
            assert_eq!(report.changed, ["crossfeed"]);
            assert_eq!(says(&report.stages[1], "Crossfeed"), lit(word));
        }
        // Where the sides are the same, or are not known, it has nothing to do.
        case.playback.effects.mono = true;
        assert_eq!(case.report().changed, ["mono"]);
        assert_eq!(says(&case.report().stages[1], "Crossfeed"), dim("Strong"));
        (case.playback.effects.mono, case.playback.effects.width) = (false, 0.);
        assert_eq!(case.report().changed, ["stereo width"]);
        case.playback.effects.width = 1.;
        for (song, output) in [(1, 2), (6, 6)] {
            case.snapshot.song = Some((48_000, song));
            case.snapshot.output.channels = output;
            let report = case.report();
            assert!(report.changed.is_empty(), "{song} on {output}: {:?}", report.changed);
            assert_eq!(says(&report.stages[1], "Crossfeed"), dim("Strong"));
        }
        case.snapshot.output.channels = 2;
        assert_eq!(case.report().changed, ["crossfeed", "channels"]);
    }

    #[test]
    fn the_equaliser_counts_only_when_a_band_runs() {
        let mut case = untouched();
        case.playback.effects.eq_on = true;
        case.playback.effects.eq[9] = 3.;
        case.snapshot.song = Some((22_050, 2));
        let report = case.report();
        assert!(!report.changed.contains(&"equaliser"), "16 kHz is above what 22.05 kHz carries");
        assert_eq!(says(&report.stages[1], "Equaliser"), dim("Custom"));
        case.snapshot.song = Some((44_100, 2));
        let report = case.report();
        assert!(report.changed.contains(&"equaliser"));
        assert_eq!(says(&report.stages[1], "Equaliser"), lit("Custom"));
        // With the rate unknown, only the gain is looked at.
        case.snapshot.song = None;
        case.track.sample_rate = None;
        assert!(case.report().changed.contains(&"equaliser"));
        // Too small a gain to run a filter.
        case.playback.effects.eq[9] = 0.05;
        assert!(!case.report().changed.contains(&"equaliser"));
    }

    #[test]
    fn bands_of_ones_own_are_counted() {
        let mut case = untouched();
        case.playback.effects.eq_on = true;
        case.playback.effects.parametric = true;
        case.playback.effects.bands = vec![Band::peak(80., 3., 1.), Band::default()];
        let report = case.report();
        assert!(report.changed.contains(&"equaliser"));
        assert_eq!(says(&report.stages[1], "Equaliser"), lit("Parametric · 2 bands"));
        case.playback.effects.bands.remove(0);
        assert!(!case.report().changed.contains(&"equaliser"), "the other one is at nothing");
    }

    #[test]
    fn below_full_volume_never_reads_full() {
        let mut case = untouched();
        case.volume = 0.996;
        let report = case.report();
        assert_eq!(report.stages[3].value, "99%");
        assert_eq!(report.changed, ["volume"]);
        case.volume = 1.;
        let report = case.report();
        assert_eq!(report.stages[3].value, "100%");
        assert!(report.changed.is_empty());
    }

    #[test]
    fn the_changed_list_keeps_the_specs_order() {
        let mut case = base();
        case.playback.effects.preamp = 3.;
        case.playback.effects.balance = 0.5;
        case.playback.effects.mono = true;
        case.playback.speed = 1.25;
        case.snapshot.held_db = 1.2;
        case.snapshot.output.float = false;
        case.snapshot.output.bits = 16;
        assert_eq!(
            case.report().changed,
            ["levelling", "equaliser", "pre-amp", "balance", "mono", "speed", "resampler", "volume", "limiter", "bit depth"]
        );
        // A surround song has all of them.
        case.snapshot.song = Some((44_100, 6));
        assert_eq!(
            case.report().changed,
            [
                "levelling",
                "equaliser",
                "pre-amp",
                "balance",
                "mono",
                "speed",
                "resampler",
                "channels",
                "volume",
                "limiter",
                "bit depth",
            ]
        );
    }

    #[test]
    fn a_song_not_yet_sounding_uses_the_tracks_own_facts() {
        let mut case = base();
        case.snapshot.song = None;
        let report = case.report();
        assert_eq!(report.stages[0].hint.as_deref(), Some("44.1 kHz · 320 kbps"));
        assert_eq!(report.stages[2].value, "44.1 → 48 kHz");
        assert!(!report.changed.contains(&"channels"));
        assert_eq!(says(&report.stages[1], "Channels"), dim("—"));
        case.track.sample_rate = None;
        case.track.bitrate = None;
        let report = case.report();
        assert_eq!(report.stages[0].hint, None);
        assert_eq!(head(&report.stages[2]), ("Resampler", "—", None, true));
        assert!(!report.changed.contains(&"resampler"));
    }

    #[test]
    fn the_quality_label_joins_with_dots() {
        let mut case = base();
        assert_eq!(quality_label(&case.track, None, None).as_deref(), Some("MP3 · 320 kbps · 44.1 kHz"));
        case.track.sample_rate = None;
        assert_eq!(quality_label(&case.track, Some(48_000), None).as_deref(), Some("MP3 · 320 kbps · 48 kHz"));
        case.track.format = None;
        case.track.bitrate = None;
        assert_eq!(quality_label(&case.track, None, None), None);
    }
}
