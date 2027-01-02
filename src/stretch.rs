//! Playing a song faster or slower at its own pitch, and in another key.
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
//! Plain sound is in the song's own key, and in another one it would be heard
//! as wrong notes wherever a song begins and ends. So there it is stretched
//! from the first frame to the last. What the stretcher hears before the one
//! and after the other is the song mirrored there: next to silence it would go
//! down, and a wave that is not at zero just there would click, as it seldom is
//! where songs join and after a jump. The waves of two songs would not meet any
//! more then, and both would be quiet for an instant. So where one joins another
//! without a gap, the stretcher does not hear the end of the first at all: it
//! goes over to the second and plays on, as if the two were one (see `Left`).
//! If the key is changed too late for that, the first ends in plain sound and the
//! second goes on in it, to pass into the other key as on the way in a song.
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
/// The run-up where a song begins in another key, in seconds. It is shorter,
/// as all of it is worked out at once.
const SHORT_RUN_UP: f64 = 0.05;
/// How long a song in another key takes to come up where it begins, and to go
/// down where it ends, in seconds.
const EDGE: f64 = 0.003;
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

/// How far the key can be moved, up or down, in semitones.
pub const KEY_MOST: f32 = 6.;

/// A key as it can be set: in half semitones, and none that is out of range.
/// What is not a number is the song's own.
pub fn tidy_key(semitones: f32) -> f32 {
    // Added to 0 so that there is no -0.
    if semitones.is_nan() { 0. } else { (semitones.clamp(-KEY_MOST, KEY_MOST) * 2.).round() / 2. + 0. }
}

/// How far the key is really moved at this speed, where it is set to so many
/// semitones. The stretcher goes down no further than two octaves, where a
/// higher speed counts as well, and sounds wrong where it has to make a song
/// more than five times as long, which a higher key counts for. So all of it
/// is there from 0.29 to 2.8 times the speed, and at four times only the keys
/// above a song's own.
pub fn key_at(speed: f32, semitones: f32) -> f32 {
    let down = ((speed / FASTEST).log2() * 24.).ceil() / 2.;
    let up = ((speed * 5.).log2() * 24.).floor() / 2.;
    tidy_key(tidy_key(semitones).clamp(down.min(0.), up.max(0.)))
}

/// Whether sound of this rate and these channels can keep its pitch at another
/// speed, and change its key.
pub fn can_keep(rate: u32, channels: u16) -> bool {
    (32_000..=192_000).contains(&rate) && (1..=2).contains(&channels)
}

/// What the player and one song's `Stretch` tell each other, in a way that
/// the audio thread never waits.
pub struct Tempo {
    rate: u32,
    channels: u16,
    /// The speed and the key asked for, as bits.
    speed: AtomicU32,
    key: AtomicU32,
    /// How far into the song the sound is, in nanoseconds.
    place: AtomicU64,
    /// The stretcher, from when it is first needed until the stage takes it.
    /// Making one takes milliseconds, so the player does that.
    ready: Mutex<Option<Box<Stretcher>>>,
    made: AtomicBool,
    /// Shared with the stage of the song behind this one, if that is to join it.
    left: Arc<Mutex<Left>>,
}

/// What a song in another key leaves to the one that joins it: its stretcher,
/// which has yet to hear what comes next, and the end of the song, which has
/// yet to be heard from it. That is about a tenth of a second, and it counts as
/// the next song's, whose place stands at zero meanwhile.
#[derive(Default)]
struct Left {
    /// `None` where it leaves nothing.
    stretcher: Option<Box<Stretcher>>,
    sound: VecDeque<f32>,
    /// As in `Raw` and `Stretch`.
    first: u64,
    at: f64,
    gain: Option<f32>,
    /// How the song ended that leaves no stretcher.
    end: End,
}

#[derive(Clone, Copy, Default, PartialEq)]
enum End {
    /// It is not over, or had no sound.
    #[default]
    None,
    /// In plain sound, at its full level.
    Plain,
    /// It went down to silence.
    Down,
}

impl Tempo {
    /// For a song made ready in this rate and these channels, at this speed
    /// and so many semitones from its own key.
    pub fn new(rate: u32, channels: u16, speed: f32, key: f32) -> Self {
        let tempo = Self {
            rate,
            channels,
            speed: AtomicU32::new(1f32.to_bits()),
            key: AtomicU32::new(0f32.to_bits()),
            place: AtomicU64::new(0),
            ready: Mutex::new(None),
            made: AtomicBool::new(false),
            left: crate::player::to_leave(Left::default()),
        };
        tempo.set(speed, key);
        tempo
    }

    /// Change the speed and the key. A song that cannot be stretched stays as
    /// it is. Not for the audio thread, as it may take milliseconds.
    pub fn set(&self, speed: f32, key: f32) {
        let can = can_keep(self.rate, self.channels);
        // A slider's steps do not always add up to 1.0 exactly.
        let normal = (speed - 1.).abs() < 0.001 || !can;
        let speed = if normal { 1. } else { speed.clamp(SLOWEST, FASTEST) };
        let key = if can { key_at(speed, key) } else { 0. };
        if (speed != 1. || key != 0.) && !self.made.swap(true, Ordering::Relaxed) {
            match Stretcher::new(self.rate, self.channels, speed, key) {
                Ok(stretcher) => {
                    if let Ok(mut ready) = self.ready.lock() {
                        *ready = Some(Box::new(stretcher));
                    }
                }
                Err(error) => log::warn!("Cannot change the speed or the key: {error}"),
            }
        }
        self.speed.store(speed.to_bits(), Ordering::Relaxed);
        self.key.store(key.to_bits(), Ordering::Relaxed);
    }

    fn speed(&self) -> f32 {
        f32::from_bits(self.speed.load(Ordering::Relaxed))
    }

