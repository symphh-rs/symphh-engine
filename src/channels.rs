//! Gives every song the channels the output has, so that rodio has nothing
//! to convert: its own conversion keeps the first two channels and drops the
//! rest, and can read a song out of step. A song with more than two channels
//! is mixed down here, the centre and the surrounds into both sides.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::player::{Effects, Glide, Shared};

/// How far a mix is turned down to make room for its channels adding up.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum MixLevel {
    /// Full level on every channel at once comes out at full volume, no more.
    #[default]
    Safe,
    /// As loud as before for channels that carry different sounds; the same
    /// sound in several of them can go over.
    Louder,
    /// Not turned down at all.
    Loudest,
}

/// How songs with more than two channels are mixed. Saved with the settings.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Surround {
    pub level: MixLevel,
    /// Mix the LFE channel in too.
    pub lfe: bool,
}

/// How much each ear hears of the other side, for headphones: from
/// loudspeakers it hears both. Saved with the settings.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Crossfeed {
    Light,
    Medium,
    Strong,
    /// Also what this version has no name for.
    #[default]
    #[serde(other)]
    Off,
}

impl Crossfeed {
    /// How much of what sets the sides apart changes sides. An ear hears the
    /// other side's bass that many decibels below its own side's.
    fn share(self) -> f32 {
        let below: f32 = match self {
            Self::Off => return 0.,
            Self::Light => 9.5,
            Self::Medium => 6.,
            Self::Strong => 4.5,
        };
        1. / (1. + 10f32.powf(below / 20.))
    }
}

/// What is done to a song's channels on their way to the output's.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Plan {
    /// Each channel goes to its own: there are as many as the output has.
    AsIs,
    /// A mono song on the output's first two channels, the same on both.
    MonoOnBoth,
    /// A stereo song on the first two channels of more.
    FrontPair,
    /// Three to eight channels mixed down to two.
    ToStereo,
    /// Anything mixed down to an output's one channel.
    ToMono,
    /// More than eight channels have no layout: only the first two play.
    FirstTwo,
}

impl Plan {
    /// Whether channels are added together or left out, which changes the sound.
    pub fn mixes(self) -> bool {
        matches!(self, Self::ToStereo | Self::ToMono | Self::FirstTwo)
    }
}

/// What a song of `song` channels needs for an output of `output`.
pub fn plan(song: u16, output: u16) -> Plan {
    match (song, output) {
        _ if song == output => Plan::AsIs,
        (9.., _) => Plan::FirstTwo,
        (_, 1) => Plan::ToMono,
        (1, _) => Plan::MonoOnBoth,
        (2, _) => Plan::FrontPair,
        _ => Plan::ToStereo,
    }
}

/// How many of the output's channels carry a song of `song` channels.
pub fn carrying(song: u16, output: u16) -> u16 {
    if song == output { output } else { output.min(2) }
}

/// Whether a song of `song` channels reaches an output of `output` as a left
/// and a right, which is what Balance, Mono, the stereo width and the
/// crossfeed act on.
pub fn paired(song: u16, output: u16) -> bool {
    // A song passed on channel for channel to more than two has no such pair:
    // which of the output's channels is on which side is not known.
    output >= 2 && (song == 2 || song != output)
}

/// What a channel is, in the layouts FLAC and Vorbis give each channel count.
#[derive(Clone, Copy)]
enum Place {
    Left,
    Right,
    Centre,
    Lfe,
    BackCentre,
    /// At the back or the side, on the left.
    SurroundLeft,
    SurroundRight,
}

/// The layout of a song with this many channels, where there is one to mix.
fn places(channels: u16) -> Option<&'static [Place]> {
    use Place::*;
    Some(match channels {
        3 => &[Left, Right, Centre],
        4 => &[Left, Right, SurroundLeft, SurroundRight],
        5 => &[Left, Right, Centre, SurroundLeft, SurroundRight],
        6 => &[Left, Right, Centre, Lfe, SurroundLeft, SurroundRight],
        7 => &[Left, Right, Centre, Lfe, BackCentre, SurroundLeft, SurroundRight],
        8 => &[Left, Right, Centre, Lfe, SurroundLeft, SurroundRight, SurroundLeft, SurroundRight],
        _ => return None,
    })
}

/// Rounding while a frame is added up must not carry a Safe mix over full
/// volume, so it is turned down by this much more: 0.00003 dB.
const SAFE: f64 = 1. - 4e-6;

/// The song as two sides: what the left and the right take of each channel.
fn sides(song: u16, surround: Surround) -> impl Fn(usize) -> (f32, f32) {
    // The centre and the surrounds 3 dB down, as broadcasters mix them (ITU-R BS.775).
    let part = std::f64::consts::FRAC_1_SQRT_2;
    let lfe = if surround.lfe { 0.5 } else { 0. };
    let places = places(song);
    let side = move |channel: usize| -> (f64, f64) {
        let Some(places) = places else {
            // A mono song is the same on both sides. Of anything else that has no
            // layout, only the first two channels are known for what they are.
            return match channel {
                0 => (1., if song == 1 { 1. } else { 0. }),
                1 => (0., 1.),
                _ => (0., 0.),
            };
        };
        match places[channel] {
            Place::Left => (1., 0.),
            Place::Right => (0., 1.),
            Place::Centre => (part, part),
            Place::Lfe => (lfe, lfe),
            Place::BackCentre => (0.5, 0.5),
            Place::SurroundLeft => (part, 0.),
            Place::SurroundRight => (0., part),
        }
    };
    let most = |of: fn(f64) -> f64| {
        let each = (0..song as usize).map(side);
        let (left, right) = each.fold((0., 0.), |sum, (left, right)| (sum.0 + of(left), sum.1 + of(right)));
        f64::max(left, right)
    };
    let room = match surround.level {
        _ if places.is_none() => 1.,
        MixLevel::Safe => SAFE / most(|share| share),
        MixLevel::Louder => 1. / most(|share| share * share).sqrt(),
        MixLevel::Loudest => 1.,
    };
    move |channel| {
        let (left, right) = side(channel);
        ((left * room) as f32, (right * room) as f32)
    }
}

/// The settings this stage goes by.
#[derive(Clone, Copy, PartialEq)]
struct Asked {
    surround: Surround,
    mono: bool,
    /// -1.0 (all left) to 1.0 (all right).
    balance: f32,
    /// How far apart the sides are: 0.0 (the same) to 2.0, 1.0 as they came.
    width: f32,
    crossfeed: Crossfeed,
}

impl Asked {
    fn of(effects: &Effects) -> Self {
        // A balance that is not a number is none.
        let balance = if effects.balance.is_nan() { 0. } else { effects.balance.clamp(-1., 1.) };
        let Effects { surround, mono, width, crossfeed, .. } = *effects;
        Self { surround, mono, balance, width, crossfeed }
    }

    /// How loud the left and the right are. Balance only ever turns one down.
    fn levels(&self) -> [f32; 2] {
        [(1. - self.balance).min(1.), (1. + self.balance).min(1.)]
    }
}

/// What each of the output's channels takes of each of the song's: `output`
/// rows of `song` shares. They go into `shares`, in the room it has: the audio
/// thread may not ask for more. The crossfeed and Balance come after this.
fn share_out(song: u16, output: u16, asked: Asked, shares: &mut Vec<f32>) {
    let (from, to) = (song as usize, output as usize);
    shares.clear();
    shares.resize(from * to, 0.);
    if from == to && !paired(song, output) {
        for channel in 0..from {
            shares[channel * from + channel] = 1.;
        }
        return;
    }
    let sides = sides(song, asked.surround);
    for channel in 0..from {
        let (mut left, mut right) = sides(channel);
        if to == 1 {
            shares[channel] = (left + right) / 2.;
            continue;
        }
        if asked.mono {
            (left, right) = ((left + right) / 2., (left + right) / 2.);
        } else if asked.width != 1. {
            // What both sides have in common stays, and what sets them apart
            // is turned up or down.
            let (middle, apart) = ((left + right) / 2., (left - right) / 2. * asked.width);
            (left, right) = (middle + apart, middle - apart);
        }
        // Which of the output's channels is which speaker is not known past
        // the first two, so the rest stay silent.
        shares[channel] = left;
        shares[from + channel] = right;
    }
}

