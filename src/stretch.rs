//! Playing a song faster or slower at its own pitch.
//!
//! The stretching itself is done by the `timestretch` crate. What is here
//! feeds it, and keeps two things it does not: the exact place in the song,
//! and a sound without a gap where stretching begins and ends. For that the
//! sound as it was read is kept until it has been heard, so that plain and
//! stretched sound can pass into each other at any place. They do so where a
//! song begins, where it ends and where the speed leaves 1.0 or comes back to
//! it. The two are first shifted by a few milliseconds so that their waves
//! agree, or they would cancel each other out on the way. At 1.0 the sound
//! passes through as it is.
//!
//! Stretching moves the parts of a sound against each other, and where they
//! lay flat under full volume, as in most loud songs, they now stand out by up
//! to 6 dB. The limiter would hold such a song back by 2 dB on average, up and
//! down all the time. Turned down by 3 dB before it, it is left alone but for
//! a few tenths, and ends up some 1.5 dB quieter than the limiter made it.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use timestretch::{
    Backend, Parameters, PitchRatio, PreparedSession, ProcessStatus, RatioConstraint, SessionConfig, SessionError,
    SourceAccess, StreamSession, TempoRate,
};

use crate::ahead::Wait;

/// The slowest and the fastest a song can be played.
pub const SLOWEST: f32 = 0.25;
pub const FASTEST: f32 = 4.;

/// How long plain and stretched sound take to pass into each other, in seconds.
const BLEND: f64 = 0.03;
/// How far one of them is shifted for that at most, either way, in seconds.
const SHIFT: f64 = 0.005;
/// How much of what came before the stretcher hears first, in seconds, so
/// that it is in full swing at the place it takes over.
const RUN_UP: f64 = 0.1;
/// How long the sound stays plain before stretched sound joins in, in
/// seconds: where a song begins, after a jump and when the speed leaves 1.0.
/// The run-up and the sound for the blend are worked out meanwhile, bit by
/// bit, as all of it at once would take a phone longer than it has. Only the
/// stretcher's very first step cannot be divided: 3 ms on a computer. At the beginning of a song there is also
/// nothing before it to run up on, and the stretcher needs about as long to
/// get its loudness right after a sudden start.
const PLAIN_FIRST: f64 = 0.05;
/// How much of what has been heard is kept, in seconds: the rest of the
/// run-up, and what the plain sound takes up again at a slow song's end.
const KEPT: f64 = 0.1;
/// The most that is read ahead of what is heard, in seconds of the song. It
/// is what the room for the sound is made for; more would only cost a moment.
const AHEAD: f64 = 0.5;
/// Frames of stretched sound made at a time.
const BLOCK: usize = 256;
/// How many frames are promised to be alike while stretching. rodio takes up a
/// new speed of its own after that many, and where it has to convert the rate
/// it starts anew, which is not to be often.
const SPAN: usize = 1024;
/// How far a song is turned down while it is stretched, in decibels, and how
/// long that takes when the speed leaves 1.0 or comes back to it, in seconds.
pub const TURNED_DOWN: f32 = 3.;
const GLIDE: f32 = 0.05;

/// Whether sound of this rate and these channels can keep its pitch.
pub fn can_keep(rate: u32, channels: u16) -> bool {
    (32_000..=192_000).contains(&rate) && (1..=2).contains(&channels)
}

/// What the player and one song's `Stretch` tell each other, in a way that
/// the audio thread never waits.
pub struct Tempo {
    rate: u32,
    channels: u16,
    /// The speed asked for, as bits.
    speed: AtomicU32,
    /// How far into the song the sound is, in nanoseconds.
    place: AtomicU64,
    /// The stretcher, from when it is first needed until the stage takes it.
    /// Making one takes milliseconds, so the player does that.
    ready: Mutex<Option<Box<Stretcher>>>,
    made: AtomicBool,
}

impl Tempo {
    /// For a song made ready in this rate and these channels, at this speed.
    pub fn new(rate: u32, channels: u16, speed: f32) -> Self {
        let tempo = Self {
            rate,
            channels,
            speed: AtomicU32::new(1f32.to_bits()),
            place: AtomicU64::new(0),
            ready: Mutex::new(None),
            made: AtomicBool::new(false),
        };
        tempo.set_speed(speed);
        tempo
    }

    /// Change the speed. It stays at 1.0 for a song that cannot be stretched.
    /// Not for the audio thread, as it may take milliseconds.
    pub fn set_speed(&self, speed: f32) {
        // A slider's steps do not always add up to 1.0 exactly.
        let normal = (speed - 1.).abs() < 0.001 || !can_keep(self.rate, self.channels);
        let speed = if normal { 1. } else { speed.clamp(SLOWEST, FASTEST) };
        if speed != 1. && !self.made.swap(true, Ordering::Relaxed) {
            match Stretcher::new(self.rate, self.channels, speed) {
                Ok(stretcher) => {
                    if let Ok(mut ready) = self.ready.lock() {
                        *ready = Some(Box::new(stretcher));
                    }
                }
                Err(error) => log::warn!("Cannot change the speed: {error}"),
            }
        }
        self.speed.store(speed.to_bits(), Ordering::Relaxed);
    }

    fn speed(&self) -> f32 {
        f32::from_bits(self.speed.load(Ordering::Relaxed))
    }