    fn key(&self) -> f32 {
        f32::from_bits(self.key.load(Ordering::Relaxed))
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
    /// The speed and the key it was last told, and a count of what it was
    /// told, as it wants a number for each.
    speed: f32,
    key: f32,
    told: u64,
    /// What the key makes of a frequency. It stretches a song by that much
    /// more, and then plays it that much faster.
    pitch: f64,
    /// How far it got in the song with each frame it stretched, at first and
    /// since: from which frame on. Only the last matter, see `position`.
    first_pace: f64,
    paces: VecDeque<(f64, f64)>,
    /// How many frames it has stretched since it started.
    made: f64,
    /// Half its window, in frames.
    half: f64,
    /// The song's frame that is its first. Below zero where the run-up begins
    /// before the song does: see `Raw::copy` for what it hears there.
    origin: i64,
    /// How many frames it hears before its sound is used.
    run_up: f64,
    /// The first of that sound, as far as it is made, and how many frames of
    /// it there will be.
    opening: Vec<f32>,
    opens: usize,
    input: Vec<f32>,
    /// It has heard something after the song's end.
    past: bool,
}

impl Stretcher {
    fn new(rate: u32, channels: u16, speed: f32, key: f32) -> Result<Self, SessionError> {
        let config = SessionConfig {
            source_sample_rate: rate,
            output_sample_rate: rate,
            channels: channels as usize,
            backend: Backend::Portable,
            source_access: SourceAccess::Seekable,
            parameters: parameters(speed, key)?,
            max_inflight_frames: 65_536,
            ..SessionConfig::default()
        };
        let session = PreparedSession::new(config)?.activate();
        let opens = ((BLEND + 2. * SHIFT) * rate as f64) as usize;
        Ok(Self {
            session,
            channels: channels as usize,
            speed,
            key,
            told: 0,
            pitch: 1.,
            first_pace: speed as f64,
            paces: VecDeque::with_capacity(64),
            made: 0.,
            // As `timestretch` has it.
            half: if rate < 64_000 { 2048. } else { 4096. },
            origin: 0,
            run_up: 0.,
            opening: Vec::with_capacity(opens * channels as usize),
            opens,
            input: Vec::with_capacity(16_384),
            past: false,
        })
    }