/// How one of the output's channels is made.
#[derive(Clone, Copy, PartialEq)]
enum Route {
    Silent,
    /// One of the song's channels as it is, so that it stays bit for bit.
    Copy(usize),
    /// Several added up by their shares.
    Mix,
}

fn routes(shares: &[f32], from: usize) -> impl Iterator<Item = Route> {
    shares.chunks(from).map(|row| {
        let mut used = row.iter().enumerate().filter(|(_, share)| **share != 0.);
        match (used.next(), used.next()) {
            (None, _) => Route::Silent,
            (Some((channel, share)), None) if *share == 1. => Route::Copy(channel),
            _ => Route::Mix,
        }
    })
}

/// How long a change of the mix's settings, of Balance, Mono or the stereo
/// width takes, in seconds.
const GLIDE: f32 = 0.05;
/// How long a change of the crossfeed takes, in seconds.
const FEED_GLIDE: f32 = 0.03;
/// How much later a sound from one side is at the other ear, in seconds.
const LATER: f32 = 0.0003;
/// Above this many Hz it is duller there, as the head is in the way.
const DULLER: f32 = 700.;

/// The crossfeed: what each side has more than the other goes over to the
/// other ear in part, later and duller, and that part is taken from its own
/// side. So the bass stays as loud as it was, and what is the same on both
/// sides is not touched, as nothing goes over.
pub(crate) struct Feed {
    share: Glide,
    /// By how much the right was above the left, for the time the way takes.
    late: Vec<f32>,
    at: usize,
    dull: f64,
    /// How far `dull` goes with one frame towards what arrives.
    pace: f64,
}

impl Feed {
    pub(crate) fn new(rate: u32) -> Self {
        let frames = (LATER * rate as f32).round().max(1.) as usize;
        let pace = 1. - (-std::f64::consts::TAU * f64::from(DULLER) / f64::from(rate)).exp();
        Self { share: Glide::at(0.), late: vec![0.; frames], at: 0, dull: 0., pace }
    }

    /// Forget what is on its way.
    fn clear(&mut self) {
        self.late.fill(0.);
        self.dull = 0.;
    }

    /// Have on its way what `other` has.
    fn go_on(&mut self, other: &Self) {
        self.late.clone_from(&other.late);
        (self.at, self.dull) = (other.at, other.dull);
    }

    /// Head for another share, to be there in so many frames.
    fn to(&mut self, share: f32, frames: u32) {
        if self.share.is_at(0.) {
            self.clear();
        }
        self.share.to(share, frames);
    }

    /// Pass on one frame, of which the first two channels are the sides.
    fn pass(&mut self, frame: &mut [f32]) {
        if self.share.is_at(0.) {
            return;
        }
        let arrives = std::mem::replace(&mut self.late[self.at], frame[1] - frame[0]);
        self.at = (self.at + 1) % self.late.len();
        self.dull += self.pace * (f64::from(arrives) - self.dull);
        // Numbers this small are slow to reckon with, and nothing is heard of
        // them. And what is no number would stay for the rest of the song.
        if self.dull.is_nan() || self.dull.abs() < 1e-30 {
            self.dull = 0.;
        }
        let over = self.share.step() * self.dull as f32;
        frame[0] += over;
        frame[1] -= over;
    }
}

/// A source in the output's channel count, whatever its own, with the stereo
/// width, Mono, the crossfeed and Balance applied to its left and right. It
/// comes after the resampler, which so converts a mono song once and still
/// sees the song as decoded, and before the limiter, since a mix is where
/// sound can go over.
pub struct Fit<S> {
    source: S,
    /// The output's channel count.
    to: usize,
    shared: Arc<Shared>,
    seen: u64,
    asked: Asked,
    /// The channel count the shares are for; 0 before the first frame.
    from: usize,
    /// What each of the output's channels takes of each of the song's just
    /// now, where that is heading after a change of setting, and how many
    /// frames it still takes to get there.
    shares: Vec<f32>,
    goal: Vec<f32>,
    left: u32,
    routes: Vec<Route>,
    /// Whether the first two of the output's channels are a left and a right.
    pair: bool,
    feed: Feed,
    /// Where the song this one joins has left its crossfeed, until the first
    /// frame, and where this one leaves it.
    joins: Option<Arc<Mutex<Feed>>>,
    leaves: Option<Arc<Mutex<Feed>>>,
    /// How loud those two are after it, for Balance.
    levels: [Glide; 2],
    /// One frame as it was read, the frame made of it, and how much of that
    /// has been given.
    read: Vec<f32>,
    frame: Vec<f32>,
    given: usize,
}

impl<S: rodio::Source> Fit<S> {
    pub fn new(source: S, to: rodio::ChannelCount, shared: Arc<Shared>) -> Self {
        let mut seen = u64::MAX;
        let asked = shared.newer(&mut seen, Asked::of).unwrap_or_else(|| Asked::of(&Effects::default()));
        let feed = Feed::new(source.sample_rate().get());
        Self {
            source,
            to: to.get() as usize,
            shared,
            seen,
            asked,
            from: 0,
            shares: Vec::new(),
            goal: Vec::new(),
            left: 0,
            routes: Vec::new(),
            pair: false,
            feed,
            joins: None,
            leaves: None,
            levels: [1., 1.].map(Glide::at),
            read: Vec::new(),
            frame: Vec::new(),
            given: 0,
        }
    }

    /// Go on with the crossfeed of the song before, where there is one, and
    /// leave this one's to the next: both are for the output's rate.
    pub(crate) fn joining(self, before: Option<Arc<Mutex<Feed>>>, leaves: Arc<Mutex<Feed>>) -> Self {
        Self { joins: before, leaves: Some(leaves), ..self }
    }

    fn leave(&self) {
        if let Some(leaves) = &self.leaves && let Ok(mut left) = leaves.try_lock() {
            left.go_on(&self.feed);
            left.share = self.feed.share;
        }
    }