    /// How far into the song the sound is that was last given to the output.
    pub fn place(&self) -> Duration {
        Duration::from_nanos(self.place.load(Ordering::Relaxed))
    }
}

/// `timestretch` at work on one stretch of a song.
struct Stretcher {
    session: StreamSession,
    channels: usize,
    /// The speed it was last told, and a count of what it was told, as it
    /// wants a number for each.
    speed: f32,
    told: u64,
    /// The speed it started at, and those since: from which frame it made on.
    /// Only the last matter, see `position`.
    first_speed: f64,
    speeds: VecDeque<(i64, f64)>,
    /// How many frames it has made since it started.
    made: i64,
    /// Half its window, in frames.
    half: i64,
    /// The song's frame that is its first. Below zero where the run-up begins
    /// before the song does: it hears silence there.
    origin: i64,
    /// How many frames it hears before its sound is used.
    run_up: f64,
    /// The first of that sound, as far as it is made, and how many frames of
    /// it there will be.
    opening: Vec<f32>,
    opens: usize,
    input: Vec<f32>,
}

impl Stretcher {
    fn new(rate: u32, channels: u16, speed: f32) -> Result<Self, SessionError> {
        let config = SessionConfig {
            source_sample_rate: rate,
            output_sample_rate: rate,
            channels: channels as usize,
            backend: Backend::Portable,
            source_access: SourceAccess::Seekable,
            parameters: parameters(speed)?,
            max_inflight_frames: 65_536,
            ..SessionConfig::default()
        };
        let session = PreparedSession::new(config)?.activate();
        let opens = ((BLEND + 2. * SHIFT) * rate as f64) as usize;
        Ok(Self {
            session,
            channels: channels as usize,
            speed,
            told: 0,
            first_speed: speed as f64,
            speeds: VecDeque::with_capacity(64),
            made: 0,
            // As `timestretch` has it.
            half: if rate < 64_000 { 2048 } else { 4096 },
            origin: 0,
            run_up: 0.,
            opening: Vec::with_capacity(opens * channels as usize),
            opens,
            input: Vec::with_capacity(16_384),
        })
    }

    fn set_speed(&mut self, speed: f32) -> Result<(), SessionError> {
        if speed != self.speed {
            self.told += 1;
            self.session.schedule(self.told, 0, parameters(speed)?)?;
            self.speed = speed;
            if self.made == 0 {
                self.first_speed = speed as f64;
            }
            // Of those that are older than half a window, the last one counts.
            let past = self.made - self.half;
            while self.speeds.len() > 1 && self.speeds[1].0 <= past {
                self.speeds.pop_front();
            }
            self.speeds.pop_back_if(|(from, _)| *from == self.made);
            self.speeds.push_back((self.made, speed as f64));
        }
        Ok(())
    }

    /// The song's frame that its next one comes from.
    fn at(&self) -> f64 {
        self.origin as f64 + self.position()
    }

    /// How far into what it hears its sound is.
    ///
    /// The session tells the place its window has come to, less what lies
    /// between that and the sound at the speed it started at. But a frame
    /// leaves the window half its length after it was reached, so a new speed
    /// is heard that much later, and from then on the distance is another.
    fn position(&self) -> f64 {
        let more = self.lately().map(|(frames, speed)| frames * (speed - self.first_speed)).sum::<f64>();
        self.session.position() - more
    }

    /// The speeds at which the next frames will be heard, up to half a window
    /// from here, and for how many frames each. After them it is the present one.
    fn lately(&self) -> impl Iterator<Item = (f64, f64)> {
        let mut from = self.made - self.half;
        let before = std::iter::once((i64::MIN, self.first_speed));
        let starts = before.chain(self.speeds.iter().copied());
        let ends = self.speeds.iter().map(|(from, _)| *from).chain([self.made]);
        starts.zip(ends).filter_map(move |((_, speed), end)| {
            let frames = end - from;
            (frames > 0).then(|| {
                from = end;
                (frames as f64, speed)
            })
        })
    }

    /// The fastest its next frames can be heard.
    fn fastest(&self) -> f64 {
        self.lately().fold(self.speed as f64, |most, (_, speed)| most.max(speed))
    }

    /// How many frames it will make until it is this much further in the song.
    fn takes(&self, further: f64) -> f64 {
        let (mut left, mut taken) = (further, 0.);
        for (frames, speed) in self.lately() {
            if frames * speed >= left {
                return taken + left / speed;
            }
            left -= frames * speed;
            taken += frames;
        }
        taken + left / self.speed as f64
    }

    /// Forget all it heard, and get ready to join at the song's frame `at`.
    fn start(&mut self, at: i64, run_up: usize) -> Result<(), SessionError> {
        self.session.seek(0)?;
        self.origin = at - run_up as i64;
        self.run_up = run_up as f64;
        // What was told before the jump may be gone with it.
        self.speed = f32::NAN;
        self.speeds.clear();
        self.made = 0;
        self.opening.clear();
        Ok(())
    }

