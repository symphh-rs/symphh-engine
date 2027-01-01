//! Converts a song to the rate the output runs at. rodio would do it by
//! drawing straight lines between samples, which dulls the treble and adds
//! tones that were never in the song; this uses a proper (sinc) filter.

use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use rubato::audioadapter_buffers::direct::InterleavedSlice;
use rubato::{
    Async, FixedAsync, Indexing, Resampler as _, ResamplerConstructionError, Resizable as _,
    SincInterpolationParameters, SincInterpolationType, WindowFunction,
};
use serde::{Deserialize, Serialize};

use crate::player::Shared;

/// How much work goes into the conversion: a longer filter keeps more of the treble.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Quality {
    Fast,
    #[default]
    High,
    Best,
}

impl Quality {
    /// How many of the song's samples go into each one that comes out. A multiple of 8.
    fn length(self) -> usize {
        match self {
            Self::Fast => 128,
            Self::High => 256,
            Self::Best => 512,
        }
    }

    /// How many places between two samples the filter is worked out for beforehand.
    fn oversampling(self) -> usize {
        match self {
            Self::Fast => 128,
            Self::High | Self::Best => 256,
        }
    }
}

/// What the resampler is told. Saved with the settings.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Resampling {
    pub quality: Quality,
    /// Share of the lower of the two rates' ranges that is kept; `None` is automatic.
    pub cutoff: Option<f32>,
}

impl Resampling {
    pub const CUTOFF_LEAST: f32 = 0.80;
    pub const CUTOFF_MOST: f32 = 0.99;

    /// The cutoff in range; one that is not a number becomes `None`.
    pub fn tidied(self) -> Self {
        let cutoff = self.cutoff.filter(|cutoff| !cutoff.is_nan());
        Self { cutoff: cutoff.map(|cutoff| cutoff.clamp(Self::CUTOFF_LEAST, Self::CUTOFF_MOST)), ..self }
    }
}

/// What the playing song is as decoded, told to the interface.
/// The audio thread writes it and the interface reads it.
#[derive(Default)]
pub struct Layout {
    /// 0 until the first sample.
    rate: AtomicU32,
    channels: AtomicU32,
}

impl Layout {
    /// Rate and channels; `None` before the first sample.
    pub fn get(&self) -> Option<(u32, u16)> {
        let rate = self.rate.load(Ordering::Acquire);
        (rate > 0).then(|| (rate, self.channels.load(Ordering::Relaxed) as u16))
    }

    fn set(&self, (rate, channels): (u32, u16)) {
        self.channels.store(channels as u32, Ordering::Relaxed);
        self.rate.store(rate, Ordering::Release);
    }
}

/// Frames converted at a time.
const CHUNK: usize = 1024;
/// The most samples rodio reads before it looks at the rate and channels again.
pub(crate) const LONGEST_SPAN: usize = 32_768;

/// rubato's resampler with what it takes to line its sound up with the song.
struct Converter {
    resampler: Async<f32>,
    settings: Resampling,
    /// Frames still to be dropped before the first that is wanted.
    skip: usize,
    /// How far, in frames that come out, each one lies before its place in
    /// the song: the part of the filter's delay that is less than a frame.
    early: f64,
    /// Where rubato puts what it makes.
    made: Vec<f32>,
}

impl Converter {
    fn new(from: (u32, u16), to: u32, settings: Resampling) -> Result<Self, ResamplerConstructionError> {
        let (rate, channels) = from;
        let length = settings.quality.length();
        let mut parameters = SincInterpolationParameters::new(length, WindowFunction::BlackmanHarris2)
            .oversampling_factor(settings.quality.oversampling())
            .interpolation(SincInterpolationType::Cubic);
        parameters.f_cutoff = settings.cutoff;
        let ratio = to as f64 / rate as f64;
        let resampler = Async::new_sinc(ratio, 1., &parameters, CHUNK, channels as usize, FixedAsync::Input)?;
        let made = vec![0.; resampler.output_frames_max() * channels as usize];
        let mut converter = Self { resampler, settings, skip: 0, early: 0., made };
        converter.restart();
        Ok(converter)
    }

    /// Frames that come out before the song's first one, not rounded as `output_delay` is.
    fn delay(&self) -> f64 {
        self.settings.quality.length() as f64 * self.resampler.resample_ratio() / 2.
    }

    /// Forget all sound so far and begin at a song's first frame.
    fn restart(&mut self) {
        self.resampler.reset();
        self.skip = self.resampler.output_delay();
        self.early = self.delay() - self.skip as f64;
    }

    /// Convert `input`, whole frames and at most a chunk of them; silence
    /// fills a short one up. What is wanted of the result goes onto `block`.
    /// False when nothing at all was made. After an error `block` is as it was.
    fn run(&mut self, input: &[f32], block: &mut Vec<f32>) -> anyhow::Result<bool> {
        let channels = self.resampler.nbr_channels();
        let frames = input.len() / channels;
        let room = self.made.len() / channels;
        let from = InterleavedSlice::new(input, channels, frames)?;
        let mut to = InterleavedSlice::new_mut(&mut self.made, channels, room)?;
        let part = Indexing::new().partial_len(frames);
        let (_, made) = self.resampler.process_into_buffer(&from, &mut to, Some(&part))?;
        let dropped = self.skip.min(made);
        self.skip -= dropped;
        block.extend_from_slice(&self.made[dropped * channels..made * channels]);
        Ok(made > 0)
    }

    /// The same for the last of a song that another joins: nothing fills it up,
    /// so what needs the sound after it is yet to be made.
    fn run_last(&mut self, input: &[f32], block: &mut Vec<f32>) -> anyhow::Result<bool> {
        let frames = input.len() / self.resampler.nbr_channels();
        if frames == 0 {
            return Ok(false);
        }
        self.resampler.set_chunk_size(frames)?;
        let ran = self.run(input, block);
        // A chunk of the length it was made with is never refused.
        let _ = self.resampler.set_chunk_size(CHUNK);
        ran
    }