    fn set(&mut self, speed: f32, key: f32) -> Result<(), SessionError> {
        if speed != self.speed || key != self.key {
            self.told += 1;
            let parameters = parameters(speed, key)?;
            self.pitch = parameters.pitch.get();
            let pace = speed as f64 / self.pitch;
            self.session.schedule(self.told, 0, parameters)?;
            (self.speed, self.key) = (speed, key);
            if self.made == 0. {
                self.first_pace = pace;
            }
            // Of those that are older than half a window, the last one counts.
            let past = self.made - self.half;
            while self.paces.len() > 1 && self.paces[1].0 <= past {
                self.paces.pop_front();
            }
            self.paces.pop_back_if(|(from, _)| *from == self.made);
            self.paces.push_back((self.made, pace));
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
    /// between that and the sound at the speed and in the key it started in.
    /// But a frame leaves the window half its length after it was reached, so
    /// a new speed is heard that much later, and from then on the distance is
    /// another. So it is after a change of key, as that changes the pace.
    fn position(&self) -> f64 {
        let first = self.first_pace * self.pitch;
        let more = self.lately().map(|(frames, speed)| frames * (speed - first)).sum::<f64>();
        self.session.position() - more
    }

    /// The speeds at which the next frames will be heard, up to half a window
    /// from here, and for how many frames each. After them it is the present one.
    fn lately(&self) -> impl Iterator<Item = (f64, f64)> {
        let mut from = self.made - self.half;
        let before = std::iter::once((f64::NEG_INFINITY, self.first_pace));
        let starts = before.chain(self.paces.iter().copied());
        let ends = self.paces.iter().map(|(from, _)| *from).chain([self.made]);
        starts.zip(ends).filter_map(move |((_, pace), end)| {
            let frames = end - from;
            (frames > 0.).then(|| {
                from = end;
                (frames / self.pitch, pace * self.pitch)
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
        self.paces.clear();
        self.made = 0.;
        self.past = false;
        self.opening.clear();
        Ok(())
    }

    /// Do this share of the work there is before its sound joins in, from 0
    /// to 1: the run-up, and then the opening.
    fn prepare(&mut self, share: f64, raw: &mut Raw<impl rodio::Source>) -> Result<(), SessionError> {
        let run_up = self.run_up / self.speed as f64;
        let due = share * (run_up + self.opens as f64);
        self.run_to(self.run_up * (due / run_up).min(1.), raw)?;
        let (made, due) = (self.opening.len(), (due - run_up).round().max(0.) as usize * self.channels);
        if due > made {
            let mut opening = std::mem::take(&mut self.opening);
            opening.resize(due, 0.);
            let result = self.make(&mut opening[made..], false, raw);
            self.opening = opening;
            result?;
        }
        Ok(())
    }

    /// Go on without being heard until it is so far into what it hears.
    fn run_to(&mut self, to: f64, raw: &mut Raw<impl rodio::Source>) -> Result<(), SessionError> {
        let mut unheard = [0.; 2];
        while self.position() < to {
            self.make(&mut unheard[..self.channels], false, raw)?;
        }
        Ok(())
    }

    /// Fill `out`, whole frames of it, and give how many samples that are. Fewer
    /// only if it is `joined`: then it stops where it would hear the song's end.
    fn make(&mut self, out: &mut [f32], joined: bool, raw: &mut Raw<impl rodio::Source>) -> Result<usize, SessionError> {
        let mut made = 0;
        while made < out.len() {
            if self.session.output_ready() > 0 {
                let stamp = self.session.read_output(&mut out[made..])?;
                self.session.acknowledge(stamp.consumed(stamp.frames)?)?;
                made += stamp.frames * self.channels;
                self.made += stamp.frames as f64 * self.pitch;
                continue;
            }
            match self.session.advance(1).status {
                ProcessStatus::NeedSource => {
                    let request = self.session.source_request().ok_or(SessionError::InvalidState)?;
                    let from = self.origin + request.start_frame as i64;
                    let past = !raw.read_to((from + request.frames as i64).max(0) as u64);
                    if past && joined {
                        return Ok(made);
                    }
                    self.past |= past;
                    raw.copy(from, request.frames, self.key != 0., &mut self.input);
                    self.session.supply(request, &self.input)?;
                }
                ProcessStatus::Priming | ProcessStatus::Progress => {}
                _ => return Err(self.session.fault().unwrap_or(SessionError::InvalidState)),
            }
            while self.session.next_applied().is_some() {}
        }
        Ok(made)
    }
}

/// The song at this speed, and so many semitones from its own key. The crate
/// does not meet both to the last digit. At another speed it is the speed that
/// is a little off, as a wrong pitch is heard sooner. In another key alone it is
/// the pitch, by a thirtieth of a semitone at most, and the song stays as long
/// as it is.
fn parameters(speed: f32, key: f32) -> Result<Parameters, SessionError> {
    Ok(Parameters {
        tempo: TempoRate::new(speed as f64)?,
        pitch: PitchRatio::from_semitones(key as f64)?,
        constraint: match speed == 1. && key != 0. {
            true => RatioConstraint::PreserveDuration,
            false => RatioConstraint::PreservePitch,
        },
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
    /// what is not a number. After its end the song is mirrored, as its key can
    /// still be changed when that has been heard. Before its beginning it is
    /// silence, or `mirrored` as well.
    fn copy(&mut self, from: i64, frames: usize, mirrored: bool, out: &mut Vec<f32>) {
        let to = from + frames as i64;
        self.read_to(if mirrored { to.max(-from) } else { to.max(0) } as u64);
        let end = self.end() as i64;
        out.clear();
        for mut frame in from..to {
            if mirrored && frame < 0 {
                frame = -1 - frame;
            }
            if frame >= end && end > 0 {
                // A very short one goes back and forth.
                frame %= 2 * end;
                frame = frame.min(2 * end - 1 - frame);
            }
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

/// A source played at the speed its `Tempo` asks for, and in that key. It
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
    /// How many frames are left of a song that is about to go down at its end.
    /// They are only counted from there, as a new speed or key would else cut
    /// it off in the middle of that.
    last: Option<usize>,
    /// It went down at its end.
    down: bool,
    /// What the song before leaves, if this one is to join it. Looked at once.
    before: Option<Arc<Mutex<Left>>>,
    /// The frame this song begins with: not the first where it joined another.
    begins: f64,
    /// How the song before ended.
    after: End,
    /// The stretcher is to go on in the next song.
    goes_on: bool,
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
            last: None,
            down: false,
            before: None,
            begins: 0.,
            after: End::None,
            goes_on: false,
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

    /// Join the song of this `Tempo`, which is to be heard right before.
    pub fn joining(self, before: &Tempo) -> Self {
        Self { before: Some(before.left.clone()), ..self }
    }

    fn frames(&self, secs: f64) -> usize {
        (secs * self.rate) as usize
    }

    /// Make the next frames. False at the end.
    fn fill(&mut self) -> bool {
        // Zero, but for a seek that came in the middle of a frame.
        self.given %= self.raw.channels;
        if let Some(before) = self.before.take() {
            self.go_on_from(&before);
        }
        let (speed, key) = (self.tempo.speed(), self.tempo.key());
        let plain = speed == 1. && key == 0.;
        if plain {
            self.joins = None;
        }
        if (self.stretching || !plain) && let Some(mut stretcher) = self.take_stretcher() {
            let made = if self.stretching {
                self.stretch(&mut stretcher, speed, key)
            } else if key != 0. && self.at == 0. && self.after != End::Plain {
                self.begin(&mut stretcher, speed, key)
            } else {
                self.approach(&mut stretcher, speed, key)
            };
            match made {
                Ok(()) => self.stretcher = Some(stretcher),
                // The song goes on as it is.
                Err(error) => {
                    log::warn!("Cannot stretch the sound: {error}");
                    self.block.clear();
                    self.joins = None;
                    self.stretching = false;
                    self.last = None;
                    self.at = self.at.round();
                }
            }
        }
        if self.block.is_empty() && !self.goes_on && !self.plain() {
            self.tell_end();
            return false;
        }
        self.turn_down(plain);
        self.raw.forget((self.at as u64).saturating_sub(self.frames(KEPT) as u64));
        if std::mem::take(&mut self.goes_on) {
            self.leave_to_next();
        }
        if self.block.is_empty() {
            // With no frame to hand out its end is told here.
            self.place = self.at;
            self.tell();
            return false;
        }
        true
    }

    /// Leave what there is to the song that joins this one, which is over with
    /// the block in hand.
    fn leave_to_next(&mut self) {
        let (at, end) = (self.at, self.raw.end() as f64);
        self.at = self.place;
        self.count(end);
        self.stretching = false;
        // Nobody else has it just now: the next song looks after this one is over.
        if let Ok(mut left) = self.tempo.left.try_lock() {
            (left.first, left.at, left.gain) = (self.raw.first, at, self.gain);
            left.stretcher = self.stretcher.take();
            std::mem::swap(&mut left.sound, &mut self.raw.sound);
        }
    }

    /// Tell the song that joins this one how it ended.
    fn tell_end(&self) {
        if let Ok(mut left) = self.tempo.left.try_lock() {
            left.gain = self.gain;
            left.end = match self.down {
                true => End::Down,
                false if self.at > 0. => End::Plain,
                false => End::None,
            };
        }
    }

    /// Go on with what the song before has left.
    fn go_on_from(&mut self, before: &Mutex<Left>) {
        let Ok(mut left) = before.try_lock() else { return };
        let Some(stretcher) = left.stretcher.take() else {
            (self.after, self.gain) = (left.end, left.gain);
            return;
        };
        self.stretcher = Some(stretcher);
        self.stretching = true;
        (self.raw.first, self.at, self.gain) = (left.first, left.at, left.gain);
        std::mem::swap(&mut left.sound, &mut self.raw.sound);
        self.begins = self.raw.end() as f64;
    }

    /// Bring the block in hand to the level of plain sound, or of stretched.
    fn turn_down(&mut self, plain: bool) {
        let down = 10f32.powf(-TURNED_DOWN / 20.);
        let goal = if plain { 1. } else { down };
        let step = (1. - down) / (GLIDE * self.rate as f32);
        // A song starts at its level; only a change on the way glides.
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
        // After a song that went down it comes up.
        let level = match self.after {
            End::Down => ((at + 1) as f32 / self.frames(EDGE) as f32).min(1.),
            _ => 1.,
        };
        self.block.extend((0..self.raw.channels).map(|channel| self.raw.sample(at as i64, channel) * level));
        self.count(self.at + 1.);
        true
    }

    /// Begin in another key with the first frame, from a song's beginning or
    /// from where a jump went.
    fn begin(&mut self, stretcher: &mut Stretcher, speed: f32, key: f32) -> Result<(), SessionError> {
        if !self.raw.read_to(1) {
            return Ok(());
        }
        stretcher.start(0, self.frames(SHORT_RUN_UP))?;
        stretcher.set(speed, key)?;
        stretcher.run_to(stretcher.run_up, &mut self.raw)?;
        self.stretching = true;
        self.stretch(stretcher, speed, key)?;
        let (edge, channels) = (self.frames(EDGE).min(BLOCK) as f32, self.raw.channels);
        for (i, frame) in self.block.chunks_mut(channels).enumerate() {
            frame.iter_mut().for_each(|sample| *sample *= (i as f32 / edge).min(1.));
        }
        Ok(())
    }

    /// Get ready to pass into stretched sound, and do so when it is time.
    /// Until then no sound is made here.
    fn approach(&mut self, stretcher: &mut Stretcher, speed: f32, key: f32) -> Result<(), SessionError> {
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
        stretcher.set(speed, key)?;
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
    fn stretch(&mut self, stretcher: &mut Stretcher, speed: f32, key: f32) -> Result<(), SessionError> {
        stretcher.set(speed, key)?;
        if let Some(left) = self.last {
            return self.run_out(stretcher, left);
        }
        let (long, shift) = (self.frames(BLEND), self.frames(SHIFT));
        // Where the song ends within the blend, it ends as below.
        if speed == 1. && key == 0. && self.raw.read_to(self.at as u64 + (long + 2 * shift) as u64) {
            return self.leave(stretcher, self.at.round() as i64, long);
        }
        let near = long + 2 * shift + BLOCK;
        // Not in its first block, which has to be long enough to come up in.
        let joined = key != 0. && self.at > 0. && !stretcher.past && Arc::strong_count(&self.tempo.left) > 1;
        if !joined && !self.raw.read_to((self.at + near as f64 * stretcher.fastest()).ceil() as u64) {
            // The plain sound comes in so that both would be at the end at once.
            let end = self.raw.end();
            let left = stretcher.takes((end as f64 - self.at).max(0.)).round() as usize;
            // Without the time for a blend it goes down as well.
            if key != 0. || left < 2 * shift {
                // All of a song may be shorter than that takes, but not what a
                // new speed leaves of one that is heard already.
                let least = if self.at > 0. { self.frames(EDGE) } else { 0 };
                return self.run_out(stretcher, left.max(least));
            }
            // It is longer where the song has just become slow: plain sound would
            // begin with what has been heard.
            if left <= near {
                return self.leave(stretcher, end as i64 - left as i64, long.min(left - shift));
            }
        }
        self.block.resize(BLOCK * self.raw.channels, 0.);
        let made = stretcher.make(&mut self.block, joined, &mut self.raw)?;
        self.goes_on = made < self.block.len();
        self.block.truncate(made);
        self.count(stretcher.at());
        Ok(())
    }

    /// Make a block of the last of a song in another key, of which so many
    /// frames are left to be heard.
    fn run_out(&mut self, stretcher: &mut Stretcher, left: usize) -> Result<(), SessionError> {
        let (edge, channels) = (self.frames(EDGE) as f32, self.raw.channels);
        self.block.resize(left.min(BLOCK) * channels, 0.);
        stretcher.make(&mut self.block, false, &mut self.raw)?;
        for (i, frame) in self.block.chunks_mut(channels).enumerate() {
            frame.iter_mut().for_each(|sample| *sample *= ((left - 1 - i) as f32 / edge).min(1.));
        }
        let rest = left.saturating_sub(BLOCK);
        self.stretching = rest > 0;
        self.down = rest == 0;
        self.last = (1..self.frames(EDGE) + BLOCK).contains(&rest).then_some(rest);
        // A speed that has only just changed may be off by a little.
        let end = self.raw.end() as f64;
        self.count(if self.stretching { stretcher.at().min(end) } else { end });
        Ok(())
    }

    /// Pass into plain sound from about the frame `plain` on, taking `long` frames.
    fn leave(&mut self, stretcher: &mut Stretcher, plain: i64, long: usize) -> Result<(), SessionError> {
        let shift = self.frames(SHIFT);
        let channels = self.raw.channels;
        self.block.resize(long * channels, 0.);
        stretcher.make(&mut self.block, false, &mut self.raw)?;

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
        let since = Duration::from_nanos(((self.place - self.begins) * 1e9 / self.rate) as u64);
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
            // At a block's end it is known to the last digit.
            self.place = if self.given == self.block.len() { self.at } else { self.place + self.step };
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
        // The next song does not go on from here after all.
        if let Ok(mut left) = self.tempo.left.try_lock() && let Some(stretcher) = left.stretcher.take() {
            self.stretcher = Some(stretcher);
            std::mem::swap(&mut left.sound, &mut self.raw.sound);
        }
        self.before = None;
        self.after = End::None;
        self.down = false;
        self.begins = 0.;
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
        self.last = None;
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
        in_key(source, speed, 0.)
    }

    fn in_key(source: SamplesBuffer, speed: f32, key: f32) -> (Stretch<SamplesBuffer>, Arc<Tempo>) {
        let tempo = Arc::new(Tempo::new(source.sample_rate().get(), source.channels().get(), speed, key));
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
            tempo.set(speed, 0.);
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
            tempo.set(speed, 0.);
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
                    tempo.set(*speed, 0.);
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
                        tempo.set(to, 0.);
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

    /// Plain sound that is to end with it would begin with what has been heard.
    #[test]
    fn a_song_that_becomes_slow_near_its_end_does_not_go_back() {
        for change in [1_700, 1_750, 1_800, 1_850] {
            let (mut stage, tempo) = stage(tone(440., RATE, 2, 2.), 4.);
            let (mut place, mut still, mut longest) = (Duration::ZERO, 0, 0);
            while stage.next().is_some() {
                still = if tempo.place() == place { still + 1 } else { 0 };
                longest = longest.max(still);
                place = tempo.place();
                if place.as_millis() == change {
                    tempo.set(0.25, 0.);
                }
            }
            // As long as it takes to pass into plain sound, and no more.
            assert!(longest as f64 <= (BLEND + 2. * SHIFT) * 2. * RATE as f64, "{change} ms: it stood still for {longest} samples");
            assert_eq!(place.as_millis(), 2_000);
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
                    tempo.set(1., 0.);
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

    const KEYS: [f32; 8] = [-6., -2.5, -1., -0.5, 0.5, 1., 2.5, 6.];

    /// What a tone of this pitch is in another key.
    fn moved(hz: f64, key: f32) -> f64 {
        hz * 2f64.powf(key as f64 / 12.)
    }

    #[test]
    fn a_key_is_a_half_semitone_in_range() {
        let tidied = [0., 2., -2.3, 2.3, 9., -9., 0.2, -0.2, f32::NAN, f32::INFINITY].map(tidy_key);
        assert_eq!(tidied, [0., 2., -2.5, 2.5, 6., -6., 0., 0., 0., 6.]);
        assert!(tidied.iter().all(|key| *key != 0. || key.is_sign_positive()), "no -0");
    }

    #[test]
    fn another_key_moves_the_pitch_and_nothing_else() {
        for rate in [44_100, 48_000, 96_000] {
            for key in KEYS {
                for hz in [110., 440., 3_000.] {
                    let (stage, tempo) = in_key(tone(hz, rate, 2, 2.), 1., key);
                    let sound = left(&stage.collect::<Vec<_>>());
                    let about = format!("{hz} Hz by {key} semitones at {rate} Hz");
                    assert!(sound.len().abs_diff(rate as usize * 2) < 8, "{about}: {} frames", sound.len());
                    // From the first frame to the last but for the edges.
                    let edge = rate as usize / 100;
                    let sound = &sound[edge..sound.len() - edge];
                    let heard = pitch(sound, rate);
                    assert!((heard - moved(hz, key)).abs() < hz * 0.003, "{about}: {heard} Hz");
                    let peaks = peaks(sound, rate);
                    // Next to the edges the mirrored sound may be for or against it.
                    assert!(peaks.iter().all(|peak| (0.2 * DOWN..DOWN).contains(peak)), "{about}: {peaks:.2?}");
                    let inside = &peaks[4..peaks.len() - 4];
                    assert!(inside.iter().all(|peak| (peak - 0.5 * DOWN).abs() < 0.05 * DOWN), "{about}: {inside:.2?}");
                    assert_eq!(tempo.place().as_millis(), 2_000, "{about}");
                }
            }
        }
        // 440 Hz by six semitones are 622 Hz.
        let sound = left(&in_key(tone(440., RATE, 2, 2.), 1., 6.).0.collect::<Vec<_>>());
        assert!((pitch(&sound[480..95_000], RATE) - 622.25).abs() < 1.);
    }

    /// What is moved over the highest pitch there can be is gone, and is not
    /// heard as another one.
    #[test]
    fn what_goes_over_the_top_does_not_come_back() {
        let level = |hz: f64, key: f32| {
            let sound = left(&in_key(tone(hz, RATE, 2, 1.), 1., key).0.collect::<Vec<_>>());
            peaks(&sound[4_800..43_200], RATE).into_iter().fold(0f32, f32::max)
        };
        let (gone, stays) = (level(20_000., 6.), level(15_000., 6.));
        assert!(gone < 0.004 && stays > 0.25, "{gone} and {stays}");
    }

    #[test]
    fn a_key_and_a_speed_go_together() {
        for (speed, key) in [(1.5, 3.), (0.5, -6.), (0.5, 6.), (2., -6.), (2.8, -6.), (4., 6.), (0.25, 3.5), (0.25, -6.)] {
            let (stage, tempo) = in_key(tone(440., RATE, 2, 4.), speed, key);
            let sound = left(&stage.collect::<Vec<_>>());
            let about = format!("{key} semitones at {speed} times the speed");
            let secs = sound.len() as f64 / RATE as f64;
            assert!((secs * speed as f64 - 4.).abs() < 0.03, "{about}: {secs} s");
            let heard = pitch(&sound[480..sound.len() - 480], RATE);
            assert!((heard - moved(440., key)).abs() < 2., "{about}: {heard} Hz");
            assert_eq!(tempo.place().as_millis(), 4_000, "{about}");
        }
    }

    /// Too much for the crate in all, which is no reason to lose the speed too.
    #[test]
    fn at_a_very_high_or_low_speed_the_key_goes_as_far_as_it_can() {
        for (speed, key, least) in [
            (4., -6., 0.),
            (3.5, -6., -2.),
            (3., -6., -4.5),
            (3., -1., -1.),
            (2.8, -6., -6.),
            (0.25, 6., 3.5),
            (0.25, 2., 2.),
            (0.29, 6., 6.),
        ] {
            let (stage, tempo) = in_key(tone(440., RATE, 2, 4.), speed, key);
            assert_eq!(tempo.key(), least, "{key} at {speed}");
            let sound = left(&stage.collect::<Vec<_>>());
            assert!((sound.len() as f64 / RATE as f64 - 4. / speed as f64).abs() < 0.05, "{speed}");
            let heard = pitch(&sound[4_800..sound.len() - 4_800], RATE);
            assert!((heard - moved(440., least)).abs() < 2., "{key} at {speed}: {heard} Hz");
        }
    }

    #[test]
    fn a_change_of_key_makes_no_click() {
        let hz = 440.;
        let (mut stage, tempo) = stage(tone(hz, RATE, 2, 16.), 1.);
        let mut sound = Vec::new();
        for (speed, key) in [(1., 2.), (1., 2.5), (1., -6.), (1., 6.), (1., 0.), (1., 1.), (1.5, 1.), (1.5, 0.), (1., -1.), (1., 0.)] {
            sound.extend(stage.by_ref().take(RATE as usize / 2 * 2));
            tempo.set(speed, key);
        }
        sound.extend(stage.by_ref().take(RATE as usize));
        let sound = left(&sound);
        let natural = 0.5 * (std::f64::consts::TAU * moved(hz, 6.) / RATE as f64) as f32;
        assert!(longest_step(&sound) < natural * 1.3, "{} to {natural}", longest_step(&sound));
        let peaks = peaks(&sound, RATE);
        assert!(peaks.iter().all(|peak| *peak > 0.15), "{peaks:.2?}");
        // Back in its own key every sample is as it was.
        let place = (tempo.place().as_secs_f64() * RATE as f64).round() as usize;
        let song: Vec<f32> = tone(hz, RATE, 2, 16.).skip(place * 2).take(10_000).collect();
        assert!(stage.take(10_000).eq(song));
    }

    /// Ticks as in `the_place_told_is_that_of_the_sound`, with the key changed on the way.
    #[test]
    fn the_place_told_is_that_of_the_sound_in_any_key() {
        let ticking = |i: usize| {
            let since = i % (RATE as usize / 2);
            let loud = if (12_000..12_240).contains(&since) { 0.8 } else { 0. };
            loud * (std::f32::consts::TAU * 2_000. * since as f32 / RATE as f32).sin()
        };
        let song = buffer(RATE, 2, (0..RATE as usize * 6).flat_map(|i| [ticking(i); 2]).collect());
        let steady = KEYS.map(|key| vec![(1., key)]);
        let changing = [
            vec![(1., -6.), (1., 6.)],
            vec![(1., 6.), (1., -6.), (1., 2.)],
            vec![(1., 0.), (1., 3.), (1., 0.), (1., -3.)],
            vec![(1.5, 2.), (0.75, -2.)],
            vec![(1.5, 0.), (1.5, 6.), (1.5, -6.)],
        ];
        for steps in steady.into_iter().chain(changing) {
            let (mut stage, tempo) = in_key(song.clone(), steps[0].0, steps[0].1);
            let mut next = steps.iter().enumerate().skip(1).peekable();
            let mut ticks = [(0f64, 0f64); 12];
            while let Some(sample) = stage.next() {
                let _ = stage.next();
                let at = tempo.place().as_secs_f64();
                if let Some((_, (speed, key))) = next.next_if(|(n, _)| at > *n as f64 * 1.05) {
                    tempo.set(*speed, *key);
                }
                let tick = &mut ticks[((at * 2.) as usize).min(11)];
                let power = (sample * sample) as f64;
                *tick = (tick.0 + power, tick.1 + power * at);
            }
            let off = ticks.iter().enumerate().map(|(n, (power, sum))| (sum / power - (n as f64 / 2. + 0.2525)) * 1e3);
            let off: Vec<f64> = off.collect();
            assert!(off.iter().all(|off| off.abs() < 4.), "the ticks with {steps:?} are this many ms off: {off:.1?}");
        }
    }

    #[test]
    fn a_seek_in_another_key_begins_with_the_first_frame() {
        for heard in [0, 1, 2_001, 191_000, 192_000 * 2] {
            let (mut stage, tempo) = in_key(tone(440., RATE, 2, 3.), 1., 3.);
            let heard = stage.by_ref().take(heard).count();
            stage.try_seek(Duration::from_secs(1)).unwrap();
            assert_eq!(tempo.place(), Duration::from_secs(1));
            let mut sound: Vec<f32> = stage.by_ref().collect();
            if heard % 2 == 1 {
                sound.remove(0);
            }
            assert_eq!(tempo.place().as_millis(), 3_000);
            assert!(sound.len().abs_diff(RATE as usize * 4) < 16, "after {heard}: {}", sound.len());
            let early = pitch(&left(&sound)[150..3_000], RATE);
            assert!((early - moved(440., 3.)).abs() < 8., "after {heard}: {early} Hz");
        }
    }

    /// Where songs join, and after a jump, a wave is seldom at zero.
    #[test]
    fn a_wave_that_is_cut_makes_no_click_in_another_key() {
        for key in [-6., -1., 2., 6.] {
            for phase in [0., 0.15, 0.25, 0.4] {
                let sample = |i: usize| 0.5 * (std::f32::consts::TAU * (440. * i as f32 / RATE as f32 + phase)).sin();
                let song = buffer(RATE, 2, (0..RATE as usize).flat_map(|i| [sample(i); 2]).collect());
                let (mut stage, _) = in_key(song, 1., key);
                let mut sounds = vec![left(&stage.by_ref().collect::<Vec<_>>())];
                stage.try_seek(Duration::from_millis(700)).unwrap();
                sounds.push(left(&stage.collect::<Vec<_>>()));
                for (sound, what) in sounds.iter().zip(["whole", "after a jump"]) {
                    let (edge, step) = (RATE as usize / 20, longest_step(&sound[4_800..9_600]));
                    let ends = [&sound[..edge], &sound[sound.len() - edge..]].map(longest_step);
                    assert!(ends.iter().all(|end| *end < step * 1.7), "{key}, {phase}, {what}: {ends:?} to {step}");
                }
            }
        }
    }

    #[test]
    fn a_short_song_in_another_key_is_heard_whole() {
        for millis in [1, 5, 50, 119, 200] {
            let (stage, tempo) = in_key(tone(440., RATE, 2, millis as f64 / 1e3), 1., -4.);
            let sound: Vec<f32> = stage.collect();
            assert!(sound.len().abs_diff(millis * 96) < 8, "{millis} ms: {}", sound.len());
            assert!(sound.iter().all(|sample| sample.is_finite()));
            assert_eq!(tempo.place().as_millis(), millis as u128);
        }
        assert_eq!(in_key(buffer(RATE, 2, Vec::new()), 1., 2.).0.count(), 0);
    }

    /// A tone that ends at the top of its wave, so that there is no step in it
    /// where it is mirrored.
    fn ends_high(rate: u32, frames: usize) -> SamplesBuffer {
        let sample = |i: usize| 0.5 * (std::f64::consts::TAU * 300. * (frames as f64 - 0.5 - i as f64) / rate as f64).cos() as f32;
        buffer(rate, 2, (0..frames).flat_map(|i| [sample(i); 2]).collect())
    }

    /// The longest step there should be in that, in any key, with a song going
    /// down within `EDGE`.
    fn no_click(rate: u32) -> f32 {
        0.5 * (std::f64::consts::TAU * moved(300., 6.) / rate as f64) as f32 + 0.5 / (EDGE * rate as f64) as f32
    }

    /// It is shorter than what the stretcher hears before it, and after it.
    #[test]
    fn a_very_short_song_in_another_key_makes_no_click() {
        for (rate, frames) in [(44_100, 390), (48_000, 700), (192_000, 1_219)] {
            for (speed, key) in [(0.5, -0.5), (1., 6.), (0.25, 3.)] {
                let sound = left(&in_key(ends_high(rate, frames), speed, key).0.collect::<Vec<_>>());
                let step = longest_step(&sound);
                assert!(step < no_click(rate), "{frames} frames at {rate} Hz, {speed} times, {key}: {step}");
            }
        }
    }

    #[test]
    fn a_change_as_a_song_ends_in_another_key_makes_no_click() {
        for (from, to) in [((1., 6.), (1., 0.)), ((0.25, -2.), (4., -6.)), ((1., -6.), (0.25, 2.)), ((1., 2.), (4., 2.))] {
            // So many milliseconds before its end.
            for change in [20., 10., 6., 4., 3., 2., 1.] {
                let (mut stage, tempo) = in_key(ends_high(RATE, 24_000), from.0, from.1);
                let mut sound = Vec::new();
                for sample in stage.by_ref() {
                    sound.push(sample);
                    if tempo.place().as_secs_f64() * 1e3 > 500. - change {
                        tempo.set(to.0, to.1);
                    }
                }
                let step = longest_step(&left(&sound));
                assert!(step < no_click(RATE), "{from:?} to {to:?}, {change} ms before the end: {step}");
                assert_eq!(tempo.place().as_millis(), 500);
            }
        }
    }

    /// Two halves of one song, the second joining the first, and what each is heard of.
    fn in_halves(whole: &SamplesBuffer, at: usize, speed: f32, key: f32) -> [Vec<f32>; 2] {
        let (rate, channels) = (whole.sample_rate().get(), whole.channels().get());
        let whole: Vec<f32> = whole.clone().collect();
        let (one, two) = whole.split_at(at * channels as usize);
        let tempos = [(); 2].map(|()| Arc::new(Tempo::new(rate, channels, speed, key)));
        let second = Stretch::new(buffer(rate, channels, two.to_vec()), tempos[1].clone(), None).joining(&tempos[0]);
        let first = Stretch::new(buffer(rate, channels, one.to_vec()), tempos[0].clone(), None).collect();
        let heard = [first, second.collect()];
        for (tempo, half) in tempos.iter().zip([one, two]) {
            let secs = half.len() as f64 / channels as f64 / rate as f64;
            assert!((tempo.place().as_secs_f64() - secs).abs() < 1e-4, "{:?} of {secs}", tempo.place());
        }
        heard
    }

    #[test]
    fn a_song_joins_another_in_any_key_as_if_they_were_one() {
        for rate in [44_100, 96_000] {
            for (speed, key) in [(1., -6.), (1., 0.5), (1., 6.), (1.5, 3.), (4., 6.), (0.25, -2.)] {
                let whole = tone(440., rate, 2, 4.);
                // Also where there is next to nothing of one of them.
                for at in [rate as usize, rate as usize * 4 - 300] {
                    let halves = in_halves(&whole, at, speed, key);
                    let unbroken: Vec<f32> = in_key(whole.clone(), speed, key).0.collect();
                    let joined = halves.concat();
                    // How many frames are left is rounded anew with each block, so
                    // the way down at the very end may be one shorter.
                    assert!(joined.len().abs_diff(unbroken.len()) <= 2);
                    let end = unbroken.len() - (2. * EDGE * rate as f64) as usize * 2;
                    let about = format!("{at} frames at {rate} Hz, {speed} times, {key}");
                    assert!(joined[..end] == unbroken[..end], "{about}");
                    assert!(joined[end..].iter().zip(&unbroken[end..]).all(|(a, b)| (a - b).abs() < 0.002), "{about}");
                    // That much of the first is still to be heard as the second begins.
                    let early = (at as f64 / speed as f64 - halves[0].len() as f64 / 2.) / rate as f64;
                    assert!((0. ..0.25).contains(&(early * speed as f64)), "{early} s early at {rate} Hz, {speed} times, {key}");
                }
            }
        }
    }

    #[test]
    fn a_song_that_was_to_go_on_in_the_next_can_be_gone_back_in() {
        let [first, second] = [(); 2].map(|()| tone(440., RATE, 2, 1.));
        let (mut first, tempo) = in_key(first, 1., 3.);
        let mut second = in_key(second, 1., 3.).0.joining(&tempo);
        assert!(Iterator::count(first.by_ref()) < RATE as usize * 2);
        first.try_seek(Duration::from_millis(500)).unwrap();
        let again = left(&first.by_ref().collect::<Vec<_>>());
        assert!((pitch(&again[480..], RATE) - moved(440., 3.)).abs() < 2.);
        let after = left(&second.by_ref().collect::<Vec<_>>());
        assert!(after.len() > RATE as usize, "it goes on into the next all the same");
        assert!(longest_step(&[again, after].concat()) < 0.05);
    }

    /// What is heard of a song in parts that join, with the key set to others
    /// after so many frames. Each part is to tell that it came to its end.
    fn in_parts(whole: &SamplesBuffer, parts: &[usize], (speed, key): (f32, f32), changes: &[(usize, f32)]) -> Vec<f32> {
        let (rate, mut whole) = (whole.sample_rate().get(), whole.clone());
        let tempos: Vec<_> = parts.iter().map(|_| Arc::new(Tempo::new(rate, 2, speed, key))).collect();
        let stage = |(n, frames): (usize, &usize)| {
            let part = buffer(rate, 2, whole.by_ref().take(frames * 2).collect());
            let stage = Stretch::new(part, tempos[n].clone(), None);
            if n > 0 { stage.joining(&tempos[n - 1]) } else { stage }
        };
        let stages: Vec<_> = parts.iter().enumerate().map(stage).collect();
        let mut sound = Vec::new();
        for ((stage, tempo), frames) in stages.into_iter().zip(&tempos).zip(parts) {
            for sample in stage {
                sound.push(sample);
                for (_, key) in changes.iter().filter(|(at, _)| sound.len() == at * 2) {
                    tempos.iter().for_each(|tempo| tempo.set(speed, *key));
                }
            }
            let secs = *frames as f64 / rate as f64;
            assert!((tempo.place().as_secs_f64() - secs).abs() < 1e-4, "{:?} of {secs} in {parts:?}", tempo.place());
        }
        left(&sound)
    }

    #[test]
    fn many_songs_join_in_another_key_and_each_comes_to_its_end() {
        let whole = tone(300., RATE, 2, 4.);
        for parts in [[9_600, 1_500, 30_000, 20_000], [30_000, 25_721, 40_252, 23_329], [5_000, 6_000, 7_000, 8_000]] {
            for key in [-3., 6.] {
                let step = longest_step(&in_parts(&whole, &parts, (1., key), &[]));
                assert!(step < no_click(RATE), "{parts:?}, {key}: {step}");
            }
        }
    }

    /// It may be over, or nearly, before all of the first block is made.
    #[test]
    fn a_very_short_song_that_another_joins_comes_up_without_a_click() {
        let whole = tone(300., RATE, 2, 2.);
        for first in (6_000..7_500).step_by(20) {
            let step = longest_step(&in_parts(&whole, &[first, 20_000], (1.5, -3.), &[]));
            assert!(step < no_click(RATE), "{first} frames: {step}");
        }
    }

    #[test]
    fn a_key_that_is_set_just_before_the_next_song_makes_no_click() {
        let whole = tone(300., RATE, 2, 2.);
        // Where the wave is at its highest.
        let first = 24_040;
        for before in (1..150).step_by(7).chain((150..9_000).step_by(150)) {
            let step = longest_step(&in_parts(&whole, &[first, 24_000], (1., 0.), &[(first - before, 3.)]));
            assert!(step < no_click(RATE), "{before} frames before: {step}");
        }
    }

    /// The first song may be going down by then.
    #[test]
    fn a_key_that_is_set_and_taken_back_just_before_the_next_song_makes_no_click() {
        let whole = tone(300., RATE, 2, 2.);
        for speed in [1., 1.5, 0.75] {
            let first = 24_040;
            let over = (first as f32 / speed) as usize;
            for set in [5_000, 2_500, 1_200, 600, 300, 150] {
                for back in [400, 200, 130, 90, 50, 10].into_iter().filter(|back| *back < set) {
                    let changes = [(over - set, 3.), (over - back, 0.)];
                    let step = longest_step(&in_parts(&whole, &[first, 24_000], (speed, 0.), &changes));
                    assert!(step < no_click(RATE), "{speed} times, {set} and {back} frames before: {step}");
                }
            }
        }
    }

    /// By then the stretcher has heard what comes after the song.
    #[test]
    fn a_song_that_leaves_its_own_key_near_its_end_makes_no_click() {
        for (from, to) in [((0.5, 0.), (0.5, 2.)), ((1.25, 0.), (1., 1.)), ((1.5, 0.), (1.5, 3.)), ((2., 0.), (2., -4.))] {
            for change in (1..50).map(|n| n as f64 * 2.) {
                let (mut stage, tempo) = in_key(ends_high(RATE, 24_000), from.0, from.1);
                let mut sound = Vec::new();
                for sample in stage.by_ref() {
                    sound.push(sample);
                    if tempo.place().as_secs_f64() * 1e3 > 500. - change {
                        tempo.set(to.0, to.1);
                    }
                }
                let step = longest_step(&left(&sound));
                assert!(step < no_click(RATE), "{from:?} to {to:?}, {change} ms before the end: {step}");
                assert_eq!(tempo.place().as_millis(), 500);
            }
        }
    }

    #[test]
    fn the_key_stays_where_it_cannot_be_changed() {
        let song = tone(440., RATE, 6, 0.2);
        assert!(in_key(song.clone(), 1., 3.).0.eq(song));
        let song = tone(440., 22_050, 2, 0.2);
        assert!(in_key(song.clone(), 1., 3.).0.eq(song));
    }

    /// How long a second of stereo takes, and the first and the longest block
    /// of it: `cargo test --release stretching_takes -- --ignored --nocapture`.
    #[test]
    #[ignore = "a measurement"]
    fn stretching_takes() {
        for (speed, key) in [(1., 0.), (1.25, 0.), (1., 2.), (1., -6.), (1., 6.), (1.25, 2.)] {
            let (mut stage, _) = in_key(tone(440., RATE, 2, 10.), speed, key);
            let (mut blocks, begun) = (Vec::new(), std::time::Instant::now());
            loop {
                let since = std::time::Instant::now();
                if stage.by_ref().take(BLOCK * 2).count() == 0 {
                    break;
                }
                blocks.push(since.elapsed().as_secs_f64() * 1e3);
            }
            let (all, longest) = (begun.elapsed().as_secs_f64() * 1e3, blocks.iter().fold(0f64, |most, x| most.max(*x)));
            let secs = (blocks.len() * BLOCK) as f64 / RATE as f64;
            println!("{speed} times, {key} semitones: {:.1} ms a second, first {:.1} ms, longest {longest:.1} ms", all / secs, blocks[0]);
        }
    }
}