    /// Do this share of the work there is before its sound joins in, from 0
    /// to 1: the run-up, and then the opening.
    fn prepare(&mut self, share: f64, raw: &mut Raw<impl rodio::Source>) -> Result<(), SessionError> {
        let run_up = self.run_up / self.speed as f64;
        let due = share * (run_up + self.opens as f64);
        let mut unheard = [0.; 2];
        while self.position() < self.run_up * (due / run_up).min(1.) {
            self.make(&mut unheard[..self.channels], raw)?;
        }
        let (made, due) = (self.opening.len(), (due - run_up).round().max(0.) as usize * self.channels);
        if due > made {
            let mut opening = std::mem::take(&mut self.opening);
            opening.resize(due, 0.);
            let result = self.make(&mut opening[made..], raw);
            self.opening = opening;
            result?;
        }
        Ok(())
    }

    /// Fill `out`, whole frames of it.
    fn make(&mut self, out: &mut [f32], raw: &mut Raw<impl rodio::Source>) -> Result<(), SessionError> {
        let mut made = 0;
        while made < out.len() {
            if self.session.output_ready() > 0 {
                let stamp = self.session.read_output(&mut out[made..])?;
                self.session.acknowledge(stamp.consumed(stamp.frames)?)?;
                made += stamp.frames * self.channels;
                self.made += stamp.frames as i64;
                continue;
            }
            match self.session.advance(1).status {
                ProcessStatus::NeedSource => {
                    let request = self.session.source_request().ok_or(SessionError::InvalidState)?;
                    let from = self.origin + request.start_frame as i64;
                    raw.copy(from, request.frames, &mut self.input);
                    self.session.supply(request, &self.input)?;
                }
                ProcessStatus::Priming | ProcessStatus::Progress => {}
                _ => return Err(self.session.fault().unwrap_or(SessionError::InvalidState)),
            }
            while self.session.next_applied().is_some() {}
        }
        Ok(())
    }
}

/// The song at this speed and at its own pitch.
fn parameters(speed: f32) -> Result<Parameters, SessionError> {
    Ok(Parameters {
        tempo: TempoRate::new(speed as f64)?,
        pitch: PitchRatio::UNITY,
        constraint: RatioConstraint::PreservePitch,
    })
}

/// A source, and what was read of it: a little that has been heard, and all
/// that has not. Frames are counted from the song's beginning, or from the
/// last jump in it.
struct Raw<S> {
    source: S,
    channels: usize,
    sound: VecDeque<f32>,
    /// The frame that is the first in `sound`.
    first: u64,
    /// Tells of the silence while the song was waited for, which is no part of it.
    wait: Option<Arc<Wait>>,
    /// How much silence there was in all by a frame that has yet to be heard.
    silences: VecDeque<(u64, Duration)>,
    silent: Duration,
    /// The source has nothing more.
    ended: bool,
}

impl<S: rodio::Source> Raw<S> {
    /// The frame after the last one read.
    fn end(&self) -> u64 {
        self.first + (self.sound.len() / self.channels) as u64
    }

    /// Read on until all before the frame `to` is here. False if the song
    /// ends sooner.
    fn read_to(&mut self, to: u64) -> bool {
        while self.end() < to {
            for channel in 0..self.channels {
                let sample = if self.ended { None } else { self.source.next() };
                match sample {
                    Some(sample) => self.sound.push_back(sample),
                    None if channel == 0 => {
                        self.ended = true;
                        return false;
                    }
                    None => {
                        self.ended = true;
                        self.sound.push_back(0.);
                    }
                }
            }
            let silent = self.wait.as_ref().map_or(Duration::ZERO, |wait| wait.silent());
            if silent != self.silent {
                self.silent = silent;
                self.silences.push_back((self.end(), silent));
            }
        }
        true
    }

    /// One sample, silence where the song has none.
    fn sample(&self, frame: i64, channel: usize) -> f32 {
        let place = (frame - self.first as i64) * self.channels as i64 + channel as i64;
        usize::try_from(place).ok().and_then(|place| self.sound.get(place)).copied().unwrap_or(0.)
    }

    /// Put `frames` from `from` on into `out`, for the stretcher: it refuses
    /// what is not a number.
    fn copy(&mut self, from: i64, frames: usize, out: &mut Vec<f32>) {
        let to = from + frames as i64;
        self.read_to(to.max(0) as u64);
        out.clear();
        for frame in from..to {
            out.extend((0..self.channels).map(|channel| {
                let sample = self.sample(frame, channel);
                if sample.is_finite() { sample } else { 0. }
            }));
        }
    }

    /// Put `frames` from `from` on into `out`, all channels as one.
    fn mono(&self, from: i64, frames: usize, out: &mut Vec<f32>) {
        let frame = |frame: i64| (0..self.channels).map(|channel| self.sample(frame, channel)).sum::<f32>();
        out.clear();
        out.extend((from..from + frames as i64).map(frame));
    }

    /// Let go of all before the frame `to`.
    fn forget(&mut self, to: u64) {
        let frames = to.min(self.end()).saturating_sub(self.first);
        self.sound.drain(..frames as usize * self.channels);
        self.first += frames;
    }
}

