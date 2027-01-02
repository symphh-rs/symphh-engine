//! Audio output and processing.
//!
//! Sound goes decoder (on a thread of its own while the song is still
//! arriving, see `ahead`) → `Dsp` (levelling, equaliser, bass and treble) →
//! `Resample` (to the output's rate) → `Fit` (to the output's channels; stereo
//! width, mono, crossfeed, balance) → `Stretch` (another speed at the same
//! pitch, another key) → `Limit` (nothing over full volume) → `Ebb` (no click
//! where a song is over as it goes down) → `Leap` (a soft jump within the
//! song) → `Faded` (the deck's fade, and its dip) → `Tap` (copy for the
//! visualiser) → `Faded` (the volume) → `Late` (silence while the song before
//! goes down) → one of the decks → the output device.
//! rodio is so handed sound it has nothing to convert, but for a speed that
//! moves the pitch: that one is rodio's own.
//! Several decks let one track fade out while the next fades in. The device
//! stream lives on its own thread (it is not `Send` on every platform); the
//! deck handles are used from the UI thread. That thread can open the output
//! again and move the decks over to it, for a phone that lost its headphones,
//! and close it meanwhile, for one that is paused.

use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::io::{Cursor, Read, Seek};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result, anyhow};
use rodio::cpal::{self, traits::HostTrait as _};
use rodio::mixer::Mixer;
use rodio::{DeviceSinkBuilder, DeviceSinkError, DeviceTrait as _, MixerDeviceSink};
use serde::{Deserialize, Serialize};

use crate::ahead::{Ahead, Wait};
use crate::channels::{Crossfeed, Feed, Fit, Surround, carrying};
use crate::equaliser::{Band, Biquad, MOST, MOST_FILTERS};
use crate::limiter::{Held, Limit};
use crate::resample::{LONGEST_SPAN, Layout, Left, Resample, Resampling};
use crate::sources::{Arriving, Codec, sniff};
use crate::stretch::{FASTEST, SLOWEST, Stretch, Tempo, can_keep, tidy_key};

/// Centre frequencies of the equaliser's ten bands, an octave apart.
pub const EQ_BANDS: [f32; 10] = [31., 62., 125., 250., 500., 1000., 2000., 4000., 8000., 16000.];
/// How far a band, the pre-amp, the bass or the treble can be raised or cut,
/// in decibels.
pub const EQ_RANGE: f32 = 12.;
/// The most the stereo width can be set to. The least is 0.0.
pub const WIDEST: f32 = 2.;

/// Named equaliser curves, in decibels per band.
pub const EQ_PRESETS: [(&str, [f32; 10]); 10] = [
    ("Flat", [0.; 10]),
    ("Bass boost", [6., 5., 4., 2., 0., 0., 0., 0., 0., 0.]),
    ("Bass cut", [-6., -5., -4., -2., 0., 0., 0., 0., 0., 0.]),
    ("Treble boost", [0., 0., 0., 0., 0., 0., 2., 4., 5., 6.]),
    ("Vocal", [-2., -2., -1., 1., 3., 4., 3., 1., 0., -1.]),
    ("Rock", [4., 3., 2., 0., -1., -1., 1., 2., 3., 4.]),
    ("Pop", [-1., 0., 2., 3., 3., 2., 0., -1., -1., -1.]),
    ("Jazz", [3., 2., 1., 2., -1., -1., 0., 1., 2., 3.]),
    ("Classical", [3., 2., 1., 0., 0., 0., -1., -1., 1., 2.]),
    ("Electronic", [5., 4., 1., 0., -2., 1., 0., 1., 4., 5.]),
];

/// Everything the stages of the chain can be told to do. Saved with the settings.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Effects {
    pub eq_on: bool,
    /// Decibels per band, in `EQ_BANDS` order.
    pub eq: [f32; 10],
    /// `bands` are the equaliser, in place of the ten in `eq`.
    pub parametric: bool,
    /// Bands with places and widths of their own (see `equaliser`).
    pub bands: Vec<Band>,
    /// Overall gain in decibels, applied whether or not the equaliser is on.
    pub preamp: f32,
    /// How far the bass and the treble are raised or cut, in decibels up to
    /// `EQ_RANGE`, whether or not the equaliser is on (see `tone`).
    pub bass: f32,
    pub treble: f32,
    /// -1.0 (all left) to 1.0 (all right).
    pub balance: f32,
    /// Play left and right as their average.
    pub mono: bool,
    /// How far apart left and right are: 0.0 (the same on both) to `WIDEST`,
    /// 1.0 being as they came. Mono leaves nothing for it to do.
    pub width: f32,
    /// How much each ear hears of the other side. For headphones.
    pub crossfeed: Crossfeed,
    /// How songs at another rate than the output's are converted.
    pub resampling: Resampling,
    /// How songs with more than two channels are mixed down.
    pub surround: Surround,
}

impl Default for Effects {
    fn default() -> Self {
        Self {
            eq_on: false,
            eq: [0.; 10],
            parametric: false,
            bands: Vec::new(),
            preamp: 0.,
            bass: 0.,
            treble: 0.,
            balance: 0.,
            mono: false,
            width: 1.,
            crossfeed: Crossfeed::Off,
            resampling: Resampling::default(),
            surround: Surround::default(),
        }
    }
}

impl Effects {
    /// Settings with what is out of range brought into it.
    pub fn tidied(mut self) -> Self {
        self.resampling = self.resampling.tidied();
        let tidy = |value: f32, (least, most): (f32, f32), new: f32| {
            if value.is_nan() { new } else { value.clamp(least, most) }
        };
        self.width = tidy(self.width, (0., WIDEST), 1.);
        self.bass = tidy(self.bass, (-EQ_RANGE, EQ_RANGE), 0.);
        self.treble = tidy(self.treble, (-EQ_RANGE, EQ_RANGE), 0.);
        self.bands.iter_mut().for_each(|band| *band = band.tidied());
        self
    }

    /// With room for all the bands there can be, for `copy`.
    fn with_room() -> Self {
        Self { bands: Vec::with_capacity(MOST), ..Self::default() }
    }

    /// Become the same as `other`, in the room there is: the audio thread may
    /// not ask for more. Bands past the last that is run are left out.
    fn copy(&mut self, other: &Self) {
        let mut bands = std::mem::take(&mut self.bands);
        bands.clear();
        bands.extend(other.bands.iter().take(MOST));
        *self = Self { bands, ..*other };
    }
}

fn db(decibels: f32) -> f32 {
    10f32.powf(decibels / 20.)
}

/// Whether a band of the equaliser runs a filter: flat ones are left out, and
/// ones above what the song's sample rate can carry, where that is known.
pub fn band_runs(hz: f32, gain: f32, rate: Option<u32>) -> bool {
    gain.abs() > 0.05 && rate.is_none_or(|rate| hz < rate as f32 * 0.45)
}

/// The effects every playing source reads, with a counter that says when they changed.
#[derive(Default)]
pub struct Shared {
    effects: Mutex<Effects>,
    version: AtomicU64,
}

impl Shared {
    pub(crate) fn set(&self, effects: &Effects) {
        if let Ok(mut current) = self.effects.lock() {
            *current = effects.clone().tidied();
        }
        self.version.fetch_add(1, Ordering::Relaxed);
    }

    /// What `take` has of the effects, when they have changed since `seen` and
    /// are not being written just now. Never waits, so the audio thread can ask.
    pub(crate) fn newer<T>(&self, seen: &mut u64, take: impl FnOnce(&Effects) -> T) -> Option<T> {
        let version = self.version.load(Ordering::Relaxed);
        if version == *seen {
            return None;
        }
        let effects = self.effects.try_lock().ok()?;
        *seen = version;
        Some(take(&effects))
    }
}

/// What a song leaves to the next, for the audio thread to fetch. It is locked
/// once here, as a Mac and an iPhone ask for room in memory the first time.
pub(crate) fn to_leave<T>(nothing: T) -> Arc<Mutex<T>> {
    let left = Arc::new(Mutex::new(nothing));
    drop(left.lock());
    left
}

/// A level of a deck's (0.0..=1.0): where it is, where it is heading, and how
/// many seconds a full swing takes. Stored as bits so the audio thread, which
/// moves it on, never waits.
struct Fade {
    level: AtomicU32,
    target: AtomicU32,
    seconds: AtomicU32,
}

impl Fade {
    fn new() -> Self {
        let bits = |value: f32| AtomicU32::new(value.to_bits());
        Self { level: bits(1.), target: bits(1.), seconds: bits(0.1) }
    }

    fn level(&self) -> f32 {
        f32::from_bits(self.level.load(Ordering::Relaxed))
    }

    fn target(&self) -> f32 {
        f32::from_bits(self.target.load(Ordering::Relaxed))
    }

    fn seconds(&self) -> f32 {
        f32::from_bits(self.seconds.load(Ordering::Relaxed))
    }

    /// Head for a level from wherever it is.
    fn set(&self, target: f32, seconds: f32) {
        self.seconds.store(seconds.max(0.005).to_bits(), Ordering::Relaxed);
        self.target.store(target.to_bits(), Ordering::Relaxed);
    }

    /// Be there at once. For a deck that is silent: in a song it would click.
    fn put(&self, level: f32) {
        self.set(level, 0.);
        self.level.store(level.to_bits(), Ordering::Relaxed);
    }

    /// Be where it is heading. For the audio thread, while the deck is silent.
    fn arrive(&self) {
        self.level.store(self.target.load(Ordering::Relaxed), Ordering::Relaxed);
    }

    /// How many seconds it still takes to silence, where it is heading there.
    fn to_silence(&self) -> Option<f32> {
        (self.target() == 0.).then(|| self.level() * self.seconds())
    }

    /// The level one frame on, of which there are `rate` a second. For the
    /// audio thread alone.
    fn step(&self, rate: u32) -> f32 {
        let (level, target) = (self.level(), self.target());
        if level == target {
            return level;
        }
        let step = 1. / (self.seconds() * rate as f32);
        let next = if level < target { (level + step).min(target) } else { (level - step).max(target) };
        // What was `put` there in the meantime stays.
        let _ = self.level.compare_exchange(level.to_bits(), next.to_bits(), Ordering::Relaxed, Ordering::Relaxed);
        next
    }
}

/// How long a song may take to fade out that gives way to one just told to
/// play, while a louder one is fading out as well, in seconds.
const GIVE_WAY: f32 = 0.03;

/// The longest the sound can take to go down for a skip or to come up after a
/// jump, in seconds.
pub const LONGEST_CUT: f32 = 0.5;
/// How long it takes at most to go down for a jump. It is waited for, so it is
/// shorter than the way up.
const JUMP_DOWN: f32 = 0.04;

/// How long a change of the volume takes, in seconds.
const VOLUME_GLIDE: f32 = 0.03;

/// One song's levelling gain in decibels, which can be changed while it plays.
/// Stored as bits so the audio thread never waits.
struct Gain(AtomicU32);

impl Gain {
    fn new(db: f32) -> Self {
        Self(AtomicU32::new(db.to_bits()))
    }

    fn set(&self, db: f32) {
        self.0.store(db.to_bits(), Ordering::Relaxed);
    }

    fn db(&self) -> f32 {
        f32::from_bits(self.0.load(Ordering::Relaxed))
    }
}

/// How long a change of a song's gain or of the pre-amp takes, in seconds.
const GAIN_GLIDE: f32 = 0.05;
/// How long the sound takes to pass from one set of filters to another.
const CROSSING: f32 = 0.03;

/// A factor on its way to another one, a little with every frame.
#[derive(Clone, Copy)]
pub(crate) struct Glide {
    now: f32,
    goal: f32,
    /// Frames it still takes. Counted, so that it gets there even when a step
    /// is too small to change it.
    left: u32,
}

impl Glide {
    pub(crate) fn at(level: f32) -> Self {
        Self { now: level, goal: level, left: 0 }
    }

    /// Whether it is at `level` and stays there.
    pub(crate) fn is_at(&self, level: f32) -> bool {
        self.left == 0 && self.now == level
    }

    /// Head for `goal`, to be there in so many frames.
    pub(crate) fn to(&mut self, goal: f32, frames: u32) {
        self.goal = goal;
        self.left = frames;
    }

    /// The factor one frame on.
    pub(crate) fn step(&mut self) -> f32 {
        if self.left > 0 {
            self.now += (self.goal - self.now) / self.left as f32;
            self.left -= 1;
            if self.left == 0 {
                self.now = self.goal;
            }
        }
        self.now
    }
}

/// The filters of the bands that run.
struct Filters {
    /// Which of the two equalisers the bands are of.
    parametric: bool,
    /// Each with its place in the equaliser. The bass and the treble have
    /// places of their own behind the last there.
    bands: Vec<(usize, Band)>,
    /// A filter for each band, for the first channel, then the next.
    filters: Vec<Biquad>,
}

impl Filters {
    /// None yet, with room for all there can be: the audio thread may not ask for more.
    fn with_room(channels: u16) -> Self {
        let filters = Vec::with_capacity(MOST_FILTERS * channels as usize);
        Self { parametric: false, bands: Vec::with_capacity(MOST_FILTERS), filters }
    }

    /// Become those for these effects and this layout. A band that ran
    /// `before` goes on from where it was.
    fn set(&mut self, effects: &Effects, (channels, rate): (u16, u32), before: &Self) {
        self.parametric = effects.parametric;
        self.bands.clear();
        self.bands.extend(effects.each_filter(rate));
        self.filters.clear();
        for channel in 0..channels as usize {
            let was = before.filters.get(channel * before.bands.len()..).unwrap_or_default();
            for (place, band) in &self.bands {
                let new = Biquad::new(*band, rate as f32);
                let old = before.bands.iter().zip(was).find(|((at, _), _)| at == place);
                let old = old.filter(|_| before.parametric == self.parametric || *place >= MOST);
                self.filters.push(old.map_or(new, |(_, old)| new.after(old)));
            }
        }
    }

    /// Become what `other` is, in the room there is.
    fn copy(&mut self, other: &Self) {
        self.parametric = other.parametric;
        self.bands.clone_from(&other.bands);
        self.filters.clone_from(&other.filters);
    }

    fn run(&mut self, channel: usize, sample: f32) -> f32 {
        let each = self.bands.len();
        if each == 0 {
            return sample;
        }
        let filters = &mut self.filters[channel * each..][..each];
        filters.iter_mut().fold(f64::from(sample), |sound, filter| filter.run(sound)) as f32
    }

    fn forget(&mut self) {
        self.filters.iter_mut().for_each(Biquad::forget);
    }
}

/// What a song's `Dsp` was at when it ended, and the layout that was for. A
/// song that joins it goes on from there, also with a change that is under way:
/// a filter that starts anew in the middle of a sound clicks.
struct Ended {
    layout: (u16, u32),
    seen: u64,
    effects: Effects,
    level: Glide,
    filters: Filters,
    before: Filters,
    crossing: u32,
}

impl Ended {
    /// Nothing yet, with room for all there can be.
    fn with_room(channels: u16) -> Self {
        Self {
            layout: (0, 0),
            seen: u64::MAX,
            effects: Effects::with_room(),
            level: Glide::at(1.),
            filters: Filters::with_room(channels),
            before: Filters::with_room(channels),
            crossing: 0,
        }
    }
}

/// What is left of a song for one that joins it, by each stage. The stretcher has its own
/// way for that, see `Tempo`.
#[derive(Clone)]
struct Ends {
    filters: Arc<Mutex<Ended>>,
    converter: Arc<Mutex<Left>>,
    feed: Arc<Mutex<Feed>>,
    limiter: Arc<Held>,
}

/// Applies levelling, the equaliser, the bass and the treble to a source.
/// Balance and Mono come later, in `Fit`, once the song is a left and a right.
struct Dsp<S> {
    source: S,
    shared: Arc<Shared>,
    /// This track's own gain (volume levelling), as it is asked for.
    gain: Arc<Gain>,
    /// The gain and the pre-amp that were last asked for, in decibels, and
    /// the two as one multiplier.
    asked: (f32, f32),
    level: Glide,
    seen: u64,
    effects: Effects,
    /// The song has begun, with the effects as they were set by then. Only
    /// later changes glide.
    begun: bool,
    /// The stream layout the filters were built for.
    layout: (u16, u32),
    filters: Filters,
    /// The filters before the last change, and for how many more frames they
    /// are heard as well, less and less.
    before: Filters,
    crossing: u32,
    /// Where the song this one joins has left its filters, until the first
    /// frame, and where this one leaves them.
    joins: Option<Arc<Mutex<Ended>>>,
    leaves: Option<Arc<Mutex<Ended>>>,
    /// One processed frame waiting to be handed out, and how much of it has been.
    frame: Vec<f32>,
    given: usize,
}

impl<S: rodio::Source> Dsp<S> {
    fn new(source: S, shared: Arc<Shared>, gain: Arc<Gain>) -> Self {
        let channels = source.channels().get();
        Self {
            source,
            shared,
            gain,
            asked: (0., 0.),
            level: Glide::at(1.),
            // Guaranteed to differ, so the first frame loads the effects.
            seen: u64::MAX,
            effects: Effects::with_room(),
            begun: false,
            layout: (0, 0),
            filters: Filters::with_room(channels),
            before: Filters::with_room(channels),
            crossing: 0,
            joins: None,
            leaves: None,
            frame: Vec::with_capacity(channels as usize),
            given: 0,
        }
    }

    /// Go on from where the song before this one was, when it has one.
    fn go_on(&mut self, layout: (u16, u32)) {
        let Some(before) = self.joins.take() else { return };
        // Nobody else has it by now: that song is over.
        if let Ok(ended) = before.try_lock() && ended.layout == layout {
            self.layout = layout;
            self.seen = ended.seen;
            self.effects.copy(&ended.effects);
            self.filters.copy(&ended.filters);
            self.before.copy(&ended.before);
            self.crossing = ended.crossing;
            // The gain is this song's own, and as far on its way as that one's.
            self.asked = (self.gain.db(), self.effects.preamp);
            let goal = db(self.asked.0) * db(self.asked.1);
            let share = if ended.level.left > 0 { ended.level.now / ended.level.goal } else { 1. };
            self.level = Glide { now: goal * share, goal, left: ended.level.left };
            self.begun = true;
        }
    }

    fn leave(&self) {
        if self.begun && let Some(leaves) = &self.leaves && let Ok(mut ended) = leaves.try_lock() {
            ended.layout = self.layout;
            ended.seen = self.seen;
            ended.effects.copy(&self.effects);
            ended.level = self.level;
            ended.filters.copy(&self.filters);
            ended.before.copy(&self.before);
            ended.crossing = self.crossing;
        }
    }

    /// Pick up changed settings; never wait for the UI thread to finish writing them.
    fn follow(&mut self, channels: u16, rate: u32) {
        let begun = self.begun;
        let frames = |seconds: f32| (seconds * rate as f32).round().max(1.) as u32;
        let same_layout = (channels, rate) == self.layout;
        // One change is carried through before the next is looked at.
        let changed = self.crossing == 0 && self.shared.newer(&mut self.seen, |new| self.effects.copy(new)).is_some();
        self.begun = self.seen != u64::MAX;
        let runs = |filters: &Filters| self.effects.each_filter(rate).eq(filters.bands.iter().copied());
        if !same_layout || (changed && !runs(&self.filters)) {
            self.layout = (channels, rate);
            std::mem::swap(&mut self.filters, &mut self.before);
            self.filters.set(&self.effects, self.layout, &self.before);
            self.crossing = if begun && same_layout { frames(CROSSING) } else { 0 };
        }
        let asked = (self.gain.db(), self.effects.preamp);
        if !begun || asked != self.asked {
            self.asked = asked;
            let goal = db(asked.0) * db(asked.1);
            if begun {
                self.level.to(goal, frames(GAIN_GLIDE));
            } else {
                self.level = Glide::at(goal);
            }
        }
    }

    /// Read and process the next frame (one sample per channel). False at the end.
    fn fill(&mut self) -> bool {
        let channels = self.source.channels().get();
        let rate = self.source.sample_rate().get();
        for _ in 0..channels {
            match self.source.next() {
                Some(sample) => self.frame.push(sample),
                None if self.frame.is_empty() => {
                    self.leave();
                    return false;
                }
                None => self.frame.push(0.),
            }
        }
        // Zero, but for a seek that came in the middle of a frame.
        self.given %= channels as usize;

        self.go_on((channels, rate));
        self.follow(channels, rate);
        let gain = self.level.step();
        let before = self.crossing as f32 / (CROSSING * rate as f32).round().max(1.);
        for (channel, sample) in self.frame.iter_mut().enumerate() {
            let sound = *sample * gain;
            *sample = self.filters.run(channel, sound);
            if self.crossing > 0 {
                *sample += (self.before.run(channel, sound) - *sample) * before;
            }
        }
        self.crossing = self.crossing.saturating_sub(1);
        true
    }
}

impl<S: rodio::Source> Iterator for Dsp<S> {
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

impl<S: rodio::Source> rodio::Source for Dsp<S> {
    fn current_span_len(&self) -> Option<usize> {
        self.source.current_span_len()
    }

    fn channels(&self) -> rodio::ChannelCount {
        self.source.channels()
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
        self.filters.forget();
        self.crossing = 0;
        Ok(())
    }
}

/// Applies a level of the deck's to a source: its fade, and the volume. The
/// fade comes after the resampler, which reads ahead: a fade put before it
/// would be heard late. It comes after the limiter too, which would undo part
/// of a loud song's fade, and let two loud songs in a crossfade add up to more
/// than full volume. The volume comes last, so that the visualiser's copy is
/// as large at any volume.
struct Faded<S> {
    source: S,
    fade: Arc<Fade>,
    /// It is the fade from one song to the next: a song that has faded out is
    /// over, and one lined up behind it never begins.
    ends: bool,
    begun: bool,
    /// The level of the current frame.
    level: f32,
    /// How much of the current frame has been given. A seek leaves it as it
    /// is: what comes next is for the channel whose turn it is.
    given: u16,
}

impl<S: rodio::Source> Faded<S> {
    fn new(source: S, fade: Arc<Fade>) -> Self {
        Self { source, fade, ends: false, begun: false, level: 0., given: 0 }
    }
}

impl<S: rodio::Source> Iterator for Faded<S> {
    type Item = rodio::Sample;

    fn next(&mut self) -> Option<Self::Item> {
        // Asked first: with a frame's last sample the source may already tell of the next.
        let channels = self.source.channels().get();
        if self.given == 0 && self.ends && self.fade.target() == 0. && (self.fade.level() == 0. || !self.begun) {
            return None;
        }
        let sample = self.source.next()?;
        if self.given == 0 {
            self.begun = true;
            self.level = self.fade.step(self.source.sample_rate().get());
        }
        self.given = (self.given + 1) % channels;
        Some(sample * self.level)
    }
}

impl<S: rodio::Source> rodio::Source for Faded<S> {
    fn current_span_len(&self) -> Option<usize> {
        self.source.current_span_len()
    }

    fn channels(&self) -> rodio::ChannelCount {
        self.source.channels()
    }

    fn sample_rate(&self) -> rodio::SampleRate {
        self.source.sample_rate()
    }

    fn total_duration(&self) -> Option<Duration> {
        self.source.total_duration()
    }

    fn try_seek(&mut self, pos: Duration) -> Result<(), rodio::source::SeekError> {
        self.source.try_seek(pos)
    }
}

/// The place a song is to go on from as soon as its sound is down.
struct Jump {
    /// In nanoseconds, or `NOWHERE`.
    to: AtomicU64,
    /// How long the sound takes to come up again there, as bits.
    seconds: AtomicU32,
    /// It could not be gone to.
    failed: AtomicBool,
    /// The level the song ended at, as bits: below 1.0 when that was on the
    /// way up. The one that joins it comes up from there.
    ended: AtomicU32,
}

impl Jump {
    const NOWHERE: u64 = u64::MAX;

    fn new() -> Self {
        Self {
            to: AtomicU64::new(Self::NOWHERE),
            seconds: AtomicU32::new(0),
            failed: AtomicBool::new(false),
            ended: AtomicU32::new(1f32.to_bits()),
        }
    }

    fn set(&self, to: Duration, seconds: f32) {
        self.seconds.store(seconds.to_bits(), Ordering::Relaxed);
        self.to.store(to.as_nanos() as u64, Ordering::Relaxed);
    }

    /// Stay after all.
    fn cancel(&self) {
        self.to.store(Self::NOWHERE, Ordering::Relaxed);
    }

    fn to(&self) -> Option<Duration> {
        // With the song's own place, which is set before this is taken back.
        let to = self.to.load(Ordering::Acquire);
        (to != Self::NOWHERE).then(|| Duration::from_nanos(to))
    }

    /// It is there. A place asked for in the meantime is still to come.
    fn arrived(&self, at: Duration) {
        let at = at.as_nanos() as u64;
        let _ = self.to.compare_exchange(at, Self::NOWHERE, Ordering::Release, Ordering::Relaxed);
    }
}

/// How long a song that is over takes to silence, in seconds.
const EBB: f32 = 0.005;

/// Has a song that is over while it goes down, for a jump or for another song,
/// go on to silence from its last frame. Its wave need not be at zero there, as
/// the very end of it is made with the beginning of the song that was to join it.
struct Ebb<S> {
    source: S,
    jump: Arc<Jump>,
    fade: Arc<Fade>,
    /// The song's last frame, and how much of the current one has been given.
    last: Vec<f32>,
    given: usize,
    /// The song is over, and the level of what is given since.
    over: bool,
    level: f32,
}

impl<S: rodio::Source> Ebb<S> {
    fn new(source: S, jump: Arc<Jump>, fade: Arc<Fade>) -> Self {
        let last = vec![0.; source.channels().get() as usize];
        Self { source, jump, fade, last, given: 0, over: false, level: 1. }
    }

    /// Go one frame on after the song's end. False once there is no need to.
    fn step(&mut self) -> bool {
        self.level = (self.level - 1. / (EBB * self.source.sample_rate().get() as f32)).max(0.);
        let fades = self.fade.target() == 0. && self.fade.level() > 0.;
        // A jump is waited for in silence, as the song goes on with it.
        self.jump.to().is_some() || fades && self.level > 0.
    }
}

impl<S: rodio::Source> Iterator for Ebb<S> {
    type Item = rodio::Sample;

    fn next(&mut self) -> Option<Self::Item> {
        let at = self.given;
        if !self.over {
            if let Some(sample) = self.source.next() {
                self.last[at] = sample;
                self.given = (at + 1) % self.last.len();
                return Some(sample);
            }
            self.over = true;
        }
        if at == 0 && !self.step() {
            return None;
        }
        self.given = (at + 1) % self.last.len();
        Some(self.last[at] * self.level)
    }
}

impl<S: rodio::Source> rodio::Source for Ebb<S> {
    fn current_span_len(&self) -> Option<usize> {
        match self.over {
            true => Some(self.last.len() - self.given),
            false => self.source.current_span_len(),
        }
    }

    fn channels(&self) -> rodio::ChannelCount {
        self.source.channels()
    }

    fn sample_rate(&self) -> rodio::SampleRate {
        self.source.sample_rate()
    }

    fn total_duration(&self) -> Option<Duration> {
        self.source.total_duration()
    }

    fn try_seek(&mut self, pos: Duration) -> Result<(), rodio::source::SeekError> {
        self.source.try_seek(pos)?;
        // `given` stays: what comes next is for the channel whose turn it is.
        (self.over, self.level) = (false, 1.);
        Ok(())
    }
}

/// Carries out soft jumps: the sound goes down, on from the place asked for
/// and up again, without anyone waiting for it. Its level is its own, so that
/// a pause, a skip or a fade in the meantime goes on as it would.
struct Leap<S> {
    source: S,
    jump: Arc<Jump>,
    /// Of the song this one joins, until the first frame.
    joins: Option<Arc<Jump>>,
    /// Tells whether silence was given in place of the song since the jump.
    wait: Option<Arc<Wait>>,
    /// Nothing was to be heard in the last frame.
    silent: bool,
    /// The level of the current frame, and how much of that has been given.
    level: f32,
    given: u16,
}

impl<S: rodio::Source> Leap<S> {
    fn waited(&self) -> bool {
        self.wait.as_ref().is_some_and(|wait| !wait.silent().is_zero())
    }