    /// Get ready to take over from `old`. The next input is the song's frame
    /// `heard`, and the first frame wanted from here is number `wanted`.
    fn follow(&mut self, old: &Converter, heard: u64, wanted: u64) -> anyhow::Result<()> {
        let ratio = self.resampler.resample_ratio();
        // The two filters' delays differ by part of a frame, which would be
        // heard as a tick. A little silence fed in first moves where the
        // frames fall, so take as much of it as puts them where the old ones are.
        let place = |silence: usize| {
            wanted as f64 - old.early - (heard as f64 - silence as f64) * ratio + self.delay()
        };
        let miss = |silence: usize| (place(silence) - place(silence).round()).abs();
        let silence = (0..CHUNK).min_by(|a, b| miss(*a).total_cmp(&miss(*b))).unwrap_or(0);
        let skip = place(silence).round();
        self.early = old.early + skip - place(silence);
        self.skip = skip.max(0.) as usize;
        if silence > 0 && self.resampler.set_chunk_size(silence).is_ok() {
            self.run(&[], &mut Vec::new())?;
            // A chunk of the length it was made with is never refused.
            let _ = self.resampler.set_chunk_size(CHUNK);
        }
        Ok(())
    }
}

/// Where a helper thread leaves a new converter for the audio thread, which
/// only ever tries the lock.
type Building = Arc<Mutex<Option<Result<Converter, ResamplerConstructionError>>>>;

/// What a song leaves to the one that joins it: its converter, which still
/// holds its last few milliseconds. They are made once the next song's first
/// sound is there, and so count as that one's.
#[derive(Default)]
pub(crate) struct Left {
    /// The rate and channels of the song that is to join, if it is converted.
    wanted: Option<(u32, u16)>,
    converter: Option<Converter>,
    /// As in `Resample`.
    heard: u64,
    made: u64,
}

/// A source converted to the output's rate. One already at that rate passes
/// through as it is, and so does one that cannot be converted, or no longer
/// can, which leaves the work to rodio.
pub struct Resample<S> {
    source: S,
    to: u32,
    shared: Arc<Shared>,
    layout: Arc<Layout>,
    seen: u64,
    settings: Resampling,
    /// Rate and channels of the sound being read.
    from: (u32, u16),
    /// `None` while the sound passes through as it is.
    converter: Option<Converter>,
    /// The converter being built for changed settings; never more than one.
    building: Option<Building>,
    /// The settings last asked of a helper thread, so that a build that
    /// failed is not tried again with every chunk.
    asked: Resampling,
    /// Samples left in the source's span, where it tells.
    left: Option<usize>,
    /// The first frame after a change of rate or channels, and what they are
    /// now. It waits until everything before it has been played out.
    next: Option<((u32, u16), Vec<f32>)>,
    /// The source has nothing more.
    ended: bool,
    /// One chunk as it was read.
    input: Vec<f32>,
    /// Frames read and frames made since the song, or its present layout, began.
    heard: u64,
    made: u64,
    /// Finished sound waiting to be handed out, and how much of it has been.
    block: Vec<f32>,
    given: usize,
    /// What the song before leaves, if this one is to join it, and what this
    /// one leaves to the next.
    joins: Option<Arc<Mutex<Left>>>,
    leaves: Option<Arc<Mutex<Left>>>,
    /// The converter has gone over to the next song.
    handed: bool,
    /// The song's own converter, where it goes on with that of the one before.
    /// Kept, as giving it back could hold up the audio thread.
    spare: Option<Converter>,
}

impl<S: rodio::Source> Resample<S> {
    pub fn new(source: S, to: u32, shared: Arc<Shared>, layout: Arc<Layout>) -> Self {
        let mut seen = u64::MAX;
        let settings = shared.newer(&mut seen, |effects| effects.resampling).unwrap_or_default();
        let from = (source.sample_rate().get(), source.channels().get());
        let mut stage = Self {
            source,
            to,
            shared,
            layout,
            seen,
            settings,
            from,
            converter: None,
            building: None,
            asked: settings,
            left: None,
            next: None,
            ended: false,
            input: Vec::new(),
            heard: 0,
            made: 0,
            block: Vec::new(),
            given: 0,
            joins: None,
            leaves: None,
            handed: false,
            spare: None,
        };
        stage.begin(from);
        stage
    }

    /// Join the song that leaves `before`, which is to be heard right before,
    /// and leave the same to the next. Not for the audio thread.
    pub(crate) fn joining(self, before: Option<Arc<Mutex<Left>>>, leaves: Arc<Mutex<Left>>) -> Self {
        if let Some(before) = &before && let Ok(mut left) = before.lock() {
            left.wanted = self.converter.as_ref().map(|_| self.from);
        }
        Self { joins: before, leaves: Some(leaves), ..self }
    }

    /// Go on with the converter of the song before, where it left one.
    fn go_on(&mut self) {
        // Nobody else has it by now: that song is over.
        let Some(Ok(mut left)) = self.joins.as_ref().map(|before| before.try_lock()) else { return };
        let Some(converter) = left.converter.take() else { return };
        // If the settings have changed since, it is changed on the way.
        self.asked = converter.settings;
        (self.heard, self.made) = (left.heard, left.made);
        self.spare = self.converter.replace(converter);
    }

    /// Whether another song like this one is to go on from its end.
    fn is_joined(&self) -> bool {
        let left = self.leaves.as_ref().and_then(|leaves| leaves.try_lock().ok());
        self.ended && left.is_some_and(|left| left.wanted == Some(self.from))
    }

    /// Leave the converter to the next song.
    fn leave(&mut self) {
        if let Some(leaves) = &self.leaves && let Ok(mut left) = leaves.try_lock() {
            (left.heard, left.made) = (self.heard, self.made);
            left.converter = self.converter.take();
            self.handed = true;
        }
    }

    /// Have it back.
    fn take_back(&mut self) {
        if let Some(leaves) = &self.leaves && let Ok(mut left) = leaves.try_lock() {
            self.converter = left.converter.take();
        }
        self.handed = false;
    }

    /// Start on sound of this rate and these channels.
    fn begin(&mut self, from: (u32, u16)) {
        self.from = from;
        self.heard = 0;
        self.made = 0;
        self.converter = None;
        self.building = None;
        self.asked = self.settings;
        if from.0 != self.to {
            match Converter::new(from, self.to, self.settings) {
                Ok(converter) => self.converter = Some(converter),
                Err(error) => log::warn!("Cannot resample from {} to {} Hz: {error}", from.0, self.to),
            }
        }
    }