/// By how much to shift `moving`, the longer one, to have it agree with
/// `still` as well as it can. Half the room there is where nothing is better.
fn best_shift(still: &[f32], moving: &[f32], rate: f64) -> usize {
    let room = moving.len() - still.len();
    // All that matters for it is there at these rates.
    let (apart, step) = ((rate / 24_000.).max(1.) as usize, (rate / 48_000.).max(1.) as usize);
    let agree = |shift: usize| {
        let pairs = still.iter().zip(&moving[shift..]).step_by(apart);
        let (both, own) = pairs.fold((0., 1e-9), |(both, own), (a, b)| (both + a * b, own + b * b));
        both / own.sqrt()
    };
    let middle = (room / 2, agree(room / 2));
    let best = (0..=room).step_by(step).map(|shift| (shift, agree(shift)));
    best.fold(middle, |best, other| if other.1 > best.1 { other } else { best }).0
}

/// A source played at the speed its `Tempo` asks for, at its own pitch. It
/// comes after `Fit`, as `timestretch` takes no more than two channels, and
/// before the limiter, which catches what it makes louder.
pub(crate) struct Stretch<S> {
    raw: Raw<S>,
    tempo: Arc<Tempo>,
    rate: f64,
    stretcher: Option<Box<Stretcher>>,
    /// The frame at which stretched sound is to join in.
    joins: Option<u64>,
    stretching: bool,
    /// The next frame to be heard. A whole one, but while stretching.
    at: f64,
    /// Frames ready to be handed out, and how many samples of them have been.
    block: Vec<f32>,
    given: usize,
    /// Plain and stretched sound in mono, to compare them.
    mono: [Vec<f32>; 2],
    /// What the sound is multiplied by just now. `None` until the first frame.
    gain: Option<f32>,
    /// The place of the frame being handed out, and how far it is to the next.
    place: f64,
    step: f64,
    /// Where the last jump went, how much silence there has been since, and
    /// the place that was last told.
    jumped: Duration,
    silent: Duration,
    told: Duration,
}

impl<S: rodio::Source> Stretch<S> {
    pub fn new(source: S, tempo: Arc<Tempo>, wait: Option<Arc<Wait>>) -> Self {
        let channels = source.channels().get() as usize;
        let rate = source.sample_rate().get() as f64;
        let room = |secs: f64| (secs * rate) as usize + BLOCK;
        let raw = Raw {
            source,
            channels,
            sound: VecDeque::with_capacity(room(KEPT + AHEAD) * channels),
            first: 0,
            wait,
            silences: VecDeque::with_capacity(64),
            silent: Duration::ZERO,
            ended: false,
        };
        Self {
            raw,
            tempo,
            rate,
            stretcher: None,
            joins: None,
            stretching: false,
            at: 0.,
            block: Vec::with_capacity(room(BLEND + 2. * SHIFT) * channels),
            given: 0,
            mono: [(); 2].map(|()| Vec::with_capacity(room(BLEND + 2. * SHIFT))),
            gain: None,
            place: 0.,
            step: 1.,
            jumped: Duration::ZERO,
            silent: Duration::ZERO,
            told: Duration::ZERO,
        }
    }

    fn frames(&self, secs: f64) -> usize {
        (secs * self.rate) as usize
    }

    /// Make the next frames. False at the end.
    fn fill(&mut self) -> bool {
        // Zero, but for a seek that came in the middle of a frame.
        self.given %= self.raw.channels;
        let speed = self.tempo.speed();
        if speed == 1. {
            self.joins = None;
        }
        if (self.stretching || speed != 1.) && let Some(mut stretcher) = self.take_stretcher() {
            let made = if self.stretching { self.stretch(&mut stretcher, speed) } else { self.approach(&mut stretcher, speed) };
            match made {
                Ok(()) => self.stretcher = Some(stretcher),
                // The song goes on at its own speed.
                Err(error) => {
                    log::warn!("Cannot stretch the sound: {error}");
                    self.block.clear();
                    self.joins = None;
                    self.stretching = false;
                    self.at = self.at.round();
                }
            }
        }
        if self.block.is_empty() && !self.plain() {
            return false;
        }
        self.turn_down(speed);
        self.raw.forget((self.at as u64).saturating_sub(self.frames(KEPT) as u64));
        true
    }

    /// Bring the block in hand to the level that goes with this speed.
    fn turn_down(&mut self, speed: f32) {
        let down = 10f32.powf(-TURNED_DOWN / 20.);
        let goal = if speed == 1. { 1. } else { down };
        let step = (1. - down) / (GLIDE * self.rate as f32);
        // A song starts at its level; only a change of speed glides.
        let gain = self.gain.get_or_insert(goal);
        if *gain == 1. && goal == 1. {
            return;
        }
        for frame in self.block.chunks_mut(self.raw.channels) {
            *gain += (goal - *gain).clamp(-step, step);
            frame.iter_mut().for_each(|sample| *sample *= *gain);
        }
    }

    fn take_stretcher(&mut self) -> Option<Box<Stretcher>> {
        self.stretcher.take().or_else(|| self.tempo.ready.try_lock().ok()?.take())
    }

    /// Hand on the next frame as it is. False at the end.
    fn plain(&mut self) -> bool {
        let at = self.at as u64;
        if !self.raw.read_to(at + 1) {
            return false;
        }
        self.block.extend((0..self.raw.channels).map(|channel| self.raw.sample(at as i64, channel)));
        self.count(self.at + 1.);
        true
    }