    /// Read the next frame and make the output's of it. False at the end.
    fn fill(&mut self) -> bool {
        // Asked first: with a frame's last sample the source may already tell of the next.
        let from = self.source.channels().get() as usize;
        self.read.clear();
        for _ in 0..from {
            match self.source.next() {
                Some(sample) => self.read.push(sample),
                None if self.read.is_empty() => {
                    self.leave();
                    return false;
                }
                None => self.read.push(0.),
            }
        }

        // Pick up changed settings; never wait for the UI thread to finish writing them.
        let asked = self.shared.newer(&mut self.seen, Asked::of).unwrap_or(self.asked);
        if let Some(before) = self.joins.take() && let Ok(left) = before.try_lock() && !left.share.is_at(0.) {
            self.feed.go_on(&left);
        }
        if from != self.from {
            // Another layout begins as it is set; only a change of setting glides.
            self.from = from;
            self.asked = asked;
            share_out(from as u16, self.to as u16, asked, &mut self.goal);
            self.shares.clone_from(&self.goal);
            self.left = 0;
            self.routes.clear();
            self.routes.extend(routes(&self.goal, from));
            self.pair = paired(from as u16, self.to as u16);
            self.feed.share = Glide::at(asked.crossfeed.share());
            self.levels = asked.levels().map(Glide::at);
        } else if asked != self.asked {
            let rate = self.source.sample_rate().get() as f32;
            let frames = |secs: f32| (secs * rate).round().max(1.) as u32;
            if asked.crossfeed != self.asked.crossfeed {
                self.feed.to(asked.crossfeed.share(), frames(FEED_GLIDE));
            }
            if asked.balance != self.asked.balance {
                for (level, goal) in self.levels.iter_mut().zip(asked.levels()) {
                    level.to(goal, frames(GLIDE));
                }
            }
            self.asked = asked;
            share_out(from as u16, self.to as u16, asked, &mut self.goal);
            // A setting that means nothing to this song changes nothing for it.
            if self.goal != self.shares {
                self.left = frames(GLIDE);
                // On the way every channel is added up, also one that was or will be a plain copy.
                self.routes.fill(Route::Mix);
            }
        }
        if self.left > 0 {
            for (share, goal) in self.shares.iter_mut().zip(&self.goal) {
                *share += (goal - *share) / self.left as f32;
            }
            self.left -= 1;
            if self.left == 0 {
                self.shares.clone_from(&self.goal);
                self.routes.clear();
                self.routes.extend(routes(&self.goal, from));
            }
        }

        for (row, route) in self.shares.chunks(from).zip(&self.routes) {
            self.frame.push(match route {
                Route::Silent => 0.,
                Route::Copy(channel) => self.read[*channel],
                Route::Mix => row.iter().zip(&self.read).map(|(share, sample)| share * sample).sum(),
            });
        }
        if self.pair {
            self.feed.pass(&mut self.frame);
            for (sample, level) in self.frame.iter_mut().zip(&mut self.levels) {
                *sample *= level.step();
            }
        }
        true
    }
}

impl<S: rodio::Source> Iterator for Fit<S> {
    type Item = rodio::Sample;

    fn next(&mut self) -> Option<Self::Item> {
        if self.frame.is_empty() && !self.fill() {
            return None;
        }
        let sample = self.frame[self.given];
        self.given += 1;
        if self.given == self.frame.len() {
            self.frame.clear();
            self.given = 0;
        }
        Some(sample)
    }
}

impl<S: rodio::Source> rodio::Source for Fit<S> {
    /// The source's span in frames of the output's, and what is left of the
    /// frame in hand, so that a span ends where a frame does.
    fn current_span_len(&self) -> Option<usize> {
        let waiting = self.frame.len().saturating_sub(self.given);
        let from = self.source.channels().get() as usize;
        let frames = self.source.current_span_len()?.div_ceil(from);
        // No longer than rodio reads before it looks again.
        let most = (crate::resample::LONGEST_SPAN / self.to).max(1) - usize::from(waiting > 0);
        Some(frames.min(most) * self.to + waiting)
    }

    fn channels(&self) -> rodio::ChannelCount {
        rodio::ChannelCount::new(self.to as u16).unwrap_or(self.source.channels())
    }

    fn sample_rate(&self) -> rodio::SampleRate {
        self.source.sample_rate()
    }

    fn total_duration(&self) -> Option<Duration> {
        self.source.total_duration()
    }