    /// The converter for changed settings, once it is ready. Working out a
    /// filter takes milliseconds, which the audio thread may not have, so a
    /// helper thread does it; the sound goes on as it was until then.
    fn changed(&mut self) -> Option<Converter> {
        let current = self.converter.as_ref()?.settings;
        if let Some(building) = &self.building {
            let built = building.try_lock().ok()?.take()?;
            self.building = None;
            match built {
                Ok(converter) if converter.settings == self.settings => return Some(converter),
                // The settings have changed again since.
                Ok(_) => self.asked = current,
                Err(error) => log::warn!("Cannot change the resampler: {error}"),
            }
        }
        if self.settings != current && self.settings != self.asked {
            self.asked = self.settings;
            let building = Building::default();
            let (slot, from, to, settings) = (building.clone(), self.from, self.to, self.settings);
            let helper = std::thread::Builder::new().name("resampler".into()).spawn(move || {
                let converter = Converter::new(from, to, settings);
                if let Ok(mut slot) = slot.lock() {
                    *slot = Some(converter);
                }
            });
            match helper {
                Ok(_) => self.building = Some(building),
                Err(error) => log::warn!("Cannot change the resampler: {error}"),
            }
        }
        None
    }

    /// Read one frame onto `input`. False at the end, and where the rate or
    /// the channels change.
    fn read(&mut self) -> bool {
        let Some(first) = self.source.next() else {
            self.ended = true;
            return false;
        };
        // A source may tell of its next span with the last sample of this one
        // or only with the first of the next, so see whose sample this was.
        let last = self.left == Some(1);
        let now = (self.source.sample_rate().get(), self.source.channels().get());
        let changed = now != self.from && !last;
        let channels = if changed { now.1 } else { self.from.1 } as usize;

        let mut other = Vec::new();
        let frame = if changed { &mut other } else { &mut self.input };
        frame.push(first);
        frame.extend((1..channels).map(|_| self.source.next().unwrap_or(0.)));
        self.left = match self.left {
            Some(left) if left > 0 && !changed => Some(left.saturating_sub(channels)),
            _ => self.source.current_span_len().map(|span| span.saturating_sub(channels)),
        };
        if changed {
            self.next = Some((now, other));
        }
        !changed
    }

    /// Make the next block. It stays empty when there is no sound left.
    fn fill(&mut self) {
        self.block.clear();
        if let Some(settings) = self.shared.newer(&mut self.seen, |effects| effects.resampling) {
            self.settings = settings;
        }
        if self.heard == 0 {
            self.go_on();
        }
        while self.block.is_empty() && !self.ended {
            self.input.clear();
            if let Some((from, frame)) = self.next.take() {
                self.begin(from);
                self.input = frame;
            }
            let channels = self.from.1 as usize;
            let mut more = true;
            while more && self.input.len() < CHUNK * channels {
                more = self.read();
            }
            let heard = self.heard;
            self.heard += (self.input.len() / channels) as u64;

            // A song's last chunk is not worth a change.
            let changed = if more { self.changed() } else { None };
            let joined = !more && self.is_joined();
            let Some(converter) = &mut self.converter else {
                std::mem::swap(&mut self.block, &mut self.input);
                continue;
            };
            let ran = match joined {
                true => converter.run_last(&self.input, &mut self.block),
                false => converter.run(&self.input, &mut self.block),
            };
            let mut going = match ran {
                Ok(going) => going,
                Err(error) => {
                    // From here on the song passes through, beginning with this chunk.
                    log::warn!("Could not resample: {error}");
                    self.converter = None;
                    self.building = None;
                    std::mem::swap(&mut self.block, &mut self.input);
                    continue;
                }
            };
            if more || joined {
                self.made += (self.block.len() / channels) as u64;
                if joined {
                    self.leave();
                } else if let Some(mut new) = changed {
                    // The new filter hears this chunk too, so that it is in
                    // full swing when its own sound is first used.
                    let before = self.block.len();
                    let ran = new
                        .follow(converter, heard, self.made)
                        .and_then(|()| new.run(&self.input, &mut self.block));
                    match ran {
                        Ok(_) => {
                            self.made += ((self.block.len() - before) / channels) as u64;
                            *converter = new;
                        }
                        Err(error) => log::warn!("Cannot change the resampler: {error}"),
                    }
                }
            } else {
                // Silence pushes out what the filter still holds.
                let whole = (self.heard * self.to as u64).div_ceil(self.from.0 as u64);
                let rest = whole.saturating_sub(self.made) as usize * channels;
                while going && self.block.len() < rest {
                    going = converter.run(&[], &mut self.block).unwrap_or_else(|error| {
                        log::warn!("Could not resample: {error}");
                        false
                    });
                }
                self.block.resize(rest, 0.);
            }
        }
        if !self.block.is_empty() {
            self.layout.set(self.from);
        }
        // Zero, but for a seek that came in the middle of a frame.
        self.given %= self.from.1 as usize;
    }
}

impl<S: rodio::Source> Iterator for Resample<S> {
    type Item = rodio::Sample;

    fn next(&mut self) -> Option<Self::Item> {
        if self.block.is_empty() {
            self.fill();
        }
        let sample = *self.block.get(self.given)?;
        self.given += 1;
        // Not left for the next call: rodio asks for the next span's length,
        // rate and channels before it reads on.
        if self.given == self.block.len() {
            self.given = 0;
            self.fill();
        }
        Some(sample)
    }
}

impl<S: rodio::Source> rodio::Source for Resample<S> {
    /// What is left of the block, so that whoever asks, and whenever, stops
    /// to look again where the channels may change.
    fn current_span_len(&self) -> Option<usize> {
        let channels = self.from.1 as usize;
        if !self.block.is_empty() {
            let left = (self.block.len() - self.given).next_multiple_of(channels);
            return Some(left.min((LONGEST_SPAN / channels).max(1) * channels));
        }
        // Nothing has been read yet, or not since a seek: promise one frame.
        let over = self.ended || self.source.current_span_len() == Some(0);
        Some(if over { 0 } else { channels })
    }