    /// Get ready to pass into stretched sound, and do so when it is time.
    /// Until then no sound is made here.
    fn approach(&mut self, stretcher: &mut Stretcher, speed: f32) -> Result<(), SessionError> {
        let (at, wait) = (self.at as u64, self.frames(PLAIN_FIRST) as u64);
        // Room to pass into it, and out of it again.
        let room = (3. * self.frames(BLEND) as f64 * speed.max(1.) as f64) as u64;
        let joins = match self.joins {
            Some(joins) => joins,
            // As good as over.
            None if self.raw.ended && self.raw.end() < at + wait + room => return Ok(()),
            None => {
                let early = self.frames(SHIFT) as f64 * speed as f64;
                stretcher.start((at + wait) as i64 - early as i64, self.frames(RUN_UP))?;
                *self.joins.insert(at + wait)
            }
        };
        stretcher.set_speed(speed)?;
        stretcher.prepare(1. - (joins - at) as f64 / wait as f64, &mut self.raw)?;
        if at == joins {
            self.joins = None;
            if self.raw.read_to(at + room) {
                return self.enter(stretcher);
            }
        }
        Ok(())
    }

    /// Pass into stretched sound.
    fn enter(&mut self, stretcher: &mut Stretcher) -> Result<(), SessionError> {
        let (at, long, channels) = (self.at as u64, self.frames(BLEND), self.raw.channels);
        self.block.append(&mut stretcher.opening);

        let [plain, stretched] = &mut self.mono;
        self.raw.mono(at as i64, long, plain);
        stretched.clear();
        stretched.extend(self.block.chunks(channels).map(|frame| frame.iter().sum::<f32>()));
        self.block.drain(..best_shift(plain, stretched, self.rate) * channels);
        self.mix(at as i64, long, |done| 1. - done);
        self.count(stretcher.at());
        self.stretching = true;
        Ok(())
    }

    /// Make a block of stretched sound, or pass out of it.
    fn stretch(&mut self, stretcher: &mut Stretcher, speed: f32) -> Result<(), SessionError> {
        stretcher.set_speed(speed)?;
        let (long, shift) = (self.frames(BLEND), self.frames(SHIFT));
        if speed == 1. {
            return self.leave(stretcher, self.at.round() as i64, long);
        }
        let near = (long + 2 * shift + BLOCK) as f64 * stretcher.fastest();
        if !self.raw.read_to((self.at + near).ceil() as u64) {
            // The plain sound comes in so that both would be at the end at once.
            let end = self.raw.end();
            let left = stretcher.takes((end as f64 - self.at).max(0.)).round() as usize;
            return self.leave(stretcher, end as i64 - left as i64, long.min(left.saturating_sub(shift)));
        }
        self.block.resize(BLOCK * self.raw.channels, 0.);
        stretcher.make(&mut self.block, &mut self.raw)?;
        self.count(stretcher.at());
        Ok(())
    }

    /// Pass into plain sound from about the frame `plain` on, taking `long` frames.
    fn leave(&mut self, stretcher: &mut Stretcher, plain: i64, long: usize) -> Result<(), SessionError> {
        let shift = self.frames(SHIFT);
        let channels = self.raw.channels;
        self.block.resize(long * channels, 0.);
        stretcher.make(&mut self.block, &mut self.raw)?;

        let first = (plain - shift as i64).max(0);
        self.raw.read_to(first as u64 + (long + 2 * shift) as u64);
        let [unshifted, stretched] = &mut self.mono;
        self.raw.mono(first, long + 2 * shift, unshifted);
        stretched.clear();
        stretched.extend(self.block.chunks(channels).map(|frame| frame.iter().sum::<f32>()));
        let from = first + best_shift(stretched, unshifted, self.rate) as i64;
        self.mix(from, long, |done| done);
        self.count(((from as u64 + long as u64).min(self.raw.end())) as f64);
        self.stretching = false;
        Ok(())
    }

    /// Mix the plain sound from the frame `from` on into the first `long`
    /// frames of the block. `share` is its part, by how much of them is done.
    fn mix(&mut self, from: i64, long: usize, share: impl Fn(f32) -> f32) {
        for (i, frame) in self.block.chunks_mut(self.raw.channels).take(long).enumerate() {
            let share = share((i as f32 + 0.5) / long as f32);
            for (channel, sample) in frame.iter_mut().enumerate() {
                *sample += (self.raw.sample(from + i as i64, channel) - *sample) * share;
            }
        }
    }

    /// The block in hand ends at the song's frame `to`.
    fn count(&mut self, to: f64) {
        let frames = self.block.len() / self.raw.channels;
        (self.place, self.step) = (self.at, (to - self.at) / frames.max(1) as f64);
        self.at = to;
    }

    /// Tell how far into the song the sound is. That never goes back, though
    /// a silence is known of some 20 ms before it is heard.
    fn tell(&mut self) {
        while let Some((_, silent)) = self.raw.silences.pop_front_if(|(frame, _)| *frame as f64 <= self.place) {
            self.silent = silent;
        }
        let since = Duration::from_nanos((self.place * 1e9 / self.rate) as u64);
        self.told = self.told.max((self.jumped + since).saturating_sub(self.silent));
        self.tempo.place.store(self.told.as_nanos() as u64, Ordering::Relaxed);
    }
}

impl<S: rodio::Source> Iterator for Stretch<S> {
    type Item = rodio::Sample;