    /// Go one frame on, or to the place asked for where the sound is down.
    fn step(&mut self) {
        let to = self.jump.to();
        if to.is_none() && self.level == 1. {
            return;
        }
        let seconds = f32::from_bits(self.jump.seconds.load(Ordering::Relaxed));
        let rate = self.source.sample_rate().get() as f32;
        let step = |seconds: f32| 1. / (seconds.max(0.005) * rate);
        self.level = match to {
            Some(to) if self.level == 0. => {
                if self.source.try_seek(to).is_err() {
                    self.jump.failed.store(true, Ordering::Relaxed);
                }
                self.jump.arrived(to);
                0.
            }
            Some(_) => (self.level - step(seconds.min(JUMP_DOWN))).max(0.),
            // Where the place has yet to arrive, it comes up with the first sound from there.
            None if self.level == 0. && self.silent && self.waited() => 0.,
            None => (self.level + step(seconds)).min(1.),
        };
    }
}

impl<S: rodio::Source> Iterator for Leap<S> {
    type Item = rodio::Sample;

    fn next(&mut self) -> Option<Self::Item> {
        // Asked first: with a frame's last sample the source may already tell of the next.
        let channels = self.source.channels().get();
        if let Some(before) = self.joins.take() {
            self.level = f32::from_bits(before.ended.load(Ordering::Relaxed));
        }
        if self.given == 0 {
            self.step();
        }
        let mut sample = self.source.next();
        if sample.is_none() && self.given == 0 && self.jump.to().is_some() {
            // The song ended on the way down.
            self.level = 0.;
            self.step();
            sample = self.source.next();
        }
        if sample.is_none() {
            self.jump.ended.store(self.level.to_bits(), Ordering::Relaxed);
        }
        // What a stretcher or a filter makes of silence can be a little more than none.
        self.silent = sample.is_some_and(|sample| sample.abs() < 1e-5) && (self.silent || self.given == 0);
        self.given = (self.given + 1) % channels;
        sample.map(|sample| sample * self.level)
    }
}

impl<S: rodio::Source> rodio::Source for Leap<S> {
    fn current_span_len(&self) -> Option<usize> {
        self.source.current_span_len()
    }

    fn channels(&self) -> rodio::ChannelCount {
        self.source.channels()
    }

    fn sample_rate(&self) -> rodio::SampleRate {
        self.source.sample_rate()
    }

    fn total_duration(&self) -> Option<Duration> {
        self.source.total_duration()
    }

    fn try_seek(&mut self, pos: Duration) -> Result<(), rodio::source::SeekError> {
        // `given` stays: what comes next is for the channel whose turn it is.
        self.joins = None;
        self.source.try_seek(pos)
    }
}

/// Silence and then a song, which so begins when the one before it is down.
/// The song is not read until then: to all who ask, it has yet to begin.
struct Late<S> {
    source: S,
    /// How many samples of silence are left.
    left: usize,
    dip: Arc<Fade>,
}

impl<S: rodio::Source> Iterator for Late<S> {
    type Item = rodio::Sample;

    fn next(&mut self) -> Option<Self::Item> {
        if self.left == 0 {
            return self.source.next();
        }
        self.left -= 1;
        if self.left == 0 {
            // A pause that faded the sound in the meantime is not to be heard
            // fading this song, too late.
            self.dip.arrive();
        }
        Some(0.)
    }
}

impl<S: rodio::Source> rodio::Source for Late<S> {
    fn current_span_len(&self) -> Option<usize> {
        let channels = self.channels().get() as usize;
        match self.left {
            0 => self.source.current_span_len(),
            left => Some(left.min((LONGEST_SPAN / channels).max(1) * channels)),
        }
    }

    fn channels(&self) -> rodio::ChannelCount {
        self.source.channels()
    }

    fn sample_rate(&self) -> rodio::SampleRate {
        self.source.sample_rate()
    }

    fn total_duration(&self) -> Option<Duration> {
        self.source.total_duration()
    }

    fn try_seek(&mut self, pos: Duration) -> Result<(), rodio::source::SeekError> {
        self.source.try_seek(pos)
    }
}

/// The most recent audio handed to the output, for the visualiser, and what
/// tells of the song it is from.
#[derive(Default)]
struct Recent {
    /// Mono samples, newest last, and how many of them make a second.
    samples: VecDeque<f32>,
    rate: u32,
    /// Which source is writing: the newest one that has started producing sound.
    owner: u64,
    /// The owner's song as decoded, and what its limiter holds back.
    layout: Arc<Layout>,
    held: Arc<Held>,
}

/// How much recent audio is kept: enough for one bass spectrum.
const RECENT: usize = 8192;
/// The most samples a second of it has. At a higher rate the same number of
/// them would be too short a time to tell one low note from another.
const RECENT_RATE: u32 = 48_000;

/// What refuses a seek that was for the song before.
const NEXT: &str = "the next song";

/// Passes audio through untouched while copying it (mixed to mono, and thinned
/// out at a high rate) into `Recent`.
struct Tap<S> {
    source: S,
    recent: Arc<Mutex<Recent>>,
    /// This source's number; later sources have higher ones.
    id: u64,
    /// The number of the song the last seek is for, 0 for any.
    sought: Arc<AtomicU64>,
    /// This source's own, put into `Recent` when it becomes the owner.
    layout: Arc<Layout>,
    held: Arc<Held>,
    /// Running sum and count of the current frame's channels.
    frame: (f32, u16),
    /// The same of the frames that make one sample of the copy.
    thinned: (f32, u32),
}

impl<S: rodio::Source> Iterator for Tap<S> {
    type Item = rodio::Sample;

    fn next(&mut self) -> Option<Self::Item> {
        let sample = self.source.next()?;
        let channels = self.source.channels().get();
        self.frame.0 += sample;
        self.frame.1 += 1;
        if self.frame.1 >= channels {
            // The mean of the channels the song is on: the output may have more.
            let song = self.layout.get().map_or(channels, |(_, song)| song);
            let mono = self.frame.0 / carrying(song, channels) as f32;
            self.frame = (0., 0);
            let rate = self.source.sample_rate().get();
            let every = rate.div_ceil(RECENT_RATE);
            self.thinned.0 += mono;
            self.thinned.1 += 1;
            if self.thinned.1 < every {
                return Some(sample);
            }
            // Their mean leaves out enough of what is too high for the copy.
            let mono = self.thinned.0 / self.thinned.1 as f32;
            self.thinned = (0., 0);
            // Never wait on the UI thread from the audio thread: skip if it is reading.
            if let Ok(mut recent) = self.recent.try_lock() {
                // During a crossfade two sources play; only the newer one is shown.
                if self.id >= recent.owner {
                    if self.id > recent.owner {
                        recent.owner = self.id;
                        recent.layout = self.layout.clone();
                        recent.held = self.held.clone();
                    }
                    recent.rate = rate / every;
                    if recent.samples.len() >= RECENT {
                        recent.samples.pop_front();
                    }
                    recent.samples.push_back(mono);
                }
            }
        }
        Some(sample)
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        self.source.size_hint()
    }
}

impl<S: rodio::Source> rodio::Source for Tap<S> {
    fn current_span_len(&self) -> Option<usize> {
        self.source.current_span_len()
    }

    fn channels(&self) -> rodio::ChannelCount {
        self.source.channels()
    }

    fn sample_rate(&self) -> rodio::SampleRate {
        self.source.sample_rate()
    }

    fn total_duration(&self) -> Option<Duration> {
        self.source.total_duration()
    }

    fn try_seek(&mut self, pos: Duration) -> Result<(), rodio::source::SeekError> {
        // rodio has the song that plays by then take it. This one may have begun
        // since, and is not to jump.
        if ![0, self.id].contains(&self.sought.load(Ordering::Relaxed)) {
            return Err(rodio::source::SeekError::NotSupported { underlying_source: NEXT });
        }
        // `frame` stays: what comes next is for the channel whose turn it is.
        self.source.try_seek(pos)
    }
}

/// How much of an Opus song is decoded and thrown away before a place that
/// is sought. Its decoder builds each stretch of sound on the ones before,
/// and after a jump needs this long to be right again.
const OPUS_RUN_UP: Duration = Duration::from_millis(80);

/// An Opus song. A seek in it starts decoding a little before the place
/// sought and drops the sound up to it; begun at the place itself, the first
/// few milliseconds come out too quiet.
struct RunUp<S: rodio::Source>(S);

impl<S: rodio::Source> Iterator for RunUp<S> {
    type Item = rodio::Sample;

    fn next(&mut self) -> Option<Self::Item> {
        self.0.next()
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        self.0.size_hint()
    }
}

impl<S: rodio::Source> rodio::Source for RunUp<S> {
    fn current_span_len(&self) -> Option<usize> {
        self.0.current_span_len()
    }

    fn channels(&self) -> rodio::ChannelCount {
        self.0.channels()
    }

    fn sample_rate(&self) -> rodio::SampleRate {
        self.0.sample_rate()
    }

    fn total_duration(&self) -> Option<Duration> {
        self.0.total_duration()
    }

    fn try_seek(&mut self, pos: Duration) -> Result<(), rodio::source::SeekError> {
        let run_up = OPUS_RUN_UP.min(pos);
        self.0.try_seek(pos - run_up)?;
        let frames = (run_up.as_secs_f64() * self.0.sample_rate().get() as f64).round() as usize;
        for _ in 0..frames * self.0.channels().get() as usize {
            if self.0.next().is_none() {
                break;
            }
        }
        Ok(())
    }
}

/// Where a decoder looks in a song that may still be on its way.
#[derive(Clone, Copy, PartialEq)]
pub(crate) enum Goes {
    /// It asks for one byte after the other.
    Onward,
    /// It can be sent to one place from the beginning, once, and looks for that
    /// in what is here before it asks for what has yet to come.
    Ahead,
    /// It can be sent to any place, and may look at the song's end as it is
    /// opened. For a song that is whole.
    Anywhere,
}

/// Decoded audio, ready to hand to the player.
pub struct Audio {
    sound: Box<dyn rodio::Source + Send>,
    /// For a song that may have to be waited for.
    wait: Option<Arc<Wait>>,
}

impl Audio {
    pub fn from_file(path: &Path) -> Result<Self> {
        let mut file = std::fs::File::open(path).with_context(|| format!("opening {}", path.display()))?;
        let mut head = [0u8; 64];
        let read = file.read(&mut head).unwrap_or(0);
        file.rewind().with_context(|| format!("reading {}", path.display()))?;
        let decoder =
            rodio::Decoder::try_from(file).map_err(|e| anyhow!("Can't play {}: {e}", path.display()))?;
        Ok(Self::of(Self::with_run_up(decoder, sniff(&head[..read]))))
    }

    /// Audio held in memory, with seeking enabled.
    pub fn from_bytes(bytes: impl AsRef<[u8]> + Send + Sync + 'static) -> Result<Self> {
        let len = bytes.as_ref().len();
        let codec = sniff(&bytes.as_ref()[..len.min(64)]);
        Ok(Self::of(Self::with_run_up(decode(Cursor::new(bytes), Some(len as u64))?, codec)))
    }

    /// A song that may still be on its way. Waits until there is enough of it
    /// to begin with, so it is not to be called where nothing may wait. The
    /// rest can be slow to come, or not come at all: [`Player::waiting`] and
    /// [`Player::broken_off`] tell.
    pub fn arriving(song: &Arriving) -> Result<Self> {
        Self::arriving_unless(song, &AtomicBool::new(false))
    }

    /// The same, with an error as soon as `stop` is set.
    pub fn arriving_unless(song: &Arriving, stop: &AtomicBool) -> Result<Self> {
        if song.is_over() {
            // Known to be no use before any of it was heard.
            if let Some(broken) = song.broken() {
                return Err(anyhow!(broken.why));
            }
            return Ok(Self::of(Self::decoder_of(song, Goes::Anywhere, Arc::default())?));
        }
        let ahead = Ahead::unless(song, stop)?;
        let wait = Some(ahead.wait());
        Ok(Self { sound: Box::new(ahead), wait })
    }

    #[cfg(test)]
    pub(crate) fn samples(self) -> Box<dyn rodio::Source + Send> {
        self.sound
    }

    /// A decoder for an arriving song. `stop` ends whatever it waits for.
    pub(crate) fn decoder_of(song: &Arriving, goes: Goes, stop: Arc<AtomicBool>) -> Result<Box<dyn rodio::Source + Send>> {
        let (reader, len) = match goes {
            Goes::Onward => (song.reader(stop), None),
            Goes::Anywhere => (song.reader(stop), song.size()),
            Goes::Ahead => match song.flac_reader(stop.clone()) {
                Some((reader, here)) => (reader, Some(here)),
                None => (song.reader(stop), None),
            },
        };
        Ok(Self::with_run_up(decode(reader, len)?, song.codec()))
    }

    /// How long the song is, where its decoder can say.
    pub fn total(&self) -> Option<Duration> {
        self.sound.total_duration()
    }

    fn of(sound: Box<dyn rodio::Source + Send>) -> Self {
        Self { sound, wait: None }
    }

    /// A decoder as the player takes it.
    fn with_run_up(decoder: impl rodio::Source + Send + 'static, codec: Option<Codec>) -> Box<dyn rodio::Source + Send> {
        match codec {
            Some(Codec::Opus) => Box::new(RunUp(decoder)),
            _ => Box::new(decoder),
        }
    }
}

/// The device sound goes to, as it was opened.
#[derive(Clone, Debug, PartialEq)]
pub struct Output {
    /// cpal's name for the system's sound layer: "ALSA", "WASAPI", "CoreAudio".
    pub host: String,
    pub device: String,
    /// The kind of numbers the device takes: float or integer, and of how many bits.
    pub float: bool,
    pub bits: u32,
    pub rate: u32,
    pub channels: u16,
    /// The buffer size asked for, where a fixed one was. The system need not
    /// have granted it.
    pub buffer_frames: Option<u32>,
}

/// What the player knows about the sound on its way out.
#[derive(Clone, Debug, PartialEq)]
pub struct Snapshot {
    /// The sounding song's rate and channels as decoded.
    pub song: Option<(u32, u16)>,
    /// The most the sounding song's limiter has held back within the last
    /// second, in decibels; 0.0 while paused.
    pub held_db: f32,
    /// Whether songs can keep their pitch at another speed, and be played in
    /// another key. That depends on the output they are made for, which is the
    /// one the player began with.
    pub can_keep_pitch: bool,
    pub output: Output,
}

fn device_name(device: Option<&rodio::Device>) -> String {
    device
        .and_then(|device| device.description().ok())
        .map(|about| about.name().to_string())
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| "Unknown device".into())
}

/// Counts as an output reads, so that it shows whether it still does.
#[derive(Default)]
struct Pulse(AtomicU32);

impl Pulse {
    /// Once before each sample and once after it, by the one thread that reads.
    fn beat(&self) {
        self.0.store(self.0.load(Ordering::Relaxed).wrapping_add(1), Ordering::Relaxed);
    }

    /// The count, 0 before the first sample. It is odd while a sample is
    /// waited for, as with a song on a disk that has to wake up.
    fn count(&self) -> u32 {
        self.0.load(Ordering::Relaxed)
    }
}

/// What is known of an output from its own threads: what it reports of its
/// device, and that it reads.
#[derive(Clone, Default)]
struct Reports {
    /// Set whenever the system moves the sound to another device.
    moved: Arc<AtomicBool>,
    /// Set for good once the device is gone and the output silent. Each output
    /// has its own, so that a late word from an old one says nothing of the next.
    lost: Arc<AtomicBool>,
    pulse: Arc<Pulse>,
}

impl Reports {
    fn take(&self, error: rodio::CpalErrorKind) {
        match error {
            rodio::CpalErrorKind::DeviceChanged => self.moved.store(true, Ordering::Relaxed),
            rodio::CpalErrorKind::DeviceNotAvailable => self.lost.store(true, Ordering::Relaxed),
            // `StreamInvalidated` is among the rest for now. cpal says of it
            // that the output must be opened again, and reports as it some
            // failures of Android's sound, a restart of iOS's, and some mere
            // changes of where iOS sends it. Where it has stopped the output,
            // that shows in the pulse.
            _ => {}
        }
    }
}

/// Open the default output device or, failing that, the first other one that
/// works, as rodio's `open_default_sink` does, and tell what was opened.
fn open_output(reports: Reports) -> Result<(MixerDeviceSink, Output), DeviceSinkError> {
    let on_error = move |error: rodio::CpalError| {
        reports.take(error.kind());
        log::warn!("Audio output: {error}");
    };
    let host = cpal::default_host();
    let default = host.default_output_device().ok_or(DeviceSinkError::NoDevice).and_then(|device| {
        let builder = DeviceSinkBuilder::from_device(device.clone())?.with_error_callback(on_error.clone());
        Ok((builder.open_stream()?, device))
    });
    let (sink, device) = default.or_else(|first_error| {
        let others = match host.output_devices() {
            Ok(others) => others,
            Err(error) => {
                log::warn!("Could not list the output devices: {error}");
                return Err(first_error);
            }
        };
        others
            .filter(|device| {
                device.description().is_ok_and(|about| about.driver().is_some_and(|driver| driver != "null"))
            })
            .find_map(|device| {
                let builder = DeviceSinkBuilder::from_device(device.clone()).ok()?;
                let sink = builder.with_error_callback(on_error.clone()).open_sink_or_fallback().ok()?;
                Some((sink, device))
            })
            .ok_or(first_error)
    })?;
    let config = sink.config();
    let output = Output {
        host: host.id().name().into(),
        device: device_name(Some(&device)),
        float: config.sample_format().is_float(),
        bits: config.sample_format().bits_per_sample(),
        rate: config.sample_rate().get(),
        channels: config.channel_count().get(),
        buffer_frames: match config.buffer_size() {
            cpal::BufferSize::Fixed(frames) => Some(*frames),
            cpal::BufferSize::Default => None,
        },
    };
    Ok((sink, output))
}

/// A sound with nothing in it, in the output's layout.
struct Blank {
    channels: rodio::ChannelCount,
    rate: rodio::SampleRate,
}

impl Iterator for Blank {
    type Item = rodio::Sample;

    fn next(&mut self) -> Option<Self::Item> {
        None
    }
}

impl rodio::Source for Blank {
    fn current_span_len(&self) -> Option<usize> {
        Some(0)
    }

    fn channels(&self) -> rodio::ChannelCount {
        self.channels
    }

    fn sample_rate(&self) -> rodio::SampleRate {
        self.rate
    }

    fn total_duration(&self) -> Option<Duration> {
        Some(Duration::ZERO)
    }
}

/// One of rodio's players for this output, and its sound for the mixer.
///
/// rodio reads a song's first 512 samples under the channels and the rate of
/// what its queue played before, and between songs that is silence, which
/// the queue makes in the layout of the last sound it held: mono at 48 kHz
/// for a queue that has held none. So a sound with nothing in it goes through
/// first, in the output's layout, and every silence after it is the output's.
fn deck(output: &Output) -> (rodio::Player, rodio::queue::SourcesQueueOutput) {
    let (player, mut sound) = rodio::Player::new();
    if let (Some(channels), Some(rate)) = (rodio::ChannelCount::new(output.channels), rodio::SampleRate::new(output.rate)) {
        player.append(Blank { channels, rate });
        // The first sample asked for takes the queue past the empty sound and
        // into its first stretch of silence. The rest of that stretch is read
        // too, so that the mixer begins where a stretch does.
        sound.next();
        let rest = rodio::Source::current_span_len(&sound).unwrap_or(1).saturating_sub(1);
        sound.by_ref().take(rest).for_each(drop);
    }
    (player, sound)
}

type Sound = rodio::queue::SourcesQueueOutput;

/// A deck's sound while an output has it. When the output is closed the sound
/// goes back, with all that is loaded in it, for the next output to play on.
struct Lent {
    sound: Sound,
    pulse: Arc<Pulse>,
    deck: usize,
    back: Sender<(usize, Sound)>,
}

impl Drop for Lent {
    fn drop(&mut self) {
        let nothing = rodio::queue::queue(false).1;
        let _ = self.back.send((self.deck, std::mem::replace(&mut self.sound, nothing)));
    }
}

impl Iterator for Lent {
    type Item = rodio::Sample;

    fn next(&mut self) -> Option<Self::Item> {
        self.pulse.beat();
        let sample = self.sound.next();
        self.pulse.beat();
        sample
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        self.sound.size_hint()
    }
}

impl rodio::Source for Lent {
    fn current_span_len(&self) -> Option<usize> {
        self.sound.current_span_len()
    }

    fn channels(&self) -> rodio::ChannelCount {
        self.sound.channels()
    }

    fn sample_rate(&self) -> rodio::SampleRate {
        self.sound.sample_rate()
    }

    fn total_duration(&self) -> Option<Duration> {
        self.sound.total_duration()
    }

    fn try_seek(&mut self, pos: Duration) -> Result<(), rodio::source::SeekError> {
        self.sound.try_seek(pos)
    }
}

/// An output that has been opened: what keeps it open, the mixer it plays, and what it is.
struct Opened<S> {
    stream: S,
    mixer: Mixer,
    output: Output,
}

/// What the thread that holds the output is asked to do.
enum Ask {
    /// Open it again. The answer is the new output, and what it reports to.
    Reopen(Sender<Result<(Output, Reports)>>),
    /// Close it, and leave it closed.
    Close(Sender<Result<()>>),
}

/// How long an output that has begun to read may read nothing before it is
/// taken for lost. Moving to other headphones takes some of them about a second.
const STILL: Duration = Duration::from_secs(2);

/// How long an output may take to begin before nothing waits for it any more.
const BEGIN: Duration = Duration::from_secs(5);

/// How long a closed output may take to give the decks' sounds back.
const GIVE_BACK: Duration = Duration::from_secs(1);

/// How many decks there are: one for the song that plays and one for the song
/// before it, still fading out, and a free one for the next song. So that one
/// can begin at once, whenever it comes.
const DECKS: usize = 3;

struct Deck {
    /// Shared with a seek that waits for the output.
    player: Arc<rodio::Player>,
    /// The fade from one song to the next.
    fade: Arc<Fade>,
    /// What `fade_to` sets, for a pause and the like. The sound is at both
    /// levels multiplied, so that neither undoes the other.
    dip: Arc<Fade>,
    /// The volume. rodio's own stays at full, as it changes in one step.
    volume: Arc<Fade>,
}

impl Deck {
    fn new(player: rodio::Player) -> Self {
        let fade = || Arc::new(Fade::new());
        Self { player: Arc::new(player), fade: fade(), dip: fade(), volume: fade() }
    }

    /// Take out all that is loaded. Waits until the output has read on.
    fn clear(&self) {
        self.player.stop();
        if !self.player.empty() {
            self.player.sleep_until_end();
        }
    }
}

impl Drop for Deck {
    /// rodio's player does so as it goes, but a seek may hold it longer.
    fn drop(&mut self) {
        self.player.stop();
    }
}

/// Take back the decks' sounds from an output that has been closed. False when
/// it kept one: those that did come back wait here for the next try.
fn take_back(sounds: &mut [Option<Sound>; DECKS], returned: &Receiver<(usize, Sound)>) -> bool {
    while sounds.iter().any(Option::is_none) {
        let Ok((deck, sound)) = returned.recv_timeout(GIVE_BACK) else { return false };
        sounds[deck] = Some(sound);
    }
    true
}

/// Hold the output for the life of the app, closing it and opening it again
/// when asked. When it is opened again, the new one is opened before the old one is closed: where that fails, the
/// old one is still there, with the decks on it. With nothing lost, a device
/// that takes one output at a time (ALSA without mixing) is still held by the
/// old one, and the new one may be opened on another device.
fn keep_output<S>(
    mut open: impl FnMut(Reports) -> Result<Opened<S>, DeviceSinkError>,
    stream: S,
    mut reports: Reports,
    requests: Receiver<Ask>,
    back: Sender<(usize, Sound)>,
    returned: Receiver<(usize, Sound)>,
) {
    let mut stream = Some(stream);
    let mut sounds = [const { None }; DECKS];
    for ask in requests {
        let answer = match ask {
            Ask::Reopen(answer) => answer,
            Ask::Close(answer) => {
                drop(stream.take());
                // Said first: from here on nothing reads the decks.
                reports.lost.store(true, Ordering::Relaxed);
                let _ = answer.send(match take_back(&mut sounds, &returned) {
                    true => Ok(()),
                    false => Err(anyhow!("The audio output did not close")),
                });
                continue;
            }
        };
        let fresh = Reports { moved: reports.moved.clone(), ..Reports::default() };
        let opened = match open(fresh.clone()) {
            Ok(opened) => opened,
            Err(err) => {
                let _ = answer.send(Err(anyhow!("No audio output device: {err}")));
                continue;
            }
        };
        drop(stream.take());
        if !take_back(&mut sounds, &returned) {
            reports.lost.store(true, Ordering::Relaxed);
            let _ = answer.send(Err(anyhow!("The old audio output did not close")));
            continue;
        }
        for (deck, sound) in sounds.iter_mut().enumerate() {
            if let Some(sound) = sound.take() {
                opened.mixer.add(Lent { sound, pulse: fresh.pulse.clone(), deck, back: back.clone() });
            }
        }
        stream = Some(opened.stream);
        reports = fresh;
        let _ = answer.send(Ok((opened.output, reports.clone())));
    }
    // The player is gone, and the device stays open all the same, unless a seek
    // still waited for it. That one is answered by whoever reads on.
    for sound in sounds.iter_mut().flatten() {
        let (channels, rate) = (rodio::Source::channels(sound), rodio::Source::sample_rate(sound));
        sound.take(channels.get() as usize * rate.get() as usize / 50).for_each(drop);
    }
    loop {
        std::thread::park();
    }
}

/// Plays songs on an output device, one after another or one into the next.
///
/// `play` and `seek` may wait for the output to read on. Where it has stopped,
/// `seek` gives up after two seconds, and `play` never returns. That is so when
/// the output is lost, which `output_lost` tells, and on iOS during an
/// interruption such as a call, which is not reported here and shows only after
/// two seconds: the app has to know of it by itself. Do not call `play` then.
/// A call that hangs cannot be helped from outside, as a `Player` is not
/// `Sync`: no other thread can open the output again for it.
pub struct Player {
    decks: [Deck; DECKS],
    /// The deck carrying the current track.
    active: Cell<usize>,
    recent: Arc<Mutex<Recent>>,
    shared: Arc<Shared>,
    /// Numbers sources as they start, for `Recent::owner`.
    started: Cell<u64>,
    /// The number of the source that was last told to play.
    current: Cell<u64>,
    /// Each source's levelling gain, by its number.
    gains: RefCell<Vec<(u64, Arc<Gain>)>>,
    /// The songs that may have to be waited for, by their numbers.
    waits: RefCell<Vec<(u64, Arc<Wait>)>>,
    /// Each song's speed and place, by its number. A song keeps them after
    /// its end, until the next is made ready.
    tempos: RefCell<Vec<(u64, Arc<Tempo>)>>,
    /// Where each song is to jump, by its number.
    jumps: RefCell<Vec<(u64, Arc<Jump>)>>,
    /// The number of the song the last seek is for.
    sought: Arc<AtomicU64>,
    /// What the song that was made ready last leaves for one that joins it.
    ends: RefCell<Option<Ends>>,
    /// Whether all was stopped since the last song was put on.
    stopped: Cell<bool>,
    /// How many seconds the sound takes for a skip and for a jump.
    cuts: Cell<(f32, f32)>,
    /// The speed that is asked for, and whether songs keep their pitch at it.
    speed: Cell<f32>,
    keep_pitch: Cell<bool>,
    /// How many semitones songs are moved from their own key.
    key: Cell<f32>,
    /// The volume that is asked for. A paused deck is given it as it goes on.
    volume: Cell<f32>,
    output: RefCell<Output>,
    /// The rate and channels songs are made ready in: those of the first
    /// output. They stay when another is opened, as a deck's songs must all be
    /// alike to join without a gap; rodio converts for an output that differs.
    layout: (u32, u16),
    /// What the present output reports.
    reports: RefCell<Reports>,
    /// The count of its pulse when that was last looked at and had moved on.
    read: Cell<(u32, Instant)>,
    /// Asks the audio thread to open the output again, or to close it.
    asks: Sender<Ask>,
}