    fn try_seek(&mut self, pos: Duration) -> Result<(), rodio::source::SeekError> {
        self.source.try_seek(pos)?;
        // rodio may seek in the middle of a frame. What is left of it goes, but
        // `given` stays, so that the next sample is for the channel whose turn it is.
        self.frame.clear();
        self.joins = None;
        self.feed.clear();
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::limiter::{Held, Limit};
    use rodio::Source as _;
    use rodio::buffer::SamplesBuffer;
    use std::num::NonZero;

    const RATE: u32 = 48_000;
    /// The share of a centre or a surround: 3 dB down.
    const G: f32 = std::f32::consts::FRAC_1_SQRT_2;

    fn buffer(channels: u16, samples: Vec<f32>) -> SamplesBuffer {
        SamplesBuffer::new(NonZero::new(channels).unwrap(), NonZero::new(RATE).unwrap(), samples)
    }

    fn told(surround: Surround) -> Arc<Shared> {
        let shared = Arc::new(Shared::default());
        shared.set(&Effects { surround, ..Effects::default() });
        shared
    }

    fn fit<S: rodio::Source>(source: S, to: u16, surround: Surround) -> Fit<S> {
        Fit::new(source, NonZero::new(to).unwrap(), told(surround))
    }

    /// With Balance and Mono set as well.
    fn fit_with<S: rodio::Source>(source: S, to: u16, effects: Effects) -> Fit<S> {
        let shared = Arc::new(Shared::default());
        shared.set(&effects);
        Fit::new(source, NonZero::new(to).unwrap(), shared)
    }

    fn balanced(balance: f32) -> Effects {
        Effects { balance, ..Effects::default() }
    }

    fn as_one() -> Effects {
        Effects { mono: true, ..Effects::default() }
    }

    /// As `shares`, with all the settings: the surround mix at its loudest, so that the figures are plain.
    fn shares_with(song: u16, to: u16, effects: Effects) -> Vec<Vec<f32>> {
        let n = song as usize;
        let frames: Vec<f32> = (0..n).flat_map(|loud| (0..n).map(move |i| if i == loud { 1. } else { 0. })).collect();
        let effects = Effects { surround: of(MixLevel::Loudest), ..effects };
        let out: Vec<f32> = fit_with(buffer(song, frames), to, effects).collect();
        (0..to as usize).map(|side| out.chunks(to as usize).map(|frame| frame[side]).collect()).collect()
    }

    fn of(level: MixLevel) -> Surround {
        Surround { level, lfe: false }
    }

    /// Noise with values of its own for every sample, never over 0.5.
    fn noise(samples: usize) -> Vec<f32> {
        let mut state = 7u32;
        (0..samples)
            .map(|_| {
                state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                (state >> 8) as f32 / (1 << 24) as f32 - 0.5
            })
            .collect()
    }

    fn bits(samples: &[f32]) -> Vec<u32> {
        samples.iter().map(|sample| sample.to_bits()).collect()
    }

    /// What each of the output's channels takes of each of the song's: one
    /// frame out for each channel in turn at full level and the others silent.
    fn shares(song: u16, to: u16, surround: Surround) -> Vec<Vec<f32>> {
        let n = song as usize;
        let frames: Vec<f32> = (0..n).flat_map(|loud| (0..n).map(move |i| if i == loud { 1. } else { 0. })).collect();
        let out: Vec<f32> = fit(buffer(song, frames), to, surround).collect();
        assert_eq!(out.len(), n * to as usize, "{song} channels to {to}");
        // Turned round: a row for each of the output's channels.
        (0..to as usize).map(|side| out.chunks(to as usize).map(|frame| frame[side]).collect()).collect()
    }

    fn assert_close(got: &[f32], wanted: &[f32], what: &str) {
        assert_eq!(got.len(), wanted.len(), "{what}: {got:?}");
        for (a, b) in got.iter().zip(wanted) {
            assert!((a - b).abs() < 2e-5, "{what}: {got:?}, not {wanted:?}");
        }
    }

    /// Both sides of a mix at `Loudest`, to be compared with `wanted` turned down by `room`.
    fn assert_mix(song: u16, surround: Surround, room: f32, wanted: [&[f32]; 2]) {
        let got = shares(song, 2, surround);
        for (side, wanted) in wanted.into_iter().enumerate() {
            let wanted: Vec<f32> = wanted.iter().map(|share| share * room).collect();
            assert_close(&got[side], &wanted, &format!("{song} channels, side {side}, {surround:?}"));
        }
    }

    #[test]
    fn each_layout_has_its_plan() {
        assert_eq!(plan(2, 2), Plan::AsIs);
        assert_eq!(plan(1, 1), Plan::AsIs);
        assert_eq!(plan(6, 6), Plan::AsIs);
        assert_eq!(plan(12, 12), Plan::AsIs);
        assert_eq!(plan(1, 2), Plan::MonoOnBoth);
        assert_eq!(plan(1, 6), Plan::MonoOnBoth);
        assert_eq!(plan(2, 6), Plan::FrontPair);
        for song in 3..=8 {
            assert_eq!(plan(song, 2), Plan::ToStereo, "{song}");
        }
        assert_eq!(plan(6, 8), Plan::ToStereo);
        assert_eq!(plan(8, 6), Plan::ToStereo);
        assert_eq!(plan(2, 1), Plan::ToMono);
        assert_eq!(plan(6, 1), Plan::ToMono);
        assert_eq!(plan(9, 2), Plan::FirstTwo);
        assert_eq!(plan(12, 1), Plan::FirstTwo);
        assert_eq!(plan(12, 6), Plan::FirstTwo);

        let mixing: Vec<Plan> =
            [Plan::AsIs, Plan::MonoOnBoth, Plan::FrontPair, Plan::ToStereo, Plan::ToMono, Plan::FirstTwo]
                .into_iter()
                .filter(|plan| plan.mixes())
                .collect();
        assert_eq!(mixing, [Plan::ToStereo, Plan::ToMono, Plan::FirstTwo]);
    }

    #[test]
    fn balance_and_mono_have_a_left_and_a_right_to_act_on() {
        // Stereo, and whatever is brought to a pair.
        for (song, output) in [(2, 2), (1, 2), (6, 2), (8, 2), (12, 2), (1, 6), (2, 6), (6, 8)] {
            assert!(paired(song, output), "{song} on {output}");
        }
        // A mono output, and a song passed on channel for channel to more than two.
        for (song, output) in [(1, 1), (2, 1), (6, 1), (6, 6), (8, 8)] {
            assert!(!paired(song, output), "{song} on {output}");
        }
    }

    #[test]
    fn balance_turns_one_side_down() {
        let song = noise(1_000);
        let (lefts, rights): (Vec<f32>, Vec<f32>) = song.chunks(2).map(|frame| (frame[0], frame[1])).unzip();
        let sides = |out: Vec<f32>| -> (Vec<f32>, Vec<f32>) { out.chunks(2).map(|frame| (frame[0], frame[1])).unzip() };
        // All the way left: the left as it is, bit for bit, and no right.
        let (left, right) = sides(fit_with(buffer(2, song.clone()), 2, balanced(-1.)).collect());
        assert!(bits(&left) == bits(&lefts));
        assert!(right.iter().all(|sample| *sample == 0.));
        // Half way right: the left at half.
        let (left, right) = sides(fit_with(buffer(2, song.clone()), 2, balanced(0.5)).collect());
        assert!(left.iter().zip(&lefts).all(|(got, was)| *got == was * 0.5));
        assert!(bits(&right) == bits(&rights));
        // In the middle the song is not touched.
        let out: Vec<f32> = fit_with(buffer(2, song.clone()), 2, balanced(0.)).collect();
        assert!(bits(&out) == bits(&song));
    }

    #[test]
    fn balance_shifts_a_mono_song_and_a_surround_one() {
        let song = noise(500);
        let out: Vec<f32> = fit_with(buffer(1, song.clone()), 2, balanced(0.5)).collect();
        assert!(out.chunks(2).zip(&song).all(|(frame, was)| frame[0] == was * 0.5 && frame[1] == *was));
        // On a wider output it is the front pair that is balanced.
        let out: Vec<f32> = fit_with(buffer(1, song.clone()), 6, balanced(-1.)).collect();
        assert!(out.chunks(6).zip(&song).all(|(frame, was)| frame[0] == *was && frame[1..] == [0.; 5]));

        let got = shares_with(6, 2, balanced(-0.5));
        assert_close(&got[0], &[1., 0., G, 0., G, 0.], "left");
        assert_close(&got[1], &[0., 0.5, G / 2., 0., 0., G / 2.], "right");
    }

    #[test]
    fn mono_puts_the_mean_of_both_sides_on_each() {
        // A sound on one side only comes out on both, at half its level.
        let one_sided: Vec<f32> = (0..500).flat_map(|_| [0.4, 0.]).collect();
        let out: Vec<f32> = fit_with(buffer(2, one_sided), 2, as_one()).collect();
        assert!(out.iter().all(|sample| (sample - 0.2).abs() < 1e-6), "{:?}", &out[..4]);
        // Of a surround song it is the two sides of its mix.
        let got = shares_with(6, 2, as_one());
        for side in &got {
            assert_close(side, &[0.5, 0.5, G, 0., G / 2., G / 2.], "5.1");
        }
        // A mono song is one already.
        let song = noise(500);
        let out: Vec<f32> = fit_with(buffer(1, song.clone()), 2, as_one()).collect();
        assert!(bits(&out) == bits(&song.iter().flat_map(|sample| [*sample; 2]).collect::<Vec<_>>()));
    }

    #[test]
    fn balance_comes_after_mono() {
        let got = shares_with(2, 2, Effects { balance: 0.5, ..as_one() });
        assert_close(&got[0], &[0.25, 0.25], "left");
        assert_close(&got[1], &[0.5, 0.5], "right");
    }

    fn wide(width: f32) -> Effects {
        Effects { width, ..Effects::default() }
    }

    #[test]
    fn the_width_sets_the_sides_apart() {
        let song = noise(1_000);
        let heard = |effects: Effects| -> Vec<f32> { fit_with(buffer(2, song.clone()), 2, effects).collect() };
        for width in [0., 0.5, 1.35, 2.] {
            for (got, was) in heard(wide(width)).chunks(2).zip(song.chunks(2)) {
                let (middle, apart) = ((was[0] + was[1]) / 2., (was[0] - was[1]) / 2. * width);
                assert_close(got, &[middle + apart, middle - apart], &format!("at {width}"));
            }
        }
        // At nothing both sides are the same, and as it came not a bit is changed.
        assert!(heard(wide(0.)).chunks(2).all(|frame| frame[0] == frame[1]));
        assert!(bits(&heard(wide(1.))) == bits(&song));
        // Out of range it is brought into it, and what is no number is as it came.
        assert!(bits(&heard(wide(-3.))) == bits(&heard(wide(0.))));
        assert!(bits(&heard(wide(9.))) == bits(&heard(wide(2.))));
        assert!(bits(&heard(wide(f32::NAN))) == bits(&song));
        // Balance comes after it, and Mono leaves nothing for it to do.
        let got = shares_with(2, 2, Effects { balance: 0.5, ..wide(2.) });
        assert_close(&got[0], &[0.75, -0.25], "left");
        assert_close(&got[1], &[-0.5, 1.5], "right");
        assert!(bits(&heard(Effects { mono: true, ..wide(2.) })) == bits(&heard(as_one())));
    }

    #[test]
    fn the_width_counts_only_where_the_sides_differ() {
        // A mono song is the same on both sides at any width, bit for bit.
        let song = noise(500);
        for width in [0., 0.35, 1.9, 2.] {
            let out: Vec<f32> = fit_with(buffer(1, song.clone()), 2, wide(width)).collect();
            assert!(bits(&out) == bits(&song.iter().flat_map(|sample| [*sample; 2]).collect::<Vec<_>>()), "{width}");
        }
        // In the mix of a 5.1 song the centre stays, and the rest is moved.
        let got = shares_with(6, 2, wide(2.));
        assert_close(&got[0], &[1.5, -0.5, G, 0., 1.5 * G, -0.5 * G], "left");
        assert_close(&got[1], &[-0.5, 1.5, G, 0., -0.5 * G, 1.5 * G], "right");
        // Passed on channel for channel, or to one channel, there are no sides.
        let song = noise(6 * 300);
        let out: Vec<f32> = fit_with(buffer(6, song.clone()), 6, wide(2.)).collect();
        assert!(bits(&out) == bits(&song));
        assert_close(&shares_with(2, 1, wide(2.))[0], &[0.5, 0.5], "stereo to mono");
    }

    #[test]
    fn a_change_of_width_glides_there_and_back() {
        let shared = Arc::new(Shared::default());
        let steady = buffer(2, [0.5, 0.3].repeat(RATE as usize));
        let mut fitted = Fit::new(steady, NonZero::new(2).unwrap(), shared.clone());
        let mut out: Vec<f32> = fitted.by_ref().take(9_600).collect();
        for width in [2., 0., 1.] {
            shared.set(&wide(width));
            out.extend(fitted.by_ref().take(9_600));
        }
        // Half way after 25 ms, and there after 50.
        for (change, from, to) in [(9_600, 0.5, 0.6), (19_200, 0.6, 0.4), (28_800, 0.4, 0.5)] {
            let (half, there) = (out[change + 2_400], out[change + 4_800]);
            assert!((half - (from + to) / 2.).abs() < 0.002 && (there - to).abs() < 1e-6, "{half}, {there}");
        }
        let step = out.iter().zip(&out[2..]).fold(0f32, |most, (a, b)| most.max((b - a).abs()));
        assert!(step < 0.0002, "{step}");
        // As it came again, bit for bit.
        assert!(out[28_800 + 4_800..].chunks(2).all(|frame| frame == [0.5, 0.3]));
    }

    fn fed(crossfeed: Crossfeed) -> Effects {
        Effects { crossfeed, ..Effects::default() }
    }

    const STRENGTHS: [(Crossfeed, f32); 3] = [(Crossfeed::Light, 9.5), (Crossfeed::Medium, 6.), (Crossfeed::Strong, 4.5)];

    /// A tone that is on the left alone, for half a second.
    fn on_the_left(hz: f32, rate: u32) -> SamplesBuffer {
        let wave = |i: u32| 0.5 * (i as f32 * std::f32::consts::TAU * hz / rate as f32).sin();
        let samples: Vec<f32> = (0..rate / 2).flat_map(|i| [wave(i), 0.]).collect();
        SamplesBuffer::new(NonZero::new(2).unwrap(), NonZero::new(rate).unwrap(), samples)
    }

    /// How loud each side is once the sound has settled, in decibels against
    /// the tone of `on_the_left`.
    fn loudness(out: &[f32]) -> [f32; 2] {
        [0, 1].map(|side| {
            let settled = out.chunks(2).skip(out.len() / 4).map(|frame| f64::from(frame[side]).powi(2));
            let mean = settled.sum::<f64>() / (out.len() / 4) as f64;
            (10. * (mean / 0.125).log10()) as f32
        })
    }

    #[test]
    fn the_crossfeed_brings_a_side_to_the_other_ear_duller() {
        for rate in [44_100, 48_000, 88_200, 96_000, 192_000] {
            for (crossfeed, below) in STRENGTHS {
                let heard = |hz: f32| -> Vec<f32> { fit_with(on_the_left(hz, rate), 2, fed(crossfeed)).collect() };
                let what = format!("{crossfeed:?} at {rate} Hz");
                // The bass is that far below, and both sides together have as much of it as the one had.
                let out = heard(50.);
                let [left, right] = loudness(&out);
                assert!((left - right - below).abs() < 0.3, "{what}: {left}, {right}");
                for (got, was) in out.chunks(2).zip(on_the_left(50., rate).collect::<Vec<_>>().chunks(2)) {
                    assert!((got[0] + got[1] - was[0]).abs() < 1e-6, "{what}: {got:?} of {was:?}");
                }
                // Higher up there is less and less of it, and its own side is nearly as it was.
                let bass = right;
                for (hz, less) in [(1_000., 4.8), (5_000., 17.2)] {
                    let [left, right] = loudness(&heard(hz));
                    assert!((bass - right - less).abs() < 1., "{what}, a tone of {hz}: {right}, not {less} under {bass}");
                    assert!((-0.1..1.8).contains(&left), "{what}, a tone of {hz}: {left}");
                }
            }
        }
    }

    #[test]
    fn the_crossfeed_brings_a_side_to_the_other_ear_later() {
        for (rate, later) in [(44_100, 13), (48_000, 14), (96_000, 29), (192_000, 58)] {
            let samples = [1., 0.].repeat(1_000);
            let song = SamplesBuffer::new(NonZero::new(2).unwrap(), NonZero::new(rate).unwrap(), samples);
            let out: Vec<f32> = fit_with(song, 2, fed(Crossfeed::Medium)).collect();
            let reached = out.chunks(2).position(|frame| frame[1] != 0.);
            assert_eq!(reached, Some(later), "at {rate} Hz");
            assert!(out[..2 * later].chunks(2).all(|frame| frame == [1., 0.]), "at {rate} Hz");
        }
    }

    #[test]
    fn the_crossfeed_leaves_what_is_the_same_on_both_sides() {
        for (crossfeed, _) in STRENGTHS {
            // Bit for bit, and so as loud: a mono song, and a stereo one that is the same on both.
            let song = noise(2_000);
            let both: Vec<f32> = song.iter().flat_map(|sample| [*sample; 2]).collect();
            let out: Vec<f32> = fit_with(buffer(1, song.clone()), 2, fed(crossfeed)).collect();
            assert!(bits(&out) == bits(&both), "{crossfeed:?}");
            let out: Vec<f32> = fit_with(buffer(2, both.clone()), 2, fed(crossfeed)).collect();
            assert!(bits(&out) == bits(&both), "{crossfeed:?}");
            // With Mono, or no width at all, nothing is left for it.
            let song = noise(4_000);
            for made_one in [as_one(), wide(0.)] {
                let plain: Vec<f32> = fit_with(buffer(2, song.clone()), 2, made_one.clone()).collect();
                let out: Vec<f32> = fit_with(buffer(2, song.clone()), 2, Effects { crossfeed, ..made_one }).collect();
                assert!(bits(&out) == bits(&plain), "{crossfeed:?}");
            }
            // And where there is no left and right, there is none.
            for (channels, to) in [(6, 6), (2, 1)] {
                let plain: Vec<f32> = fit_with(buffer(channels, noise(6_000)), to, Effects::default()).collect();
                let out: Vec<f32> = fit_with(buffer(channels, noise(6_000)), to, fed(crossfeed)).collect();
                assert!(bits(&out) == bits(&plain), "{crossfeed:?}, {channels} to {to}");
            }
        }
    }

    #[test]
    fn balance_comes_after_the_crossfeed() {
        let song = noise(4_000);
        let heard = |balance: f32| -> Vec<f32> {
            fit_with(buffer(2, song.clone()), 2, Effects { balance, ..fed(Crossfeed::Strong) }).collect()
        };
        let (even, left) = (heard(0.), heard(-1.));
        assert!(even.chunks(2).zip(left.chunks(2)).all(|(even, left)| left[0] == even[0] && left[1] == 0.));
    }

    #[test]
    fn the_crossfeed_glides_in_and_out() {
        let shared = Arc::new(Shared::default());
        let song: Vec<f32> = on_the_left(100., RATE).collect::<Vec<_>>().repeat(4);
        let mut fitted = Fit::new(buffer(2, song.clone()), NonZero::new(2).unwrap(), shared.clone());
        let mut out: Vec<f32> = Vec::new();
        for crossfeed in [Crossfeed::Off, Crossfeed::Strong, Crossfeed::Light, Crossfeed::Off] {
            shared.set(&fed(crossfeed));
            out.extend(fitted.by_ref().take(2 * 9_600));
        }
        // No step larger than the tone's own and a little for the glide.
        for side in [0, 1] {
            let heard: Vec<f32> = out.chunks(2).map(|frame| frame[side]).collect();
            let step = heard.windows(2).fold(0f32, |most, pair| most.max((pair[1] - pair[0]).abs()));
            assert!(step < 0.5 * std::f32::consts::TAU * 100. / RATE as f32 + 0.0004, "side {side}: {step}");
        }
        // Untouched before it is switched on, and again 30 ms after it is off.
        let off = 2 * (3 * 9_600 + 1_440);
        assert!(bits(&out[..2 * 9_600]) == bits(&song[..2 * 9_600]));
        assert!(out[off - 200..off - 100].iter().any(|sample| *sample != 0.));
        assert!(bits(&out[off..]) == bits(&song[off..4 * 2 * 9_600]));
        assert!(out[2 * 9_600..off].chunks(2).any(|frame| frame[1].abs() > 0.1));
    }

    #[test]
    fn a_seek_leaves_nothing_of_the_crossfeed_behind() {
        let song: Vec<f32> = [1., 0.].repeat(RATE as usize / 2).into_iter().chain(vec![0.; RATE as usize]).collect();
        let mut fitted = fit_with(buffer(2, song), 2, fed(Crossfeed::Strong));
        assert!(fitted.by_ref().take(4_800).last().unwrap() > 0.3);
        fitted.try_seek(Duration::from_millis(750)).unwrap();
        assert!(fitted.all(|sample| sample == 0.));
    }

    #[test]
    fn a_sample_that_is_no_number_does_not_stay_in_the_crossfeed() {
        for odd in [f32::NAN, f32::INFINITY] {
            let mut song = noise(4_000);
            song[200] = odd;
            let out: Vec<f32> = fit_with(buffer(2, song), 2, fed(Crossfeed::Strong)).collect();
            // The limiter makes silence of what is left of it.
            let gone = out.iter().rposition(|sample| !sample.is_finite()).unwrap();
            assert!(gone < 240, "{odd}: still there at {gone}");
        }
    }

    #[test]
    fn a_crossfeed_that_is_not_known_is_off() {
        let read = |text: &str| serde_json::from_str::<Effects>(text).unwrap().crossfeed;
        assert_eq!(read(r#"{"width":1.5}"#), Crossfeed::Off);
        assert_eq!(read(r#"{"crossfeed":"overwhelming"}"#), Crossfeed::Off);
        for (crossfeed, word) in [
            (Crossfeed::Off, r#""off""#),
            (Crossfeed::Light, r#""light""#),
            (Crossfeed::Medium, r#""medium""#),
            (Crossfeed::Strong, r#""strong""#),
        ] {
            assert_eq!(serde_json::to_string(&crossfeed).unwrap(), word);
            assert_eq!(read(&format!(r#"{{"crossfeed":{word}}}"#)), crossfeed);
        }
    }

    #[test]
    fn balance_and_mono_leave_alone_what_has_no_left_and_right() {
        let both = Effects { balance: -1., ..as_one() };
        // Passed on channel for channel to as many channels.
        let song = noise(6 * 300);
        let out: Vec<f32> = fit_with(buffer(6, song.clone()), 6, both.clone()).collect();
        assert!(bits(&out) == bits(&song));
        // A mono output.
        assert_close(&shares_with(2, 1, both.clone())[0], &[0.5, 0.5], "stereo to mono");
        let song = noise(300);
        let out: Vec<f32> = fit_with(buffer(1, song.clone()), 1, both).collect();
        assert!(bits(&out) == bits(&song));
    }

    #[test]
    fn a_change_of_balance_glides_there_and_back() {
        let shared = Arc::new(Shared::default());
        let steady = buffer(2, vec![0.5; 2 * RATE as usize]);
        let mut fitted = Fit::new(steady, NonZero::new(2).unwrap(), shared.clone());
        let mut left: Vec<f32> = Vec::new();
        let mut hear = |fitted: &mut Fit<SamplesBuffer>, frames: usize| {
            let out: Vec<f32> = fitted.by_ref().take(frames * 2).collect();
            assert!(out.chunks(2).all(|frame| frame[1] == 0.5), "the right is left alone");
            left.extend(out.chunks(2).map(|frame| frame[0]));
        };
        hear(&mut fitted, 4_800);
        shared.set(&balanced(1.));
        hear(&mut fitted, 4_800);
        shared.set(&balanced(0.));
        hear(&mut fitted, 4_800);
        // Silent 50 ms after it was sent right, and whole again 50 ms after it came back.
        assert!(left[..4_800].iter().all(|sample| *sample == 0.5));
        assert!((0.05..0.45).contains(&left[4_800 + 1_200]), "{}", left[4_800 + 1_200]);
        assert!(left[4_800 + 2_400..9_600].iter().all(|sample| *sample == 0.), "{}", left[4_800 + 2_400]);
        assert!((0.05..0.45).contains(&left[9_600 + 1_200]), "{}", left[9_600 + 1_200]);
        assert!(left[9_600 + 2_400..].iter().all(|sample| *sample == 0.5), "{}", left[9_600 + 2_400]);
        let step = left.windows(2).fold(0f32, |most, pair| most.max((pair[1] - pair[0]).abs()));
        assert!(step < 0.001, "{step}");
    }

    /// The surround settings mean nothing to a stereo song, so changing them
    /// while it plays must not put it through the mixer for a moment.
    #[test]
    fn a_setting_that_changes_nothing_for_the_song_leaves_it_bit_for_bit() {
        let shared = Arc::new(Shared::default());
        let song = noise(2 * 9_600);
        let mut fitted = Fit::new(buffer(2, song.clone()), NonZero::new(2).unwrap(), shared.clone());
        let mut out: Vec<f32> = fitted.by_ref().take(4_800).collect();
        shared.set(&Effects { surround: Surround { level: MixLevel::Loudest, lfe: true }, ..Effects::default() });
        out.extend(fitted);
        assert!(bits(&out) == bits(&song));
    }

    #[test]
    fn the_copy_for_the_visualiser_knows_which_channels_carry_the_song() {
        assert_eq!(carrying(2, 2), 2);
        assert_eq!(carrying(1, 2), 2);
        assert_eq!(carrying(6, 2), 2);
        assert_eq!(carrying(6, 6), 6);
        assert_eq!(carrying(2, 6), 2);
        assert_eq!(carrying(1, 6), 2);
        assert_eq!(carrying(8, 6), 2);
        assert_eq!(carrying(2, 1), 1);
        assert_eq!(carrying(1, 1), 1);
    }

    #[test]
    fn the_outputs_channels_are_reported_from_the_start() {
        for (song, to) in [(1, 2), (2, 2), (6, 2), (2, 6), (6, 1)] {
            let mut fitted = fit(buffer(song, noise(song as usize * 100)), to, Surround::default());
            assert_eq!(fitted.channels().get(), to, "{song} to {to}, before the first sample");
            assert_eq!(fitted.sample_rate().get(), RATE);
            fitted.next();
            assert_eq!(fitted.channels().get(), to, "{song} to {to}");
            assert_eq!(fitted.count(), 100 * to as usize - 1, "{song} to {to}: as many frames out as in");
        }
    }

    #[test]
    fn a_song_with_the_outputs_channels_comes_out_bit_for_bit() {
        for channels in [1, 2, 6, 12] {
            let song = noise(channels as usize * 500);
            let out: Vec<f32> = fit(buffer(channels, song.clone()), channels, of(MixLevel::Loudest)).collect();
            assert!(bits(&out) == bits(&song), "{channels} channels");
        }
        // Negative nothing stays what it is.
        let out: Vec<f32> = fit(buffer(2, vec![-0., 0., -0., -0.]), 2, Surround::default()).collect();
        assert_eq!(bits(&out), bits(&[-0., 0., -0., -0.]));
    }

    #[test]
    fn a_mono_song_goes_to_both_sides_untouched() {
        let song = noise(500);
        let out: Vec<f32> = fit(buffer(1, song.clone()), 2, Surround::default()).collect();
        let both: Vec<f32> = song.iter().flat_map(|sample| [*sample; 2]).collect();
        assert!(bits(&out) == bits(&both));
        // On more than two, the others are silent.
        let out: Vec<f32> = fit(buffer(1, song.clone()), 6, Surround::default()).collect();
        let wanted: Vec<f32> = song.iter().flat_map(|x| [*x, *x, 0., 0., 0., 0.]).collect();
        assert!(bits(&out) == bits(&wanted));
    }

    #[test]
    fn a_stereo_song_takes_the_front_pair_of_more() {
        let song = noise(1_000);
        let out: Vec<f32> = fit(buffer(2, song.clone()), 6, Surround::default()).collect();
        let wanted: Vec<f32> = song.chunks(2).flat_map(|f| [f[0], f[1], 0., 0., 0., 0.]).collect();
        assert!(bits(&out) == bits(&wanted));
    }

    #[test]
    fn each_side_takes_its_front_the_centre_and_its_surrounds() {
        let loudest = of(MixLevel::Loudest);
        assert_mix(3, loudest, 1., [&[1., 0., G], &[0., 1., G]]);
        assert_mix(4, loudest, 1., [&[1., 0., G, 0.], &[0., 1., 0., G]]);
        assert_mix(5, loudest, 1., [&[1., 0., G, G, 0.], &[0., 1., G, 0., G]]);
        assert_mix(6, loudest, 1., [&[1., 0., G, 0., G, 0.], &[0., 1., G, 0., 0., G]]);
        assert_mix(7, loudest, 1., [&[1., 0., G, 0., 0.5, G, 0.], &[0., 1., G, 0., 0.5, 0., G]]);
        assert_mix(8, loudest, 1., [&[1., 0., G, 0., G, 0., G, 0.], &[0., 1., G, 0., 0., G, 0., G]]);
    }

    #[test]
    fn the_lfe_is_left_out_unless_asked_for() {
        let with = Surround { level: MixLevel::Loudest, lfe: true };
        assert_mix(6, with, 1., [&[1., 0., G, 0.5, G, 0.], &[0., 1., G, 0.5, 0., G]]);
        assert_mix(7, with, 1., [&[1., 0., G, 0.5, 0.5, G, 0.], &[0., 1., G, 0.5, 0.5, 0., G]]);
        assert_mix(8, with, 1., [&[1., 0., G, 0.5, G, 0., G, 0.], &[0., 1., G, 0.5, 0., G, 0., G]]);
        // Layouts without one are as they were.
        assert_mix(5, with, 1., [&[1., 0., G, G, 0.], &[0., 1., G, 0., G]]);
    }

    /// Decibels as a share.
    fn down(db: f32) -> f32 {
        10f32.powf(-db / 20.)
    }

    #[test]
    fn the_mix_level_makes_room() {
        let six: [&[f32]; 2] = [&[1., 0., G, 0., G, 0.], &[0., 1., G, 0., 0., G]];
        // Safe by the sum of the shares, Louder by the root of the sum of their squares.
        assert_mix(6, of(MixLevel::Safe), 1. / (1. + 2. * G), six);
        assert_mix(6, of(MixLevel::Louder), G, six);
        assert_mix(6, Surround::default(), 1. / (1. + 2. * G), six);
        // The figures the design gives, in decibels down.
        for (song, safe, louder) in [(3, 4.6, 1.8), (4, 4.6, 1.8), (5, 7.7, 3.0), (6, 7.7, 3.0), (7, 9.3, 3.5), (8, 9.9, 4.0)]
        {
            for (level, db) in [(MixLevel::Safe, safe), (MixLevel::Louder, louder), (MixLevel::Loudest, 0.)] {
                let front = shares(song, 2, of(level))[0][0];
                assert!((front - down(db)).abs() < 0.005, "{song} channels, {level:?}: {front}, not {db} dB down");
            }
        }
        let with = |level| Surround { level, lfe: true };
        assert!((shares(6, 2, with(MixLevel::Safe))[0][0] - down(9.3)).abs() < 0.005);
        assert!((shares(6, 2, with(MixLevel::Louder))[0][0] - down(3.5)).abs() < 0.005);
    }

    #[test]
    fn a_safe_mix_never_goes_over_full_volume() {
        for song in 3..=8u16 {
            for lfe in [false, true] {
                for to in [1, 2] {
                    // Every channel at full level, the same way. Half a second in
                    // all, so that the limiter's figure still tells of all of it.
                    let quarter = song as usize * RATE as usize / 4;
                    let full: Vec<f32> = [1f32, -1.].iter().flat_map(|x| vec![*x; quarter]).collect();
                    let held: Arc<Held> = Arc::default();
                    let surround = Surround { level: MixLevel::Safe, lfe };
                    let out: Vec<f32> = Limit::new(fit(buffer(song, full), to, surround), held.clone()).collect();
                    let loudest = out.iter().fold(0f32, |m, x| m.max(x.abs()));
                    assert!(loudest <= 1., "{song} channels, LFE {lfe}, to {to}: {loudest}");
                    assert!(loudest > 0.9999, "{song} channels, LFE {lfe}, to {to}: no more room than it takes, {loudest}");
                    assert_eq!(held.db(), 0., "{song} channels, LFE {lfe}, to {to}: the limiter stays idle");
                }
            }
        }
    }

    #[test]
    fn the_other_levels_can_go_over() {
        let full = || buffer(6, vec![1.; 6 * 100]);
        let out: Vec<f32> = fit(full(), 2, of(MixLevel::Louder)).collect();
        assert!(out.iter().all(|x| (x - (G + 1.)).abs() < 1e-5), "{}", out[0]);
        let out: Vec<f32> = fit(full(), 2, of(MixLevel::Loudest)).collect();
        assert!(out.iter().all(|x| (x - (1. + 2. * G)).abs() < 1e-5), "{}", out[0]);
    }

    #[test]
    fn more_than_eight_channels_play_their_first_two() {
        let song = noise(12 * 300);
        let out: Vec<f32> = fit(buffer(12, song.clone()), 2, Surround::default()).collect();
        let wanted: Vec<f32> = song.chunks(12).flat_map(|frame| [frame[0], frame[1]]).collect();
        assert!(bits(&out) == bits(&wanted));
    }

    #[test]
    fn a_mono_output_takes_the_mean_of_both_sides() {
        assert_close(&shares(2, 1, Surround::default())[0], &[0.5, 0.5], "stereo");
        let room = 1. / (1. + 2. * G);
        let wanted: Vec<f32> = [0.5, 0.5, G, 0., G / 2., G / 2.].iter().map(|share| share * room).collect();
        assert_close(&shares(6, 1, Surround::default())[0], &wanted, "5.1");
        assert_close(&shares(12, 1, Surround::default())[0][..3], &[0.5, 0.5, 0.], "twelve channels");
    }

    #[test]
    fn a_surround_song_on_another_surround_output_plays_as_stereo_in_front() {
        let room = 1. / (1. + 2. * G);
        let got = shares(6, 8, Surround::default());
        assert_close(&got[0], &[1., 0., G, 0., G, 0.].map(|share| share * room), "left");
        assert_close(&got[1], &[0., 1., G, 0., 0., G].map(|share| share * room), "right");
        for silent in &got[2..] {
            assert_eq!(bits(silent), bits(&[0.; 6]));
        }
    }

    /// A six-channel song whose left side is always above nothing and whose right is below.
    fn sides() -> SamplesBuffer {
        buffer(6, (0..RATE).flat_map(|_| [0.5, -0.5, 0.1, 0., 0.2, -0.3]).collect())
    }

    /// rodio seeks between any two samples, so the next one must be for the channel whose turn it is.
    #[test]
    fn a_seek_in_mid_frame_keeps_left_and_right() {
        for level in [MixLevel::Safe, MixLevel::Loudest] {
            let mut fitted = fit(sides(), 2, of(level));
            let mut out: Vec<f32> = fitted.by_ref().take(3).collect();
            fitted.try_seek(Duration::from_millis(500)).unwrap();
            out.extend(fitted.take(2_000));
            assert_eq!(out.len(), 2_003);
            for (i, sample) in out.iter().enumerate() {
                assert_eq!(*sample > 0., i % 2 == 0, "sample {i} is {sample}");
            }
        }
        // And a mono song put on both sides goes on with a whole frame of its own.
        let ramp: Vec<f32> = (0..RATE).map(|i| i as f32 / RATE as f32).collect();
        let mut fitted = fit(buffer(1, ramp), 2, Surround::default());
        assert_eq!(fitted.by_ref().take(3).count(), 3);
        fitted.try_seek(Duration::from_millis(500)).unwrap();
        let out: Vec<f32> = fitted.take(5).collect();
        assert_eq!(out[0], 0.5, "the right of the frame sought to");
        assert!(out[1] == out[2] && out[3] == out[4] && out[1] > out[0] && out[3] > out[1], "{out:?}");
    }

    #[test]
    fn spans_end_on_whole_frames() {
        for (song, to) in [(1, 2), (2, 2), (6, 2), (2, 6), (6, 1)] {
            let mut fitted = fit(buffer(song, noise(song as usize * 1_000)), to, Surround::default());
            let (to, mut samples) = (to as usize, 0);
            loop {
                let span = fitted.current_span_len().unwrap();
                // Asked in the middle of a frame too, it ends where a frame does.
                assert_eq!((samples + span) % to, 0, "{song} to {to}: {span} after {samples}");
                assert!(span <= 32_768, "{span}");
                assert_eq!(span == 0, fitted.is_exhausted());
                if fitted.next().is_none() {
                    assert_eq!(span, 0);
                    break;
                }
                assert!(span > 0);
                samples += 1;
            }
            assert_eq!(samples, 1_000 * to, "{song} to {to}");
        }
    }

    /// A span no longer than rodio reads at a time, cut to whole frames.
    #[test]
    fn a_long_span_is_cut_to_whole_frames() {
        let fitted = fit(buffer(1, vec![0.25; 100_000]), 6, Surround::default());
        assert_eq!(fitted.current_span_len(), Some(32_766));
    }

    /// Spans one after another, each with channels of its own.
    struct Spans(Vec<SamplesBuffer>);

    impl Iterator for Spans {
        type Item = f32;

        fn next(&mut self) -> Option<f32> {
            let sample = self.0[0].next();
            // Tells of the next span as soon as this one is used up, as the resampler does.
            if self.0.len() > 1 && self.0[0].len() == 0 {
                self.0.remove(0);
            }
            sample
        }
    }

    impl rodio::Source for Spans {
        fn current_span_len(&self) -> Option<usize> {
            Some(self.0[0].len())
        }
        fn channels(&self) -> rodio::ChannelCount {
            self.0[0].channels()
        }
        fn sample_rate(&self) -> rodio::SampleRate {
            self.0[0].sample_rate()
        }
        fn total_duration(&self) -> Option<Duration> {
            None
        }
    }

    #[test]
    fn a_change_of_channels_midway_plays_on() {
        let mono = || buffer(1, vec![0.1; 50]);
        let stereo = buffer(2, (0..50).flat_map(|_| [0.25, -0.25]).collect());
        let six = buffer(6, (0..50).flat_map(|_| [0.5, -0.5, 0., 0., 0., 0.]).collect());
        let mut fitted = fit(Spans(vec![mono(), stereo, six, mono()]), 2, of(MixLevel::Loudest));
        let mut out = Vec::new();
        while let Some(span) = fitted.current_span_len().filter(|span| *span > 0) {
            assert_eq!(span % 2, 0);
            assert_eq!(fitted.channels().get(), 2);
            out.extend(fitted.by_ref().take(span));
        }
        let wanted: Vec<f32> = [[0.1, 0.1], [0.25, -0.25], [0.5, -0.5], [0.1, 0.1]]
            .iter()
            .flat_map(|frame| frame.repeat(50))
            .collect();
        assert_eq!(out, wanted);
    }

    #[test]
    fn a_song_that_ends_in_mid_frame_ends_on_a_whole_one() {
        let out: Vec<f32> = fit(buffer(2, vec![0.25, -0.25, 0.5]), 2, Surround::default()).collect();
        assert_eq!(out, [0.25, -0.25, 0.5, 0.]);
        assert!(fit(buffer(6, Vec::new()), 2, Surround::default()).next().is_none());
    }

    /// Half a second of a 5.1 song with every channel at a steady 0.2.
    fn steady() -> SamplesBuffer {
        buffer(6, vec![0.2; 6 * RATE as usize / 2])
    }

    #[test]
    fn a_change_of_mix_level_glides() {
        let shared = told(of(MixLevel::Safe));
        let mut fitted = Fit::new(steady(), NonZero::new(2).unwrap(), shared.clone());
        let (safe, loudest) = (0.2, 0.2 * (1. + 2. * G));
        let mut out: Vec<f32> = fitted.by_ref().take(9_600).collect();
        assert!(out.iter().all(|x| (x - safe).abs() < 1e-5), "{}", out[0]);
        shared.set(&Effects { surround: of(MixLevel::Loudest), ..Effects::default() });
        let change = out.len();
        out.extend(fitted);
        // Part of the way after 25 ms, all of it after 50, and no jump on the way.
        let at = |ms: usize| out[change + RATE as usize * ms / 1_000 * 2];
        assert!((safe + 0.05..loudest - 0.05).contains(&at(25)), "{}", at(25));
        assert!((at(50) - loudest).abs() < 1e-5, "{}", at(50));
        assert!((out[out.len() - 1] - loudest).abs() < 1e-5);
        let step = out.chunks(2).map(|frame| frame[0]).collect::<Vec<_>>().windows(2).fold(0f32, |m, w| m.max((w[1] - w[0]).abs()));
        assert!(step < 0.001, "{step}");
        // Both sides move together.
        assert!(out.chunks(2).all(|frame| frame[0] == frame[1]));
    }

    #[test]
    fn a_song_starts_at_the_mix_level_set() {
        let mut fitted = fit(steady(), 2, of(MixLevel::Loudest));
        assert!((fitted.next().unwrap() - 0.2 * (1. + 2. * G)).abs() < 1e-5);
    }

    #[test]
    fn settings_from_before_load_safe_and_without_the_lfe() {
        let effects: Effects = serde_json::from_str(r#"{"eq_on":true}"#).unwrap();
        assert_eq!(effects.surround, Surround { level: MixLevel::Safe, lfe: false });
        assert_eq!(effects.width, 1.);
        let effects: Effects = serde_json::from_str(r#"{"surround":{"level":"louder","lfe":true}}"#).unwrap();
        assert_eq!(effects.surround, Surround { level: MixLevel::Louder, lfe: true });
        assert_eq!(serde_json::to_string(&of(MixLevel::Loudest)).unwrap(), r#"{"level":"loudest","lfe":false}"#);
    }
}