    fn next(&mut self) -> Option<Self::Item> {
        if self.block.is_empty() && !self.fill() {
            return None;
        }
        let sample = self.block[self.given];
        self.given += 1;
        if self.given.is_multiple_of(self.raw.channels) {
            self.place += self.step;
            self.tell();
        }
        if self.given == self.block.len() {
            self.block.clear();
            self.given = 0;
        }
        Some(sample)
    }
}

impl<S: rodio::Source> rodio::Source for Stretch<S> {
    /// The source's own, where nothing has been read ahead of what is heard.
    fn current_span_len(&self) -> Option<usize> {
        let waiting = self.block.len().saturating_sub(self.given);
        let ahead = (self.raw.end().saturating_sub(self.at as u64)) as usize;
        if self.stretching {
            return Some(waiting + SPAN * self.raw.channels);
        }
        if ahead > 0 || waiting > 0 {
            return Some(waiting + ahead * self.raw.channels);
        }
        self.raw.source.current_span_len()
    }

    fn channels(&self) -> rodio::ChannelCount {
        self.raw.source.channels()
    }

    fn sample_rate(&self) -> rodio::SampleRate {
        self.raw.source.sample_rate()
    }

    fn total_duration(&self) -> Option<Duration> {
        self.raw.source.total_duration()
    }