impl Player {
    /// Open the default output device.
    pub fn open() -> Result<Self> {
        Self::open_with(|reports| {
            let (mut stream, output) = open_output(reports)?;
            stream.log_on_drop(false);
            Ok(Opened { mixer: stream.mixer().clone(), stream, output })
        })
    }

    /// `open` opens an output, now and whenever `reopen_output` asks for it.
    fn open_with<S>(
        mut open: impl FnMut(Reports) -> Result<Opened<S>, DeviceSinkError> + Send + 'static,
    ) -> Result<Self> {
        let (tx, rx) = channel();
        let (asks, requests) = channel();
        let reports = Reports::default();
        let told = reports.clone();
        std::thread::Builder::new().name("audio-output".into()).spawn(move || {
            match open(reports.clone()) {
                Ok(Opened { stream, mixer, output }) => {
                    let (back, returned) = channel();
                    let decks = std::array::from_fn(|n| {
                        let (player, sound) = deck(&output);
                        mixer.add(Lent { sound, pulse: reports.pulse.clone(), deck: n, back: back.clone() });
                        player
                    });
                    let _ = tx.send(Ok((decks, output)));
                    keep_output(open, stream, reports, requests, back, returned);
                }
                Err(err) => {
                    let _ = tx.send(Err(anyhow!("No audio output device: {err}")));
                }
            }
        })?;
        let (decks, output) = rx.recv().context("audio thread stopped before it started")??;
        let mut player = Self::with_decks(decks, output);
        (player.reports, player.asks) = (RefCell::new(told), asks);
        Ok(player)
    }

    /// Whether the device sound went to is gone, headphones pulled out for
    /// one, or the output was closed by `close_output`: nothing is heard or
    /// moves on until `reopen_output` succeeds. Until then `play` may wait for
    /// ever on the output that stopped, so ask this before calling it. A system
    /// that moves the sound to another device by itself has not lost it.
    ///
    /// An output that stops without a word, as PipeWire's does when PipeWire is
    /// started again, counts as lost when it has read nothing for two seconds,
    /// and no more once it reads on. That shows only to one who asks again and
    /// again, as `poll` does too.
    pub fn output_lost(&self) -> bool {
        let Reports { lost, pulse, .. } = &*self.reports.borrow();
        let count = pulse.count();
        let (before, since) = self.read.get();
        // One that waits for a song would do so again if it were opened
        // afresh, and headphones without a wire take their time to begin.
        if count != before || count % 2 == 1 || count == 0 {
            self.read.set((count, Instant::now()));
            return lost.load(Ordering::Relaxed);
        }
        lost.load(Ordering::Relaxed) || since.elapsed() >= STILL
    }

    /// Open the system's default output afresh and carry on there: the same
    /// song and place, paused if it was, with whatever is lined up. Waits until
    /// it is open.
    ///
    /// On an error the player is as it was, but for one case: an old output
    /// that does not give its sounds back within a second is closed by then,
    /// and the new one is dropped, so the player is silent and its output
    /// lost. Either way this can be called again, and nothing loaded is gone.
    pub fn reopen_output(&self) -> Result<()> {
        let (answer, answered) = channel();
        self.asks.send(Ask::Reopen(answer)).map_err(|_| anyhow!("The audio thread has stopped"))?;
        let (output, reports) = answered.recv().context("the audio thread stopped")??;
        self.output.replace(output);
        self.reports.replace(reports);
        self.read.set((0, Instant::now()));
        Ok(())
    }

    /// Close the output until `reopen_output`, with all that is loaded kept as
    /// it is. For a pause on a phone: an open output is fed silence, which
    /// costs battery, and which iOS takes for playing, so that the lock screen
    /// goes on offering to pause. Until it is open again the output counts as
    /// lost, and what `output_lost` says of `play` holds.
    ///
    /// Pause first, or the song stands still while the player says it plays.
    pub fn close_output(&self) -> Result<()> {
        let (answer, answered) = channel();
        self.asks.send(Ask::Close(answer)).map_err(|_| anyhow!("The audio thread has stopped"))?;
        answered.recv().context("the audio thread stopped")?
    }

    fn with_decks(decks: [rodio::Player; DECKS], output: Output) -> Self {
        Self {
            decks: decks.map(Deck::new),
            active: Cell::new(0),
            recent: Arc::default(),
            shared: Arc::default(),
            started: Cell::new(0),
            current: Cell::new(0),
            gains: RefCell::default(),
            waits: RefCell::default(),
            tempos: RefCell::default(),
            jumps: RefCell::default(),
            sought: Arc::default(),
            ends: RefCell::default(),
            stopped: Cell::new(false),
            cuts: Cell::new((0., 0.)),
            speed: Cell::new(1.),
            keep_pitch: Cell::new(true),
            key: Cell::new(0.),
            volume: Cell::new(1.),
            layout: (output.rate, output.channels),
            output: RefCell::new(output),
            reports: RefCell::default(),
            read: Cell::new((0, Instant::now())),
            // Nobody listens, until `open_with` puts in one that is heard.
            asks: channel().0,
        }
    }

    fn deck(&self) -> &Deck {
        &self.decks[self.active.get()]
    }

    /// Wrap decoded audio in the processing chain for one deck. It may be `joined`
    /// to the song that was made ready last, to be heard right after it.
    fn chain(&self, audio: Audio, deck: usize, gain_db: f32, joined: bool) -> impl rodio::Source + Send + 'static {
        self.poll();
        self.started.set(self.started.get() + 1);
        let (layout, held) = (Arc::<Layout>::default(), Arc::<Held>::default());
        let gain = Arc::new(Gain::new(gain_db));
        self.gains.borrow_mut().push((self.started.get(), gain.clone()));
        self.waits.borrow_mut().extend(audio.wait.clone().map(|wait| (self.started.get(), wait)));
        let (rate, channels) = self.layout;
        let ends = Ends {
            filters: to_leave(Ended::with_room(audio.sound.channels().get())),
            converter: to_leave(Left::default()),
            feed: to_leave(Feed::new(rate)),
            limiter: held.clone(),
        };
        let processed = Dsp::new(audio.sound, self.shared.clone(), gain);
        let tempo = Arc::new(Tempo::new(rate, channels, self.speeds().0, self.key.get()));
        let mut tempos = self.tempos.borrow_mut();
        tempos.retain(|(_, tempo)| Arc::strong_count(tempo) > 1);
        let before = tempos.last().filter(|_| joined).map(|(_, tempo)| tempo.clone());
        let ended = self.ends.replace(Some(ends.clone())).filter(|_| before.is_some());
        let processed = Dsp { joins: ended.as_ref().map(|ends| ends.filters.clone()), leaves: Some(ends.filters), ..processed };
        tempos.push((self.started.get(), tempo.clone()));
        let jump = Arc::new(Jump::new());
        let mut jumps = self.jumps.borrow_mut();
        let joins = jumps.last().filter(|_| before.is_some()).map(|(_, jump)| jump.clone());
        jumps.push((self.started.get(), jump.clone()));
        let resampled = Resample::new(processed, rate, self.shared.clone(), layout.clone())
            .joining(ended.as_ref().map(|ends| ends.converter.clone()), ends.converter);
        let channels = rodio::ChannelCount::new(channels).unwrap_or(rodio::ChannelCount::MIN);
        let fitted = Fit::new(resampled, channels, self.shared.clone())
            .joining(ended.as_ref().map(|ends| ends.feed.clone()), ends.feed);
        let stretched = Stretch::new(fitted, tempo, audio.wait.clone());
        let stretched = match before {
            Some(before) => stretched.joining(&before),
            None => stretched,
        };
        let limited = Limit::new(stretched, held.clone()).joining(ended.map(|ends| ends.limiter));
        let Deck { fade, dip, volume, .. } = &self.decks[deck];
        let ebbing = Ebb::new(limited, jump.clone(), fade.clone());
        let leaping = Leap { source: ebbing, jump, joins, wait: audio.wait, silent: false, level: 1., given: 0 };
        let faded = Faded { ends: true, ..Faded::new(leaping, fade.clone()) };
        let copied = Tap {
            source: Faded::new(faded, dip.clone()),
            recent: self.recent.clone(),
            id: self.started.get(),
            sought: self.sought.clone(),
            layout,
            held,
            frame: (0., 0),
            thinned: (0., 0),
        };
        Faded::new(copied, volume.clone())
    }

    /// Start a track now, replacing whatever plays. With `crossfade` seconds
    /// above zero and something playing, the old track fades out underneath
    /// the new one instead of being cut, and what was lined up behind it is
    /// gone. `gain_db` is the track's levelling gain. The new track is at its
    /// full level, also after a `fade_to`.
    ///
    /// Without a crossfade it begins once the old one is down, where `set_cuts`
    /// has given that some time. Until its first sound it is at its beginning.
    pub fn play(&self, audio: Audio, gain_db: f32, crossfade: f32) {
        let sounds = |deck: &Deck| !deck.player.empty() && !deck.player.is_paused();
        // The last song may be over while the one before it still fades out.
        let stopped = self.stopped.replace(false);
        let fades_out = !stopped && self.deck().player.empty() && self.decks.iter().any(sounds);
        let blend = crossfade > 0. && (fades_out || !self.finished() && !self.deck().player.is_paused());
        let (skip, _) = self.cuts.get();
        let mut silence = 0.;
        if blend {
            self.make_way(crossfade);
            self.active.set(self.quietest());
        } else if skip > 0. && self.decks.iter().any(sounds) {
            silence = self.go_down(skip);
            self.active.set(self.quietest());
        } else {
            for deck in &self.decks {
                deck.player.stop();
            }
            if let Ok(mut recent) = self.recent.lock() {
                recent.samples.clear();
            }
        }
        let deck = self.deck();
        deck.clear();
        // Nothing of how the last song here was left is heard in this one.
        deck.volume.put(self.volume.get());
        deck.dip.put(1.);
        if blend {
            deck.fade.put(0.);
            deck.fade.set(1., crossfade);
        } else {
            deck.fade.put(1.);
        }
        let (rate, channels) = self.layout;
        let left = (silence * rate as f32).ceil() as usize * channels as usize;
        let song = self.chain(audio, self.active.get(), gain_db, false);
        deck.player.append(Late { source: song, left, dip: deck.dip.clone() });
        deck.player.play();
        self.current.set(self.started.get());
    }

    /// How loud a deck's song is in its fade. One without a song is below all others.
    fn loudness(&self, deck: usize) -> f32 {
        let Deck { player, fade, .. } = &self.decks[deck];
        if player.empty() { -1. } else { fade.level() }
    }

    /// The deck for a new song: a free one, or without one that with the quietest song.
    fn quietest(&self) -> usize {
        (0..DECKS).min_by(|a, b| self.loudness(*a).total_cmp(&self.loudness(*b))).unwrap_or(0)
    }

    /// A song that is skipped before its first sound is as good as gone. So it
    /// is not taken for a loud one, and its deck is free for the next.
    fn leave_unheard(&self) {
        if !self.finished() && self.sounding().is_none() {
            let Deck { player, fade, .. } = self.deck();
            player.stop();
            fade.put(0.);
        }
    }

    /// Have all that sounds go down within so many seconds, to end there, and
    /// give how long that takes.
    fn go_down(&self, seconds: f32) -> f32 {
        self.leave_unheard();
        let mut takes = 0f32;
        for Deck { player, fade, dip, .. } in &self.decks {
            if player.empty() {
                continue;
            }
            // One that is fading out already is not held up.
            fade.set(0., if fade.target() == 0. { seconds.min(fade.seconds()) } else { seconds });
            let down = [fade, dip].into_iter().filter_map(|level| level.to_silence()).reduce(f32::min);
            takes = takes.max(down.unwrap_or(0.));
        }
        takes
    }

    /// Have all that sounds fade out for a song that fades in.
    fn make_way(&self, crossfade: f32) {
        self.leave_unheard();
        let loudest = (0..DECKS).max_by(|a, b| self.loudness(*a).total_cmp(&self.loudness(*b))).unwrap_or(0);
        for (n, deck) in self.decks.iter().enumerate() {
            let seconds = if n != loudest {
                GIVE_WAY
            } else if deck.dip.target() < 1. {
                // On its way to silence, it is not to come back when the dip ends.
                deck.dip.seconds()
            } else if n == self.active.get() {
                crossfade
            } else {
                // It goes on from where it is.
                continue;
            };
            deck.fade.set(0., seconds.min(crossfade));
        }
    }

    /// Line a track up to follow the current one with no gap. In another key than
    /// the songs' own it takes over about a tenth of a second before its first sound.
    /// Where both are converted to the output's rate it does so some 3 ms before that.
    pub fn queue(&self, audio: Audio, gain_db: f32) {
        let deck = self.active.get();
        self.decks[deck].player.append(self.chain(audio, deck, gain_db, true));
    }

    /// How many tracks the current deck holds: the playing one plus any queued.
    pub fn loaded(&self) -> usize {
        if self.finished() { 0 } else { self.deck().player.len() }
    }

    /// How skips and jumps are to sound, each in seconds up to `LONGEST_CUT`.
    /// At 0.0, as it is at first, both are cuts.
    ///
    /// `skip` is for `play` without a crossfade, and `stop_softly`: how long
    /// the old song takes to go down. `jump` is for `seek` in a song that
    /// sounds: it goes down in up to 0.04 s, and takes that long to come up.
    pub fn set_cuts(&self, skip: f32, jump: f32) {
        let tidy = |seconds: f32| if seconds.is_nan() { 0. } else { seconds.clamp(0., LONGEST_CUT) };
        self.cuts.set((tidy(skip), tidy(jump)));
    }

    /// Housekeeping, called regularly: lets go of what was kept for songs that
    /// are over. One that has faded out ends by itself.
    pub fn poll(&self) {
        self.output_lost();
        // A source that has been dropped has let go of its gain.
        self.gains.borrow_mut().retain(|(_, gain)| Arc::strong_count(gain) > 1);
        self.waits.borrow_mut().retain(|(_, wait)| Arc::strong_count(wait) > 1);
        self.jumps.borrow_mut().retain(|(_, jump)| {
            if jump.failed.swap(false, Ordering::Relaxed) {
                log::warn!("Can't seek in this track");
            }
            Arc::strong_count(jump) > 1
        });
    }

    /// Change what the processing stage does. The resampler has read a little
    /// ahead, so it is heard some 25 ms later, and up to 0.2 s later at another
    /// speed that keeps the pitch. A change to the resampler itself waits until
    /// its new filter has been worked out.
    pub fn set_effects(&self, effects: &Effects) {
        self.shared.set(effects);
    }

    /// The latest mono audio and its sample rate, for the visualiser. That is
    /// the output's rate, or a part of it where that is above 48 kHz.
    pub fn recent(&self) -> (Vec<f32>, u32) {
        match self.recent.lock() {
            Ok(recent) => (recent.samples.iter().copied().collect(), recent.rate),
            Err(_) => (Vec::new(), 0),
        }
    }

    /// Change the levelling gain of the song that is playing and of those
    /// lined up behind it, in decibels. Songs already past are left as they are.
    pub fn set_gains(&self, playing_db: f32, lined_up_db: f32) {
        // Until a new song's first sound, it is the one last told to play.
        let playing = self.sounding().map_or(self.current.get(), |(id, ..)| id);
        let mut gains = self.gains.borrow_mut();
        gains.retain(|(id, _)| *id >= playing);
        for (id, gain) in gains.iter() {
            gain.set(if *id == playing { playing_db } else { lined_up_db });
        }
    }

    /// The number of the song that is sounding and what tells of it: `None`
    /// with nothing loaded, and until a new song's first sound.
    fn sounding(&self) -> Option<(u64, Arc<Layout>, Arc<Held>)> {
        if self.finished() {
            return None;
        }
        let recent = self.recent.lock().ok()?;
        (recent.owner >= self.current.get()).then(|| (recent.owner, recent.layout.clone(), recent.held.clone()))
    }

    /// What is known just now about the sound on its way out.
    pub fn snapshot(&self) -> Snapshot {
        if self.reports.borrow().moved.swap(false, Ordering::Relaxed) {
            self.output.borrow_mut().device = device_name(cpal::default_host().default_output_device().as_ref());
        }
        let (song, held_db) = match self.sounding() {
            // A limiter keeps its last word while nothing reads from it.
            Some((_, layout, held)) => (layout.get(), if self.deck().player.is_paused() { 0. } else { held.db() }),
            None => (None, 0.),
        };
        let (rate, channels) = self.layout;
        Snapshot { song, held_db, can_keep_pitch: can_keep(rate, channels), output: self.output.borrow().clone() }
    }

    /// The sounding song's own sample rate, before it is converted.
    pub fn song_rate(&self) -> Option<u32> {
        let (_, layout, _) = self.sounding()?;
        layout.get().map(|(rate, _)| rate)
    }

    /// Glide the level of all that sounds to `target` (0.0..=1.0) over `seconds`.
    /// A crossfade goes on underneath. In no seconds it is there at once, as
    /// for a song that is put on only to be paused.
    pub fn fade_to(&self, target: f32, seconds: f32) {
        for Deck { dip, .. } in &self.decks {
            if seconds > 0. { dip.set(target, seconds) } else { dip.put(target) }
        }
    }

    pub fn pause(&self) {
        for deck in &self.decks {
            deck.player.pause();
        }
    }

    pub fn resume(&self) {
        // Only the current deck (and a deck still fading out) has anything to resume.
        for deck in &self.decks {
            if deck.player.is_paused() {
                deck.volume.put(self.volume.get());
            }
            deck.player.play();
        }
    }

    pub fn stop(&self) {
        self.stopped.set(true);
        for deck in &self.decks {
            deck.player.stop();
        }
        self.tempos.borrow_mut().clear();
        self.jumps.borrow_mut().clear();
    }

    /// `stop` for a skip to a song that has yet to be fetched: what sounds
    /// goes down in the time `set_cuts` has for a skip. To all who ask it is
    /// gone at once, and the next song waits until it is down.
    pub fn stop_softly(&self) {
        let (skip, _) = self.cuts.get();
        if skip == 0. || self.deck().player.is_paused() {
            return self.stop();
        }
        self.stopped.set(true);
        self.go_down(skip);
        self.tempos.borrow_mut().clear();
        self.jumps.borrow_mut().clear();
    }

    /// True once the current track has played to its end (or nothing is loaded).
    pub fn finished(&self) -> bool {
        let Deck { player, fade, .. } = self.deck();
        // The current song only ever goes to silence when it was stopped.
        player.empty() || fade.target() == 0.
    }

    /// What is known of the waiting for the song with this number. `None`
    /// for a song that was all there from the start.
    fn wait_of(&self, song: u64) -> Option<Arc<Wait>> {
        self.waits.borrow().iter().find(|(id, _)| *id == song).map(|(_, wait)| wait.clone())
    }

    /// The same for the song that is playing.
    fn wait(&self) -> Option<Arc<Wait>> {
        if self.finished() {
            return None;
        }
        self.wait_of(self.song())
    }

    /// The number of the song that plays. Until a new song's first sound, it
    /// is the one last told to play.
    fn song(&self) -> u64 {
        self.recent.lock().map_or(self.current.get(), |recent| recent.owner.max(self.current.get()))
    }

    /// Where the song that plays is to jump.
    fn jump(&self) -> Option<Arc<Jump>> {
        let song = self.song();
        self.jumps.borrow().iter().find(|(id, _)| *id == song).map(|(_, jump)| jump.clone())
    }

    /// Whether the song is silent for now, because the rest of it has yet to
    /// arrive. Its place stands still meanwhile, and it goes on by itself.
    pub fn waiting(&self) -> bool {
        self.wait().is_some_and(|wait| wait.waiting())
    }

    /// Whether all that came of the song has been played, and no more of it
    /// will come. It stays silent, and is not `finished`, until it is
    /// replaced: by the same song, fetched anew, or by the next.
    pub fn broken_off(&self) -> bool {
        self.wait().is_some_and(|wait| wait.broken())
    }

    /// How far into the track playback is. Zero until a new track's first
    /// sound, unless it has been sought in before that. In a jump it is there
    /// already.
    pub fn position(&self) -> Duration {
        if let Some(to) = self.jump().and_then(|jump| jump.to()) {
            return to;
        }
        let song = self.song();
        let tempos = self.tempos.borrow();
        tempos.iter().find(|(id, _)| *id == song).map_or(Duration::ZERO, |(_, tempo)| tempo.place())
    }

    /// Jump to a point in the track. Refused with nothing loaded: the deck
    /// would keep the seek and carry it out on the next song it is given.
    ///
    /// With time for it from `set_cuts`, a song that sounds jumps softly. That
    /// is done by the output as it reads on, so nobody waits for it here, and
    /// no error is given for a song that cannot be sought in: it stays where
    /// it is.
    ///
    /// Any other is waited for, for some milliseconds and as long as a disk
    /// takes. It is an error if the song ends first; the next one does not jump
    /// there. It is one as well if the output is lost, or has read nothing for two
    /// seconds. The song is then at its new place once there is an output again.
    pub fn seek(&self, to: Duration) -> Result<()> {
        if self.finished() {
            return Err(anyhow!("Nothing is loaded to seek in"));
        }
        let (_, soft) = self.cuts.get();
        if let Some(jump) = self.jump() {
            // Nothing is heard of a song that waits for the rest of itself.
            let heard = self.sounding().is_some() && !self.waiting() && !self.broken_off();
            if soft > 0. && heard && !self.deck().player.is_paused() {
                jump.set(to, soft);
                return Ok(());
            }
            // One that is not done yet would take the song away again.
            jump.cancel();
        }
        // The deck counts in played time by its own speed, which it takes
        // before it seeks.
        self.seek_deck(to.div_f32(self.speeds().1))
    }

    /// rodio's seek has no end where the output has stopped, so it is waited
    /// for by a thread of its own. That ends with the next seek, or when the
    /// output reads on.
    fn seek_deck(&self, to: Duration) -> Result<()> {
        self.sought.store(self.song(), Ordering::Relaxed);
        let (player, (tell, told)) = (self.deck().player.clone(), channel());
        std::thread::Builder::new().name("seek".into()).spawn(move || {
            let _ = tell.send(player.try_seek(to));
        })?;
        let since = Instant::now();
        loop {
            match told.recv_timeout(Duration::from_millis(10)) {
                Ok(Err(rodio::source::SeekError::NotSupported { underlying_source: NEXT })) => {
                    return Err(anyhow!("The song is over"));
                }
                Ok(sought) => return sought.map_err(|e| anyhow!("Can't seek in this track: {e}")),
                Err(RecvTimeoutError::Disconnected) => return Err(anyhow!("Can't seek in this track")),
                Err(RecvTimeoutError::Timeout) => {}
            }
            // It ended first, and nobody would answer. Nor is the next song to
            // jump there, so what is asked for is put back to the beginning.
            if self.deck().player.empty() {
                let begin = || drop(self.deck().player.try_seek(Duration::ZERO));
                begin();
                let _ = told.recv();
                begin();
                return Err(anyhow!("The song is over"));
            }
            let begun = self.reports.borrow().pulse.count() > 0;
            if self.output_lost() || !begun && since.elapsed() >= BEGIN {
                return Err(anyhow!("The sound output has stopped"));
            }
        }
    }

    /// 0.0..=1.0
    pub fn set_volume(&self, volume: f32) {
        let volume = volume.clamp(0., 1.);
        self.volume.set(volume);
        for Deck { player, volume: now, .. } in &self.decks {
            if player.empty() {
                now.put(volume);
            } else if !player.is_paused() {
                // So fast that it is there in this time, however far it is.
                now.set(volume, VOLUME_GLIDE / (volume - now.level()).abs().max(0.001));
            }
            // A paused one sounds on for a few milliseconds, and is not to be
            // heard getting louder in them.
        }
    }

    /// Playback speed, 1.0 being normal. With `keep_pitch` only the tempo
    /// changes, and at any speed but 1.0 the sound is 3 dB quieter (see
    /// `stretch`); without it the pitch moves along, as on a tape. It does so
    /// in any case where the output's sound cannot be stretched (see
    /// `stretch::can_keep`).
    pub fn set_speed(&self, speed: f32, keep_pitch: bool) {
        self.speed.set(speed.clamp(SLOWEST, FASTEST));
        self.keep_pitch.set(keep_pitch);
        self.stretch();
        for deck in &self.decks {
            deck.player.set_speed(self.speeds().1);
        }
    }

    /// Move all songs so many semitones from their own key, for singing and
    /// playing along: -6.0 to 6.0 in halves, 0.0 being none. Their tempo
    /// stays, and in any other key than their own they are 3 dB quieter, as at
    /// another speed. Without `keep_pitch` the key comes on top of what the
    /// speed does to the pitch. With it, a song at a very high or low speed is
    /// not moved as far, see `stretch::key_at`. Nothing happens where the output's sound
    /// cannot be stretched, see `Snapshot::can_keep_pitch`.
    pub fn set_key(&self, semitones: f32) {
        self.key.set(tidy_key(semitones));
        self.stretch();
    }

    /// Have the songs stretched to the speed and the key that are set.
    fn stretch(&self) {
        // A song that has ended is only kept for its place.
        for (_, tempo) in self.tempos.borrow().iter().filter(|(_, tempo)| Arc::strong_count(tempo) > 1) {
            tempo.set(self.speeds().0, self.key.get());
        }
    }

    /// The speed songs are stretched to, and the one their deck then plays
    /// them at. One of the two is 1.0.
    fn speeds(&self) -> (f32, f32) {
        let (rate, channels) = self.layout;
        match self.keep_pitch.get() && can_keep(rate, channels) {
            true => (self.speed.get(), 1.),
            false => (1., self.speed.get()),
        }
    }
}

impl Drop for Player {
    /// A seek that gave up on a stopped output waits on in its thread. It only
    /// gets an answer from a sound that is read, so the output is closed, and
    /// the thread that held it reads the sounds.
    fn drop(&mut self) {
        self.decks.iter().for_each(|deck| deck.player.stop());
        if self.decks.iter().any(|deck| Arc::strong_count(&deck.player) > 1) {
            let _ = self.asks.send(Ask::Close(channel().0));
        }
    }
}