    fn channels(&self) -> rodio::ChannelCount {
        rodio::ChannelCount::new(self.from.1).unwrap_or(self.source.channels())
    }

    fn sample_rate(&self) -> rodio::SampleRate {
        let rate = if self.converter.is_some() || self.handed { self.to } else { self.from.0 };
        rodio::SampleRate::new(rate).unwrap_or(self.source.sample_rate())
    }

    fn total_duration(&self) -> Option<Duration> {
        self.source.total_duration()
    }

    fn try_seek(&mut self, pos: Duration) -> Result<(), rodio::source::SeekError> {
        self.source.try_seek(pos)?;
        self.block.clear();
        // rodio may seek in the middle of a frame; carry on with the same channel.
        self.given %= self.from.1 as usize;
        self.next = None;
        self.left = None;
        self.ended = false;
        self.heard = 0;
        self.made = 0;
        self.joins = None;
        // The next song does not go on from here after all.
        if self.handed {
            self.take_back();
        }
        if let Some(converter) = &mut self.converter {
            converter.restart();
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::player::Effects;
    use rodio::Source as _;
    use rodio::buffer::SamplesBuffer;
    use std::num::NonZero;

    const FROM: u32 = 44_100;
    const TO: u32 = 48_000;
    const QUALITIES: [Quality; 3] = [Quality::Fast, Quality::High, Quality::Best];

    fn buffer(rate: u32, channels: u16, samples: Vec<f32>) -> SamplesBuffer {
        SamplesBuffer::new(NonZero::new(channels).unwrap(), NonZero::new(rate).unwrap(), samples)
    }

    /// A tone, the same on every channel.
    fn tone(hz: f32, amplitude: f32, rate: u32, channels: u16, secs: f32) -> SamplesBuffer {
        let samples = (0..(secs * rate as f32).round() as u32)
            .flat_map(|i| {
                let turns = hz as f64 * i as f64 / rate as f64;
                let value = amplitude * (std::f64::consts::TAU * turns).sin() as f32;
                std::iter::repeat_n(value, channels as usize)
            })
            .collect();
        buffer(rate, channels, samples)
    }

    /// One second of two tones together, at 0.25 each.
    fn two_tones(low: f32, high: f32) -> SamplesBuffer {
        let sum = tone(low, 0.25, FROM, 1, 1.).zip(tone(high, 0.25, FROM, 1, 1.)).map(|(a, b)| a + b);
        buffer(FROM, 1, sum.collect())
    }

    /// How strong one frequency is in the middle half of a mono sound, as an amplitude.
    fn level_at(samples: &[f32], rate: u32, hz: f32) -> f32 {
        let middle = &samples[samples.len() / 4..samples.len() * 3 / 4];
        let turn = std::f64::consts::TAU / middle.len() as f64;
        let coefficient = 2. * (std::f64::consts::TAU * hz as f64 / rate as f64).cos();
        let (mut one, mut two) = (0f64, 0f64);
        for (i, sample) in middle.iter().enumerate() {
            // A Hann window, so that a strong tone does not spill over a weak one.
            let window = 1. - (turn * i as f64).cos();
            (one, two) = (*sample as f64 * window + coefficient * one - two, one);
        }
        let power = one * one + two * two - coefficient * one * two;
        (power.max(0.).sqrt() * 2. / middle.len() as f64) as f32
    }

    fn decibels(level: f32, reference: f32) -> f32 {
        20. * (level / reference).log10()
    }

    fn told(settings: Resampling) -> Arc<Shared> {
        let shared = Arc::new(Shared::default());
        shared.set(&Effects { resampling: settings, ..Effects::default() });
        shared
    }

    fn stage<S: rodio::Source>(source: S, to: u32, settings: Resampling) -> Resample<S> {
        Resample::new(source, to, told(settings), Arc::new(Layout::default()))
    }

    fn through(source: impl rodio::Source, to: u32, settings: Resampling) -> Vec<f32> {
        stage(source, to, settings).collect()
    }

    fn of(quality: Quality) -> Resampling {
        Resampling { quality, cutoff: None }
    }

    /// Spans one after another, each with its own rate and channels.
    struct Spans {
        parts: Vec<SamplesBuffer>,
        /// Tell of the next span as soon as this one is used up, as rodio
        /// asks, and not only with its first sample, as Symphonia's decoder does.
        early: bool,
    }

    impl Iterator for Spans {
        type Item = f32;

        fn next(&mut self) -> Option<f32> {
            while self.parts.len() > 1 && self.parts[0].len() == 0 {
                self.parts.remove(0);
            }
            let sample = self.parts[0].next();
            if self.early && self.parts.len() > 1 && self.parts[0].len() == 0 {
                self.parts.remove(0);
            }
            sample
        }
    }

    impl rodio::Source for Spans {
        fn current_span_len(&self) -> Option<usize> {
            self.parts[0].current_span_len()
        }
        fn channels(&self) -> rodio::ChannelCount {
            self.parts[0].channels()
        }
        fn sample_rate(&self) -> rodio::SampleRate {
            self.parts[0].sample_rate()
        }
        fn total_duration(&self) -> Option<Duration> {
            None
        }
    }

    #[test]
    fn a_song_is_as_long_after_as_before() {
        for channels in [1, 2, 6] {
            let resampled = stage(tone(1000., 0.5, FROM, channels, 1.), TO, Resampling::default());
            assert_eq!(resampled.sample_rate().get(), TO);
            assert_eq!(resampled.channels().get(), channels);
            let out: Vec<f32> = resampled.collect();
            assert_eq!(out.len() % channels as usize, 0);
            let frames = out.len() / channels as usize;
            assert!(frames.abs_diff(48_000) <= 2, "{channels} channels: {frames}");
            assert!(out.chunks(channels as usize).all(|frame| frame.iter().all(|x| (x - frame[0]).abs() < 1e-5)));
        }
    }

    #[test]
    fn the_same_rate_is_left_alone() {
        let input = tone(1000., 0.5, TO, 2, 1.);
        let bits = |samples: Vec<f32>| samples.iter().map(|x| x.to_bits()).collect::<Vec<_>>();
        assert_eq!(bits(through(input.clone(), TO, Resampling::default())), bits(input.collect()));
    }

    #[test]
    fn a_tone_keeps_its_pitch_and_level() {
        let out = through(tone(1000., 0.5, FROM, 1, 1.), TO, Resampling::default());
        let level = level_at(&out, TO, 1000.);
        assert!(level > level_at(&out, TO, 900.) && level > level_at(&out, TO, 1100.));
        let peak = out.iter().fold(0f32, |peak, x| peak.max(x.abs()));
        assert!((0.49..0.51).contains(&peak), "{peak}");
    }

    #[test]
    fn images_are_far_below_the_sound() {
        for quality in QUALITIES {
            let out = through(two_tones(15_000., 16_000.), TO, of(quality));
            let sound = level_at(&out, TO, 15_000.);
            for image in [18_900., 19_900.] {
                let under = decibels(level_at(&out, TO, image), sound);
                println!("{quality:?}: {image} Hz at {under:.1} dB");
                assert!(under <= -70., "{quality:?}: {image} Hz at {under} dB");
            }
        }
    }

    #[test]
    fn the_top_of_the_range_is_kept_and_clean() {
        for quality in [Quality::High, Quality::Best] {
            let out = through(two_tones(19_000., 20_000.), TO, of(quality));
            let sound = level_at(&out, TO, 19_000.);
            let kept = decibels(sound, 0.25);
            println!("{quality:?}: 19 kHz {kept:.3} dB, 20 kHz {:.3} dB", decibels(level_at(&out, TO, 20_000.), 0.25));
            assert!(kept.abs() <= 1., "{quality:?}: 19 kHz changed by {kept} dB");
            for image in [22_900., 23_900.] {
                let under = decibels(level_at(&out, TO, image), sound);
                println!("{quality:?}: {image} Hz at {under:.1} dB");
                assert!(under <= -60., "{quality:?}: {image} Hz at {under} dB");
            }
        }
    }

    #[test]
    fn fast_keeps_the_treble() {
        for (hz, most) in [(16_000., 0.5), (18_000., 3.)] {
            let out = through(tone(hz, 0.25, FROM, 1, 1.), TO, of(Quality::Fast));
            let kept = decibels(level_at(&out, TO, hz), 0.25);
            println!("Fast: {hz} Hz {kept:.3} dB");
            assert!(kept.abs() <= most, "{hz} Hz changed by {kept} dB");
        }
    }

    /// Going down in rate, 30 kHz would fold to 18 kHz.
    #[test]
    fn sound_above_the_outputs_range_is_kept_out() {
        let from = 96_000;
        for quality in QUALITIES {
            let sum = tone(1000., 0.25, from, 1, 1.).zip(tone(30_000., 0.25, from, 1, 1.)).map(|(a, b)| a + b);
            let out = through(buffer(from, 1, sum.collect()), TO, of(quality));
            let sound = level_at(&out, TO, 1000.);
            let kept = decibels(sound, 0.25);
            let under = decibels(level_at(&out, TO, 18_000.), sound);
            println!("{quality:?}: 1 kHz {kept:.4} dB, 18 kHz at {under:.1} dB");
            assert!(kept.abs() <= 0.1, "{quality:?}: 1 kHz changed by {kept} dB");
            assert!(under <= -70., "{quality:?}: 18 kHz at {under} dB");
        }
    }

    /// The check on images can see the fault this stage is there to mend.
    #[test]
    fn rodios_converter_fails_the_same_check() {
        let one = NonZero::new(1).unwrap();
        let source = two_tones(15_000., 16_000.);
        let out: Vec<f32> =
            rodio::source::UniformSourceIterator::new(source, one, NonZero::new(TO).unwrap()).collect();
        let under = decibels(level_at(&out, TO, 18_900.), level_at(&out, TO, 15_000.));
        println!("rodio: 18900 Hz at {under:.1} dB");
        assert!(under > -40., "{under} dB");
    }

    #[test]
    fn a_seek_leaves_nothing_behind() {
        let mut resampled = stage(tone(1000., 0.5, FROM, 1, 1.), TO, Resampling::default());
        assert_eq!(resampled.by_ref().take(10_000).count(), 10_000);
        resampled.try_seek(Duration::ZERO).unwrap();
        let out: Vec<f32> = resampled.collect();
        assert!(out.len().abs_diff(48_000) <= 2, "{}", out.len());
        assert!(out[0].abs() < 0.05, "{}", out[0]);
        assert_eq!(out, through(tone(1000., 0.5, FROM, 1, 1.), TO, Resampling::default()));
    }

    /// rodio seeks between any two samples, so the next one must be for the channel whose turn it is.
    #[test]
    fn a_seek_in_mid_frame_keeps_the_channels_apart() {
        for rate in [FROM, TO] {
            let samples = (0..rate).flat_map(|_| [0.25, -0.25]).collect();
            let mut resampled = stage(buffer(rate, 2, samples), TO, Resampling::default());
            assert_eq!(resampled.by_ref().take(9_001).count(), 9_001);
            resampled.try_seek(Duration::from_millis(500)).unwrap();
            let right = resampled.nth(4_000).unwrap();
            assert!((right + 0.25).abs() < 0.01, "from {rate}: {right}");
        }
    }

    /// Pull one block.
    fn pull<S: rodio::Source>(resampled: &mut Resample<S>, out: &mut Vec<f32>) {
        let span = resampled.current_span_len().unwrap();
        out.extend(resampled.by_ref().take(span));
    }

    /// Pull until the stage runs with `wanted`, giving each build the time it
    /// takes, so that the test does not hang on how fast the machine is.
    fn settle<S: rodio::Source>(resampled: &mut Resample<S>, wanted: Resampling, out: &mut Vec<f32>) {
        for _ in 0..10 {
            pull(resampled, out);
            if resampled.converter.as_ref().unwrap().settings == wanted {
                return;
            }
            let Some(building) = resampled.building.clone() else { continue };
            let start = std::time::Instant::now();
            while building.lock().unwrap().is_none() {
                assert!(start.elapsed() < Duration::from_secs(30), "the filter was never built");
                std::thread::sleep(Duration::from_millis(1));
            }
        }
        panic!("{wanted:?} was never taken up");
    }

    /// The song went on as if nothing had happened. Any slip in time would
    /// show up most in a high tone.
    fn assert_no_click(out: &[f32], unchanged: &[f32], hz: f32, what: &str) {
        assert!(out.len().abs_diff(48_000) <= 4, "{what}: {}", out.len());
        if hz == 1000. {
            let step = out.windows(2).map(|pair| (pair[1] - pair[0]).abs()).fold(0f32, f32::max);
            assert!(step <= 0.1, "{what}: {step}");
        }
        let middle = 1_000..47_000;
        let off = out[middle.clone()].iter().zip(&unchanged[middle]).map(|(a, b)| (a - b).abs()).fold(0f32, f32::max);
        println!("{what} at {hz} Hz: off by {off}");
        assert!(off <= if hz == 1000. { 0.002 } else { 0.02 }, "{what} at {hz} Hz: off by {off}");
    }

    #[test]
    fn a_change_of_quality_makes_no_click() {
        let cut = Resampling { cutoff: Some(0.85), ..of(Quality::High) };
        for (before, after) in
            [(of(Quality::High), of(Quality::Best)), (of(Quality::Best), of(Quality::Fast)), (of(Quality::High), cut)]
        {
            for hz in [1000., 10_000.] {
                let source = tone(hz, 0.5, FROM, 1, 1.);
                let shared = told(before);
                let mut resampled = Resample::new(source.clone(), TO, shared.clone(), Arc::new(Layout::default()));
                let mut out: Vec<f32> = resampled.by_ref().take(12_000).collect();
                shared.set(&Effects { resampling: after, ..Effects::default() });
                settle(&mut resampled, after, &mut out);
                assert!(out.len() < 40_000, "taken up while the song still plays");
                out.extend(resampled);
                assert_no_click(&out, &through(source, TO, before), hz, &format!("{before:?} to {after:?}"));
            }
        }
    }

    #[test]
    fn several_changes_in_a_row_end_on_the_last() {
        // Without sound between them, and with one being built when the others come.
        for pulled in [false, true] {
            for hz in [1000., 10_000.] {
                let source = tone(hz, 0.5, FROM, 1, 1.);
                let shared = told(of(Quality::Best));
                let mut resampled = Resample::new(source.clone(), TO, shared.clone(), Arc::new(Layout::default()));
                let mut out: Vec<f32> = resampled.by_ref().take(12_000).collect();
                for quality in [Quality::Fast, Quality::Best, Quality::High] {
                    shared.set(&Effects { resampling: of(quality), ..Effects::default() });
                    if pulled {
                        pull(&mut resampled, &mut out);
                    }
                }
                settle(&mut resampled, of(Quality::High), &mut out);
                out.extend(resampled.by_ref());
                assert_eq!(resampled.converter.as_ref().unwrap().settings, of(Quality::High));
                assert!(resampled.building.is_none(), "nothing more was asked for");
                assert_no_click(&out, &through(source, TO, of(Quality::Best)), hz, "several changes");
            }
        }
    }

    /// A build that takes for ever, with its lock held all the while: the
    /// sound goes on as it was, and the new filter is used once it is there.
    #[test]
    fn sound_goes_on_while_a_filter_is_built() {
        let source = tone(1000., 0.5, FROM, 1, 1.);
        let unchanged = through(source.clone(), TO, of(Quality::High));
        let shared = told(of(Quality::High));
        let mut resampled = Resample::new(source, TO, shared.clone(), Arc::new(Layout::default()));
        let mut out: Vec<f32> = resampled.by_ref().take(12_000).collect();

        let building: Building = Arc::default();
        resampled.building = Some(building.clone());
        resampled.asked = of(Quality::Best);
        shared.set(&Effects { resampling: of(Quality::Best), ..Effects::default() });
        let mut slot = building.lock().unwrap();
        pull(&mut resampled, &mut out);
        for _ in 0..20 {
            let before = out.len();
            pull(&mut resampled, &mut out);
            assert!(out.len() - before >= 1_100, "a short block: {}", out.len() - before);
        }
        assert_eq!(out, unchanged[..out.len()]);
        assert_eq!(resampled.converter.as_ref().unwrap().settings, of(Quality::High));

        *slot = Some(Converter::new((FROM, 1), TO, of(Quality::Best)));
        drop(slot);
        settle(&mut resampled, of(Quality::Best), &mut out);
        out.extend(resampled);
        assert_no_click(&out, &unchanged, 1000., "after a long build");
    }

    #[test]
    fn a_low_cutoff_lowers_the_top() {
        let level = |hz, cutoff| {
            let settings = Resampling { quality: Quality::High, cutoff };
            decibels(level_at(&through(tone(hz, 0.25, FROM, 1, 1.), TO, settings), TO, hz), 0.25)
        };
        let (automatic, low) = (level(19_000., None), level(19_000., Some(0.80)));
        println!("19 kHz: automatic {automatic:.3} dB, 0.80 {low:.1} dB");
        assert!(low <= automatic - 6., "{low} dB against {automatic} dB");
        for cutoff in [None, Some(0.80)] {
            let kept = level(1000., cutoff);
            assert!(kept.abs() <= 0.1, "{cutoff:?}: 1 kHz changed by {kept} dB");
        }
    }

    #[test]
    fn spans_end_on_whole_frames() {
        // The last of these makes more than a span may hold out of one chunk.
        for (from, to) in [(FROM, TO), (TO, TO), (8_000, 384_000)] {
            let mut resampled = stage(tone(1000., 0.5, from, 2, 0.2), to, Resampling::default());
            let mut samples = 0;
            loop {
                let span = resampled.current_span_len().unwrap();
                assert!(span % 2 == 0 && span <= 32_768, "{span}");
                assert_eq!(span == 0, resampled.is_exhausted());
                if resampled.next().is_none() {
                    assert_eq!(span, 0);
                    break;
                }
                assert!(span > 0);
                samples += 1;
            }
            assert_eq!(samples, to as usize / 5 * 2);
        }
    }

    #[test]
    fn the_song_layout_is_told() {
        let layout = Arc::new(Layout::default());
        let source = tone(1000., 0.5, FROM, 2, 0.1);
        let mut resampled = Resample::new(source, TO, told(Resampling::default()), layout.clone());
        assert_eq!(layout.get(), None);
        resampled.next();
        assert_eq!(layout.get(), Some((44_100, 2)));
    }

    #[test]
    fn a_song_shorter_than_one_chunk_comes_out_whole() {
        for quality in QUALITIES {
            let short = tone(1000., 0.5, FROM, 1, 100. / FROM as f32);
            let out = through(short, TO, of(quality));
            assert!((107..=111).contains(&out.len()), "{quality:?}: {}", out.len());
            assert!(out.iter().any(|x| x.abs() > 0.4), "{quality:?}: the sound itself is there");
            assert!(through(buffer(FROM, 2, Vec::new()), TO, of(quality)).is_empty());
        }
        assert!(through(buffer(TO, 2, Vec::new()), TO, Resampling::default()).is_empty());
    }

    #[test]
    fn a_change_of_rate_midway_plays_on() {
        for early in [false, true] {
            let layout = Arc::new(Layout::default());
            let parts = vec![tone(1000., 0.5, FROM, 1, 0.5), tone(1000., 0.5, 22_050, 1, 0.5)];
            let source = Spans { parts, early };
            let mut resampled = Resample::new(source, TO, told(Resampling::default()), layout.clone());
            let out: Vec<f32> = resampled.by_ref().collect();
            assert!(out.len().abs_diff(48_000) <= 8, "{}", out.len());
            assert!(out.iter().all(|x| x.is_finite()));
            assert_eq!(resampled.sample_rate().get(), TO);
            assert_eq!(layout.get(), Some((22_050, 1)));
            // The second half is the same tone, not one played at the wrong speed.
            let second = &out[24_000..];
            assert!((level_at(second, TO, 1000.) - 0.5).abs() < 0.01);
        }
    }

    /// Mono, then stereo, then mono: each span ends exactly where the channels
    /// change, and left stays left.
    #[test]
    fn a_change_of_channels_midway_plays_on() {
        for (early, rate) in [(false, FROM), (true, FROM), (false, TO), (true, TO)] {
            let mono = || buffer(rate, 1, vec![0.1; rate as usize / 10]);
            let stereo = buffer(rate, 2, (0..rate / 10).flat_map(|_| [0.25, -0.25]).collect());
            let source = Spans { parts: vec![mono(), stereo, mono()], early };
            let mut resampled = stage(source, TO, Resampling::default());
            let mut frames = [0; 3];
            let mut middle = Vec::new();
            while let Some(span) = resampled.current_span_len().filter(|span| *span > 0) {
                let channels = resampled.channels().get() as usize;
                let samples: Vec<f32> = resampled.by_ref().take(span).collect();
                assert_eq!(samples.len(), span);
                frames[channels] += span / channels;
                if channels == 2 {
                    middle.extend(samples);
                }
            }
            assert_eq!(frames, [0, 9_600, 4_800], "early {early}, from {rate}");
            let frame = &middle[4_800..4_802];
            assert!((frame[0] - 0.25).abs() < 0.01 && (frame[1] + 0.25).abs() < 0.01, "{frame:?}");
        }
    }

    /// A song in parts, each joining the one before, and what each is heard of.
    fn in_parts(whole: &SamplesBuffer, parts: &[usize], to: u32, settings: Resampling) -> Vec<Vec<f32>> {
        let (rate, channels, mut whole) = (whole.sample_rate().get(), whole.channels().get(), whole.clone());
        let mut before = None;
        let stages: Vec<_> = (parts.iter())
            .map(|frames| {
                let leaves = Arc::<Mutex<Left>>::default();
                let part = buffer(rate, channels, whole.by_ref().take(frames * channels as usize).collect());
                stage(part, to, settings).joining(before.replace(leaves.clone()), leaves)
            })
            .collect();
        stages.into_iter().map(|stage| stage.collect()).collect()
    }

    /// How far two sounds are apart at most.
    fn apart(one: &[f32], other: &[f32]) -> f32 {
        assert_eq!(one.len(), other.len());
        one.iter().zip(other).fold(0f32, |most, (a, b)| most.max((a - b).abs()))
    }

    #[test]
    fn songs_that_join_sound_as_if_they_were_one() {
        for (from, to) in [(FROM, TO), (TO, FROM), (FROM, 88_200), (FROM, 96_000), (88_200, TO), (96_000, FROM)] {
            for (quality, channels) in [(Quality::Fast, 1), (Quality::High, 2), (Quality::Best, 2), (Quality::High, 6)] {
                let whole = tone(440., 0.2, from, channels, 1.);
                let unbroken = through(whole.clone(), to, of(quality));
                let all = from as usize;
                // Also where a part is a whole number of chunks, and where there is next to nothing of one.
                for parts in [
                    vec![20_001, all - 20_001],
                    vec![CHUNK * 9, all - CHUNK * 9],
                    vec![all - 1, 1],
                    vec![1, 300, 40, CHUNK + 1, 1, all - CHUNK - 343],
                ] {
                    let heard = in_parts(&whole, &parts, to, of(quality));
                    let about = format!("{parts:?} of {channels} channels from {from} to {to}, {quality:?}");
                    let most = apart(&heard.concat(), &unbroken);
                    assert!(most < 1e-6, "{about}: {most}");
                    // What a part is short of is only what the filter needs of the next.
                    let secs = heard[0].len() as f64 / channels as f64 / to as f64;
                    let early = parts[0] as f64 / from as f64 - secs;
                    assert!((0. ..0.0062).contains(&early), "{about}: {early} s early");
                }
            }
        }
    }

    /// They end and begin as they always did.
    #[test]
    fn songs_of_different_rates_or_channels_do_not_join() {
        let first = tone(440., 0.2, FROM, 2, 0.3);
        for second in [tone(440., 0.2, 96_000, 2, 0.3), tone(440., 0.2, FROM, 1, 0.3), tone(440., 0.2, TO, 2, 0.3)] {
            let [one, two] = [(); 2].map(|()| Arc::<Mutex<Left>>::default());
            let stages = [
                stage(first.clone(), TO, Resampling::default()).joining(None, one.clone()),
                stage(second.clone(), TO, Resampling::default()).joining(Some(one), two),
            ];
            let heard = stages.map(|stage| stage.collect::<Vec<_>>());
            let alone = [&first, &second].map(|song| through(song.clone(), TO, Resampling::default()));
            assert!(heard == alone);
        }
    }

    #[test]
    fn a_song_that_another_was_to_join_can_be_gone_back_in() {
        let whole = tone(440., 0.2, FROM, 1, 1.);
        let half = Duration::from_millis(500);
        let songs = || {
            let [one, two] = [(); 2].map(|()| Arc::<Mutex<Left>>::default());
            let first = stage(whole.clone(), TO, Resampling::default()).joining(None, one.clone());
            (first, stage(whole.clone(), TO, Resampling::default()).joining(Some(one), two))
        };
        let (mut first, second) = songs();
        assert!(first.by_ref().count() < TO as usize);
        first.try_seek(half).unwrap();
        assert_eq!(first.sample_rate().get(), TO);
        let mut heard: Vec<f32> = first.collect();
        heard.extend(second);
        // The song from there on, and the whole of the other.
        let rest: Vec<f32> = whole.clone().skip(FROM as usize / 2).chain(whole.clone()).collect();
        assert!(apart(&heard, &through(buffer(FROM, 1, rest), TO, Resampling::default())) < 1e-6);

        // One that is sought in before its first sound begins there by itself.
        let (first, mut second) = songs();
        assert!(first.count() < TO as usize);
        second.try_seek(half).unwrap();
        let alone: Vec<f32> = whole.clone().skip(FROM as usize / 2).collect();
        assert!(second.collect::<Vec<_>>() == through(buffer(FROM, 1, alone), TO, Resampling::default()));
    }

    /// Other settings just before a join are taken up by the next song.
    #[test]
    fn a_song_that_joins_takes_up_other_settings() {
        let whole = tone(1000., 0.5, FROM, 1, 1.);
        let shared = told(of(Quality::High));
        let [one, two] = [(); 2].map(|()| Arc::<Mutex<Left>>::default());
        let halves: Vec<f32> = whole.clone().collect();
        let (first, second) = halves.split_at(20_000);
        let song = |part: &[f32]| Resample::new(buffer(FROM, 1, part.to_vec()), TO, shared.clone(), Arc::default());
        let first = song(first).joining(None, one.clone());
        let mut second = song(second).joining(Some(one), two);
        let mut out: Vec<f32> = first.collect();
        shared.set(&Effects { resampling: of(Quality::Best), ..Effects::default() });
        settle(&mut second, of(Quality::Best), &mut out);
        assert!(out.len() < 40_000, "taken up while the song still plays");
        out.extend(second);
        assert_no_click(&out, &through(whole, TO, of(Quality::High)), 1000., "over a join");
    }

    #[test]
    fn a_rate_that_cannot_be_made_passes_the_song_through() {
        let source = tone(1000., 0.5, FROM, 2, 0.1);
        let resampled = stage(source.clone(), 0, Resampling::default());
        assert_eq!(resampled.sample_rate().get(), FROM);
        assert_eq!(resampled.collect::<Vec<_>>(), source.collect::<Vec<_>>());
    }

    /// With no room for what it makes, rubato refuses every conversion.
    fn break_down(converter: &mut Converter) {
        converter.made.clear();
    }

    #[test]
    fn a_conversion_that_fails_lets_the_song_through() {
        let source = tone(1000., 0.5, FROM, 2, 1.);
        let mut resampled = stage(source.clone(), TO, Resampling::default());
        assert_eq!(resampled.by_ref().take(12_000).count(), 12_000);
        break_down(resampled.converter.as_mut().unwrap());
        let unread = resampled.source.len();
        let mut out = Vec::new();
        loop {
            let before = resampled.source.len();
            let sample = resampled.next();
            let read = before - resampled.source.len();
            assert!(read <= CHUNK * 2, "{read} samples read in one call");
            let Some(sample) = sample else { break };
            out.push(sample);
        }
        assert_eq!(resampled.sample_rate().get(), FROM);
        assert!(out.len() > 60_000, "{}", out.len());
        // From the chunk that failed on, every sample is the song's own.
        let own: Vec<f32> = source.collect();
        assert!(out[out.len() - unread..] == own[own.len() - unread..]);
    }

    #[test]
    fn a_new_filter_that_fails_leaves_the_old_one_at_work() {
        let source = tone(1000., 0.5, FROM, 1, 1.);
        let shared = told(of(Quality::High));
        let mut resampled = Resample::new(source.clone(), TO, shared.clone(), Arc::new(Layout::default()));
        let mut out: Vec<f32> = resampled.by_ref().take(12_000).collect();
        let mut broken = Converter::new((FROM, 1), TO, of(Quality::Best)).unwrap();
        break_down(&mut broken);
        resampled.building = Some(Arc::new(Mutex::new(Some(Ok(broken)))));
        resampled.asked = of(Quality::Best);
        shared.set(&Effects { resampling: of(Quality::Best), ..Effects::default() });
        out.extend(resampled);
        assert!(out == through(source, TO, of(Quality::High)));
    }

    #[test]
    fn a_cutoff_out_of_range_is_tidied() {
        let tidied = |cutoff| Resampling { quality: Quality::Best, cutoff }.tidied();
        assert_eq!(tidied(Some(5.)).cutoff, Some(0.99));
        assert_eq!(tidied(Some(0.1)).cutoff, Some(0.80));
        assert_eq!(tidied(Some(f32::NAN)).cutoff, None);
        assert_eq!(tidied(Some(0.9)), Resampling { quality: Quality::Best, cutoff: Some(0.9) });
        assert_eq!(tidied(None).cutoff, None);
        // The player's settings are tidied on their way to the audio thread.
        let shared = told(Resampling { quality: Quality::Best, cutoff: Some(5.) });
        assert_eq!(shared.newer(&mut { u64::MAX }, |effects| effects.resampling.cutoff).unwrap(), Some(0.99));
    }
}