    fn try_seek(&mut self, pos: Duration) -> Result<(), rodio::source::SeekError> {
        self.raw.source.try_seek(pos)?;
        self.raw.sound.clear();
        self.raw.first = 0;
        self.raw.silences.clear();
        self.raw.silent = Duration::ZERO;
        self.raw.ended = false;
        // rodio may seek in the middle of a frame. What is left of it goes, but
        // `given` stays, so that the next sample is for the channel whose turn it is.
        self.block.clear();
        self.joins = None;
        self.stretching = false;
        self.at = 0.;
        self.place = 0.;
        (self.jumped, self.silent, self.told) = (pos, Duration::ZERO, pos);
        self.tempo.place.store(pos.as_nanos() as u64, Ordering::Relaxed);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rodio::Source as _;
    use rodio::buffer::SamplesBuffer;
    use std::num::NonZero;

    const RATE: u32 = 48_000;
    const SPEEDS: [f32; 7] = [0.5, 0.75, 0.95, 1.05, 1.25, 1.5, 2.];

    fn buffer(rate: u32, channels: u16, samples: Vec<f32>) -> SamplesBuffer {
        SamplesBuffer::new(NonZero::new(channels).unwrap(), NonZero::new(rate).unwrap(), samples)
    }

    /// What a stretched song is multiplied by.
    const DOWN: f32 = 0.708;

    /// A tone at half volume, the same on every channel.
    fn tone(hz: f64, rate: u32, channels: u16, secs: f64) -> SamplesBuffer {
        let sample = |i: usize| 0.5 * (std::f64::consts::TAU * hz * i as f64 / rate as f64).sin() as f32;
        let frames = (secs * rate as f64).round() as usize;
        buffer(rate, channels, (0..frames).flat_map(|i| std::iter::repeat_n(sample(i), channels as usize)).collect())
    }

    fn stage(source: SamplesBuffer, speed: f32) -> (Stretch<SamplesBuffer>, Arc<Tempo>) {
        let tempo = Arc::new(Tempo::new(source.sample_rate().get(), source.channels().get(), speed));
        (Stretch::new(source, tempo.clone(), None), tempo)
    }

    /// How long this much of a song takes at this speed, but for the shifts
    /// where it begins and ends: 5 ms each at most.
    fn lasts(secs: f64, speed: f32) -> f64 {
        PLAIN_FIRST + (secs - PLAIN_FIRST) / speed as f64
    }

    fn left(sound: &[f32]) -> Vec<f32> {
        sound.iter().step_by(2).copied().collect()
    }

    /// The pitch of a mono tone, by how often it rises through zero.
    fn pitch(sound: &[f32], rate: u32) -> f64 {
        let rises = sound.windows(2).enumerate().filter(|(_, pair)| pair[0] <= 0. && pair[1] > 0.);
        let rises: Vec<f64> = rises.map(|(i, pair)| i as f64 + (-pair[0] / (pair[1] - pair[0])) as f64).collect();
        (rises.len() - 1) as f64 * rate as f64 / (rises[rises.len() - 1] - rises[0])
    }

    /// The loudest sample in every hundredth of a second.
    fn peaks(sound: &[f32], rate: u32) -> Vec<f32> {
        let long = rate as usize / 100;
        sound.chunks_exact(long).map(|part| part.iter().fold(0f32, |most, x| most.max(x.abs()))).collect()
    }

    /// The longest step from one sample to the next.
    fn longest_step(sound: &[f32]) -> f32 {
        sound.windows(2).fold(0f32, |most, pair| most.max((pair[1] - pair[0]).abs()))
    }

    #[test]
    fn at_normal_speed_every_sample_is_as_it_was() {
        for channels in [1, 2, 6] {
            let song = tone(440., RATE, channels, 0.5);
            let plain: Vec<f32> = song.clone().collect();
            let (stage, tempo) = stage(song, 1.);
            assert!(stage.eq(plain), "{channels} channels");
            assert_eq!(tempo.place(), Duration::from_millis(500));
        }
    }

    #[test]
    fn the_pitch_stays_the_length_changes_and_no_gap_opens() {
        for rate in [44_100, 48_000, 96_000] {
            for speed in SPEEDS {
                for hz in [110., 440., 3_000.] {
                    let (stage, tempo) = stage(tone(hz, rate, 2, 2.), speed);
                    let sound = left(&stage.collect::<Vec<_>>());
                    let about = format!("{hz} Hz at {speed} times the speed and {rate} Hz");
                    let secs = sound.len() as f64 / rate as f64;
                    assert!((secs - lasts(2., speed)).abs() < 0.0105, "{about}: {secs} s long");
                    let heard = pitch(&sound, rate);
                    assert!((heard - hz).abs() < hz * 0.003, "{about}: {heard} Hz");
                    let peaks = peaks(&sound, rate);
                    let least = peaks.iter().copied().fold(1f32, f32::min);
                    let most = peaks.iter().copied().fold(0f32, f32::max);
                    assert!(least > 0.35 * DOWN && most < 0.65 * DOWN, "{about}: from {least} to {most}, {peaks:.2?}");
                    assert_eq!(tempo.place().as_millis(), 2_000, "{about}");
                }
            }
        }
    }

    #[test]
    fn a_change_of_speed_makes_no_click() {
        let hz = 440.;
        let (mut stage, tempo) = stage(tone(hz, RATE, 2, 12.), 1.);
        let mut sound = Vec::new();
        for speed in [1.5, 1.55, 2., 0.5, 1., 0.75, 1., 1.05, 1.] {
            sound.extend(stage.by_ref().take(RATE as usize / 2 * 2));
            tempo.set_speed(speed);
        }
        sound.extend(stage.by_ref().take(RATE as usize));
        let sound = left(&sound);
        let natural = 0.5 * (std::f64::consts::TAU * hz / RATE as f64) as f32;
        assert!(longest_step(&sound) < natural * 1.3, "{} to {natural}", longest_step(&sound));
        let least = peaks(&sound, RATE).into_iter().fold(1f32, f32::min);
        assert!(least > 0.35 * DOWN, "{least}");
    }

    #[test]
    fn it_is_turned_down_only_while_it_is_stretched() {
        let (mut stage, tempo) = stage(tone(440., RATE, 2, 12.), 1.);
        let mut level = |speed: f32| {
            tempo.set_speed(speed);
            // Past the glide, and the time until stretched sound joins in.
            stage.by_ref().take(RATE as usize / 2).for_each(drop);
            peaks(&left(&stage.by_ref().take(RATE as usize).collect::<Vec<_>>()), RATE).into_iter().fold(0f32, f32::max)
        };
        for (speed, wanted) in [(1., 0.5), (1.5, 0.5 * DOWN), (0.5, 0.5 * DOWN), (1., 0.5)] {
            let got = level(speed);
            assert!((got - wanted).abs() < 0.01, "at {speed}: {got}, not {wanted}");
        }
        // Back at 1.0 every sample is as it was again.
        let place = (tempo.place().as_secs_f64() * RATE as f64).round() as usize;
        let song: Vec<f32> = tone(440., RATE, 2, 12.).skip(place * 2).take(10_000).collect();
        assert!(stage.take(10_000).eq(song));
    }

    /// Ticks half a second apart. When one is heard, the place is that tick's,
    /// also once the speed has changed on the way.
    #[test]
    fn the_place_told_is_that_of_the_sound() {
        let ticking = |i: usize| {
            let since = i % (RATE as usize / 2);
            let loud = if (12_000..12_240).contains(&since) { 0.8 } else { 0. };
            loud * (std::f32::consts::TAU * 2_000. * since as f32 / RATE as f32).sin()
        };
        let song = buffer(RATE, 2, (0..RATE as usize * 6).flat_map(|i| [ticking(i); 2]).collect());
        let steady = SPEEDS.map(|speed| vec![speed]);
        let changing = [vec![1.05, 2.], vec![0.5, 2.], vec![2., 0.5], vec![1.2, 1.3, 1.4, 1.5], vec![0.5, 1., 2.], vec![2., 1., 0.5, 0.75]];
        for speeds in steady.into_iter().chain(changing) {
            let (mut stage, tempo) = stage(song.clone(), speeds[0]);
            // Each a little more than a second after the one before.
            let mut next = speeds.iter().enumerate().skip(1).peekable();
            // For each tick the middle of its sound, by how loud it is.
            let mut ticks = [(0f64, 0f64); 12];
            while let Some(sample) = stage.next() {
                let _ = stage.next();
                let at = tempo.place().as_secs_f64();
                if let Some((_, speed)) = next.next_if(|(n, _)| at > *n as f64 * 1.05) {
                    tempo.set_speed(*speed);
                }
                let tick = &mut ticks[((at * 2.) as usize).min(11)];
                let power = (sample * sample) as f64;
                *tick = (tick.0 + power, tick.1 + power * at);
            }
            for (n, (power, sum)) in ticks.into_iter().enumerate() {
                let off = sum / power - (n as f64 / 2. + 0.2525);
                assert!(off.abs() < 0.004, "tick {n} at the speeds {speeds:?} is {:.1} ms off", off * 1e3);
            }
        }
    }

    #[test]
    fn a_song_ends_cleanly_when_its_speed_has_changed() {
        for (from, to) in [(2., 0.5), (0.5, 2.), (1.5, 1.)] {
            // Long before the end, and when the end is nearly heard.
            for change in [1_000, 1_800, 1_900, 1_950, 1_980] {
                let (mut stage, tempo) = stage(tone(440., RATE, 2, 2.), from);
                let mut sound = Vec::new();
                while let Some(sample) = stage.next() {
                    sound.push(sample);
                    if tempo.place().as_millis() == change {
                        tempo.set_speed(to);
                    }
                }
                let about = format!("from {from} to {to} at {change} ms");
                let peaks = peaks(&left(&sound), RATE);
                assert!(peaks.iter().all(|peak| *peak > 0.35 * DOWN), "{about}: {peaks:.2?}");
                assert_eq!(tempo.place().as_millis(), 2_000, "{about}");
                // The old speed is still heard for half a window, but where the song passes into plain sound.
                let (change, late) = (change as f64 / 1e3, if to == 1. { 0. } else { 2048. / RATE as f64 });
                let late = late.min((2. - change) / from as f64);
                let wanted = lasts(change, from) + late + (2. - change - late * from as f64) / to as f64;
                let secs = sound.len() as f64 / 2. / RATE as f64;
                assert!((secs - wanted).abs() < 0.03, "{about}: {secs} s, not {wanted}");
            }
        }
    }

    #[test]
    fn a_seek_starts_afresh_from_there() {
        // Left and right differ, so that they cannot trade places unseen.
        let sample = |i: usize| (std::f32::consts::TAU * 440. * i as f32 / RATE as f32).sin();
        let song = buffer(RATE, 2, (0..RATE as usize * 3).flat_map(|i| [0.6 * sample(i), 0.2 * sample(i)]).collect());
        // In the middle of a frame as well, and once the end has been read.
        for heard in [0, 1, 2_001, 4_800, 191_000, 192_000 * 2] {
            let (mut stage, tempo) = stage(song.clone(), 1.5);
            let heard = stage.by_ref().take(heard).count();
            stage.try_seek(Duration::from_secs(1)).unwrap();
            assert_eq!(tempo.place(), Duration::from_secs(1));
            let mut sound: Vec<f32> = stage.by_ref().collect();
            if heard % 2 == 1 {
                sound.remove(0);
            }
            assert_eq!(tempo.place().as_millis(), 3_000);
            let secs = sound.len() as f64 / 2. / RATE as f64;
            assert!((secs - lasts(2., 1.5)).abs() < 0.0105, "after {heard}: {secs} s");
            for (channel, level) in [(0, 0.6 * DOWN), (1, 0.2 * DOWN)] {
                let side: Vec<f32> = sound[channel..].iter().step_by(2).copied().collect();
                let peaks = peaks(&side, RATE);
                assert!(peaks.iter().all(|peak| (level * 0.7..level * 1.3).contains(peak)), "after {heard}: {peaks:.2?}");
            }
        }
    }

    #[test]
    fn a_song_shorter_than_what_is_read_ahead_is_heard() {
        for millis in [1, 50, 119, 121, 200] {
            let secs = millis as f64 / 1e3;
            let (stage, tempo) = stage(tone(440., RATE, 2, secs), 2.);
            let long = stage.count() as f64 / 2. / RATE as f64;
            assert!(long >= secs / 2. - 0.0105 && long <= secs + 0.001, "{millis} ms: {long}");
            assert_eq!(tempo.place().as_millis(), millis as u128);
        }
        assert_eq!(stage(buffer(RATE, 2, Vec::new()), 2.).0.count(), 0);
    }

    #[test]
    fn what_is_not_a_number_does_not_stop_it() {
        let mut sound: Vec<f32> = tone(440., RATE, 2, 2.).collect();
        sound[RATE as usize] = f32::NAN;
        sound[RATE as usize + 101] = f32::INFINITY;
        let (stage, _) = stage(buffer(RATE, 2, sound), 1.5);
        let heard: Vec<f32> = stage.collect();
        assert!((heard.len() as f64 / 2. / RATE as f64 - lasts(2., 1.5)).abs() < 0.0105);
        assert!(heard.iter().all(|sample| sample.is_finite()));
    }

    #[test]
    fn a_span_is_whole_frames_and_never_none_too_soon() {
        for speed in [1., 1.5] {
            let (mut stage, tempo) = stage(tone(440., RATE, 2, 0.5), speed);
            let mut given = 0;
            loop {
                let span = stage.current_span_len();
                if stage.next().is_none() {
                    break;
                }
                assert!(span.is_none_or(|span| span > 0 && (span + given).is_multiple_of(2)), "{span:?} after {given}");
                given += 1;
                if given == 20_001 {
                    tempo.set_speed(1.);
                }
            }
        }
    }

    #[test]
    fn surround_and_low_rates_stay_as_they_are() {
        assert!(can_keep(44_100, 2) && can_keep(192_000, 1));
        assert!(!can_keep(48_000, 6) && !can_keep(8_000, 2) && !can_keep(384_000, 2));
        let song = tone(440., RATE, 6, 0.2);
        assert!(stage(song.clone(), 1.5).0.eq(song));
    }
}