/// Decode audio. With its length given, seeking is enabled.
fn decode<R: Read + Seek + Send + Sync + 'static>(data: R, len: Option<u64>) -> Result<rodio::Decoder<R>> {
    let decoder = rodio::Decoder::builder().with_data(data);
    let decoder = match len {
        Some(len) => decoder.with_byte_len(len).with_seekable(true),
        None => decoder.with_seekable(false),
    };
    decoder.build().map_err(|e| anyhow!("Can't play this track: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::equaliser::Shape;
    use rodio::Source as _;
    use std::num::NonZero;

    /// The bare decoder of a song held in memory.
    fn decode(bytes: Vec<u8>) -> Result<rodio::Decoder<Cursor<Vec<u8>>>> {
        let len = bytes.len() as u64;
        super::decode(Cursor::new(bytes), Some(len))
    }

    /// Two seconds of 16-bit mono PCM as a WAV file.
    fn wav() -> Vec<u8> {
        let (rate, secs) = (8000u32, 2u32);
        let data_len = rate * secs * 2;
        let mut out = Vec::new();
        out.extend_from_slice(b"RIFF");
        out.extend_from_slice(&(36 + data_len).to_le_bytes());
        out.extend_from_slice(b"WAVEfmt ");
        out.extend_from_slice(&16u32.to_le_bytes());
        out.extend_from_slice(&1u16.to_le_bytes()); // PCM
        out.extend_from_slice(&1u16.to_le_bytes()); // mono
        out.extend_from_slice(&rate.to_le_bytes());
        out.extend_from_slice(&(rate * 2).to_le_bytes());
        out.extend_from_slice(&2u16.to_le_bytes());
        out.extend_from_slice(&16u16.to_le_bytes());
        out.extend_from_slice(b"data");
        out.extend_from_slice(&data_len.to_le_bytes());
        out.extend((0..rate * secs).flat_map(|i| ((i % 100) as i16).to_le_bytes()));
        out
    }

    /// A stereo device at this rate that takes 32-bit float.
    fn output(rate: u32) -> Output {
        Output {
            host: "Test".into(),
            device: "Test device".into(),
            float: true,
            bits: 32,
            rate,
            channels: 2,
            buffer_frames: None,
        }
    }

    #[test]
    fn decodes_and_seeks_downloaded_audio() {
        let mut decoder = decode(wav()).unwrap();
        assert_eq!(decoder.total_duration(), Some(Duration::from_secs(2)));
        decoder.try_seek(Duration::from_secs(1)).unwrap();
        assert_eq!(decoder.count(), 8000, "one second of samples left after seeking to 1s");
    }

    #[test]
    fn a_new_song_starts_at_zero_even_before_it_sounds() {
        let (first, mut sound) = rodio::Player::new();
        let (second, _silent) = rodio::Player::new();
        let player = on_decks(first, second, output(8_000));
        let song = || Audio::from_bytes(wav()).unwrap();
        player.play(song(), 0., 0.);
        sound.by_ref().take(12_000).for_each(drop);
        assert!(player.position() > Duration::from_millis(500), "{:?}", player.position());
        // The next one takes a moment to load; the output goes on without it.
        player.stop();
        sound.by_ref().take(4_000).for_each(drop);
        assert!(player.finished());
        player.play(song(), 0., 0.);
        assert_eq!(player.position(), Duration::ZERO, "not where the last one was");
        sound.by_ref().take(12_000).for_each(drop);
        assert!(player.position() > Duration::from_millis(500), "and then it counts: {:?}", player.position());
        // One lined up behind it changes nothing yet.
        let before = player.position();
        player.queue(song(), 0.);
        assert_eq!(player.position(), before);
    }

    #[test]
    fn rejects_non_audio() {
        assert!(decode(b"<html>not audio</html>".to_vec()).is_err());
    }

    /// The tones of the AAC test songs in `testdata`, one to a channel. Each
    /// song is 0.3 s made with ffmpeg: a `sine` for every channel, joined by
    /// name (`join=...:map=0.0-FL|1.0-FR|...`) and encoded with `-c:a aac`.
    /// By the channel's name: FL 300 Hz, FR 500, FC 700, LFE 60, BL 900,
    /// BR 1100, and in 7.1 (wide) FLC 1300 and FRC 1500; in 4.0 the back centre has 900.
    /// Those named `-fdk` hold the same tones encoded by Fraunhofer's encoder
    /// (libfdk-aac, through a few lines of C), as raw AAC and once in M4A.
    const TONES: [f32; 8] = [300., 500., 700., 60., 900., 1100., 1300., 1500.];

    /// How strong a tone is in the middle half of one channel's samples.
    fn tone_level(samples: &[f32], rate: u32, hz: f32) -> f32 {
        let middle = &samples[samples.len() / 4..samples.len() * 3 / 4];
        let (mut re, mut im) = (0f32, 0f32);
        for (i, sample) in middle.iter().enumerate() {
            let turn = std::f32::consts::TAU * hz * i as f32 / rate as f32;
            re += sample * turn.cos();
            im += sample * turn.sin();
        }
        2. * (re * re + im * im).sqrt() / middle.len() as f32
    }

    /// For each channel of interleaved sound, the tones that are in it.
    fn tones_in(samples: &[f32], channels: usize, rate: u32) -> Vec<Vec<f32>> {
        (0..channels)
            .map(|channel| {
                let own: Vec<f32> = samples.iter().skip(channel).step_by(channels).copied().collect();
                TONES.into_iter().filter(|hz| tone_level(&own, rate, *hz) > 0.01).collect()
            })
            .collect()
    }

    /// The decoder is a copy kept in `vendor/` that plays more than two
    /// channels, and gives them in the order FLAC and Vorbis have: front left
    /// and right, the centre, the LFE, then the surrounds.
    #[test]
    fn surround_aac_plays_with_every_channel_in_its_place() {
        const THREE: &[f32] = &[300., 500., 700.];
        const FIVE: &[f32] = &[300., 500., 700., 900., 1100.];
        const SIX: &[f32] = &[300., 500., 700., 60., 900., 1100.];
        // From two encoders, in M4A and as raw AAC.
        let songs: [(&str, &[u8], &[f32]); 7] = [
            ("ffmpeg's 3.0", include_bytes!("testdata/aac-3.0.m4a"), THREE),
            ("ffmpeg's 5.0", include_bytes!("testdata/aac-5.0.m4a"), FIVE),
            ("ffmpeg's 5.1", include_bytes!("testdata/aac-5.1.m4a"), SIX),
            ("Fraunhofer's 3.0, raw", include_bytes!("testdata/aac-3.0-fdk.aac"), THREE),
            ("Fraunhofer's 5.0, raw", include_bytes!("testdata/aac-5.0-fdk.aac"), FIVE),
            ("Fraunhofer's 5.1, raw", include_bytes!("testdata/aac-5.1-fdk.aac"), SIX),
            ("Fraunhofer's 5.1", include_bytes!("testdata/aac-5.1-fdk.m4a"), SIX),
        ];
        for (name, song, wanted) in songs {
            let decoder = decode(song.to_vec()).unwrap_or_else(|error| panic!("{name}: {error}"));
            let (channels, rate) = (decoder.channels().get() as usize, decoder.sample_rate().get());
            assert_eq!(channels, wanted.len(), "{name}");
            let samples: Vec<f32> = decoder.collect();
            assert!(samples.len() > channels * 10_000, "{name}: {} samples", samples.len());
            let found = tones_in(&samples, channels, rate);
            let wanted: Vec<Vec<f32>> = wanted.iter().map(|hz| vec![*hz]).collect();
            assert_eq!(found, wanted, "{name}");
        }
    }

    /// The Opus test songs in `testdata`, made with ffmpeg's libopus at 48 kHz.
    /// Stereo and mono are one second exactly: 440 Hz on the left and 880 Hz
    /// on the right, 440 Hz in mono. The surround ones are 0.3 s with the AAC
    /// songs' tones by the channel's name, and in 7.1 the sides (SL, SR) have
    /// 1300 and 1500 Hz. The 5.0 was made with its last three tones handed to
    /// ffmpeg as FC 1100, BL 700, BR 900: ffmpeg's encoder for libopus turns
    /// those three about in 5.0, and so writes the centre at 700 and the back
    /// pair at 900 and 1100, which is how libopus's own decoder reads the file.
    const OPUS_STEREO: &[u8] = include_bytes!("testdata/opus-stereo.opus");

    /// How loud a stretch of sound is.
    fn rms(samples: &[f32]) -> f32 {
        (samples.iter().map(|sample| sample * sample).sum::<f32>() / samples.len() as f32).sqrt()
    }

    /// Opus is decoded by `opus1` through a small crate kept in `vendor/`,
    /// which also cuts off what is not the song: the encoder's lead-in before
    /// it and the padding after it.
    #[test]
    fn opus_decodes_to_its_exact_length() {
        let decoder = decode(OPUS_STEREO.to_vec()).unwrap();
        assert_eq!((decoder.sample_rate().get(), decoder.channels().get()), (48_000, 2));
        // The stream's own length counts the lead-in, 6.5 ms, with the song.
        let total = decoder.total_duration().unwrap();
        assert!(total.abs_diff(Duration::from_secs(1)) <= Duration::from_millis(10), "{total:?}");
        assert_eq!(decoder.count(), 96_000, "one second in two channels, nothing before it and nothing after");
    }

    #[test]
    fn opus_starts_without_the_encoders_lead_in() {
        let samples: Vec<f32> = decode(OPUS_STEREO.to_vec()).unwrap().collect();
        let (first, middle) = (rms(&samples[..480]), rms(&samples[48_000..48_480]));
        assert!(first >= 0.8 * middle, "the first 5 ms are at {first}, the middle of the song at {middle}");
        // Each side has its own tone and not the other's.
        let side = |n: usize| -> Vec<f32> { samples.iter().skip(n).step_by(2).copied().collect() };
        let (left, right) = (side(0), side(1));
        assert!(tone_level(&left, 48_000, 440.) > 0.05 && tone_level(&left, 48_000, 880.) < 0.01);
        assert!(tone_level(&right, 48_000, 880.) > 0.05 && tone_level(&right, 48_000, 440.) < 0.01);
    }

    #[test]
    fn opus_seeks_without_a_burst() {
        let mut song = Audio::from_bytes(OPUS_STEREO.to_vec()).unwrap().sound;
        song.try_seek(Duration::from_millis(500)).unwrap();
        let after: Vec<f32> = song.collect();
        // Half a second is left. The place sought is counted with the
        // lead-in, so it is up to 6.5 ms early, and never late.
        assert!((48_000..=48_960).contains(&after.len()), "{} samples after the seek", after.len());
        // The tone goes straight on: no silence and no burst while the decoder finds its feet.
        let (first, later) = (rms(&after[..480]), rms(&after[9_600..10_080]));
        assert!((first / later - 1.).abs() <= 0.2, "the first 5 ms after the seek are at {first}, later ones at {later}");
    }

    /// A converter that stops part-way leaves a copy that opens and plays like
    /// a whole one, as far as it goes. What gives it away is that it no
    /// longer says how long it is. (The stereo song is on several Ogg pages.)
    #[test]
    fn an_opus_song_cut_off_on_its_way_does_not_say_how_long_it_is() {
        let whole = Audio::from_bytes(OPUS_STEREO.to_vec()).unwrap();
        assert!(whole.total().is_some_and(|total| total.abs_diff(Duration::from_secs(1)) <= Duration::from_millis(10)));
        let cut = Audio::from_bytes(OPUS_STEREO[..OPUS_STEREO.len() * 3 / 5].to_vec()).unwrap();
        assert_eq!(cut.total(), None);
        let frames = cut.sound.count() / 2;
        assert!((9_600..40_000).contains(&frames), "{frames} frames of the 48,000 play");
    }

    #[test]
    fn mono_opus_plays() {
        let decoder = decode(include_bytes!("testdata/opus-mono.opus").to_vec()).unwrap();
        assert_eq!(decoder.channels().get(), 1);
        assert_eq!(decoder.count(), 48_000);
    }

    #[test]
    fn an_opus_file_on_this_computer_plays() {
        let path = std::env::temp_dir().join(format!("symphh-opus-file-test-{}.opus", std::process::id()));
        std::fs::write(&path, OPUS_STEREO).unwrap();
        let audio = Audio::from_file(&path);
        std::fs::remove_file(&path).unwrap();
        assert_eq!(audio.unwrap().sound.count(), 96_000);
    }

    /// Opus has Vorbis's order of channels (in 5.1: left, centre, right, the
    /// back pair, LFE). They are given in the order the other decoders have.
    #[test]
    fn surround_opus_plays_with_every_channel_in_its_place() {
        // With each, how many frames libopus itself decodes it to. They are so
        // short that all their sound is on one Ogg page, where the padding
        // after the song is told another way than in a longer file.
        let songs: [(&str, &[u8], &[f32], usize); 4] = [
            ("3.0", include_bytes!("testdata/opus-3.0.opus"), &[300., 500., 700.], 14_400),
            ("5.0", include_bytes!("testdata/opus-5.0.opus"), &[300., 500., 700., 900., 1100.], 14_336),
            ("5.1", include_bytes!("testdata/opus-5.1.opus"), &[300., 500., 700., 60., 900., 1100.], 14_336),
            ("7.1", include_bytes!("testdata/opus-7.1.opus"), &[300., 500., 700., 60., 900., 1100., 1300., 1500.], 14_336),
        ];
        for (name, song, wanted, frames) in songs {
            let decoder = decode(song.to_vec()).unwrap_or_else(|error| panic!("{name}: {error}"));
            let (channels, rate) = (decoder.channels().get() as usize, decoder.sample_rate().get());
            assert_eq!((channels, rate), (wanted.len(), 48_000), "{name}");
            let samples: Vec<f32> = decoder.collect();
            assert_eq!(samples.len(), channels * frames, "{name}: as long as libopus makes it");
            let found = tones_in(&samples, channels, rate);
            let wanted: Vec<Vec<f32>> = wanted.iter().map(|hz| vec![*hz]).collect();
            assert_eq!(found, wanted, "{name}");
        }
    }

    /// Four channels in AAC are left, right, centre and back centre, which
    /// by the count alone would be taken for four corners. And 7.1 comes with
    /// a description of its channels that the decoder does not read.
    #[test]
    fn four_and_eight_channel_aac_are_not_played_rather_than_played_wrong() {
        assert!(decode(include_bytes!("testdata/aac-4.0.m4a").to_vec()).is_err());
        assert!(decode(include_bytes!("testdata/aac-7.1.m4a").to_vec()).is_err());
    }

    #[test]
    fn a_surround_aac_song_is_mixed_like_any_other() {
        let player = player(48_000);
        let song = Audio::from_bytes(include_bytes!("testdata/aac-5.1.m4a").to_vec()).unwrap();
        let out: Vec<f32> = player.chain(song, 0, 0., false).collect();
        // Each side has its front, the centre and its surround, and no LFE.
        assert_eq!(tones_in(&out, 2, 48_000), [[300., 700., 900.], [500., 700., 1100.]]);
    }

    const RATE: u32 = 44_100;

    /// One second of a tone, on `channels` channels.
    fn tone(hz: f32, channels: u16) -> rodio::buffer::SamplesBuffer {
        tone_at(RATE, hz, channels)
    }

    fn tone_at(rate: u32, hz: f32, channels: u16) -> rodio::buffer::SamplesBuffer {
        let samples: Vec<f32> = (0..rate)
            .flat_map(|i| {
                let value = 0.2 * (2. * std::f32::consts::PI * hz * i as f32 / rate as f32).sin();
                std::iter::repeat_n(value, channels as usize)
            })
            .collect();
        rodio::buffer::SamplesBuffer::new(NonZero::new(channels).unwrap(), NonZero::new(rate).unwrap(), samples)
    }

    /// Run a tone through the processing stage and the limiter and return what comes out.
    fn process(hz: f32, channels: u16, effects: Effects, gain_db: f32) -> Vec<f32> {
        let shared = Arc::new(Shared::default());
        *shared.effects.lock().unwrap() = effects;
        Limit::new(Dsp::new(tone(hz, channels), shared, gain(gain_db)), Arc::default()).collect()
    }

    fn gain(db: f32) -> Arc<Gain> {
        Arc::new(Gain::new(db))
    }

    /// Loudest sample in the second half, once filters have settled.
    fn peak(samples: &[f32]) -> f32 {
        samples[samples.len() / 2..].iter().fold(0f32, |m, v| m.max(v.abs()))
    }

    #[test]
    fn untouched_settings_pass_sound_through() {
        let out = process(1000., 2, Effects::default(), 0.);
        let original: Vec<f32> = tone(1000., 2).collect();
        assert_eq!(out.len(), original.len());
        assert!(out.iter().zip(&original).all(|(a, b)| (a - b).abs() < 1e-6));
    }

    #[test]
    fn equaliser_changes_its_band_and_leaves_others() {
        let mut eq = [0.; 10];
        eq[5] = 12.; // the 1 kHz band
        let boosted = Effects { eq_on: true, eq, ..Effects::default() };
        // +12 dB is about four times the amplitude at the band's centre.
        let at_centre = peak(&process(1000., 1, boosted.clone(), 0.)) / 0.2;
        assert!((3.6..4.3).contains(&at_centre), "1 kHz gain {at_centre}");
        let far_away = peak(&process(60., 1, boosted.clone(), 0.)) / 0.2;
        assert!((0.95..1.1).contains(&far_away), "60 Hz gain {far_away}");
        // Switched off, the same curve does nothing.
        let off = Effects { eq_on: false, ..boosted };
        assert!((peak(&process(1000., 1, off, 0.)) / 0.2 - 1.).abs() < 0.01);
    }

    #[test]
    fn bands_of_ones_own_take_the_place_of_the_ten() {
        let shelf = Band { shape: Shape::LowShelf, hz: 200., gain: -6.02, q: 0.7 };
        let effects = Effects { eq_on: true, eq: [12.; 10], parametric: true, bands: vec![shelf], ..Effects::default() };
        let low = peak(&process(60., 1, effects.clone(), 0.)) / 0.2;
        assert!((0.48..0.53).contains(&low), "60 Hz gain {low}");
        let high = peak(&process(5000., 2, effects, 0.)) / 0.2;
        assert!((0.99..1.01).contains(&high), "5 kHz gain {high}");
    }

    /// How much louder a tone comes out, in decibels.
    fn raised(rate: u32, hz: f32, effects: &Effects) -> f32 {
        let shared: Arc<Shared> = Arc::default();
        shared.set(effects);
        let out: Vec<f32> = Dsp::new(tone_at(rate, hz, 1), shared, gain(0.)).collect();
        20. * (tone_level(&out, rate, hz) / 0.2).log10()
    }

    #[test]
    fn bass_and_treble_raise_and_cut_their_end() {
        let near = |got: f32, wanted: f32, by: f32| assert!((got - wanted).abs() < by, "{got} dB, not {wanted}");
        for rate in [44_100, 192_000] {
            // With the equaliser off, as it is here.
            near(raised(rate, 30., &tone_set(6., 0.)), 6., 0.3);
            near(raised(rate, 5_000., &tone_set(6., 0.)), 0., 0.2);
            near(raised(rate, 18_000., &tone_set(0., -6.)), -6., 0.7);
            near(raised(rate, 1_000., &tone_set(0., -6.)), 0., 0.2);
            // And on top of it where it is on.
            let flat_there = Effects { eq_on: true, eq: [6.; 10], ..tone_set(6., 0.) };
            let equaliser = raised(rate, 30., &Effects { bass: 0., ..flat_there.clone() });
            near(raised(rate, 30., &flat_there), equaliser + 6., 0.3);
        }
        // Out of range it is brought into it, and what is no number is nothing.
        near(raised(44_100, 30., &tone_set(99., f32::NAN)), 12., 0.5);
        near(raised(44_100, 18_000., &tone_set(99., f32::NAN)), 0., 0.1);
    }

    /// A song at a low rate holds nothing as high as the treble.
    #[test]
    fn the_treble_is_left_out_where_a_song_has_none() {
        for rate in [8_000, 16_000, 22_050] {
            let shared: Arc<Shared> = Arc::default();
            shared.set(&tone_set(0., 12.));
            let out = Dsp::new(tone_at(rate, 440., 2), shared, gain(0.));
            assert!(out.map(f32::to_bits).eq(tone_at(rate, 440., 2).map(f32::to_bits)), "{rate}");
            assert!((raised(rate, 50., &tone_set(12., 12.)) - 11.).abs() < 1., "the bass is there at {rate}");
        }
    }

    #[test]
    fn levelling_and_the_pre_amp_add_up() {
        // -6 dB of levelling plus -6 dB of pre-amp is a quarter of the amplitude.
        let quiet = process(1000., 1, Effects { preamp: -6.02, ..Effects::default() }, -6.02);
        assert!((peak(&quiet) / 0.2 - 0.25).abs() < 0.01);
    }

    /// Balance and Mono act once, on the left and right a song ends up as:
    /// a stereo song, a mono one put on both sides, and the mix of a 5.1 one.
    #[test]
    fn balance_and_mono_reach_every_song_through_the_chain() {
        let player = player(48_000);
        // Steady sound: stereo and 5.1 louder on the left, so that Mono shows.
        let songs = [(1, vec![0.4]), (2, vec![0.4, 0.2]), (6, vec![0.4, 0.2, 0., 0., 0., 0.])];
        let heard = |channels: u16, frame: &Vec<f32>| -> (f32, f32) {
            let out: Vec<f32> = player.chain(audio(48_000, channels, frame.repeat(4_800)), 0, 0., false).collect();
            assert_eq!(out.len(), 9_600, "{channels} channels");
            let last = &out[out.len() - 2..];
            assert!(out.chunks(2).all(|frame| frame == last), "{channels} channels: steady all through");
            (last[0], last[1])
        };
        let plain: Vec<(f32, f32)> = songs.iter().map(|(channels, frame)| heard(*channels, frame)).collect();
        assert_eq!(plain[..2], [(0.4, 0.4), (0.4, 0.2)]);

        player.set_effects(&Effects { balance: 0.5, ..Effects::default() });
        for ((channels, frame), (left, right)) in songs.iter().zip(&plain) {
            let (got_left, got_right) = heard(*channels, frame);
            assert!((got_left - left * 0.5).abs() < 1e-6, "{channels} channels: the left once at half, {got_left}");
            assert_eq!(got_right, *right, "{channels} channels");
        }

        player.set_effects(&Effects { mono: true, ..Effects::default() });
        for ((channels, frame), (left, right)) in songs.iter().zip(&plain) {
            let (got_left, got_right) = heard(*channels, frame);
            assert!((got_left - (left + right) / 2.).abs() < 1e-6, "{channels} channels: {got_left}");
            assert_eq!(got_left, got_right, "{channels} channels");
        }
    }

    #[test]
    fn fades_in_at_the_decks_pace() {
        let fade = Arc::new(Fade::new());
        fade.put(0.);
        fade.set(1., 0.5);
        let out: Vec<f32> = Faded::new(tone(1000., 1), fade).collect();
        let loudest = |range: std::ops::Range<usize>| out[range].iter().fold(0f32, |m, v| m.max(v.abs()));
        // Silent at the start, about half way after a quarter second, full after half a second.
        assert!(loudest(0..200) < 0.01);
        let quarter = loudest(RATE as usize / 4 - 200..RATE as usize / 4 + 200);
        assert!((0.08..0.12).contains(&quarter), "{quarter}");
        assert!(loudest(RATE as usize * 3 / 4..RATE as usize) > 0.19);
    }

    /// The resampler reads ahead, so a fade put before it would come late.
    #[test]
    fn a_fade_is_heard_on_time() {
        let shared: Arc<Shared> = Arc::default();
        let fade = Arc::new(Fade::new());
        let processed = Dsp::new(tone(1000., 1), shared.clone(), gain(0.));
        let mut faded = Faded::new(Resample::new(processed, 48_000, shared, Arc::default()), fade.clone());
        faded.by_ref().take(12_000).for_each(drop);
        fade.set(0., 0.1);
        let out: Vec<f32> = faded.collect();
        // Half way after half the time, silent once it is over.
        let half = out[2_400 - 48..2_400 + 48].iter().fold(0f32, |m, v| m.max(v.abs()));
        assert!((0.08..0.12).contains(&half), "{half}");
        assert!(out.len() > 30_000);
        assert!(out[4_896..].iter().all(|v| *v == 0.));
    }

    /// A player whose first two decks are these.
    fn on_decks(first: rodio::Player, second: rodio::Player, output: Output) -> Player {
        Player::with_decks([first, second, rodio::Player::new().0], output)
    }

    /// What `chain` needs to make chains as it does for playing.
    fn player(rate: u32) -> Player {
        let (first, _) = rodio::Player::new();
        let (second, _) = rodio::Player::new();
        on_decks(first, second, output(rate))
    }

    /// Decibels that take `tone` to twice full volume.
    const TO_TWICE_FULL: f32 = 20.;

    /// Were the fade before the limiter, the limiter would undo it.
    #[test]
    fn a_fade_turns_down_a_limited_song() {
        let player = player(48_000);
        player.decks[0].fade.put(0.5);
        let out: Vec<f32> = player.chain(Audio::of(Box::new(tone(1000., 2))), 0, TO_TWICE_FULL, false).collect();
        assert!((peak(&out) - 0.5).abs() < 0.01, "{}", peak(&out));
    }

    #[test]
    fn two_boosted_decks_in_a_crossfade_stay_within_full_volume() {
        let player = player(48_000);
        let chain = |deck| player.chain(Audio::of(Box::new(tone(1000., 2))), deck, TO_TWICE_FULL, false);
        let (mut old, new) = (chain(0), chain(1));
        // One that has not begun would not begin any more.
        old.by_ref().take(2).for_each(drop);
        player.decks[0].fade.set(0., 0.5);
        player.decks[1].fade.put(0.);
        player.decks[1].fade.set(1., 0.5);
        let mixed: Vec<f32> = old.zip(new).map(|(old, new)| old + new).collect();
        let loudest = mixed.iter().fold(0f32, |m, v| m.max(v.abs()));
        assert!((0.99..=1.001).contains(&loudest), "{loudest}");
    }

    #[test]
    fn loud_settings_never_pass_full_volume() {
        let loud = process(1000., 1, Effects { preamp: 12., ..Effects::default() }, 12.);
        assert!((0.99..=1.).contains(&peak(&loud)), "{}", peak(&loud));
        assert!(loud.iter().all(|v| v.abs() <= 1.));
    }

    #[test]
    fn a_quiet_song_leaves_the_chain_as_it_came() {
        let held: Arc<Held> = Arc::default();
        let out = Limit::new(Dsp::new(tone(1000., 2), Arc::default(), gain(0.)), held.clone());
        assert!(out.map(f32::to_bits).eq(tone(1000., 2).map(f32::to_bits)));
        assert_eq!(held.db(), 0.);
    }

    #[test]
    fn the_chain_hands_over_sound_at_the_outputs_rate() {
        let (first, mut sound) = rodio::Player::new();
        let (second, _silent) = rodio::Player::new();
        let player = on_decks(first, second, output(48_000));
        assert_eq!(player.snapshot(), Snapshot { song: None, held_db: 0., can_keep_pitch: true, output: output(48_000) });
        // Songs are made for the output the player began with, also when it plays into another one later.
        player.output.replace(Output { channels: 6, ..output(48_000) });
        assert!(player.snapshot().can_keep_pitch);
        player.output.replace(output(48_000));
        player.play(Audio::from_bytes(wav()).unwrap(), 0., 0.);
        assert_eq!(player.song_rate(), None, "not before it sounds");
        // One second, on both of the output's channels.
        sound.by_ref().take(48_000 * 2).for_each(drop);
        assert_eq!(player.recent().1, 48_000);
        assert_eq!(player.song_rate(), Some(8_000));
        assert_eq!(player.snapshot().song, Some((8_000, 1)));
        assert!((0.9..1.1).contains(&player.position().as_secs_f32()), "{:?}", player.position());
        // The next song says nothing of this one while it loads.
        player.stop();
        sound.by_ref().take(4_000).for_each(drop);
        assert_eq!(player.song_rate(), None);
        player.play(Audio::from_bytes(wav()).unwrap(), 0., 0.);
        assert_eq!(player.song_rate(), None);
    }

    /// The limiter keeps its last word while nothing reads from it.
    #[test]
    fn a_paused_limiter_reads_idle() {
        let (first, mut sound) = rodio::Player::new();
        let (second, _silent) = rodio::Player::new();
        let player = on_decks(first, second, output(8_000));
        // The song is very quiet; this takes its peaks to about three times full volume.
        player.play(Audio::from_bytes(wav()).unwrap(), 60., 0.);
        sound.by_ref().take(4_000).for_each(drop);
        assert!(player.snapshot().held_db > 1., "{}", player.snapshot().held_db);
        player.pause();
        assert_eq!(player.snapshot().held_db, 0.);
        player.resume();
        assert!(player.snapshot().held_db > 1.);
        // Stopped, its last word still stands but its deck is empty.
        player.stop();
        sound.by_ref().take(4_000).for_each(drop);
        assert_eq!(player.snapshot().held_db, 0.);
    }

    /// In a crossfade the newer song is the one told about, and the older
    /// one's limiter is not mixed up with its.
    #[test]
    fn each_deck_has_a_limiter_of_its_own() {
        let (first, mut old) = rodio::Player::new();
        let (second, mut new) = rodio::Player::new();
        let player = on_decks(first, second, output(8_000));
        player.play(Audio::from_bytes(wav()).unwrap(), 60., 0.);
        old.by_ref().take(4_000).for_each(drop);
        player.play(Audio::of(Box::new(tone(1000., 2))), 0., 1.);
        assert_eq!(player.snapshot().song, None, "not the old song's");
        for _ in 0..100 {
            new.by_ref().take(10).for_each(drop);
            old.by_ref().take(10).for_each(drop);
        }
        assert_eq!(player.snapshot().song, Some((RATE, 2)));
        assert_eq!(player.snapshot().held_db, 0.);
    }

    #[test]
    fn a_change_of_gain_glides() {
        let handle = gain(0.);
        let mut dsp = Dsp::new(tone(1000., 1), Arc::default(), handle.clone());
        // About halfway, and at a crest, where a jump would show.
        let mut out: Vec<f32> = dsp.by_ref().take(RATE as usize / 2 + 11).collect();
        let change = out.len();
        handle.set(-6.02);
        out.extend(dsp);
        let loudest = |from: usize| out[from..from + 45].iter().fold(0f32, |m, v| m.max(v.abs()));
        // Part of the way after 25 ms, all of it after 50.
        let ms = |ms: usize| change + RATE as usize * ms / 1_000;
        assert!((0.13..0.17).contains(&loudest(ms(25))), "{}", loudest(ms(25)));
        assert!(loudest(ms(50)) < 0.101, "{}", loudest(ms(50)));
        let last = out[out.len() * 3 / 4..].iter().fold(0f32, |m, v| m.max(v.abs()));
        assert!((last - 0.1).abs() < 0.005, "{last}");
        let step = out.windows(2).fold(0f32, |m, w| m.max((w[1] - w[0]).abs()));
        assert!(step < 0.04, "{step}");
    }

    #[test]
    fn a_song_starts_at_the_gain_set_before_its_first_frame() {
        let handle = gain(0.);
        let dsp = Dsp::new(tone(1000., 1), Arc::default(), handle.clone());
        // As when a setting is changed while the song is lined up.
        handle.set(-6.02);
        let loudest = dsp.take(200).fold(0f32, |m, v| m.max(v.abs()));
        assert!((loudest - 0.1).abs() < 0.005, "{loudest}");
    }

    /// What is set in the middle of a song is not to be heard as a click: no
    /// step from one sample to the next is larger than a tone of 50 Hz this
    /// loud takes, and the share of a change that falls on one frame.
    #[track_caller]
    fn assert_no_click(out: &[f32], rate: u32, channels: u16, what: &str) {
        let most = out.iter().fold(0f32, |most, x| most.max(x.abs()));
        let next = &out[channels as usize..];
        let largest = out.iter().zip(next).fold(0f32, |largest, (a, b)| largest.max((b - a).abs()));
        let allowed = 1.1 * most * std::f32::consts::TAU * 50. / rate as f32 + most / (0.02 * rate as f32);
        assert!(largest < allowed, "{what}, {channels} channels at {rate} Hz: a step of {largest}, not under {allowed}");
    }

    /// The layouts a change is tried in.
    const LAYOUTS: [(u32, u16); 6] = [(44_100, 1), (44_100, 2), (44_100, 6), (192_000, 1), (192_000, 2), (192_000, 6)];

    /// The ten bands with the lowest three at this many decibels.
    fn ten_bands(eq_on: bool, low: f32) -> Effects {
        let mut eq = [0.; 10];
        eq[..3].fill(low);
        Effects { eq_on, eq, ..Effects::default() }
    }

    fn tone_set(bass: f32, treble: f32) -> Effects {
        Effects { bass, treble, ..Effects::default() }
    }

    fn a_shelf() -> Effects {
        let shelf = Band { shape: Shape::LowShelf, hz: 200., gain: 12., q: 0.7 };
        Effects { eq_on: true, parametric: true, bands: vec![shelf], ..Effects::default() }
    }

    #[test]
    fn a_change_of_the_effects_does_not_click() {
        let preamp = |preamp: f32| Effects { preamp, ..Effects::default() };
        let changes = [
            ("the pre-amp down", preamp(0.), preamp(-12.)),
            ("the pre-amp up", preamp(-12.), preamp(6.)),
            ("the equaliser on", ten_bands(false, 9.), ten_bands(true, 9.)),
            ("the equaliser off", ten_bands(true, 9.), ten_bands(false, 9.)),
            ("another curve", ten_bands(true, 9.), ten_bands(true, -12.)),
            ("a flat curve", ten_bands(true, 9.), ten_bands(true, 0.)),
            ("bands of one's own", ten_bands(true, -12.), a_shelf()),
            ("and the ten again", a_shelf(), ten_bands(true, -12.)),
            ("the bass", tone_set(0., 0.), tone_set(12., -12.)),
            ("the bass back", tone_set(-12., 12.), tone_set(0., 0.)),
        ];
        for (rate, channels) in LAYOUTS {
            for (what, before, after) in &changes {
                let shared: Arc<Shared> = Arc::default();
                shared.set(before);
                let mut dsp = Dsp::new(tone_at(rate, 50., channels), shared.clone(), gain(0.));
                // Up to a crest of the tone, where a jump is largest.
                let mut out: Vec<f32> = dsp.by_ref().take((rate / 2 + rate / 200) as usize * channels as usize).collect();
                shared.set(after);
                out.extend(dsp);
                assert_eq!(out.len(), rate as usize * channels as usize);
                // The tone's own sudden start is not the change's doing.
                assert_no_click(&out[(rate / 10) as usize * channels as usize..], rate, channels, what);
                // It comes to what a song has that began with it.
                shared.set(after);
                let whole: Vec<f32> = Dsp::new(tone_at(rate, 50., channels), shared, gain(0.)).collect();
                let end = out.len() * 9 / 10;
                let apart = out[end..].iter().zip(&whole[end..]).fold(0f32, |most, (a, b)| most.max((a - b).abs()));
                assert!(apart < 1e-3, "{what}, {channels} channels at {rate} Hz: {apart} from it");
            }
        }
    }

    #[test]
    fn two_quick_changes_of_the_effects_do_not_click_and_the_last_one_counts() {
        for (rate, channels) in LAYOUTS {
            let shared: Arc<Shared> = Arc::default();
            shared.set(&ten_bands(false, 9.));
            let mut dsp = Dsp::new(tone_at(rate, 50., channels), shared.clone(), gain(0.));
            let mut out: Vec<f32> = dsp.by_ref().take((rate / 4 + rate / 200) as usize * channels as usize).collect();
            // 10 ms apart, so that each comes while the one before is under way.
            for effects in [ten_bands(true, 9.), Effects { preamp: -12., ..a_shelf() }, ten_bands(false, 9.)] {
                shared.set(&effects);
                out.extend(dsp.by_ref().take(rate as usize / 100 * channels as usize));
            }
            out.extend(dsp);
            assert_no_click(&out, rate, channels, "three changes");
            // With nothing left to do, every sample is as it came.
            let song: Vec<f32> = tone_at(rate, 50., channels).collect();
            let rest = out.len() / 2;
            assert!(bits(&out[rest..]) == bits(&song[rest..]), "{channels} channels at {rate} Hz");
        }
    }

    /// A song in two halves that join, with changes so many frames before the
    /// second begins: it goes on with them as the whole song does.
    #[test]
    fn a_change_of_the_effects_goes_on_in_a_song_that_joins() {
        let quiet = |effects| Effects { preamp: -9., ..effects };
        let changes = [
            (ten_bands(false, 9.), vec![(1_000, ten_bands(true, 9.))]),
            (ten_bands(true, 9.), vec![(700, quiet(a_shelf()))]),
            (a_shelf(), vec![(1_200, tone_set(6., -6.)), (400, quiet(ten_bands(true, -12.)))]),
            (a_shelf(), vec![(1, ten_bands(true, 9.))]),
            // Nobody has seen it when the first half is over.
            (a_shelf(), vec![(0, quiet(tone_set(-6., 6.)))]),
        ];
        for (rate, channels) in LAYOUTS {
            for (nth, (begins, changes)) in changes.iter().enumerate() {
                let heard = |parts: &[usize]| {
                    let shared: Arc<Shared> = Arc::default();
                    shared.set(begins);
                    let mut song = tone_at(rate, 50., channels);
                    let mut before = None;
                    let mut dsps: Vec<_> = (parts.iter())
                        .map(|frames| {
                            let leaves = Arc::new(Mutex::new(Ended::with_room(channels)));
                            let part = audio(rate, channels, song.by_ref().take(frames * channels as usize).collect());
                            let joins = before.replace(leaves.clone());
                            Dsp { joins, leaves: Some(leaves), ..Dsp::new(part.samples(), shared.clone(), gain(-3.)) }
                        })
                        .collect();
                    let mut sounds = dsps.iter_mut().flatten();
                    let mut out = Vec::new();
                    for (frames, effects) in changes {
                        out.extend(sounds.by_ref().take((10_000 - frames) * channels as usize - out.len()));
                        shared.set(effects);
                    }
                    out.extend(sounds);
                    out
                };
                let (joined, unbroken) = (heard(&[10_000, 12_000]), heard(&[22_000]));
                assert!(bits(&joined) == bits(&unbroken), "change {nth}, {channels} channels at {rate} Hz");
            }
        }
    }

    /// Nor is what the filters held of the old place, when one is sought.
    #[test]
    fn a_seek_in_the_middle_of_a_change_brings_nothing_along() {
        let song = tone_at(RATE, 50., 1).chain(std::iter::repeat_n(0., RATE as usize)).collect();
        let shared: Arc<Shared> = Arc::default();
        shared.set(&ten_bands(true, 9.));
        let mut dsp = Dsp::new(audio(RATE, 1, song).samples(), shared.clone(), gain(0.));
        dsp.by_ref().take(RATE as usize / 2).for_each(drop);
        shared.set(&ten_bands(false, 9.));
        assert!(dsp.by_ref().take(RATE as usize / 100).any(|x| x != 0.));
        dsp.try_seek(Duration::from_millis(1_500)).unwrap();
        assert!(dsp.all(|x| x == 0.), "silence is silent");
    }

    /// Counts how often each thread asks for room in memory or gives it back,
    /// which the audio thread is not to do: it may have to wait for that.
    struct Counting;

    thread_local! {
        static ASKED: Cell<usize> = const { Cell::new(0) };
    }

    // Everything is passed on to the system's allocator as it came.
    unsafe impl std::alloc::GlobalAlloc for Counting {
        unsafe fn alloc(&self, layout: std::alloc::Layout) -> *mut u8 {
            ASKED.set(ASKED.get() + 1);
            unsafe { std::alloc::System.alloc(layout) }
        }

        unsafe fn dealloc(&self, at: *mut u8, layout: std::alloc::Layout) {
            ASKED.set(ASKED.get() + 1);
            unsafe { std::alloc::System.dealloc(at, layout) }
        }
    }

    #[global_allocator]
    static COUNTING: Counting = Counting;

    #[test]
    fn a_change_of_the_effects_asks_for_no_room() {
        let full = vec![Band::peak(300., 3., 1.); MOST + 1];
        for channels in [1, 2, 6] {
            let player = player(RATE);
            let mut chain = player.chain(audio(RATE, channels, noise(channels, RATE as usize)), 0, 0., false);
            // Until there is as much in the visualiser's copy as it keeps.
            chain.by_ref().take(RATE as usize / 2).for_each(drop);
            for effects in [
                ten_bands(true, 9.),
                Effects { bands: full.clone(), balance: 0.5, bass: 3., treble: 3., ..a_shelf() },
                Effects { width: 2., mono: false, ..a_shelf() },
                Effects { crossfeed: Crossfeed::Strong, ..a_shelf() },
                Effects { mono: true, ..a_shelf() },
                Effects::default(),
            ] {
                player.set_effects(&effects);
                let before = ASKED.get();
                assert!(before > 0, "it counts");
                chain.by_ref().take(RATE as usize / 5).for_each(drop);
                assert_eq!(ASKED.get(), before, "{channels} channels");
            }
        }
    }

    #[test]
    fn another_key_or_speed_asks_for_no_room() {
        let changes = [(1., 3.), (1., -6.), (4., 6.), (0.25, -6.), (1., 0.), (2., 0.), (4., -6.), (0.25, 3.5), (1., 6.)];
        for rate in [44_100, 48_000, 96_000, 192_000] {
            for begins in [0., 6.] {
                let player = player(rate);
                player.set_key(begins);
                let mut chain = player.chain(audio(rate, 2, noise(2, rate as usize * 12)), 0, 0., false);
                // Until there is as much in every buffer as it gets.
                chain.by_ref().take(rate as usize).for_each(drop);
                for (nth, (speed, key)) in changes.into_iter().enumerate() {
                    player.set_speed(speed, true);
                    player.set_key(key);
                    let before = ASKED.get();
                    chain.by_ref().take(rate as usize / 2).for_each(drop);
                    assert_eq!(ASKED.get(), before, "change {nth} from {begins} at {rate} Hz");
                }
                chain.try_seek(Duration::from_millis(11_500)).unwrap();
                let before = ASKED.get();
                // To the very end of it.
                while chain.next().is_some() {}
                assert_eq!(ASKED.get(), before, "after a jump, from {begins} at {rate} Hz");
            }
        }
    }

    #[test]
    fn a_change_of_volume_does_not_click() {
        for (rate, channels) in LAYOUTS {
            let (player, mut heard) = playing_into_the_mixer(rate);
            player.play(Audio::of(Box::new(tone_at(rate, 50., channels))), 0., 0.);
            let mut listen = |ms: u32| -> Vec<f32> { heard.by_ref().take((rate / 1_000 * ms) as usize * 2).collect() };
            let mut out = listen(255);
            // The second one comes while the first is under way.
            for (volume, ms) in [(0.2, 10), (0.7, 100), (0., 100), (1., 100)] {
                player.set_volume(volume);
                out.extend(listen(ms));
                if volume == 0. {
                    assert!(out.iter().rev().take(1_000).all(|x| *x == 0.), "silent at nothing");
                }
            }
            assert_no_click(&out, rate, 2, "the volume");
            // At full volume again, every sample is as it came.
            let song = tone_at(rate, 50., channels).skip(out.len() / 2 * channels as usize);
            let song = fitted(rate, channels, song.take(500 * channels as usize).collect());
            assert!(bits(&listen(100)[..1_000]) == bits(&song), "{channels} channels at {rate} Hz");
        }
    }

    /// Nothing of a song is heard at the volume there was before it, nor of a
    /// paused one at that from before the pause.
    #[test]
    fn a_volume_set_in_silence_is_there_from_the_first_sound() {
        let song = || audio(48_000, 2, vec![0.5; 4_800 * 2]);
        let (player, mut heard) = playing_into_the_mixer(48_000);
        player.set_volume(0.5);
        player.play(song(), 0., 0.);
        player.queue(song(), 0.);
        let (_, first) = from_its_first_sound(heard.by_ref(), 2_400);
        assert!(first.iter().all(|x| *x == 0.25), "{:?}", &first[..4]);
        // Turned down in the first song, it is down for all of the next.
        player.set_volume(0.1);
        heard.by_ref().take(2_400 * 2).for_each(drop);
        let second: Vec<f32> = heard.by_ref().take(2_400 * 2).collect();
        assert!(second.iter().all(|x| *x == 0.05), "{:?}", &second[..4]);
        player.pause();
        heard.by_ref().take(1_000).for_each(drop);
        player.set_volume(0.01);
        player.resume();
        let rest: Vec<f32> = heard.take(4_800).collect();
        assert!(rest.contains(&0.005) && rest.iter().all(|x| *x <= 0.005), "{rest:?}");
    }

    /// As after the music was faded out for sleep: paused at no volume, and the
    /// volume put back up at once. rodio sets in with a pause within 5 ms.
    #[test]
    fn a_volume_set_in_a_pause_is_not_heard_before_the_music_goes_on() {
        for read in [0, 50, 100, 150, 200] {
            let (player, mut heard) = playing_into_the_mixer(48_000);
            player.play(audio(48_000, 2, vec![0.5; 48_000 * 2]), 0., 0.);
            player.set_volume(0.);
            heard.by_ref().take((4_800 + read) * 2).for_each(drop);
            player.pause();
            player.set_volume(1.);
            assert!(heard.by_ref().take(4_800).all(|x| x == 0.), "after {read} frames");
            // And then it is there at once.
            player.resume();
            let (silent, first) = from_its_first_sound(heard.take(9_600), 2_400);
            assert!(silent <= 480 && first.len() == 4_800 && first.iter().all(|x| *x == 0.5), "{silent}, {:?}", first.get(..4));
        }
    }

    /// However the last one was left: on its way down for a pause, in the
    /// middle of a blend, or while the volume was changing.
    #[test]
    fn a_song_begins_at_its_full_level() {
        let system = System::default();
        let player = system.player();
        player.play(level(0.5, 0.5, 9), 0., 0.);
        system.hear(4_800);
        player.play(level(0.5, 0.5, 9), 0., 5.);
        system.hear(4_800);
        player.fade_to(0., 0.1);
        player.set_volume(0.5);
        player.stop();
        system.hear(4_800);
        player.play(level(0.5, 0.5, 9), 0., 0.);
        let (_, first) = from_its_first_sound(system.hear(4_800).into_iter(), 2_400);
        assert!(first.len() == 4_800 && first.iter().all(|x| *x == 0.25), "{:?}", first.get(..4));
    }

    #[test]
    fn gains_reach_the_song_and_the_one_lined_up() {
        let (first, mut sound) = rodio::Player::new();
        let (second, _silent) = rodio::Player::new();
        let player = on_decks(first, second, output(8_000));
        let song = || Audio::from_bytes(wav()).unwrap();
        let kept = || player.gains.borrow().iter().map(|(_, gain)| gain.db()).collect::<Vec<_>>();
        player.play(song(), 0., 0.);
        player.queue(song(), 0.);
        // Before the first sound, and once it sounds.
        player.set_gains(-6., -12.);
        assert_eq!(kept(), [-6., -12.]);
        sound.by_ref().take(1_000).for_each(drop);
        player.set_gains(-6., -12.);
        assert_eq!(kept(), [-6., -12.]);
        // 16,500 frames in all, on two channels: the first song has run out into the second.
        sound.by_ref().take(32_000).for_each(drop);
        player.set_gains(-3., 0.);
        assert_eq!(kept(), [-3.]);
    }

    #[test]
    fn a_songs_place_stands_still_while_the_rest_of_it_is_waited_for() {
        use crate::sources::arriving::{Incoming, tests::{fed, plain}};
        // Ten seconds, of which the first three are here.
        let bytes = {
            let mut bytes = wav();
            let sound = bytes[44..].repeat(5);
            bytes.truncate(40);
            bytes.extend((sound.len() as u32).to_le_bytes());
            bytes[4..8].copy_from_slice(&(36 + sound.len() as u32).to_le_bytes());
            bytes.extend(sound);
            bytes
        };
        let (server, body) = fed();
        let incoming = Incoming { body, length: None, part: None };
        let song = Arriving::start(bytes[..44 + 48_000].to_vec(), incoming, None, 1 << 30, plain(), None).unwrap();
        for speed in [1., 2.] {
            let (player, mut heard) = playing_into_the_mixer(8_000);
            player.set_speed(speed, false);
            let mut listen = |secs: f32| heard.by_ref().take((secs * 16_000.) as usize).for_each(drop);
            player.play(Audio::arriving(&song).unwrap(), 0., 0.);
            listen(2. / speed);
            assert!((player.position().as_secs_f32() - 2.).abs() < 0.1, "{:?}", player.position());
            assert!(!player.waiting() && !player.broken_off());
            listen(4. / speed);
            // The decoder reads in larger steps than the last of what is here.
            assert!((2.7..=3.).contains(&player.position().as_secs_f32()), "at {speed}: {:?}", player.position());
            assert!(player.waiting() && !player.finished() && !player.broken_off());
        }
        // The rest comes, and it goes on by itself.
        let (player, mut heard) = playing_into_the_mixer(8_000);
        player.play(Audio::arriving(&song).unwrap(), 0., 0.);
        heard.by_ref().take(5 * 16_000).for_each(drop);
        assert!(player.waiting());
        server.send(Some(bytes[44 + 48_000..].to_vec())).unwrap();
        let mut silent = 0;
        while player.waiting() {
            heard.by_ref().take(160).for_each(drop);
            silent += 1;
            assert!(silent < 5_000, "it never goes on");
            std::thread::sleep(Duration::from_millis(1));
        }
        let before = player.position();
        heard.by_ref().take(16_000).for_each(drop);
        assert!(((player.position() - before).as_secs_f32() - 1.).abs() < 0.1, "{before:?}, {:?}", player.position());
        // A song that was there from the start is never waited for.
        let (player, _heard) = playing_into_the_mixer(8_000);
        player.play(Audio::from_bytes(wav()).unwrap(), 0., 0.);
        assert!(!player.waiting());
    }

    type Reader = rodio::source::UniformSourceIterator<rodio::queue::SourcesQueueOutput>;

    /// A deck's sound read as rodio's mixer reads it for a stereo output:
    /// it looks at the rate and channels again only where a span ends.
    fn as_the_mixer(sound: rodio::queue::SourcesQueueOutput, rate: u32) -> Reader {
        rodio::source::UniformSourceIterator::new(sound, NonZero::new(2).unwrap(), NonZero::new(rate).unwrap())
    }

    /// Noise with values of its own for every channel, never over 0.5.
    fn noise(channels: u16, frames: usize) -> Vec<f32> {
        let mut state = 1u32;
        (0..frames * channels as usize)
            .map(|_| {
                state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                (state >> 8) as f32 / (1 << 24) as f32 - 0.5
            })
            .collect()
    }

    fn audio(rate: u32, channels: u16, samples: Vec<f32>) -> Audio {
        let (channels, rate) = (NonZero::new(channels).unwrap(), NonZero::new(rate).unwrap());
        Audio::of(Box::new(rodio::buffer::SamplesBuffer::new(channels, rate, samples)))
    }

    /// A player on two decks made as `open` makes them, and the first deck's
    /// sound as the mixer reads it.
    fn playing_into_the_mixer(rate: u32) -> (Player, Reader) {
        let (first, sound) = deck(&output(rate));
        let (second, _silent) = deck(&output(rate));
        (on_decks(first, second, output(rate)), as_the_mixer(sound, rate))
    }

    /// Play a quarter of a second of the first layout with `second` queued
    /// behind it, and give what is heard of the second song.
    fn after_a_join(first: (u32, u16), second: Audio, frames: usize) -> Vec<f32> {
        let (player, heard) = playing_into_the_mixer(48_000);
        let (rate, channels) = first;
        player.play(audio(rate, channels, noise(channels, rate as usize / 4)), 0., 0.);
        player.queue(second, 0.);
        // The first song is 12,000 frames of the output's.
        heard.skip(12_000 * 2).take(frames * 2).collect()
    }

    /// What is heard from a song's first sound on, and how many samples of silence came before it.
    fn from_its_first_sound(heard: impl Iterator<Item = f32>, frames: usize) -> (usize, Vec<f32>) {
        let mut silent = 0;
        let mut heard = heard.skip_while(|sample| {
            silent += 1;
            *sample == 0.
        });
        let song: Vec<f32> = heard.by_ref().take(frames * 2).collect();
        (silent - 1, song)
    }

    /// A song at this rate as it should reach a stereo output of the same
    /// rate: the stage that fits the channels and nothing else.
    fn fitted(rate: u32, channels: u16, samples: Vec<f32>) -> Vec<f32> {
        let (count, rate) = (NonZero::new(channels).unwrap(), NonZero::new(rate).unwrap());
        let source = rodio::buffer::SamplesBuffer::new(count, rate, samples);
        crate::channels::Fit::new(source, NonZero::new(2).unwrap(), Arc::default()).collect()
    }

    fn bits(samples: &[f32]) -> Vec<u32> {
        samples.iter().map(|sample| sample.to_bits()).collect()
    }

    /// Bit for bit: no stage rounds a song at the output's rate.
    #[test]
    fn a_gapless_join_is_exact_through_the_mixers_reader() {
        let song = noise(2, 20_000);
        let heard = after_a_join((44_100, 2), audio(48_000, 2, song.clone()), 20_000);
        assert!(heard == song, "{:?} for {:?}", &heard[..8], &song[..8]);
    }

    #[test]
    fn a_mono_song_joins_a_stereo_one_exactly() {
        let mono = noise(1, 20_000);
        let heard = after_a_join((48_000, 2), audio(48_000, 1, mono.clone()), 20_000);
        assert!(heard == mono.iter().flat_map(|x| [*x; 2]).collect::<Vec<_>>(), "{:?} for {:?}", &heard[..8], &mono[..4]);

        let stereo = noise(2, 20_000);
        let heard = after_a_join((48_000, 1), audio(48_000, 2, stereo.clone()), 20_000);
        assert!(heard == stereo, "{:?} for {:?}", &heard[..8], &stereo[..8]);
    }

    /// Mono, stereo and 5.1, each behind each: nothing of one song's layout
    /// is left over for the next.
    #[test]
    fn a_gapless_join_is_exact_for_every_pair_of_layouts() {
        for first in [1, 2, 6] {
            for second in [1, 2, 6] {
                let song = noise(second, 20_000);
                let heard = after_a_join((48_000, first), audio(48_000, second, song.clone()), 20_000);
                let wanted = fitted(48_000, second, song);
                assert!(bits(&heard) == bits(&wanted), "{second} behind {first}: {:?} for {:?}", &heard[..8], &wanted[..8]);
            }
        }
    }

    /// A deck that has never played starts on silence of rodio's own making,
    /// and rodio reads a song's first samples as it read what came before.
    #[test]
    fn the_first_song_a_deck_plays_is_exact_from_its_first_sample() {
        for rate in [48_000, 44_100] {
            for channels in [1, 2, 6] {
                let (player, mut heard) = playing_into_the_mixer(rate);
                assert!(player.finished() && player.loaded() == 0, "a new deck holds nothing");
                // The output has been running on silence for a while, as after launch.
                assert!(heard.by_ref().take(3_000).all(|sample| sample == 0.));
                let song = noise(channels, 20_000);
                player.play(audio(rate, channels, song.clone()), 0., 0.);
                let (silent, heard) = from_its_first_sound(heard, 20_000);
                let wanted = fitted(rate, channels, song);
                assert_eq!(silent % 2, 0, "{channels} channels at {rate}: it starts on a whole frame");
                assert!(
                    bits(&heard) == bits(&wanted),
                    "{channels} channels at {rate}: {:?} for {:?}",
                    &heard[..8],
                    &wanted[..8]
                );
            }
        }
    }

    #[test]
    fn a_song_after_silence_on_a_deck_that_has_played_is_exact() {
        for (before, channels) in [(1, 2), (2, 1), (2, 6), (6, 2), (6, 1), (1, 6)] {
            let (player, mut heard) = playing_into_the_mixer(48_000);
            player.play(audio(48_000, before, noise(before, 1_000)), 0., 0.);
            // That song, and then silence for a while.
            assert_eq!(heard.by_ref().take(9_000).filter(|sample| *sample != 0.).count(), 2_000);
            assert!(player.finished());
            let song = noise(channels, 20_000);
            player.play(audio(48_000, channels, song.clone()), 0., 0.);
            let (silent, heard) = from_its_first_sound(heard, 20_000);
            assert_eq!(silent % 2, 0, "{channels} after {before}");
            assert!(bits(&heard) == bits(&fitted(48_000, channels, song)), "{channels} after {before}");
        }
    }

    /// What each channel of the six-channel test song holds, all the way
    /// through: front left, front right, centre, LFE, and the two surrounds.
    const SIX: [f32; 6] = [0.1, 0.2, 0.3, 0.4, 0.5, 0.6];

    /// Half a second of `SIX` at the output's rate.
    fn six_channels() -> Audio {
        audio(48_000, 6, SIX.repeat(24_000))
    }

    /// The pairs of left and right in `heard`, each once, in the order they
    /// first come, with silence left out.
    fn pairs(heard: &[f32]) -> Vec<[f32; 2]> {
        let mut pairs: Vec<[f32; 2]> = Vec::new();
        for frame in heard.chunks_exact(2) {
            let pair = [frame[0], frame[1]];
            if pair != [0.; 2] && !pairs.contains(&pair) {
                pairs.push(pair);
            }
        }
        pairs
    }

    /// The one pair `SIX` should come to: each side its front channel, the
    /// centre and its surround at 71%, and all of it 7.7 dB down. No LFE.
    fn assert_the_mix_of_six(heard: &[f32]) {
        let pairs = pairs(heard);
        let part = std::f32::consts::FRAC_1_SQRT_2;
        let wanted = [SIX[0] + part * (SIX[2] + SIX[4]), SIX[1] + part * (SIX[2] + SIX[5])].map(|side| side / (1. + 2. * part));
        assert_eq!(pairs.len(), 1, "one pair of left and right all through: {pairs:?}, of {SIX:?}");
        assert!(pairs[0].iter().zip(wanted).all(|(got, wanted)| (got - wanted).abs() < 1e-5), "{pairs:?}, not {wanted:?}");
        assert!((pairs[0][0] - 0.2757).abs() < 1e-4 && (pairs[0][1] - 0.3464).abs() < 1e-4, "{pairs:?}");
    }

    #[test]
    fn a_six_channel_song_after_silence_plays_its_mix() {
        let (player, mut heard) = playing_into_the_mixer(48_000);
        // The output has been running on silence for a while, as after launch.
        assert!(heard.by_ref().take(3_000).all(|sample| sample == 0.));
        player.play(six_channels(), 0., 0.);
        let heard: Vec<f32> = heard.take(40_000).collect();
        assert_the_mix_of_six(&heard);
    }

    #[test]
    fn a_six_channel_song_behind_a_stereo_one_plays_its_mix() {
        assert_the_mix_of_six(&after_a_join((48_000, 2), six_channels(), 20_000));
    }

    #[test]
    fn the_chain_hands_over_sound_in_the_outputs_channels() {
        let player = player(48_000);
        for channels in [1, 2, 6] {
            let mut chain = player.chain(audio(44_100, channels, noise(channels, 4_410)), 0, 0., false);
            assert_eq!(chain.channels().get(), 2, "{channels} channels, before the first sample");
            assert_eq!(chain.sample_rate().get(), 48_000);
            let mut samples = 0;
            while let Some(span) = chain.current_span_len().filter(|span| *span > 0) {
                assert_eq!(span % 2, 0, "{channels} channels: a span of {span}");
                assert_eq!(chain.channels().get(), 2);
                samples += chain.by_ref().take(span).count();
            }
            assert!(samples.abs_diff(4_800 * 2) <= 4, "{channels} channels: {samples}");
        }
    }

    /// The visualiser's copy is the mean of the channels the song is on, not
    /// of all the output has.
    #[test]
    fn the_visualisers_copy_is_as_large_on_a_wider_output() {
        for (song, wide) in [(1, 2), (2, 2), (1, 6), (2, 6), (6, 6)] {
            let wider = Output { channels: wide, ..output(48_000) };
            let (first, mut sound) = deck(&wider);
            let (second, _silent) = deck(&wider);
            let player = on_decks(first, second, wider);
            player.play(audio(48_000, song, vec![0.25; song as usize * 4_800]), 0., 0.);
            sound.by_ref().take(4_800 * wide as usize).for_each(drop);
            let (copy, rate) = player.recent();
            assert_eq!(rate, 48_000);
            assert!(copy.len() > 1_000 && copy.iter().all(|sample| *sample == 0.25), "{song} on {wide}: {:?}", &copy[..4]);
        }
    }

    /// What the visualiser is given of this song at the rate of the output,
    /// once more of it has played than is kept.
    fn copied(rate: u32, song: Vec<f32>) -> (Vec<f32>, u32) {
        let (player, heard) = playing_into_the_mixer(rate);
        player.play(audio(rate, 2, song), 0., 0.);
        heard.take(rate as usize).for_each(drop);
        player.recent()
    }

    #[test]
    fn a_tone_lights_the_same_bar_at_any_rate() {
        for hz in [60., 1_000.] {
            for rates in [[44_100, 88_200, 176_400], [48_000, 96_000, 192_000]] {
                let seen = rates.map(|rate| {
                    let (copy, told) = copied(rate, tone_at(rate, hz, 2).collect());
                    assert_eq!((copy.len(), told), (RECENT, rates[0]), "at {rate} Hz");
                    let mut analyzer = crate::visualizer::Analyzer::new(48);
                    for _ in 0..120 {
                        analyzer.step(&copy, told, 1. / 60.);
                    }
                    let levels = analyzer.levels();
                    let bar = (0..48).max_by(|&a, &b| levels[a].total_cmp(&levels[b])).unwrap();
                    (bar, levels[bar])
                });
                let [(bar, height), higher @ ..] = seen;
                assert!(height > 0.5, "{hz} Hz: {seen:?}");
                assert!(higher.iter().all(|(b, h)| *b == bar && (h - height).abs() < 0.05), "{hz} Hz: {seen:?}");
            }
        }
    }

    #[test]
    fn the_visualisers_copy_is_thinned_out_only_above_48_khz() {
        for (rate, every, told) in
            [(44_100, 1, 44_100), (48_000, 1, 48_000), (88_200, 2, 44_100), (96_000, 2, 48_000), (192_000, 4, 48_000)]
        {
            let song = noise(2, rate as usize);
            let (copy, rate) = copied(rate, song.clone());
            assert_eq!(rate, told);
            let means: Vec<f32> = song.chunks(2).map(|frame| (frame[0] + frame[1]) / 2.).collect();
            let thinned: Vec<f32> = means.chunks(every).map(|some| some.iter().sum::<f32>() / every as f32).collect();
            // Wherever the deck was when it was read to here: the song goes by as it is.
            assert!(thinned.windows(RECENT).any(|part| part == copy), "{told}, every {every}");
        }
    }

    #[test]
    fn the_position_survives_a_change_of_speed() {
        for keep in [true, false] {
            let (first, sound) = rodio::Player::new();
            let (second, _silent) = rodio::Player::new();
            let player = on_decks(first, second, output(48_000));
            player.play(audio(48_000, 2, noise(2, 48_000 * 6)), 0., 0.);
            let mut heard = as_the_mixer(sound, 48_000);
            heard.by_ref().take(2 * 48_000 * 2).for_each(drop);
            assert!((player.position().as_secs_f32() - 2.).abs() < 0.05, "{:?}", player.position());
            player.set_speed(2., keep);
            // Where the pitch is kept, the new speed sets in 50 ms later.
            let after = if keep { 50_400 } else { 48_000 };
            heard.by_ref().take(after * 2).for_each(drop);
            assert!((player.position().as_secs_f32() - 4.).abs() < 0.05, "{:?}", player.position());
        }
    }

    /// A deck playing this many seconds of noise at `rate`, and its sound as
    /// the mixer reads it for an output at 48 kHz.
    fn a_song_playing(rate: u32, secs: usize) -> (Player, Reader) {
        let (first, sound) = rodio::Player::new();
        let (second, _) = rodio::Player::new();
        let player = on_decks(first, second, output(48_000));
        player.play(audio(rate, 2, noise(2, rate as usize * secs)), 0., 0.);
        (player, as_the_mixer(sound, 48_000))
    }

    /// Let this many seconds of the output go by.
    fn hear(heard: &mut Reader, secs: f32) {
        heard.take((secs * 48_000.) as usize * 2).for_each(drop);
    }

    /// Seek with the output running, which rodio's seek waits for. The deck is
    /// paused meanwhile, so that no more of the song goes by than a test hears.
    fn seek(player: &Player, heard: &mut Reader, secs: u64) {
        player.pause();
        let done = AtomicBool::new(false);
        let sought = std::thread::scope(|scope| {
            scope.spawn(|| {
                while !done.load(Ordering::Relaxed) {
                    heard.next();
                }
            });
            let sought = player.seek(Duration::from_secs(secs));
            done.store(true, Ordering::Relaxed);
            sought
        });
        sought.unwrap();
        player.resume();
    }

    #[track_caller]
    fn assert_at(player: &Player, secs: f32, slack: f32) {
        let at = player.position().as_secs_f32();
        assert!((at - secs).abs() < slack, "at {at} s, not {secs} s");
    }

    #[test]
    fn a_seek_keeps_its_place_when_the_speed_changes_after_it() {
        for keep in [true, false] {
            // Passed through at its own rate, and converted.
            for rate in [48_000, 44_100] {
                let (player, mut heard) = a_song_playing(rate, 16);
                hear(&mut heard, 1.);
                seek(&player, &mut heard, 10);
                player.set_speed(2., keep);
                // A second of the output is two of the song.
                hear(&mut heard, 1.);
                assert_at(&player, 12., 0.1);
            }
        }
    }

    #[test]
    fn a_seek_at_another_speed_keeps_its_place() {
        for keep in [true, false] {
            let (player, mut heard) = a_song_playing(48_000, 16);
            hear(&mut heard, 1.);
            player.set_speed(2., keep);
            seek(&player, &mut heard, 10);
            hear(&mut heard, 1.);
            assert_at(&player, 12., 0.1);
            // And when the speed goes back to what it was before the seek.
            player.set_speed(1., keep);
            hear(&mut heard, 1.);
            assert_at(&player, 13., 0.1);
        }
    }

    #[test]
    fn a_seek_keeps_its_place_when_the_speed_goes_there_and_back() {
        for keep in [true, false] {
            let (player, mut heard) = a_song_playing(48_000, 16);
            hear(&mut heard, 1.);
            seek(&player, &mut heard, 10);
            player.set_speed(2., keep);
            player.set_speed(1., keep);
            hear(&mut heard, 1.);
            assert_at(&player, 11., 0.1);
        }
    }

    #[test]
    fn a_seek_after_changes_of_speed_lands_where_it_was_asked_to() {
        for keep in [true, false] {
            for rate in [48_000, 44_100] {
                let (player, mut heard) = a_song_playing(rate, 16);
                for speed in [2., 0.5, 1.5] {
                    player.set_speed(speed, keep);
                    hear(&mut heard, 0.5);
                }
                assert_at(&player, 2., 0.1);
                seek(&player, &mut heard, 10);
                assert_at(&player, 10., 0.05);
                hear(&mut heard, 1.);
                assert_at(&player, 11.5, 0.1);
                // Back, too, and once more at another speed.
                seek(&player, &mut heard, 3);
                assert_at(&player, 3., 0.05);
                player.set_speed(0.5, keep);
                seek(&player, &mut heard, 12);
                assert_at(&player, 12., 0.05);
                hear(&mut heard, 1.);
                assert_at(&player, 12.5, 0.1);
            }
        }
    }

    /// The deck takes a new speed a moment after it is set, and reads as it
    /// did until then.
    #[test]
    fn the_position_stays_where_it_is_as_the_speed_changes() {
        for keep in [true, false] {
            let (player, mut heard) = a_song_playing(48_000, 16);
            hear(&mut heard, 2.);
            for (speed, after) in [(2., 4.), (0.5, 4.5), (1., 5.5)] {
                let before = player.position();
                player.set_speed(speed, keep);
                assert_eq!(player.position(), before, "at {speed} times the speed");
                hear(&mut heard, 1.);
                assert_at(&player, after, 0.1);
            }
            // Several changes before the deck has taken any of them.
            let before = player.position();
            player.set_speed(4., keep);
            player.set_speed(0.25, keep);
            player.set_speed(2., keep);
            assert_eq!(player.position(), before);
            hear(&mut heard, 1.);
            assert_at(&player, 7.5, 0.1);
            // After a seek as well.
            seek(&player, &mut heard, 10);
            hear(&mut heard, 1.);
            player.set_speed(1., keep);
            assert_at(&player, 12., 0.1);
            hear(&mut heard, 1.);
            assert_at(&player, 13., 0.1);
        }
    }

    #[test]
    fn a_new_song_starts_at_zero_after_a_seek_at_any_speed() {
        for keep in [true, false] {
            let (player, mut heard) = a_song_playing(48_000, 16);
            hear(&mut heard, 1.);
            seek(&player, &mut heard, 10);
            player.set_speed(2., keep);
            hear(&mut heard, 0.5);
            player.stop();
            hear(&mut heard, 0.1);
            assert!(player.finished());
            player.play(audio(48_000, 2, noise(2, 48_000 * 8)), 0., 0.);
            assert_eq!(player.position(), Duration::ZERO, "not where the last one was");
            hear(&mut heard, 1.);
            assert_at(&player, 2., 0.1);
            // And a seek in this one is its own.
            seek(&player, &mut heard, 5);
            player.set_speed(1., keep);
            hear(&mut heard, 1.);
            assert_at(&player, 6., 0.1);
        }
    }

    /// As when the app takes a song up where it was left.
    #[test]
    fn a_seek_before_a_songs_first_sound_is_that_songs() {
        for keep in [true, false] {
            let (player, mut heard) = a_song_playing(48_000, 4);
            hear(&mut heard, 1.);
            player.stop();
            hear(&mut heard, 0.1);
            player.set_speed(2., keep);
            player.play(audio(48_000, 2, noise(2, 48_000 * 16)), 0., 0.);
            seek(&player, &mut heard, 10);
            hear(&mut heard, 1.);
            assert_at(&player, 12., 0.1);
            player.set_speed(1., keep);
            hear(&mut heard, 1.);
            assert_at(&player, 13., 0.1);
        }
    }

    /// rodio keeps a seek it has no song for, and carries it out on the next
    /// one it is given.
    #[test]
    fn a_seek_with_nothing_loaded_is_not_left_for_the_next_song() {
        let (first, sound) = rodio::Player::new();
        let (second, _) = rodio::Player::new();
        let player = on_decks(first, second, output(48_000));
        let mut heard = as_the_mixer(sound, 48_000);
        // A song whose every sample tells how many seconds in it is, over 32.
        let song = || audio(48_000, 2, (0..48_000 * 16).flat_map(|i| [i as f32 / 48_000. / 32.; 2]).collect());
        let mut hear_a_second = || heard.by_ref().take(48_000 * 2).last().unwrap() * 32.;

        // Before anything has played, and once a song has been stopped.
        for stopped in [false, true] {
            let refused = player.seek(Duration::from_secs(7));
            player.play(song(), 0., 0.);
            let last = hear_a_second();
            assert!((last - 1.).abs() < 0.01, "heard the song {last} s in");
            assert_at(&player, 1., 0.01);
            assert!(refused.is_err());
            if !stopped {
                player.stop();
                hear_a_second();
                assert!(player.finished());
            }
        }
    }

    #[test]
    fn a_song_joined_to_another_starts_at_zero_after_a_seek_at_any_speed() {
        for keep in [true, false] {
            let (player, mut heard) = a_song_playing(48_000, 3);
            player.queue(audio(48_000, 2, noise(2, 48_000 * 8)), 0.);
            hear(&mut heard, 0.5);
            seek(&player, &mut heard, 2);
            player.set_speed(2., keep);
            // The last second of the first song, and a second of the next.
            hear(&mut heard, 1.);
            // Where the pitch is kept, 50 ms after the seek and 50 ms of the
            // next song are not played faster.
            if keep {
                hear(&mut heard, 0.05);
            }
            assert_eq!(player.loaded(), 1);
            assert_at(&player, 1., 0.1);
            player.set_speed(1., keep);
            hear(&mut heard, 1.);
            assert_at(&player, 2., 0.1);
        }
    }

    /// A song of one steady tone and the player it sounds from.
    fn a_tone_playing(speed: f32, keep: bool) -> (Player, Reader) {
        let (first, sound) = rodio::Player::new();
        let (second, _) = rodio::Player::new();
        let player = on_decks(first, second, output(48_000));
        player.set_speed(speed, keep);
        player.play(audio(44_100, 2, steady(4)), 0., 0.);
        (player, as_the_mixer(sound, 48_000))
    }

    /// Seconds of a tone of 440 Hz in stereo at 44.1 kHz.
    fn steady(secs: usize) -> Vec<f32> {
        let sample = |i: usize| 0.5 * (std::f64::consts::TAU * 440. * i as f64 / 44_100.).sin() as f32;
        (0..44_100 * secs).flat_map(|i| [sample(i); 2]).collect()
    }

    /// The next seconds of the output, its left side.
    fn next_secs(heard: &mut Reader, secs: f32) -> Vec<f32> {
        heard.take((secs * 48_000.) as usize * 2).step_by(2).collect()
    }

    #[test]
    fn the_pitch_moves_with_the_speed_only_where_it_is_not_kept() {
        for (keep, hz, other) in [(true, 440., 660.), (false, 660., 440.)] {
            let (player, mut heard) = a_tone_playing(1.5, keep);
            next_secs(&mut heard, 1.6);
            let sound = next_secs(&mut heard, 0.4);
            assert_at(&player, 3., 0.05);
            let (there, not) = (tone_level(&sound, 48_000, hz), tone_level(&sound, 48_000, other));
            // Stretched sound is turned down by 3 dB.
            let wanted = if keep { 0.354 } else { 0.5 };
            assert!((there - wanted).abs() < 0.03 && not < 0.01, "keep {keep}: {there} at {hz} Hz, {not} at {other} Hz");
        }
    }

    #[test]
    fn the_switch_can_be_flipped_in_a_song() {
        let (player, mut heard) = a_tone_playing(1.5, true);
        next_secs(&mut heard, 0.5);
        for (keep, hz, at) in [(false, 660., 1.35), (true, 440., 1.95), (false, 660., 2.55)] {
            let before = player.position();
            player.set_speed(1.5, keep);
            assert_eq!(player.position(), before);
            let sound = next_secs(&mut heard, 0.4);
            assert_at(&player, at, 0.06);
            let level = tone_level(&sound, 48_000, hz);
            assert!(level > if keep { 0.28 } else { 0.4 }, "keep {keep}: {level} at {hz} Hz");
        }
    }

    #[test]
    fn the_key_is_moved_at_the_same_tempo() {
        // 440 Hz by six semitones are 622 Hz, and at twice the speed of a tape 1244.
        for (speed, keep, hz) in [(1., true, 622.25), (1., false, 622.25), (1.5, true, 622.25), (2., false, 1244.5)] {
            let (player, mut heard) = a_tone_playing(speed, keep);
            player.set_key(6.);
            next_secs(&mut heard, 0.6);
            let sound = next_secs(&mut heard, 0.4);
            assert_at(&player, speed, 0.05);
            let (there, before) = (tone_level(&sound, 48_000, hz), tone_level(&sound, 48_000, 440.));
            assert!((there - 0.354).abs() < 0.03 && before < 0.01, "{speed} times, keep {keep}: {there} at {hz} Hz, {before} at 440");
        }
    }

    #[test]
    fn songs_in_their_own_key_pass_as_they_are() {
        let heard = |set: &[f32]| {
            let (player, mut heard) = a_tone_playing(1., true);
            set.iter().for_each(|key| player.set_key(*key));
            next_secs(&mut heard, 1.)
        };
        let untouched = heard(&[]);
        assert!(heard(&[0.]) == untouched && heard(&[f32::NAN]) == untouched && heard(&[3., 0.]) == untouched);
        assert!(heard(&[3.]) != untouched);
    }

    /// Two songs that are one tone in truth, in another key from their first
    /// sound to their last.
    #[test]
    fn songs_join_without_a_gap_in_another_key() {
        for key in [-3., 0.5, 6.] {
            let system = System::default();
            let player = system.player();
            player.set_key(key);
            player.play(hum(440., 1), 0., 0.);
            player.queue(hum(440., 1), 0.);
            let sound: Vec<f32> = system.hear(96_000).into_iter().step_by(2).collect();
            assert!(player.loaded() <= 1);
            let hz = 440. * 2f32.powf(key / 12.);
            // At the beginning, where the one goes over into the other, and at the end.
            for from in [0, 46_000, 48_000, 94_000] {
                let part = &sound[from..from + 2_000];
                let (there, before) = (tone_level(part, 48_000, hz), tone_level(part, 48_000, 440.));
                assert!(there > 0.1 && (there > 1.5 * before || key == 0.5), "{key} from {from}: {there} at {hz} Hz, {before} at 440");
            }
            // It is as loud there as anywhere.
            let peaks = sound[4_800..91_200].chunks(480).map(|part| part.iter().fold(0f32, |most, x| most.max(x.abs())));
            let (least, most) = peaks.fold((1f32, 0f32), |(least, most), peak| (least.min(peak), most.max(peak)));
            assert!(least > 0.9 * most, "{key}: from {least} to {most}");
        }
    }

    /// Through the filters, the crossfeed and the stretcher: two halves of a song
    /// that join sound as the whole of it does.
    #[test]
    fn halves_of_a_song_join_as_if_they_were_one() {
        let sides = |i: usize| {
            let wave = |hz: f32| 0.1 * (std::f32::consts::TAU * hz * i as f32 / 48_000. + 0.9).sin();
            [wave(60.) + wave(440.), wave(200.)]
        };
        let whole: Vec<f32> = (0..72_000).flat_map(sides).collect();
        let fed = Effects { crossfeed: Crossfeed::Strong, ..Effects::default() };
        for (effects, key) in [
            (a_shelf(), 0.),
            (tone_set(6., -6.), 0.),
            (fed.clone(), 0.),
            (Effects { crossfeed: Crossfeed::Light, ..a_shelf() }, 3.),
            (Effects::default(), -4.),
            // So loud that the limiter is at work where they meet.
            (Effects { preamp: 18., ..Effects::default() }, 0.),
            (Effects { preamp: 18., ..Effects::default() }, 2.),
        ] {
            let heard = |parts: &[&[f32]]| {
                let system = System::default();
                let player = system.player();
                player.set_effects(&effects);
                player.set_key(key);
                player.play(audio(48_000, 2, parts[0].to_vec()), 0., 0.);
                parts[1..].iter().for_each(|part| player.queue(audio(48_000, 2, part.to_vec()), 0.));
                let heard = system.hear(72_000);
                assert!(system.hear(480).iter().all(|sample| *sample == 0.) && player.finished());
                heard
            };
            let (one, two) = whole.split_at(40_001 * 2);
            assert!(bits(&heard(&[one, two])) == bits(&heard(&[&whole])), "{effects:?}, {key}");
        }
    }

    /// The same for songs at another rate than the output's, as those of a CD are.
    #[test]
    fn halves_of_a_resampled_song_join_as_if_they_were_one() {
        let wave = |i: usize| 0.2 * (std::f32::consts::TAU * 440. * i as f32 / 44_100. + 0.9).sin();
        let whole: Vec<f32> = (0..66_150).flat_map(|i| [wave(i), -0.5 * wave(i)]).collect();
        for (effects, key) in [(Effects::default(), 0.), (Effects { crossfeed: Crossfeed::Strong, ..a_shelf() }, 0.), (Effects::default(), 3.)] {
            let heard = |parts: &[&[f32]]| {
                let system = System::default();
                let player = system.player();
                player.set_effects(&effects);
                player.set_key(key);
                player.play(audio(44_100, 2, parts[0].to_vec()), 0., 0.);
                parts[1..].iter().for_each(|part| player.queue(audio(44_100, 2, part.to_vec()), 0.));
                let heard = system.hear(72_000);
                assert!(system.hear(480).iter().all(|sample| *sample == 0.) && player.finished());
                heard
            };
            let (one, two) = whole.split_at(40_001 * 2);
            let (joined, unbroken) = (heard(&[one, two]), heard(&[&whole]));
            let most = joined.iter().zip(&unbroken).fold(0f32, |most, (a, b)| most.max((a - b).abs()));
            assert!(most < 1e-4, "{effects:?}, {key}: {most}");
        }
    }

    #[test]
    fn a_song_that_another_joins_asks_for_no_room_at_its_end() {
        for (rate, key) in [(RATE, 0.), (RATE, 3.), (96_000, 0.), (96_000, 3.)] {
            let player = player(RATE);
            player.set_key(key);
            player.set_effects(&Effects { crossfeed: Crossfeed::Strong, ..a_shelf() });
            let [mut first, mut second] =
                [false, true].map(|joined| player.chain(audio(rate, 2, noise(2, rate as usize)), 0, 0., joined));
            first.by_ref().take(RATE as usize / 2).for_each(drop);
            let before = ASKED.get();
            while first.next().is_some() {}
            assert_eq!(ASKED.get(), before, "{key} at {rate} Hz");
            assert!(second.next().is_some());
        }
    }

    /// Two songs that are one tone in truth, at a speed that keeps the pitch.
    #[test]
    fn songs_join_without_a_gap_at_another_speed() {
        for speed in [0.75, 1.5, 2.] {
            let (player, mut heard) = a_tone_playing(speed, true);
            player.queue(audio(44_100, 2, steady(4)), 0.);
            next_secs(&mut heard, 4. / speed - 0.3);
            assert_eq!(player.loaded(), 2);
            let sound = next_secs(&mut heard, 0.6);
            assert_eq!(player.loaded(), 1);
            assert_at(&player, 0.3 * speed, 0.12);
            let quietest = sound.chunks_exact(480).map(|part| part.iter().fold(0f32, |most, x| most.max(x.abs())));
            let quietest = quietest.fold(1f32, f32::min);
            // It is turned down by 3 dB while it is stretched.
            assert!(quietest > 0.35 * 0.708, "at {speed} times the speed it falls to {quietest}");
        }
    }

    #[test]
    fn a_place_never_goes_back_while_a_song_is_waited_for() {
        use crate::sources::arriving::{Incoming, tests::{fed, plain}};
        // Ten seconds, of which the first three are here.
        let mut bytes = wav();
        let sound = bytes[44..].repeat(5);
        bytes.truncate(40);
        bytes.extend((sound.len() as u32).to_le_bytes());
        bytes[4..8].copy_from_slice(&(36 + sound.len() as u32).to_le_bytes());
        bytes.extend(sound);
        let (server, body) = fed();
        let incoming = Incoming { body, length: None, part: None };
        let song = Arriving::start(bytes[..44 + 48_000].to_vec(), incoming, None, 1 << 30, plain(), None).unwrap();
        let (player, mut heard) = playing_into_the_mixer(48_000);
        player.set_speed(2., true);
        player.play(Audio::arriving(&song).unwrap(), 0., 0.);
        let mut before = Duration::ZERO;
        let mut listen = |secs: f32| {
            for _ in 0..(secs * 100.) as usize {
                heard.by_ref().take(960).for_each(drop);
                let now = player.position();
                assert!(now >= before, "from {before:?} to {now:?}");
                before = now;
            }
            before.as_secs_f32()
        };
        let at = listen(4.);
        // The decoder reads in larger steps than the last of what is here.
        assert!((2.7..=3.).contains(&at) && player.waiting(), "{at}");
        // The rest comes, and all of it is heard from there.
        server.send(Some(bytes[44 + 48_000..].to_vec())).unwrap();
        drop(server);
        for _ in 0..5_000 {
            if !player.waiting() {
                break;
            }
            listen(0.01);
            std::thread::sleep(Duration::from_millis(1));
        }
        let at = listen(1.);
        assert!((4.5..5.4).contains(&at), "a second later: {at}");
        for _ in 0..500 {
            listen(0.01);
        }
        assert!(player.finished(), "{:?}, waiting {}, broken {}", player.position(), player.waiting(), player.broken_off());
        assert!((player.position().as_secs_f32() - 10.).abs() < 0.03, "{:?}", player.position());
    }

    #[test]
    fn gains_in_a_crossfade_go_to_the_song_coming_in() {
        let (first, old) = rodio::Player::new();
        let (second, new) = rodio::Player::new();
        let player = on_decks(first, second, output(48_000));
        let (mut old, mut new) = (as_the_mixer(old, 48_000), as_the_mixer(new, 48_000));
        let song = || audio(48_000, 2, noise(2, 48_000));
        player.play(song(), -3., 0.);
        old.by_ref().take(9_600).for_each(drop);
        player.play(song(), -1., 0.5);
        for _ in 0..100 {
            old.by_ref().take(96).for_each(drop);
            new.by_ref().take(96).for_each(drop);
        }
        assert!(player.decks[..2].iter().all(|deck| !deck.player.empty()), "both sound");
        let handles: Vec<Arc<Gain>> = player.gains.borrow().iter().map(|(_, gain)| gain.clone()).collect();
        player.set_gains(-6., 0.);
        assert_eq!(handles.iter().map(|gain| gain.db()).collect::<Vec<_>>(), [-3., -6.]);
    }

    /// Two seconds with the left always at +0.5 and the right always at -0.5.
    fn sides() -> rodio::buffer::SamplesBuffer {
        let samples: Vec<f32> = (0..2 * RATE).flat_map(|_| [0.5, -0.5]).collect();
        rodio::buffer::SamplesBuffer::new(NonZero::new(2).unwrap(), NonZero::new(RATE).unwrap(), samples)
    }

    /// Seek with one sample of a frame given and one not, as rodio may, and
    /// check that every sample still is for the channel whose turn it is.
    fn assert_a_seek_keeps_the_sides(mut source: impl rodio::Source) {
        let mut out: Vec<f32> = source.by_ref().take(3).collect();
        source.try_seek(Duration::from_millis(500)).unwrap();
        out.extend(source.take(2_000));
        assert_eq!(out.len(), 2_003);
        for (i, sample) in out.iter().enumerate() {
            assert_eq!(*sample > 0., i % 2 == 0, "sample {i} is {sample}");
        }
    }

    #[test]
    fn a_seek_in_mid_frame_keeps_left_and_right() {
        assert_a_seek_keeps_the_sides(Dsp::new(sides(), Arc::default(), gain(0.)));
    }

    #[test]
    fn a_seek_in_mid_frame_keeps_left_and_right_in_a_fade() {
        let fade = Arc::new(Fade::new());
        fade.put(0.);
        fade.set(1., 0.1);
        let mut faded = Faded::new(sides(), fade);
        assert_eq!(faded.by_ref().take(3).count(), 3);
        faded.try_seek(Duration::from_millis(500)).unwrap();
        // The level moves between frames, never between a frame's two sides.
        let right = faded.next().unwrap();
        assert!(right < 0., "{right}");
        let rest: Vec<f32> = faded.take(2_000).collect();
        assert!(rest.chunks(2).all(|frame| frame[0] > 0. && frame[0] == -frame[1]), "{:?}", &rest[..4]);
    }

    #[test]
    fn a_seek_in_mid_frame_keeps_left_and_right_through_the_chain() {
        // Passed through at its own rate, and converted.
        for rate in [RATE, 48_000] {
            let (first, _sound) = rodio::Player::new();
            let (second, _silent) = rodio::Player::new();
            let player = on_decks(first, second, output(rate));
            assert_a_seek_keeps_the_sides(player.chain(Audio::of(Box::new(sides())), 0, 0., false));
            // Six channels whose mix is above nothing on the left and below it on the right.
            let surround = (0..2 * RATE).flat_map(|_| [0.5, -0.5, 0.1, 0., 0.2, -0.3]).collect();
            assert_a_seek_keeps_the_sides(player.chain(audio(RATE, 6, surround), 0, 0., false));
        }
    }

    /// The visualiser's copy adds up the two sides of one frame, not of two.
    #[test]
    fn a_seek_in_mid_frame_keeps_the_copys_frames_whole() {
        let recent: Arc<Mutex<Recent>> = Arc::default();
        let steps: Vec<f32> = (0..1_000).flat_map(|i| [i as f32 / 1_024.; 2]).collect();
        let source = rodio::buffer::SamplesBuffer::new(NonZero::new(2).unwrap(), NonZero::new(RATE).unwrap(), steps);
        let mut tap = Tap {
            source,
            recent: recent.clone(),
            id: 1,
            sought: Arc::default(),
            layout: Arc::default(),
            held: Arc::default(),
            frame: (0., 0),
            thinned: (0., 0),
        };
        tap.by_ref().take(3).for_each(drop);
        tap.try_seek(Duration::from_millis(10)).unwrap();
        tap.take(9).for_each(drop);
        let copied = recent.lock().unwrap().samples.clone();
        assert_eq!(copied.len(), 6);
        // The frame the seek fell in is half from before it.
        assert_eq!(copied.into_iter().skip(2).collect::<Vec<_>>(), [441., 442., 443., 444.].map(|i| i / 1_024.));
    }

    /// Stands in for the system's sound: every output the player opened, the
    /// newest last. An output is gone once the player has closed it.
    #[derive(Clone, Default)]
    struct System {
        outputs: Arc<Mutex<Vec<(std::sync::Weak<Mutex<rodio::mixer::MixerSource>>, Reports)>>>,
        refuses: Arc<AtomicBool>,
        /// What the next output's rate is over 48 kHz.
        over: Arc<AtomicU32>,
    }

    impl System {
        fn player(&self) -> Player {
            let system = self.clone();
            Player::open_with(move |reports| {
                if system.refuses.load(Ordering::Relaxed) {
                    return Err(DeviceSinkError::NoDevice);
                }
                let output = output(48_000 + system.over.load(Ordering::Relaxed));
                let (mixer, sound) = rodio::mixer::mixer(NonZero::new(2).unwrap(), NonZero::new(output.rate).unwrap());
                let stream = Arc::new(Mutex::new(sound));
                system.outputs.lock().unwrap().push((Arc::downgrade(&stream), reports));
                Ok(Opened { stream, mixer, output })
            })
            .unwrap()
        }

        /// What the newest output plays next.
        fn hear(&self, frames: usize) -> Vec<f32> {
            let stream = self.outputs.lock().unwrap().last().unwrap().0.upgrade().unwrap();
            let mut sound = stream.lock().unwrap();
            sound.by_ref().take(frames * 2).collect()
        }

        fn report(&self, output: usize, error: rodio::CpalErrorKind) {
            self.outputs.lock().unwrap()[output].1.take(error);
        }

        fn open(&self) -> Vec<bool> {
            self.outputs.lock().unwrap().iter().map(|(stream, _)| stream.strong_count() > 0).collect()
        }
    }

    /// `StreamInvalidated` is left out: see `Reports::take`.
    #[test]
    fn only_a_device_that_is_gone_is_a_lost_output() {
        use rodio::CpalErrorKind::{DeviceChanged, DeviceNotAvailable, Xrun};
        for (error, moved, lost) in [
            (DeviceChanged, true, false),
            (DeviceNotAvailable, false, true),
            (Xrun, false, false),
        ] {
            let system = System::default();
            let player = system.player();
            assert!(!player.output_lost());
            system.report(0, error);
            let told = player.reports.borrow().moved.load(Ordering::Relaxed);
            assert_eq!((told, player.output_lost()), (moved, lost), "{error:?}");
        }
    }

    #[test]
    fn an_output_is_lost_until_another_is_opened() {
        let system = System::default();
        let player = system.player();
        system.report(0, rodio::CpalErrorKind::DeviceNotAvailable);
        system.refuses.store(true, Ordering::Relaxed);
        assert!(player.reopen_output().is_err());
        assert!(player.output_lost(), "still lost when no other opens");
        system.refuses.store(false, Ordering::Relaxed);
        player.reopen_output().unwrap();
        assert!(!player.output_lost());
        assert_eq!(system.open(), [false, true], "the old one is closed");
        // A late word from the old output is not about the new one.
        system.report(0, rodio::CpalErrorKind::DeviceNotAvailable);
        assert!(!player.output_lost());
        system.report(1, rodio::CpalErrorKind::DeviceNotAvailable);
        assert!(player.output_lost());
    }

    /// As when PipeWire is started again: the output says nothing of it.
    #[test]
    fn an_output_that_stops_reading_is_lost_though_it_says_nothing() {
        let system = System::default();
        let player = system.player();
        let wait = || std::thread::sleep(STILL + Duration::from_millis(100));
        // Headphones without a wire take their time to begin.
        assert!(!player.output_lost());
        wait();
        assert!(!player.output_lost(), "it has yet to begin");
        system.hear(480);
        assert!(!player.output_lost());
        wait();
        assert!(player.output_lost());
        // It may only have been late.
        system.hear(480);
        assert!(!player.output_lost());
    }

    /// A song that is waited for in the middle, as on a disk that has to wake up.
    struct Slow {
        given: usize,
        wait: Receiver<()>,
    }

    impl Iterator for Slow {
        type Item = rodio::Sample;

        fn next(&mut self) -> Option<Self::Item> {
            if self.given == 4_000 {
                let _ = self.wait.recv();
            }
            self.given += 1;
            (self.given < 20_000).then_some(0.5)
        }
    }

    impl rodio::Source for Slow {
        fn current_span_len(&self) -> Option<usize> {
            None
        }

        fn channels(&self) -> rodio::ChannelCount {
            NonZero::new(2).unwrap()
        }

        fn sample_rate(&self) -> rodio::SampleRate {
            NonZero::new(48_000).unwrap()
        }

        fn total_duration(&self) -> Option<Duration> {
            None
        }
    }

    /// It holds the output up, and another would have to wait as long.
    #[test]
    fn an_output_that_waits_for_a_song_is_not_lost() {
        let system = System::default();
        let player = system.player();
        let (go, wait) = channel();
        player.play(Audio::of(Box::new(Slow { given: 0, wait })), 0., 0.);
        std::thread::scope(|scope| {
            let heard = scope.spawn(|| system.hear(4_800));
            std::thread::sleep(Duration::from_millis(100));
            assert!(!player.output_lost());
            std::thread::sleep(STILL + Duration::from_millis(100));
            assert!(!player.output_lost());
            go.send(()).unwrap();
            assert!(heard.join().unwrap().iter().any(|sample| *sample != 0.));
        });
    }

    /// Carries out `act` on a player whose output has stopped with a song in
    /// it, and gives what it says and how long it takes, or nothing if it does
    /// not come back.
    fn on_a_stopped_output<T: Send + 'static>(
        act: impl FnOnce(&Player, &System) -> T + Send + 'static,
    ) -> Option<(T, Duration)> {
        let (tell, told) = channel();
        std::thread::spawn(move || {
            let system = System::default();
            let player = system.player();
            player.play(audio(48_000, 2, noise(2, 48_000 * 8)), 0., 0.);
            system.hear(4_800);
            let since = std::time::Instant::now();
            let _ = tell.send((act(&player, &system), since.elapsed()));
        });
        told.recv_timeout(Duration::from_secs(10)).ok()
    }

    #[test]
    fn a_seek_does_not_wait_for_ever_for_an_output_that_stopped() {
        let seek = |player: &Player| player.seek(Duration::from_secs(5)).is_err();
        // Nobody knows that it has.
        let (refused, took) = on_a_stopped_output(move |player, _| seek(player)).expect("it came back");
        assert!(refused && took < Duration::from_secs(3), "{took:?}");
        // It becomes known meanwhile, and known it is not waited for at all.
        let (refused, took) = on_a_stopped_output(move |player, system| {
            let system = system.clone();
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(50));
                system.report(0, rodio::CpalErrorKind::DeviceNotAvailable);
            });
            [seek(player), seek(player), seek(player)]
        })
        .expect("it came back");
        assert!(refused == [true; 3] && took < Duration::from_millis(600), "{took:?}");
        // With the next output all goes on, at the place that was asked for last.
        let (at, _) = on_a_stopped_output(move |player, system| {
            seek(player);
            let _ = player.seek(Duration::from_secs(6));
            player.reopen_output().unwrap();
            system.hear(48_000);
            player.position().as_secs_f32()
        })
        .expect("it came back");
        assert!((at - 7.).abs() < 0.05, "{at}");
    }

    /// A song takes a seek every 5 ms, so it may end before it takes the last.
    #[test]
    fn a_seek_as_the_last_song_ends_is_answered() {
        let system = System::default();
        let player = system.player();
        player.play(audio(48_000, 2, vec![0.2; 2 * 4_900]), 0., 0.);
        system.hear(4_850);
        let (tell, told) = channel();
        let sought = std::thread::spawn(move || {
            let result = player.seek(Duration::from_millis(50));
            let _ = tell.send(());
            (player, result)
        });
        // The seek is on its way by then, and the output reads on.
        std::thread::sleep(Duration::from_millis(100));
        system.hear(480);
        told.recv_timeout(Duration::from_secs(1)).expect("an answer");
        let (player, result) = sought.join().unwrap();
        assert!(result.is_err() && player.finished());
        // The next song begins at its beginning all the same.
        player.play(hum(440., 1), 0., 0.);
        system.hear(480);
        assert!(player.position() <= Duration::from_millis(11), "{:?}", player.position());
    }

    /// Nor does the song behind it jump there.
    #[test]
    fn a_seek_as_a_song_ends_leaves_the_next_one_alone() {
        let system = System::default();
        let player = system.player();
        player.play(audio(48_000, 2, vec![0.2; 2 * 4_900]), 0., 0.);
        player.queue(hum(440., 1), 0.);
        system.hear(4_850);
        let sought = std::thread::spawn(move || {
            let result = player.seek(Duration::from_millis(500));
            (player, result)
        });
        std::thread::sleep(Duration::from_millis(100));
        system.hear(530);
        let (player, result) = sought.join().unwrap();
        assert!(player.position() <= Duration::from_millis(11), "{:?}", player.position());
        assert_eq!(result.unwrap_err().to_string(), "The song is over");
        // One that is for it is carried out.
        let sought = std::thread::spawn(move || {
            player.seek(Duration::from_millis(500)).unwrap();
            player
        });
        std::thread::sleep(Duration::from_millis(100));
        system.hear(480);
        assert!(sought.join().unwrap().position() >= Duration::from_millis(500));
    }

    #[test]
    fn a_seek_that_still_waits_ends_with_the_player() {
        for closed in [false, true] {
            let system = System::default();
            let player = system.player();
            player.play(hum(440., 8), 0., 0.);
            system.hear(4_800);
            if closed {
                player.close_output().unwrap();
            } else {
                system.report(0, rodio::CpalErrorKind::DeviceNotAvailable);
            }
            assert!(player.seek(Duration::from_secs(5)).is_err());
            // The seek's thread holds it for as long as it waits.
            let held = Arc::downgrade(&player.decks[player.active.get()].player);
            assert_eq!(held.strong_count(), 2);
            drop(player);
            let since = Instant::now();
            while held.strong_count() > 0 && since.elapsed() < Duration::from_secs(5) {
                std::thread::sleep(Duration::from_millis(5));
            }
            assert_eq!(held.strong_count(), 0, "closed before: {closed}");
        }
    }

    #[test]
    fn a_song_and_the_one_behind_it_carry_on_in_another_output() {
        let start = || {
            let system = System::default();
            let player = system.player();
            player.set_volume(0.5);
            player.set_effects(&Effects { balance: 0.5, ..Effects::default() });
            player.play(audio(48_000, 2, noise(2, 24_000)), -3., 0.);
            player.queue(audio(48_000, 2, noise(2, 24_000)), -6.);
            (system, player)
        };
        let (system, _player) = start();
        let unbroken = system.hear(60_000);

        let (system, player) = start();
        let mut heard = system.hear(10_000);
        // One that fails leaves the sound where it was.
        system.refuses.store(true, Ordering::Relaxed);
        assert!(player.reopen_output().is_err());
        assert!(!player.output_lost());
        heard.extend(system.hear(1_000));
        system.refuses.store(false, Ordering::Relaxed);
        // Once in each song, the first time with the second lined up.
        for frames in [20_000, 29_000] {
            let (at, loaded) = (player.position(), player.loaded());
            player.reopen_output().unwrap();
            assert_eq!((player.position(), player.loaded()), (at, loaded));
            heard.extend(system.hear(frames));
        }
        assert!(bits(&heard) == bits(&unbroken), "every sample, in its place");
        assert!(player.finished());
    }

    #[test]
    fn a_paused_song_stays_paused_in_another_output() {
        for keep in [true, false] {
            let system = System::default();
            let player = system.player();
            player.play(audio(48_000, 2, noise(2, 48_000 * 8)), 0., 0.);
            player.set_speed(2., keep);
            // The first 50 ms are not played faster where the pitch is kept.
            system.hear(if keep { 50_400 } else { 48_000 });
            player.pause();
            system.hear(4_800);
            let at = player.position();
            assert!((at.as_secs_f32() - 2.).abs() < 0.05, "{at:?}");
            player.reopen_output().unwrap();
            assert!(system.hear(4_800).iter().all(|sample| *sample == 0.));
            assert_eq!(player.position(), at);
            player.resume();
            system.hear(48_000);
            assert_at(&player, 4., 0.05);
        }
    }

    /// As on a phone whose headphones are pulled out: the output is dead by
    /// the time the app pauses, so nothing reads the decks between the two.
    #[test]
    fn a_song_paused_after_its_output_died_is_paused_in_another() {
        let system = System::default();
        let player = system.player();
        player.play(audio(48_000, 2, noise(2, 48_000 * 8)), 0., 0.);
        // Not a whole number of rodio's 5 ms, so that it is stopped inside one.
        system.hear(48_100);
        let at = player.position();
        system.report(0, rodio::CpalErrorKind::DeviceNotAvailable);
        player.pause();
        player.reopen_output().unwrap();
        // rodio looks whether it is paused once in 5 ms of what it plays, and
        // has not looked since. So what was left of those 5 ms, 240 frames,
        // may still be heard, and nothing after it.
        let heard = system.hear(48_000);
        let sounding = heard.iter().rposition(|sample| *sample != 0.).map_or(0, |last| last / 2 + 1);
        assert!(sounding <= 240, "{sounding} frames were heard");
        let paused_at = player.position();
        assert!(paused_at.saturating_sub(at) <= Duration::from_millis(5), "{at:?}, then {paused_at:?}");
        assert!(system.hear(48_000).iter().all(|sample| *sample == 0.));
        assert_eq!(player.position(), paused_at);
        assert_eq!(player.loaded(), 1);
        // And it goes on from there.
        player.resume();
        system.hear(48_000);
        assert_at(&player, 2., 0.05);
    }

    #[test]
    fn songs_play_on_in_an_output_at_another_rate() {
        let system = System::default();
        let player = system.player();
        let song = || Audio::of(Box::new(rodio::source::SineWave::new(1000.).take_duration(Duration::from_secs(6))));
        player.play(song(), 0., 0.);
        system.hear(48_000);
        system.over.store(48_000, Ordering::Relaxed);
        player.reopen_output().unwrap();
        assert_eq!(player.snapshot().output.rate, 96_000);
        let left = |heard: Vec<f32>| heard.into_iter().step_by(2).collect::<Vec<_>>();
        assert!(tone_level(&left(system.hear(96_000)), 96_000, 1000.) > 0.5, "at its own pitch");
        assert_at(&player, 2., 0.05);
        // And one that is started there.
        player.stop();
        system.hear(9_600);
        player.play(song(), 0., 0.);
        assert!(tone_level(&left(system.hear(96_000)), 96_000, 1000.) > 0.5, "at its own pitch");
        assert_at(&player, 1., 0.05);
    }

    #[test]
    fn a_closed_output_keeps_the_song_for_the_next_one() {
        let system = System::default();
        let player = system.player();
        player.play(audio(48_000, 2, noise(2, 48_000 * 4)), 0., 0.);
        player.queue(audio(48_000, 2, noise(2, 48_000)), 0.);
        system.hear(48_000);
        player.pause();
        system.hear(4_800);
        let at = player.position();
        player.close_output().unwrap();
        assert_eq!(system.open(), [false], "nothing is open any more");
        assert!(player.output_lost(), "play would wait on it");
        // A second time does no harm, nor does looking after it meanwhile.
        player.close_output().unwrap();
        player.poll();
        assert_eq!((player.position(), player.loaded(), player.finished()), (at, 2, false));
        player.reopen_output().unwrap();
        assert!(!player.output_lost());
        assert_eq!(system.open(), [false, true]);
        assert!(system.hear(4_800).iter().skip(480).all(|sample| *sample == 0.), "still paused");
        player.resume();
        assert!(system.hear(48_000).iter().any(|sample| *sample != 0.));
        assert_at(&player, 2., 0.05);
    }

    /// A song's server works out by itself where the song has got to. It has
    /// to be right about that in any key, and while there is no output.
    #[test]
    fn a_server_is_told_where_a_song_is_in_any_key_and_without_an_output() {
        use crate::scrobble::Listening;
        use crate::sources::PlayReport;
        let track = serde_json::from_value(serde_json::json!({
            "source_id": "src", "locator": {"Subsonic": "s1"},
            "title": "Song", "artist": "Art", "album": "Alb", "album_artist": "Art",
            "disc": 1, "number": 1, "secs": 60, "added": 0, "cover": null, "cover_id": null,
        }))
        .unwrap();
        let system = System::default();
        let player = system.player();
        player.play(audio(48_000, 2, noise(2, 48_000 * 60)), 0., 0.);
        let (begun, mut tenths, mut speed) = (Instant::now(), 0, 1.);
        let mut listening = Listening::begin(&track, Duration::ZERO, 0);
        listening.said(true, speed, begun);
        // A tenth of a second goes by. What the server is told then, if it is wrong.
        let mut look = |listening: &mut Listening, speed: f32, sounds: bool| {
            if sounds {
                system.hear(4_800);
            }
            tenths += 1;
            let now = begun + Duration::from_millis(100) * tenths;
            let place = player.position();
            listening.reached(place);
            listening.astray(place, sounds, speed, now).then(|| {
                listening.moved_to(place);
                listening.said(sounds, speed, now);
                listening.still(!sounds)
            })
        };
        // The key does not count into the time, whenever it is moved.
        for key in [0., 3., -6., 0.5, 0.] {
            player.set_key(key);
            for _ in 0..20 {
                assert_eq!(look(&mut listening, speed, true), None, "{key} semitones");
            }
        }
        // The speed does, with the key or without, and is told once.
        for (next, keep, key) in [(1.5, true, 4.), (1.5, false, 4.), (0.5, true, -3.), (4., true, -6.), (1., true, 2.)] {
            player.set_speed(next, keep);
            player.set_key(key);
            let told = (0..25).filter(|_| look(&mut listening, next, true).is_some()).count();
            assert_eq!(told, (next != speed) as usize, "{next} times, {key} semitones");
            speed = next;
        }

        // Without an output the song stands still, and that is told once.
        system.report(0, rodio::CpalErrorKind::DeviceNotAvailable);
        assert!(player.output_lost());
        let at = player.position();
        let told: Vec<_> = (0..30).filter_map(|_| look(&mut listening, speed, false)).collect();
        assert_eq!(told, [PlayReport::Still { at, paused: true }]);
        // A jump gives up at once. The song is where it was for as long as it
        // is asked for, and the server goes by that.
        let to = at + Duration::from_secs(15);
        assert!(player.seek(to).is_err());
        assert_eq!(player.position(), at);
        assert_eq!((0..30).filter_map(|_| look(&mut listening, speed, false)).count(), 0);
        player.reopen_output().unwrap();
        let told: Vec<_> = (0..30).filter_map(|_| look(&mut listening, speed, true)).collect();
        let [PlayReport::Still { at, paused: false }] = told[..] else { panic!("{told:?}") };
        assert!(at.abs_diff(to) < Duration::from_millis(200), "{at:?}");
    }

    #[test]
    fn a_closed_output_is_opened_again_for_a_new_song_or_place() {
        let system = System::default();
        let player = system.player();
        player.play(audio(48_000, 2, noise(2, 48_000 * 4)), 0., 0.);
        system.hear(48_000);
        player.close_output().unwrap();
        // No output to be had: closed is how it stays, and nothing is gone.
        system.refuses.store(true, Ordering::Relaxed);
        assert!(player.reopen_output().is_err());
        assert!(player.output_lost());
        assert_eq!(player.loaded(), 1);
        system.refuses.store(false, Ordering::Relaxed);
        player.stop();
        player.reopen_output().unwrap();
        system.hear(4_800);
        player.play(audio(48_000, 2, noise(2, 48_000 * 4)), 0., 0.);
        assert!(system.hear(24_000).iter().any(|sample| *sample != 0.));
        assert_at(&player, 0.5, 0.05);
    }

    #[test]
    fn an_output_that_is_slow_to_close_loses_nothing() {
        let system = System::default();
        let player = system.player();
        player.play(audio(48_000, 2, noise(2, 48_000)), 0., 0.);
        system.hear(4_800);
        let at = player.position();
        let held = system.outputs.lock().unwrap()[0].0.upgrade();
        assert!(player.reopen_output().is_err());
        assert!(player.output_lost(), "to be tried again");
        drop(held);
        player.reopen_output().unwrap();
        assert!(!player.output_lost());
        assert_eq!((player.position(), player.loaded()), (at, 1));
        assert!(system.hear(4_800).iter().any(|sample| *sample != 0.));
    }

    /// Seconds of a tone of so many whole hertz, so low that a jump stands out from it.
    fn hum(hz: f32, secs: usize) -> Audio {
        audio(48_000, 2, tone_at(48_000, hz, 2).collect::<Vec<f32>>().repeat(secs))
    }

    /// Seconds of one steady frame, which shows a song's level as it is.
    fn level(left: f32, right: f32, secs: usize) -> Audio {
        audio(48_000, 2, [left, right].repeat(48_000 * secs))
    }

    /// How many decks still hold a song.
    fn busy(player: &Player) -> usize {
        player.decks.iter().filter(|deck| !deck.player.empty()).count()
    }

    #[test]
    fn a_skip_in_the_middle_of_a_blend_is_clean() {
        // While the song that goes is the louder one, and while it is the quieter.
        for at in [14_400, 33_600] {
            let system = System::default();
            let player = system.player();
            player.play(hum(50., 9), 0., 0.);
            let mut out = system.hear(24_240);
            player.play(hum(40., 9), 0., 1.);
            out.extend(system.hear(at));
            player.play(hum(30., 9), 0., 1.);
            assert_eq!((player.loaded(), player.position()), (1, Duration::ZERO));
            out.extend(system.hear(2_400));
            assert_at(&player, 0.05, 0.01);
            out.extend(system.hear(48_000));
            assert_no_click(&out, 48_000, 2, "two skips");
            assert_eq!((busy(&player), player.loaded()), (1, 1), "nobody had to look after it");
            let after: Vec<f32> = system.hear(48_000).into_iter().step_by(2).collect();
            let tones = [30., 40., 50.].map(|hz| (tone_level(&after, 48_000, hz) * 100.).round());
            assert_eq!(tones, [20., 0., 0.], "only the new one is left");
        }
    }

    #[test]
    fn the_quieter_of_two_songs_gives_way_and_the_louder_one_fades_on() {
        // The first is on the left, the second on the right.
        for (at, gone) in [(14_400, 1), (33_600, 0)] {
            let system = System::default();
            let player = system.player();
            player.play(level(0.5, 0., 9), 0., 0.);
            system.hear(24_000);
            player.play(level(0., 0.5, 9), 0., 1.);
            system.hear(at);
            player.play(level(0., 0., 9), 0., 1.);
            let out = system.hear(9_600);
            let side = |n: usize| -> Vec<f32> { out.iter().skip(n).step_by(2).copied().collect() };
            let (gone, stays) = (side(gone), side(1 - gone));
            assert!(gone[0] > 0.14 && gone[1_440..].iter().all(|x| *x == 0.), "gone in 30 ms");
            assert!((stays[9_599] - 0.25).abs() < 0.01, "0.2 s down from 0.35: {}", stays[9_599]);
        }
    }

    /// A song shorter than the blend it came in with, and then the next one.
    #[test]
    fn a_song_that_still_fades_out_is_not_cut_off_when_the_one_after_it_has_ended() {
        for skip in [0., 0.1] {
            let system = System::default();
            let player = system.player();
            player.set_cuts(skip, skip);
            player.play(hum(50., 9), 0., 0.);
            let mut out = system.hear(24_240);
            player.play(hum(40., 1), 0., 2.);
            out.extend(system.hear(52_800));
            assert!(player.finished() && busy(&player) == 1, "only the first one sounds");
            player.play(hum(30., 9), 0., 1.);
            let blend = system.hear(9_600);
            let left: Vec<f32> = blend.iter().step_by(2).copied().collect();
            assert!(tone_level(&left, 48_000, 50.) > 0.05, "it fades on: {}", tone_level(&left, 48_000, 50.));
            out.extend(blend);
            out.extend(system.hear(48_000));
            assert_no_click(&out, 48_000, 2, "a short song between two");
            assert_eq!((busy(&player), player.loaded()), (1, 1));
            assert_at(&player, 1.2, 0.01);
        }
    }

    #[test]
    fn a_song_after_a_stop_does_not_blend_with_what_was_stopped() {
        let system = System::default();
        let player = system.player();
        let done = AtomicBool::new(false);
        player.play(level(0.5, 0., 9), 0., 0.);
        system.hear(24_000);
        player.play(level(0.5, 0., 1), 0., 2.);
        system.hear(52_800);
        assert!(player.finished() && busy(&player) == 1);
        player.stop();
        std::thread::scope(|scope| {
            scope.spawn(|| {
                while !done.load(Ordering::Relaxed) {
                    system.hear(48);
                }
            });
            player.play(level(0., 0.5, 30), 0., 1.);
            done.store(true, Ordering::Relaxed);
        });
        system.hear(480);
        assert!(system.hear(480).iter().skip(1).step_by(2).all(|right| *right == 0.5), "it begins at its level");
    }

    #[test]
    fn ten_skips_within_a_second_leave_one_song() {
        let system = System::default();
        let player = system.player();
        player.play(hum(50., 9), 0., 0.);
        let mut out = system.hear(24_240);
        for n in 0..10 {
            player.play(hum(30. + n as f32, 9), 0., 2.);
            out.extend(system.hear(4_800));
            assert_eq!(player.loaded(), 1);
            assert_at(&player, 0.1, 0.01);
        }
        out.extend(system.hear(96_000));
        assert_no_click(&out, 48_000, 2, "ten skips");
        assert_eq!((busy(&player), player.loaded()), (1, 1));
        player.poll();
        assert_eq!((player.gains.borrow().len(), player.waits.borrow().len()), (1, 0));
        assert!(player.tempos.borrow().len() <= 4, "{}", player.tempos.borrow().len());
    }

    /// Faster than any song can give way, with the output running meanwhile.
    #[test]
    fn skips_without_a_pause_between_them_are_clean() {
        let system = System::default();
        let player = system.player();
        player.play(hum(50., 20), 0., 0.);
        let songs: Vec<Audio> = (0..8).map(|n| hum(30. + n as f32, 20)).collect();
        let mut out = system.hear(24_240);
        let done = AtomicBool::new(false);
        std::thread::scope(|scope| {
            let heard = scope.spawn(|| {
                let mut heard = Vec::new();
                while !done.load(Ordering::Relaxed) && heard.len() < 48_000 * 2 * 15 {
                    heard.extend(system.hear(480));
                    std::thread::sleep(Duration::from_millis(1));
                }
                heard
            });
            for song in songs {
                player.play(song, 0., 1.);
            }
            done.store(true, Ordering::Relaxed);
            out.extend(heard.join().unwrap());
        });
        out.extend(system.hear(96_000));
        assert_no_click(&out, 48_000, 2, "eight skips");
        assert_eq!((busy(&player), player.loaded()), (1, 1));
    }

    #[test]
    fn a_song_lined_up_is_not_heard_once_another_is_blended_to() {
        // It ends in the middle of the blend, and after it.
        for blend in [1., 0.1] {
            let system = System::default();
            let player = system.player();
            player.play(level(0.5, 0., 1), 0., 0.);
            player.queue(level(0., 0.5, 1), 0.);
            system.hear(24_000);
            player.play(level(0.25, 0., 4), 0., blend);
            assert_eq!(player.loaded(), 1, "not the one that was lined up");
            let heard = system.hear(48_000 * 2);
            assert!(heard.iter().skip(1).step_by(2).all(|right| *right == 0.), "{blend}");
            assert!(heard.ends_with(&[0.25, 0.]));
            assert_at(&player, 2., 0.01);
            assert_eq!(busy(&player), 1);
        }
    }

    #[test]
    fn a_blend_waits_while_the_music_is_paused() {
        let system = System::default();
        let player = system.player();
        // The one that goes is on the left, the one that comes on the right.
        player.play(level(0.5, 0., 9), 0., 0.);
        system.hear(24_000);
        player.play(level(0., 0.5, 9), 0., 0.2);
        let mut out = system.hear(2_400);
        player.fade_to(0., 0.05);
        out.extend(system.hear(2_880));
        assert!(out.ends_with(&[0., 0.]), "all of it goes down");
        player.pause();
        system.hear(4_800);
        // Longer than the blend takes, and looked after meanwhile.
        std::thread::sleep(Duration::from_millis(350));
        player.poll();
        player.resume();
        player.fade_to(1., 0.05);
        out.extend(system.hear(9_600));
        // How far the blend is, by the two levels, whatever the level of both.
        // Next to silence it does not count: rodio's decks do not go on at the
        // same moment after a pause, but within 5 ms.
        let shares: Vec<f32> = out.chunks(2).filter(|x| x[0] + x[1] > 0.06).map(|x| x[1] / (x[0] + x[1])).collect();
        assert!(shares.windows(2).all(|x| x[1] >= x[0] - 1e-4 && x[1] - x[0] < 0.2), "it goes one way, and waited");
        assert!(out.iter().zip(&out[2..]).all(|(a, b)| (a - b).abs() < 0.001), "nothing jumps");
        assert!(out.ends_with(&[0., 0.5]) && busy(&player) == 1);
        assert!(shares.contains(&1.) && shares.iter().any(|share| (0.5..0.6).contains(share)));
    }

    /// As when an app puts the paused song on again to take out the one behind
    /// it: turned down, started, dipped and paused before the volume is back.
    #[test]
    fn a_song_put_on_to_be_paused_is_not_heard() {
        let system = System::default();
        let player = system.player();
        player.play(level(0.5, 0.5, 2), 0., 0.);
        system.hear(4_800);
        player.pause();
        system.hear(4_800);
        for _ in 0..20 {
            let done = AtomicBool::new(false);
            let heard = std::thread::scope(|scope| {
                let heard = scope.spawn(|| {
                    let mut heard = Vec::new();
                    while !done.load(Ordering::Relaxed) {
                        heard.extend(system.hear(480));
                    }
                    heard
                });
                let song = level(0.5, 0.5, 2);
                player.set_volume(0.);
                player.play(song, 0., 0.);
                player.fade_to(0., 0.);
                player.seek(Duration::from_secs(1)).unwrap();
                player.pause();
                player.set_volume(1.);
                done.store(true, Ordering::Relaxed);
                heard.join().unwrap()
            });
            let loudest = heard.into_iter().chain(system.hear(4_800)).fold(0f32, |most, x| most.max(x));
            assert_eq!(loudest, 0.);
        }
        // It went on unheard from there until it was paused, for as long as
        // this computer took for that.
        let at = player.position().as_secs_f32();
        assert!(at >= 1., "{at}");
        player.resume();
        player.fade_to(1., 0.01);
        assert!(system.hear(4_800).ends_with(&[0.5, 0.5]));
        assert_at(&player, at + 0.1, 0.01);
    }

    /// Skipped while it was fading for a pause, a song does not come back
    /// with the next pause's end.
    #[test]
    fn a_song_that_was_fading_for_a_pause_is_gone_with_it() {
        let system = System::default();
        let player = system.player();
        player.play(level(0.5, 0., 9), 0., 0.);
        system.hear(24_000);
        player.fade_to(0., 0.15);
        let mut out = system.hear(2_400);
        player.play(level(0., 0.5, 9), 0., 5.);
        out.extend(system.hear(9_600));
        player.fade_to(0., 0.01);
        out.extend(system.hear(4_800));
        player.fade_to(1., 0.01);
        out.extend(system.hear(9_600));
        let left: Vec<f32> = out.iter().step_by(2).copied().collect();
        assert!(left.windows(2).all(|x| x[1] <= x[0]), "it only ever goes down");
        assert!(left.ends_with(&[0.]) && out[out.len() - 1] > 0.02);
    }

    /// A player that has played half a second of a song, and its output.
    fn half_a_second_in(cuts: (f32, f32), song: Audio) -> (System, Player) {
        let system = System::default();
        let player = system.player();
        player.set_cuts(cuts.0, cuts.1);
        player.play(song, 0., 0.);
        system.hear(24_000);
        (system, player)
    }

    /// The same of one steady level on the left.
    fn on_the_left(cuts: (f32, f32)) -> (System, Player) {
        half_a_second_in(cuts, level(0.5, 0., 9))
    }

    /// Do what waits for the output with that running, and give what is heard meanwhile.
    fn while_heard(system: &System, act: impl FnOnce()) -> Vec<f32> {
        let done = AtomicBool::new(false);
        std::thread::scope(|scope| {
            let heard = scope.spawn(|| {
                let mut heard = Vec::new();
                while !done.load(Ordering::Relaxed) {
                    heard.extend(system.hear(48));
                    std::thread::sleep(Duration::from_millis(1));
                }
                heard
            });
            act();
            done.store(true, Ordering::Relaxed);
            heard.join().unwrap()
        })
    }

    fn side(heard: &[f32], n: usize) -> Vec<f32> {
        heard.iter().skip(n).step_by(2).copied().collect()
    }

    #[test]
    fn a_skip_cuts_until_it_is_given_time() {
        for cuts in [(0., 0.), (f32::NAN, 0.3), (-1., 0.3)] {
            let (system, player) = on_the_left(cuts);
            let mut out = while_heard(&system, || player.play(level(0., 0.5, 9), 0., 0.));
            // rodio's deck begins within 5 ms.
            out.extend(system.hear(480));
            assert!(side(&out, 0).iter().all(|left| [0.5, 0.].contains(left)), "{cuts:?}");
            assert!(out.ends_with(&[0., 0.5]), "{cuts:?}");
        }
        let (_, player) = on_the_left((9., 0.2));
        assert_eq!(player.cuts.get(), (LONGEST_CUT, 0.2));
    }

    #[test]
    fn a_soft_skip_goes_down_and_then_begins() {
        let (system, player) = on_the_left((0.15, 0.));
        player.play(level(0., 0.5, 9), 0., 0.);
        assert_eq!((player.loaded(), player.position()), (1, Duration::ZERO));
        let mut out = system.hear(4_800);
        // Until it sounds it is at its beginning, and the visualiser shows the old one.
        assert_eq!((player.position(), player.snapshot().song), (Duration::ZERO, None));
        assert!(player.recent().0.ends_with(&[*out.iter().rev().nth(1).unwrap() / 2.]));
        out.extend(system.hear(9_600));
        let (left, right) = (side(&out, 0), side(&out, 1));
        assert!(left.windows(2).all(|x| x[1] <= x[0] && x[0] - x[1] < 0.0001), "it goes down evenly");
        let down = left.iter().position(|x| *x == 0.).unwrap();
        assert!((7_190..7_450).contains(&down), "after {down} frames");
        let begins = right.iter().position(|x| *x != 0.).unwrap();
        assert!((down..down + 260).contains(&begins), "{begins}, and it was silent at {down}");
        assert!(right[begins..].iter().all(|x| *x == 0.5), "at its full level");
        assert_at(&player, (14_400 - begins) as f32 / 48_000., 0.001);
        assert_eq!((busy(&player), player.snapshot().song), (1, Some((48_000, 2))));
    }

    #[test]
    fn a_soft_skip_does_not_click() {
        let system = System::default();
        let player = system.player();
        player.set_cuts(0.15, 0.);
        player.play(hum(50., 9), 0., 0.);
        // Where the tone is at its highest.
        let mut out = system.hear(24_240);
        player.play(hum(40., 9), 0., 0.);
        out.extend(system.hear(24_000));
        assert_no_click(&out, 48_000, 2, "a skip");
        // Again and again before the new one begins, and as soon as it has.
        for (n, frames) in [2_400, 1_200, 4_800, 480, 8_400, 9_600, 24_000].into_iter().enumerate() {
            player.play(hum(30. + n as f32, 9), 0., 0.);
            assert_eq!((player.loaded(), player.position()), (1, Duration::ZERO));
            out.extend(system.hear(frames));
        }
        assert_no_click(&out, 48_000, 2, "seven skips");
        assert_eq!((busy(&player), player.loaded()), (1, 1));
        player.poll();
        assert_eq!((player.gains.borrow().len(), player.jumps.borrow().len()), (1, 1));
    }

    #[test]
    fn a_song_skipped_before_it_began_is_not_heard() {
        let (system, player) = on_the_left((0.15, 0.));
        let mut out = Vec::new();
        for _ in 0..5 {
            player.play(level(0., 0.5, 9), 0., 0.);
            out.extend(system.hear(1_200));
        }
        player.play(level(0.25, 0., 9), 0., 0.);
        out.extend(system.hear(9_600));
        assert!(side(&out, 1).iter().all(|right| *right == 0.));
        // It waited no longer than the first one took.
        let left = side(&out, 0);
        let down = left.iter().position(|x| *x == 0.).unwrap();
        assert!((7_190..7_450).contains(&down), "after {down} frames");
        assert!(left[down + 480..].iter().all(|x| *x == 0.25));
    }

    #[test]
    fn a_soft_skip_comes_after_all_that_still_sounds() {
        // A song that ends by itself on the way down holds nothing up.
        let system = System::default();
        let player = system.player();
        player.set_cuts(0.15, 0.);
        player.play(level(0.5, 0., 1), 0., 0.);
        system.hear(48_000 - 2_400);
        player.play(level(0., 0.5, 9), 0., 0.);
        let right = side(&system.hear(9_600), 1);
        assert!(right[..7_200].iter().all(|x| *x == 0.) && right[7_500..].iter().all(|x| *x == 0.5));
        // Two in a crossfade both go down.
        player.play(level(0.5, 0., 9), 0., 1.);
        system.hear(24_000);
        player.play(level(0.25, 0.25, 9), 0., 0.);
        let out = system.hear(9_600);
        let quiet = out.chunks(2).position(|frame| frame == [0., 0.]).unwrap();
        assert!((3_500..3_900).contains(&quiet), "both were half way down: {quiet}");
        assert!(out.ends_with(&[0.25, 0.25]) && out.iter().all(|x| *x <= 0.2501));
        assert_eq!(busy(&player), 1);
    }

    /// Until it begins, the new one is not the loudest: another that is then
    /// blended to does not take the place of one that still sounds.
    #[test]
    fn a_blend_to_another_before_a_soft_skip_is_done_is_clean() {
        let system = System::default();
        let player = system.player();
        player.set_cuts(0.15, 0.);
        player.play(hum(50., 9), 0., 0.);
        let mut out = system.hear(24_240);
        player.play(hum(40., 9), 0., 1.);
        out.extend(system.hear(24_000));
        player.play(hum(30., 9), 0., 0.);
        out.extend(system.hear(1_200));
        out.extend(while_heard(&system, || player.play(hum(45., 9), 0., 1.)));
        out.extend(system.hear(57_600));
        assert_no_click(&out, 48_000, 2, "a blend in a soft skip");
        assert_eq!((busy(&player), player.loaded()), (1, 1));
    }

    #[test]
    fn a_pause_in_a_soft_skip_is_kept() {
        let (system, player) = on_the_left((0.15, 0.));
        player.play(level(0., 0.5, 9), 0., 0.);
        system.hear(2_400);
        // Paused with a fade, as the apps do it, which ends after the song would begin.
        player.fade_to(0., 0.1);
        assert!(side(&system.hear(7_200), 1).iter().all(|right| *right == 0.), "it does not begin to go down");
        player.pause();
        system.hear(4_800);
        let at = player.position();
        system.hear(4_800);
        assert_eq!(player.position(), at);
        player.resume();
        player.fade_to(1., 0.05);
        assert!(system.hear(4_800).ends_with(&[0., 0.5]));
        // With the music paused there is nothing to go down.
        player.pause();
        system.hear(480);
        while_heard(&system, || player.play(level(0.25, 0., 9), 0., 0.));
        assert!(system.hear(480).ends_with(&[0.25, 0.]));
    }

    #[test]
    fn a_song_stopped_softly_is_gone_at_once_and_heard_going() {
        let (system, player) = on_the_left((0.15, 0.));
        player.queue(level(0., 0.5, 9), 0.);
        player.stop_softly();
        assert!(player.finished() && player.seek(Duration::from_secs(1)).is_err());
        assert_eq!((player.loaded(), player.position(), player.snapshot().song), (0, Duration::ZERO, None));
        let mut out = system.hear(2_400);
        // The next one is here before the sound is down, and waits for it.
        player.play(level(0., 0.25, 9), 0., 1.);
        assert!(!player.finished());
        out.extend(system.hear(9_600));
        let (left, right) = (side(&out, 0), side(&out, 1));
        assert!(left.windows(2).all(|x| x[1] <= x[0] && x[0] - x[1] < 0.0001));
        let down = left.iter().position(|x| *x == 0.).unwrap();
        assert!((7_190..7_450).contains(&down), "after {down} frames");
        assert!(right[..down].iter().all(|x| *x == 0.) && right[down + 480..].iter().all(|x| *x == 0.25));
        // Or it comes later, and begins at once.
        player.stop_softly();
        assert!(system.hear(9_600).ends_with(&[0., 0.]) && busy(&player) == 0);
        player.play(level(0.25, 0., 9), 0., 0.);
        assert!(system.hear(480).ends_with(&[0.25, 0.]));
        // Without time for it, it is a stop like any other.
        player.set_cuts(0., 0.);
        player.stop_softly();
        assert!(system.hear(480).ends_with(&[0., 0.]) && busy(&player) == 0);
    }

    /// Ten seconds whose level tells which of them it is, on both sides.
    fn stairs() -> Audio {
        let second = |n: usize| [(n + 1) as f32 / 20.; 2].repeat(48_000);
        audio(48_000, 2, (0..10).flat_map(second).collect())
    }

    #[test]
    fn a_soft_jump_goes_down_and_up_again_at_the_new_place() {
        let (system, player) = half_a_second_in((0., 0.15), stairs());
        // With nobody reading the output, so it cannot have waited for that.
        player.seek(Duration::from_secs(5)).unwrap();
        assert_eq!(player.position(), Duration::from_secs(5), "told from the start");
        let out = side(&system.hear(24_000), 0);
        let down = out.iter().position(|x| *x == 0.).unwrap();
        assert!((1_910..1_930).contains(&down), "after {down} frames");
        assert!(out[..down].windows(2).all(|x| x[1] < x[0]), "down");
        assert!(out[down + 1..down + 7_150].windows(2).all(|x| x[1] > x[0]), "and up");
        assert!(out[down + 7_250..].iter().all(|x| *x == 0.3), "{}", out[out.len() - 1]);
        assert_at(&player, 5. + (24_000 - down) as f32 / 48_000., 0.001);
    }

    #[test]
    fn a_soft_jump_does_not_click() {
        let system = System::default();
        let player = system.player();
        player.set_cuts(0., 0.15);
        player.play(hum(50., 9), 0., 0.);
        let mut out = system.hear(24_240);
        // On to where the tone is at its lowest, and again on the way down and up.
        for (at, frames) in [(5_015, 24_000), (1_015, 960), (7_005, 4_800), (2_015, 24_000)] {
            player.seek(Duration::from_millis(at)).unwrap();
            out.extend(system.hear(frames));
        }
        assert_no_click(&out, 48_000, 2, "four jumps");
        assert_at(&player, 2.515 - JUMP_DOWN, 0.03);
        // At another speed the place is still one in the song.
        for keep in [true, false] {
            player.set_speed(2., keep);
            player.seek(Duration::from_secs(4)).unwrap();
            system.hear(24_000);
            assert_at(&player, 5., 0.15);
        }
    }

    #[test]
    fn quick_soft_jumps_add_up_and_the_last_one_counts() {
        let (system, player) = half_a_second_in((0., 0.15), stairs());
        for n in 1..=3 {
            // As an app does it: so much further than where it is.
            player.seek(player.position() + Duration::from_secs(2)).unwrap();
            assert_at(&player, 0.5 + 2. * n as f32, 0.01);
            system.hear(480);
        }
        assert!(system.hear(14_400).ends_with(&[0.35, 0.35]));
        assert_at(&player, 6.75, 0.05);
    }

    #[test]
    fn a_jump_in_a_pause_does_not_start_the_sound() {
        let (system, player) = half_a_second_in((0., 0.15), stairs());
        // Paused before the sound is down for a jump, which the next one takes the place of.
        player.seek(Duration::from_secs(7)).unwrap();
        system.hear(480);
        player.pause();
        system.hear(480);
        let heard = while_heard(&system, || player.seek(Duration::from_secs(3)).unwrap());
        assert!(heard.into_iter().chain(system.hear(9_600)).all(|sample| sample == 0.));
        assert_eq!(player.position(), Duration::from_secs(3));
        player.resume();
        assert!(system.hear(9_600).ends_with(&[0.2, 0.2]));
        assert_at(&player, 3.2, 0.01);
    }

    #[test]
    fn a_song_that_ends_on_the_way_down_still_jumps() {
        let system = System::default();
        let player = system.player();
        player.set_cuts(0., 0.1);
        player.play(stairs(), 0., 0.);
        player.queue(level(-0.5, -0.5, 9), 0.);
        system.hear(48_000 * 10 - 960);
        player.seek(Duration::from_secs(2)).unwrap();
        let out = system.hear(9_600);
        assert!(out.iter().all(|x| *x >= 0.) && out.ends_with(&[0.15, 0.15]), "{:?}", out.last());
        assert_eq!(player.loaded(), 2, "the next one is still to come");
        assert_at(&player, 2.2 - JUMP_DOWN, 0.01);
    }

    /// It hands the last of its sound to the one lined up behind it, which
    /// does not begin then. That is more of it in another key.
    #[test]
    fn a_song_that_is_over_on_its_way_down_does_not_click() {
        for (rate, key) in [(48_000, 0.), (44_100, 0.), (44_100, 3.)] {
            // The wave is at its highest where the two meet.
            let wave = |i: usize| 0.2 * (std::f32::consts::TAU * 50. * i as f32 / rate as f32).cos();
            let song = || audio(rate, 2, (0..rate as usize * 3 / 10).flat_map(|i| [wave(i); 2]).collect());
            let other = || Audio::of(Box::new(tone_at(48_000, 50., 2)));
            for what in ["a jump", "a skip", "a blend", "a stop"] {
                for before in [24, 480, 4_200] {
                    let system = System::default();
                    let player = system.player();
                    player.set_cuts(0.2, 0.2);
                    player.set_key(key);
                    player.play(song(), 0., 0.);
                    player.queue(song(), 0.);
                    // Past the song's own beginning.
                    system.hear(4_800);
                    let mut out = system.hear(14_400 - 4_800 - before);
                    match what {
                        "a jump" => player.seek(Duration::from_millis(105)).unwrap(),
                        "a skip" => player.play(other(), 0., 0.),
                        "a blend" => player.play(other(), 0., 0.3),
                        _ => player.stop_softly(),
                    }
                    out.extend(system.hear(9_600));
                    // Two songs are heard at once in a blend.
                    let step = out.iter().zip(&out[2..]).fold(0f32, |most, (a, b)| most.max((b - a).abs()));
                    assert!(step < 0.005, "{what} {before} frames before its end, {key} at {rate} Hz: a step of {step}");
                }
            }
        }
    }

    #[test]
    fn a_soft_jump_to_just_before_the_end_does_not_click_where_the_next_song_begins() {
        // The wave is at its highest where the two meet.
        let wave = |i: usize| 0.2 * (std::f32::consts::TAU * 50. * i as f32 / 48_000.).cos();
        let song = || audio(48_000, 2, (0..48_000).flat_map(|i| [wave(i); 2]).collect());
        for before in [3, 10, 50, 120] {
            let (system, player) = half_a_second_in((0., 0.2), song());
            player.queue(song(), 0.);
            player.seek(Duration::from_millis(1_000 - before)).unwrap();
            let out = system.hear(14_400);
            assert_eq!(player.loaded(), 1, "the next song plays");
            let step = out.iter().zip(&out[2..]).fold(0f32, |most, (a, b)| most.max((b - a).abs()));
            assert!(step < 0.005, "{before} ms before the end: a step of {step}");
            assert!(out[9_600 * 2..].iter().any(|sample| *sample > 0.199), "and is at its full level");
        }
    }

    #[test]
    fn a_soft_jump_to_what_has_yet_to_arrive_comes_up_once_it_is_there() {
        use crate::sources::arriving::{Incoming, tests::{fed, plain}};
        // Ten seconds at one level, of which the first three are here.
        let mut bytes = wav();
        let sound = 16_384i16.to_le_bytes().repeat(480_000);
        bytes.truncate(40);
        bytes[24..28].copy_from_slice(&48_000u32.to_le_bytes());
        bytes[28..32].copy_from_slice(&96_000u32.to_le_bytes());
        bytes.extend((sound.len() as u32).to_le_bytes());
        bytes[4..8].copy_from_slice(&(36 + sound.len() as u32).to_le_bytes());
        bytes.extend(sound);
        let (server, body) = fed();
        let incoming = Incoming { body, length: None, part: None };
        let song = Arriving::start(bytes[..44 + 288_000].to_vec(), incoming, None, 1 << 30, plain(), None).unwrap();
        let (system, player) = half_a_second_in((0., 0.1), Audio::arriving(&song).unwrap());
        player.seek(Duration::from_secs(6)).unwrap();
        // Longer than it takes to come up.
        let mut out = system.hear(48_000);
        assert!(player.waiting() && out.ends_with(&[0., 0.]));
        server.send(Some(bytes[44 + 288_000..].to_vec())).unwrap();
        for _ in 0..5_000 {
            if !player.waiting() {
                break;
            }
            out.extend(system.hear(48));
            std::thread::sleep(Duration::from_millis(1));
        }
        out.extend(system.hear(14_400));
        let left = side(&out, 0);
        assert!((left[left.len() - 1] - 0.5).abs() < 0.001, "{:?}", left.last());
        let step = left.windows(2).fold(0f32, |most, pair| most.max((pair[1] - pair[0]).abs()));
        assert!(step < 0.001, "it begins with a step of {step}");
        assert_at(&player, 6.3, 0.03);
    }

    /// The jump and the fade of a pause or a skip do not undo each other.
    #[test]
    fn a_soft_jump_leaves_the_other_fades_alone() {
        let (system, player) = on_the_left((0.1, 0.1));
        player.seek(Duration::from_secs(3)).unwrap();
        player.fade_to(0., 0.01);
        system.hear(960);
        assert!(system.hear(14_400).iter().all(|sample| *sample == 0.), "it stays down");
        player.fade_to(1., 0.01);
        assert!(system.hear(960).ends_with(&[0.5, 0.]));
        player.seek(Duration::from_secs(6)).unwrap();
        system.hear(240);
        player.play(level(0., 0.5, 9), 0., 0.);
        let out = system.hear(9_600);
        assert!(out.ends_with(&[0., 0.5]) && player.position() < Duration::from_millis(101));
        assert!(side(&out, 0)[4_900..].iter().all(|left| *left == 0.));
    }

    #[test]
    fn a_soft_jump_asks_for_no_room() {
        let player = player(RATE);
        let mut chain = player.chain(audio(RATE, 2, noise(2, 4 * RATE as usize)), 0, 0., false);
        chain.by_ref().take(RATE as usize / 2).for_each(drop);
        let jump = player.jumps.borrow()[0].1.clone();
        let before = ASKED.get();
        jump.set(Duration::from_secs(2), 0.1);
        chain.by_ref().take(RATE as usize / 2).for_each(drop);
        assert_eq!(ASKED.get(), before);
        assert_eq!(jump.to(), None);
    }

    #[test]
    fn a_player_can_be_handed_to_another_thread() {
        fn handed<T: Send>() {}
        handed::<Player>();
    }
}
