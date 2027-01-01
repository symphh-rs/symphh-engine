//! Decodes a song that is still arriving, a little ahead of the player.
//!
//! The output asks for sound on a thread that must never wait, and a decoder
//! whose bytes have yet to come does nothing else. So the decoder runs on a
//! thread of its own and hands over finished sound, and where there is none
//! the output gets silence, which is counted: the song's place stands still
//! meanwhile (`Wait`).
//!
//! A song comes from its beginning on, and it is decoded like that: straight
//! on, which asks no format for anything but what comes next. For a jump the
//! decoder is opened anew and goes ahead to the place through what is here,
//! without decoding it, and from there through what has yet to come. A decoder
//! that can jump anywhere looks at the end of many songs first, so one is
//! opened only for a song that is whole.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, SyncSender, TryRecvError, sync_channel};
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::time::Duration;

use anyhow::{Result, anyhow};
use rodio::Source;

use crate::player::{Audio, Goes};
use crate::sources::{Arriving, Codec, next_unless};

/// How much sound has to be ready before a song begins, in seconds.
const TO_BEGIN: f32 = 1.;
/// And before it goes on after a jump.
const AFTER_A_JUMP: f32 = 0.2;
/// And before it goes on where the server could not keep up: more each time.
const TO_GO_ON: f32 = 2.;
const TO_GO_ON_AT_MOST: f32 = 10.;

/// The sound is handed over in pieces, this many to a second.
const PIECES_A_SECOND: u32 = 20;
/// How many of them may wait to be taken: four seconds.
const PIECES_AHEAD: usize = 80;

/// How long the sound has to be missing before it is told, in microseconds. A
/// jump to a place that is here takes a moment too.
const TELL_AFTER: u64 = 150_000;

/// How long to wait for the decoder before the sound counts as missing. The
/// output never waits. The tests do, as they read faster than any output.
const PATIENCE: Duration = Duration::from_millis(if cfg!(test) { 200 } else { 0 });

/// How much sound is held back before it is handed over, in seconds, where
/// the song's end is to be cut to its length: more than a block of Vorbis.
const HELD_BACK: f32 = 0.2;

/// What the player knows of a song that is waited for.
#[derive(Default)]
pub(crate) struct Wait {
    /// The silence given in place of the song since the song began, or since
    /// the last jump in it, in microseconds.
    silent: AtomicU64,
    waiting: AtomicBool,
    broken: AtomicBool,
    /// The number of the last jump, and of the last one from whose place on
    /// enough has been decoded.
    jump: AtomicU64,
    ready: AtomicU64,
}

impl Wait {
    pub fn silent(&self) -> Duration {
        Duration::from_micros(self.silent.load(Ordering::Relaxed))
    }

    /// Whether the song is silent for now, as the rest has yet to come.
    pub fn waiting(&self) -> bool {
        self.waiting.load(Ordering::Relaxed)
    }

    /// Whether there is enough to begin with at the place the song is at, or
    /// all there is. Known also while nobody reads it.
    pub fn ready(&self) -> bool {
        self.ready.load(Ordering::Acquire) >= self.jump.load(Ordering::Acquire)
    }

    /// Whether all that came has been played, and no more will come.
    pub fn broken(&self) -> bool {
        self.broken.load(Ordering::Relaxed)
    }
}

/// A stretch of sound, whole frames of it.
struct Piece {
    sound: Vec<rodio::Sample>,
    channels: rodio::ChannelCount,
    rate: rodio::SampleRate,
}

impl Piece {
    fn secs(&self) -> f32 {
        self.sound.len() as f32 / self.channels.get() as f32 / self.rate.get() as f32
    }
}

enum Made {
    Sound(Piece),
    /// The song is over.
    Over,
    /// It is not, but no more of it comes.
    Broken,
}

/// What the decoding thread is told.
#[derive(Default)]
struct Told {
    /// A jump, and its number.
    jump: Option<(u64, Duration)>,
    /// The sound is no longer wanted.
    gone: bool,
}

#[derive(Default)]
struct Orders {
    told: Mutex<Told>,
    news: Condvar,
    /// Ends whatever the decoder waits for. Set while something is told.
    stop: Arc<AtomicBool>,
}

impl Orders {
    fn tell(&self, what: impl FnOnce(&mut Told)) {
        let mut told = self.told.lock().unwrap_or_else(PoisonError::into_inner);
        what(&mut told);
        self.stop.store(true, Ordering::Relaxed);
        self.news.notify_all();
    }

    fn any(&self) -> bool {
        self.stop.load(Ordering::Relaxed)
    }

    /// The jump to make, if there is one, and whether to go on at all.
    /// `wait`: until there is something.
    fn take(&self, wait: bool) -> (Option<(u64, Duration)>, bool) {
        let mut told = self.told.lock().unwrap_or_else(PoisonError::into_inner);
        while wait && told.jump.is_none() && !told.gone {
            told = self.news.wait(told).unwrap_or_else(PoisonError::into_inner);
        }
        if !told.gone {
            self.stop.store(false, Ordering::Relaxed);
        }
        (told.jump.take(), !told.gone)
    }
}

type Decoder = Box<dyn Source + Send>;

/// The decoding thread's side.
struct Decoding {
    song: Arriving,
    orders: Arc<Orders>,
    decoder: Option<Decoder>,
    /// Whether the decoder can jump anywhere. One that cannot is at `at`.
    jumps: bool,
    at: Duration,
    /// The first sample of the next piece, where that has another layout.
    next: Option<rodio::Sample>,
    /// What is left of the piece a jump ended in.
    rest: Option<Piece>,
    /// Decoded and held back.
    held: VecDeque<Piece>,
    wait: Arc<Wait>,
}

impl Decoding {
    fn open(&mut self, goes: Goes) -> Result<()> {
        // The old one goes first, with what it holds.
        self.decoder = None;
        self.forget();
        self.decoder = Some(Audio::decoder_of(&self.song, goes, self.orders.stop.clone())?);
        (self.jumps, self.at) = (goes == Goes::Anywhere, Duration::ZERO);
        Ok(())
    }

    /// Let go of what was decoded for a place that is left.
    fn forget(&mut self) {
        (self.next, self.rest) = (None, None);
        self.held.clear();
    }

    /// Open the song at its beginning, in whichever way it can be.
    fn begin(&mut self) -> Result<()> {
        if self.open(Goes::Onward).is_ok() {
            return Ok(());
        }
        // Not for want of trying.
        let given_up = || anyhow!(crate::sources::GIVEN_UP);
        if self.orders.any() {
            return Err(given_up());
        }
        // One that says at its end what is in it, as some M4A files do. That
        // end is fetched first, or the whole song before any of it is heard.
        if !self.song.is_whole() && !self.song.gives_parts() {
            self.song.wait_unless(&self.orders.stop).ok_or_else(given_up)?.map_err(|broken| anyhow!(broken.why))?;
        }
        self.song.reach(true);
        let opened = self.open(Goes::Anywhere);
        self.song.reach(false);
        opened
    }

    fn jump(&mut self, to: Duration) {
        self.forget();
        if self.song.is_whole() {
            if ((self.jumps && self.decoder.is_some()) || self.open(Goes::Anywhere).is_ok()) && self.go_to(to) {
                return;
            }
        } else if (self.open(Goes::Ahead).is_ok() || (!self.orders.any() && self.open(Goes::Anywhere).is_ok())) && self.go_to(to) {
            // The next jump begins at the beginning again: there may be more
            // of the song by then.
            self.jumps = false;
            return;
        }
        if self.orders.any() {
            return;
        }
        // A decoder that only goes ahead has the first moment behind it as soon
        // as it is opened, so that one is always reached from the beginning.
        const FIRST: Duration = Duration::from_secs(1);
        if to > FIRST && self.song.broken().is_some_and(|broken| !broken.cut_short) {
            // The place never came. That is told, and what is here can be gone back to.
            self.decoder = None;
            return;
        }
        // Straight on to the place, from the beginning if it lies behind.
        if (self.jumps || self.decoder.is_none() || self.at > to) && let Err(err) = self.open(Goes::Onward) {
            log::warn!("could not go to a place in a song: {err:#}");
            return;
        }
        // What was decoded on the way here, and not yet handed over.
        self.held.clear();
        self.rest = None;
        while self.at < to && !self.orders.any() {
            let left = to - self.at;
            let Some(mut piece) = self.decode() else { return };
            if self.at > to {
                // The place is inside this piece.
                let frames = (left.as_secs_f64() * piece.rate.get() as f64).round() as usize;
                piece.sound.drain(..(frames * piece.channels.get() as usize).min(piece.sound.len()));
                self.rest = Some(piece).filter(|piece| !piece.sound.is_empty());
            }
        }
    }

    /// Have the decoder go to a place. Where it fails it may be anywhere.
    fn go_to(&mut self, to: Duration) -> bool {
        let there = self.decoder.as_mut().is_some_and(|decoder| decoder.try_seek(to).is_ok());
        match there {
            true => self.at = to,
            false => self.decoder = None,
        }
        there
    }

    /// The next stretch of sound, or `None` when there is no more to be had.
    ///
    /// The last block of an Ogg song goes on past its end, and only its last
    /// page tells by how much. A decoder that can jump looks there first; for
    /// the other the end is cut off here, or a song would not join the next.
    fn piece(&mut self) -> Option<Piece> {
        if self.jumps || !matches!(self.song.codec(), Some(Codec::Vorbis | Codec::Opus)) {
            return self.decode();
        }
        while self.held.iter().map(Piece::secs).sum::<f32>() < HELD_BACK && self.decoder.is_some() {
            let piece = self.decode();
            self.held.extend(piece);
            if self.decoder.is_none() && !self.orders.any() && self.song.broken().is_none() {
                self.cut_the_end();
            }
        }
        self.held.pop_front()
    }

    /// Take from what is held back whatever lies past the song's end.
    fn cut_the_end(&mut self) {
        let mut over = self.past_the_end().unwrap_or(0);
        while over > 0 && let Some(mut last) = self.held.pop_back() {
            let left = last.sound.len().saturating_sub(over);
            over -= last.sound.len() - left;
            last.sound.truncate(left);
            if left > 0 {
                self.held.push_back(last);
            }
        }
    }

    /// How many samples a decoder gives out past the song's end when it does
    /// not look there first: as many as it gives out more over the last bit of
    /// the song than one that does. How far the song has been decoded does not
    /// tell, as a decoder of Vorbis lands a little late after a jump.
    fn past_the_end(&self) -> Option<usize> {
        // More than the last page holds: in that one the place would be off by
        // just what is looked for.
        const LAST: Duration = Duration::from_secs(10);
        let open = |goes| Audio::decoder_of(&self.song, goes, self.orders.stop.clone()).ok();
        let whole = open(Goes::Anywhere)?;
        let from = whole.total_duration()?.saturating_sub(LAST);
        let count = |mut decoder: Decoder| {
            if !from.is_zero() {
                decoder.try_seek(from).ok()?;
            }
            Some(decoder.count())
        };
        count(open(Goes::Onward)?)?.checked_sub(count(whole)?)
    }

    /// Decode on. A decoder that cannot jump is let go of where it stops: if
    /// it was made to stop, it has lost the bytes it was reading.
    fn decode(&mut self) -> Option<Piece> {
        if let Some(rest) = self.rest.take() {
            return Some(rest);
        }
        let decoder = self.decoder.as_mut()?;
        let Some(first) = self.next.take().or_else(|| decoder.next()) else {
            if !self.jumps {
                self.decoder = None;
            }
            return None;
        };
        let (channels, rate) = (decoder.channels(), decoder.sample_rate());
        let frame = channels.get() as usize;
        let full = (rate.get() / PIECES_A_SECOND).max(1) as usize * frame;
        let mut sound = Vec::with_capacity(full);
        sound.push(first);
        let mut stopped = false;
        while sound.len() < full {
            let Some(sample) = decoder.next() else {
                stopped = true;
                break;
            };
            if sound.len() % frame == 0 && (decoder.channels(), decoder.sample_rate()) != (channels, rate) {
                self.next = Some(sample);
                break;
            }
            sound.push(sample);
        }
        sound.resize(sound.len().next_multiple_of(frame), 0.);
        let piece = Piece { sound, channels, rate };
        self.at += Duration::from_secs_f64((piece.sound.len() / frame) as f64 / rate.get() as f64);
        if stopped && !self.jumps {
            self.decoder = None;
        }
        Some(piece)
    }

    fn run(mut self, made: SyncSender<(u64, Made)>) {
        let (mut turn, mut ended, mut secs) = (0, false, 0.);
        loop {
            if ended || self.orders.any() {
                let (jump, go_on) = self.orders.take(ended);
                if !go_on {
                    return;
                }
                if let Some((number, to)) = jump {
                    (turn, ended, secs) = (number, false, 0.);
                    self.jump(to);
                }
                continue;
            }
            let next = match self.piece() {
                Some(piece) => Made::Sound(piece),
                // It was only told something else.
                None if self.orders.any() => continue,
                None => {
                    ended = true;
                    if self.song.broken().is_some() { Made::Broken } else { Made::Over }
                }
            };
            secs += if let Made::Sound(piece) = &next { piece.secs() } else { TO_BEGIN };
            if made.send((turn, next)).is_err() {
                return;
            }
            if secs >= TO_BEGIN {
                self.wait.ready.store(turn, Ordering::Release);
            }
        }
    }
}

/// The output's side: a song that never makes it wait.
pub(crate) struct Ahead {
    /// Keeps it coming.
    _song: Arriving,
    orders: Arc<Orders>,
    made: Receiver<(u64, Made)>,
    /// The number of the last jump. What was made before it is thrown away.
    turn: u64,
    /// Taken over, and not yet played.
    ready: VecDeque<Piece>,
    /// What comes after that: nothing, for good.
    last: Option<Made>,
    piece: Piece,
    given: usize,
    /// How much has to be ready before the sound goes on, while it waits.
    waits_for: Option<f32>,
    /// And how much the next time it runs dry.
    to_go_on: f32,
    /// How long the present silence is by now, in microseconds.
    silence: u64,
    wait: Arc<Wait>,
    total: Option<Duration>,
}

impl Ahead {
    #[cfg(test)]
    pub fn new(song: &Arriving) -> Result<Self> {
        Self::unless(song, &AtomicBool::new(false))
    }

    /// Decode the song from its beginning. Waits until there is enough of it
    /// to begin with, or until `stop` is set.
    pub fn unless(song: &Arriving, stop: &AtomicBool) -> Result<Self> {
        let orders = Arc::<Orders>::default();
        let (sender, made) = sync_channel(PIECES_AHEAD);
        let (opened, says) = sync_channel(1);
        let wait = Arc::<Wait>::default();
        let mut decoding = Decoding {
            song: song.clone(),
            orders: orders.clone(),
            decoder: None,
            jumps: false,
            at: Duration::ZERO,
            next: None,
            rest: None,
            held: VecDeque::new(),
            wait: wait.clone(),
        };
        std::thread::Builder::new().name("decoder".into()).spawn(move || {
            let begun = decoding.begin().map(|()| decoding.decoder.as_ref().and_then(|decoder| decoder.total_duration()));
            let good = begun.is_ok();
            let _ = opened.send(begun);
            if good {
                decoding.run(sender);
            }
        })?;
        // Lets the decoding thread go too, and with it the song.
        let given_up = || {
            orders.tell(|told| told.gone = true);
            anyhow!(crate::sources::GIVEN_UP)
        };
        let total = match next_unless(&says, stop) {
            None => return Err(given_up()),
            Some(says) => says.map_err(|_| anyhow!("The song could not be decoded."))??,
        };

        let (mut ready, mut last, mut secs) = (VecDeque::new(), None, 0.);
        while secs < TO_BEGIN && last.is_none() {
            let Some(made) = next_unless(&made, stop) else { return Err(given_up()) };
            match made {
                Ok((_, Made::Sound(piece))) => {
                    secs += piece.secs();
                    ready.push_back(piece);
                }
                Ok((_, over)) => last = Some(over),
                Err(_) => last = Some(Made::Over),
            }
        }
        let Some(piece) = ready.pop_front() else {
            let why = song.broken().map_or("There is no sound in this song.".into(), |broken| broken.why);
            return Err(anyhow!(why));
        };
        Ok(Self {
            _song: song.clone(),
            orders,
            made,
            turn: 0,
            ready,
            last,
            piece,
            given: 0,
            waits_for: None,
            to_go_on: TO_GO_ON,
            silence: 0,
            wait,
            total,
        })
    }

    pub fn wait(&self) -> Arc<Wait> {
        self.wait.clone()
    }

    /// Take over what has been made: a piece, or while waiting all there is.
    fn gather(&mut self) {
        while self.last.is_none() && (self.ready.is_empty() || self.waits_for.is_some_and(|secs| self.secs_ready() < secs)) {
            let next = match self.waits_for {
                None if !PATIENCE.is_zero() => self.made.recv_timeout(PATIENCE).map_err(|_| TryRecvError::Empty),
                _ => self.made.try_recv(),
            };
            match next {
                Ok(made) => self.take_over(made),
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => self.last = Some(Made::Over),
            }
        }
    }

    fn take_over(&mut self, (turn, made): (u64, Made)) {
        match made {
            // From before the last jump.
            _ if turn != self.turn => {}
            Made::Sound(piece) => self.ready.push_back(piece),
            last => self.last = Some(last),
        }
    }

    fn secs_ready(&self) -> f32 {
        self.ready.iter().map(Piece::secs).sum()
    }

    /// Have something to give: the next piece, or silence in its place.
    /// False at the end of the song.
    fn go_on(&mut self) -> bool {
        self.gather();
        self.given = 0;
        if self.waits_for.is_none_or(|secs| self.last.is_some() || self.secs_ready() >= secs) {
            if let Some(piece) = self.ready.pop_front() {
                self.piece = piece;
                self.waits_for = None;
                self.silence = 0;
                self.wait.waiting.store(false, Ordering::Relaxed);
                return true;
            }
            match self.last {
                Some(Made::Over) => return false,
                // The program is told, and sees to it.
                Some(_) => self.wait.broken.store(true, Ordering::Relaxed),
                None => {
                    self.waits_for = Some(self.to_go_on);
                    self.to_go_on = (self.to_go_on * 2.).min(TO_GO_ON_AT_MOST);
                }
            }
        }
        // A hundredth of a second, in the layout of what was last heard.
        let frames = (self.piece.rate.get() / 100).max(1);
        self.piece.sound.clear();
        self.piece.sound.resize(frames as usize * self.piece.channels.get() as usize, 0.);
        let micros = frames as u64 * 1_000_000 / self.piece.rate.get() as u64;
        self.silence += micros;
        self.wait.silent.fetch_add(micros, Ordering::Relaxed);
        if self.silence >= TELL_AFTER || matches!(self.last, Some(Made::Broken)) {
            self.wait.waiting.store(true, Ordering::Relaxed);
        }
        true
    }
}

impl Drop for Ahead {
    fn drop(&mut self) {
        self.orders.tell(|told| told.gone = true);
    }
}

impl Iterator for Ahead {
    type Item = rodio::Sample;

    fn next(&mut self) -> Option<Self::Item> {
        if self.given >= self.piece.sound.len() && !self.go_on() {
            return None;
        }
        let sample = *self.piece.sound.get(self.given)?;
        self.given += 1;
        Some(sample)
    }
}

impl Source for Ahead {
    fn current_span_len(&self) -> Option<usize> {
        Some(self.piece.sound.len())
    }

    fn channels(&self) -> rodio::ChannelCount {
        self.piece.channels
    }

    fn sample_rate(&self) -> rodio::SampleRate {
        self.piece.rate
    }

    fn total_duration(&self) -> Option<Duration> {
        self.total
    }

    /// Done at once: the sound from there follows as soon as it is ready.
    /// `Dsp`, which reads this, always reads whole frames, so there is no
    /// channel to go on from.
    fn try_seek(&mut self, pos: Duration) -> Result<(), rodio::source::SeekError> {
        self.turn += 1;
        let turn = self.turn;
        self.wait.jump.store(turn, Ordering::Release);
        self.orders.tell(|told| told.jump = Some((turn, pos)));
        // The decoder may be there before this thread goes on.
        if cfg!(test) {
            std::thread::sleep(Duration::from_millis(5));
        }
        self.ready.clear();
        self.last = None;
        // Makes room too, where the decoder waits for some. What it has made
        // of the new place by now is not to be thrown away with the rest.
        while let Ok(made) = self.made.try_recv() {
            self.take_over(made);
        }
        self.given = self.piece.sound.len();
        self.waits_for = Some(AFTER_A_JUMP);
        self.to_go_on = TO_GO_ON;
        self.silence = 0;
        self.wait.silent.store(0, Ordering::Relaxed);
        self.wait.waiting.store(false, Ordering::Relaxed);
        self.wait.broken.store(false, Ordering::Relaxed);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sources::arriving::tests::{fed, plain};
    use crate::sources::arriving::{Arriving, Body, Incoming, Part};
    use crate::sources::sniff;
    use std::sync::mpsc::Sender;
    use std::time::Instant;

    /// Songs of every kind that is played, with what they are.
    const SONGS: [(&str, &[u8]); 9] = [
        ("FLAC", include_bytes!("testdata/tones.flac")),
        ("Vorbis", include_bytes!("testdata/tones.ogg")),
        ("Opus", include_bytes!("testdata/opus-stereo.opus")),
        ("Opus in six channels", include_bytes!("testdata/opus-5.1.opus")),
        ("MP3", include_bytes!("testdata/mp3-info.mp3")),
        ("MP3 of varying bitrate", include_bytes!("testdata/mp3-vbr.mp3")),
        ("AAC", include_bytes!("testdata/aac-5.0-fdk.aac")),
        ("M4A", include_bytes!("testdata/aac-5.1.m4a")),
        ("M4A from another encoder", include_bytes!("testdata/aac-5.1-fdk.m4a")),
    ];

    const RATE: u32 = 4000;

    /// The sample of the test song below at this place. None is silent, and
    /// none is like another in its eight seconds.
    fn sample(at: usize) -> i16 {
        at as i16 + 100
    }

    /// How many bytes of it hold so many seconds.
    fn secs_of(secs: f32) -> usize {
        44 + (secs * RATE as f32) as usize * 2
    }

    /// A mono song of so many seconds, as a WAV file.
    fn long_song(secs: u32) -> Vec<u8> {
        let data = RATE * secs * 2;
        let mut out = Vec::new();
        out.extend(b"RIFF");
        out.extend((36 + data).to_le_bytes());
        out.extend(b"WAVEfmt ");
        out.extend(16u32.to_le_bytes());
        out.extend([1u16, 1].map(u16::to_le_bytes).concat());
        out.extend([RATE, RATE * 2].map(u32::to_le_bytes).concat());
        out.extend([2u16, 16].map(u16::to_le_bytes).concat());
        out.extend(b"data");
        out.extend(data.to_le_bytes());
        out.extend((0..(RATE * secs) as usize).flat_map(|at| sample(at).to_le_bytes()));
        out
    }

    /// Which sample of the long song this is.
    fn place(sound: f32) -> usize {
        (sound * 32768.).round() as usize - 100
    }

    /// Gives a byte every now and then.
    struct Slow(Vec<u8>);

    impl std::io::Read for Slow {
        fn read(&mut self, into: &mut [u8]) -> std::io::Result<usize> {
            std::thread::sleep(Duration::from_millis(2));
            if self.0.is_empty() {
                return Ok(0);
            }
            let read = self.0.len().min(into.len()).min(400);
            into[..read].copy_from_slice(&self.0[..read]);
            self.0.drain(..read);
            Ok(read)
        }
    }

    fn begun(song: &[u8], here: usize, length: Option<u64>, part: Option<Part>) -> (Sender<Option<Vec<u8>>>, Arriving) {
        let (server, body) = fed();
        // One that can be left for a part of the song comes on slowly.
        let body = if part.is_some() { Box::new(Slow(song[here..].to_vec())) } else { body };
        let incoming = Incoming { body, length, part };
        (server, Arriving::start(song[..here].to_vec(), incoming, sniff(&song[..64]), 1 << 30, plain(), None).unwrap())
    }

    fn parts_of(song: &[u8]) -> Option<Part> {
        let song = song.to_vec();
        Some(Box::new(move |range| {
            Ok(Some(Box::new(std::io::Cursor::new(song[range.start as usize..range.end as usize].to_vec())) as Body))
        }))
    }

    /// Read on until something is heard. Fails if that takes too long.
    fn next_sound(ahead: &mut Ahead) -> f32 {
        let began = Instant::now();
        loop {
            match ahead.next() {
                Some(0.) => assert!(began.elapsed() < Duration::from_secs(10), "nothing is heard"),
                Some(sound) => return sound,
                None => panic!("it is over"),
            }
            if ahead.given == ahead.piece.sound.len() {
                std::thread::sleep(Duration::from_millis(1));
            }
        }
    }

    #[test]
    fn a_song_sounds_the_same_while_it_arrives() {
        for (name, bytes) in SONGS {
            let whole = Audio::from_bytes(bytes).unwrap().samples();
            let layout = (whole.channels(), whole.sample_rate());
            let right: Vec<f32> = whole.collect();
            for length in [Some(bytes.len() as u64), None] {
                let (server, song) = begun(bytes, 64, length, None);
                let sends = std::thread::spawn(move || {
                    for piece in bytes[64..].chunks(997) {
                        server.send(Some(piece.to_vec())).unwrap();
                    }
                });
                let mut ahead = Ahead::new(&song).unwrap();
                assert_eq!((ahead.channels(), ahead.sample_rate()), layout, "{name}");
                let mut got = Vec::new();
                while let Some(sound) = ahead.next() {
                    // None of the silence that is put in while it is waited for.
                    if ahead.silence == 0 {
                        got.push(sound);
                    }
                }
                sends.join().unwrap();
                assert_eq!(got.len(), right.len(), "{name}, length {length:?}");
                assert!(got == right, "{name}, length {length:?}");
            }
        }
    }

    #[test]
    fn a_song_begins_with_a_second_of_it_and_waits_in_silence_for_more() {
        let bytes = long_song(8);
        let (server, song) = begun(&bytes, secs_of(2.), None, None);
        let mut ahead = Ahead::new(&song).unwrap();
        let wait = ahead.wait();
        // Two seconds are here, and nearly all of them are heard: the decoder
        // reads in larger steps than the last of it.
        let heard: Vec<usize> = ahead.by_ref().take_while(|sound| *sound != 0.).map(place).collect();
        assert!(heard.iter().enumerate().all(|(at, heard)| at == *heard));
        assert!((RATE as usize * 3 / 2..=RATE as usize * 2).contains(&heard.len()), "{}", heard.len());
        assert!(!wait.waiting());
        // Then silence, for as long as nothing comes. It is told, and counted.
        assert!(ahead.by_ref().take(RATE as usize * 2 - 1).all(|sound| sound == 0.));
        assert!(wait.waiting() && !wait.broken());
        assert_eq!(wait.silent(), Duration::from_secs(2));
        // A little more is not enough to go on with; it would stop again at once.
        server.send(Some(bytes[secs_of(2.)..secs_of(3.)].to_vec())).unwrap();
        std::thread::sleep(Duration::from_millis(50));
        assert!(ahead.by_ref().take(RATE as usize).all(|sound| sound == 0.));
        server.send(Some(bytes[secs_of(3.)..].to_vec())).unwrap();
        drop(server);
        assert_eq!(place(next_sound(&mut ahead)), heard.len());
        assert!(!wait.waiting());
        // Nothing is left out: it goes on to the end from where it stood still.
        let rest: Vec<usize> = ahead.map(place).collect();
        assert!(rest.iter().enumerate().all(|(at, place)| heard.len() + 1 + at == *place));
        assert_eq!(heard.len() + 1 + rest.len(), 8 * RATE as usize);
    }

    #[test]
    fn it_is_told_when_there_is_enough_to_go_on_with() {
        let bytes = long_song(8);
        let (server, song) = begun(&bytes, secs_of(3.), None, None);
        let mut ahead = Ahead::new(&song).unwrap();
        let wait = ahead.wait();
        let becomes_ready = || (0..1_000).any(|_| {
            std::thread::sleep(Duration::from_millis(2));
            wait.ready()
        });
        assert!(wait.ready(), "it began with a second of it");
        // Nobody reads on, as with a song that is paused.
        ahead.try_seek(Duration::from_secs(1)).unwrap();
        assert!(becomes_ready(), "that place is here");
        ahead.try_seek(Duration::from_secs(5)).unwrap();
        assert!(!wait.ready());
        server.send(Some(bytes[secs_of(3.)..secs_of(5.3)].to_vec())).unwrap();
        std::thread::sleep(Duration::from_millis(100));
        assert!(!wait.ready(), "less than half a second of it is no start");
        server.send(Some(bytes[secs_of(5.3)..].to_vec())).unwrap();
        drop(server);
        assert!(becomes_ready());
        // Close to the end less is enough: there is no more.
        ahead.try_seek(Duration::from_secs_f32(7.8)).unwrap();
        assert!(becomes_ready());
    }

    #[test]
    fn a_jump_goes_to_the_place_whatever_the_server_can_do() {
        let bytes = long_song(8);
        let secs = Duration::from_secs_f32;
        // With little of it here, with all of it here, and without a length.
        for (name, here, length, part) in [
            ("parts", secs_of(2.), Some(bytes.len() as u64), parts_of(&bytes)),
            ("no parts", bytes.len() - 1, Some(bytes.len() as u64), None),
            ("no length", bytes.len() - 1, None, None),
        ] {
            let (_server, song) = begun(&bytes, here, length, part);
            let mut ahead = Ahead::new(&song).unwrap();
            for to in [6., 1.5, 1.51, 7.25, 0.] {
                ahead.try_seek(secs(to)).unwrap();
                let first = place(next_sound(&mut ahead));
                assert!(first.abs_diff((to * RATE as f32) as usize) <= 1, "{name}: {to} s, at {first}");
                let next: Vec<usize> = ahead.by_ref().take(500).map(place).collect();
                assert!(next.iter().enumerate().all(|(at, heard)| first + 1 + at == *heard), "{name}: {to} s");
            }
            // Many at once: the last one counts.
            for to in 0..40 {
                ahead.try_seek(secs(to as f32 / 10.)).unwrap();
            }
            assert!(place(next_sound(&mut ahead)).abs_diff(RATE as usize * 39 / 10) <= 1, "{name}");
        }
    }

    #[test]
    fn a_jump_in_a_compressed_song_lands_where_one_in_the_whole_song_does() {
        for (name, bytes) in SONGS {
            // A place that is here, and one that has yet to come.
            for (to, here) in [(200, bytes.len() * 3 / 4), (300, bytes.len() / 4)] {
                let to = Duration::from_millis(to);
                let mut whole = Audio::from_bytes(bytes).unwrap().samples();
                whole.try_seek(to).unwrap();
                let right: Vec<f32> = whole.collect();
                let (_server, song) = begun(bytes, here, Some(bytes.len() as u64), nothing_out_of_turn());
                let mut ahead = Ahead::new(&song).unwrap();
                ahead.try_seek(to).unwrap();
                let mut got = Vec::new();
                let began = Instant::now();
                while let Some(sound) = ahead.next() {
                    assert!(began.elapsed() < Duration::from_secs(5), "{name}: {} of {}", got.len(), right.len());
                    if ahead.silence == 0 {
                        got.push(sound);
                    }
                }
                // AAC fills in some noise by chance, which goes on where it was before the jump.
                let near = if name.contains("M4A") || name == "AAC" { 0.05 } else { 1e-6 };
                let other = got.iter().zip(&right).position(|(got, right)| (got - right).abs() > near);
                assert!(other.is_none(), "{name}, {to:?}: other from {other:?} of {}", got.len());
                assert_eq!(got.len(), right.len(), "{name}, {to:?}");
            }
        }
    }

    #[test]
    fn a_song_with_its_index_at_the_end_begins_before_the_middle_is_here() {
        // With room between its sound and its index, which the sound does not mind.
        let bytes: &[u8] = include_bytes!("testdata/aac-5.1-fdk.m4a");
        let index = bytes.windows(4).position(|four| four == b"moov").unwrap() - 4;
        let room = [&800_000u32.to_be_bytes()[..], b"free", &vec![0; 799_992]].concat();
        let long = [&bytes[..index], &room, &bytes[index..]].concat();
        let asked = Arc::new(Mutex::new(Vec::new()));
        let (kept, all) = (asked.clone(), long.clone());
        let part: Part = Box::new(move |range| {
            let bytes = all[range.start as usize..range.end as usize].to_vec();
            kept.lock().unwrap().push(range);
            Ok(Some(Box::new(Slow(bytes)) as Body))
        });
        let (_server, song) = begun(&long, 64, Some(long.len() as u64), Some(part));
        let mut ahead = Ahead::new(&song).unwrap();
        ahead.try_seek(Duration::from_millis(100)).unwrap();
        next_sound(&mut ahead);
        assert!(song.loaded().unwrap() < 0.5);
        // Its index, with a little before it, and then the rest in one go.
        let asked: Vec<usize> = asked.lock().unwrap().iter().map(|range| range.start as usize).collect();
        assert!(asked.len() == 2 && asked[0] + 64 * 1024 >= index + room.len() && asked[1] < 100_000, "{asked:?}");
    }

    /// A server that gives parts, and is not to be asked for any.
    fn nothing_out_of_turn() -> Option<Part> {
        Some(Box::new(|range| panic!("asked for {range:?}")))
    }

    #[test]
    fn a_jump_past_what_is_here_waits_for_it() {
        for _ in 0..10 {
            jump_past_what_is_here();
        }
    }

    /// Which goes wrong only now and then, if it does: threads meet here.
    fn jump_past_what_is_here() {
        let bytes = long_song(8);
        let (server, song) = begun(&bytes, secs_of(2.5), None, None);
        let mut ahead = Ahead::new(&song).unwrap();
        ahead.try_seek(Duration::from_secs(4)).unwrap();
        std::thread::sleep(Duration::from_millis(30));
        assert!(ahead.by_ref().take(RATE as usize / 2).all(|sound| sound == 0.));
        assert!(ahead.wait().waiting());
        // And back again, while the decoder waits: it need not wait any more.
        ahead.try_seek(Duration::from_secs(1)).unwrap();
        assert!(place(next_sound(&mut ahead)).abs_diff(RATE as usize) <= 1);
        ahead.try_seek(Duration::from_secs(4)).unwrap();
        server.send(Some(bytes[secs_of(2.5)..].to_vec())).unwrap();
        let first = place(next_sound(&mut ahead));
        assert!(first.abs_diff(4 * RATE as usize) <= 1, "{first}");
        // It is told that it waits only where that takes a while.
        assert!(!ahead.wait().waiting());
    }

    #[test]
    fn a_song_that_breaks_off_is_not_over() {
        let bytes = long_song(8);
        let (server, song) = begun(&bytes, secs_of(4.), Some(bytes.len() as u64), None);
        let mut ahead = Ahead::new(&song).unwrap();
        let wait = ahead.wait();
        server.send(None).unwrap();
        assert!(song.wait().is_err());
        // What came is played.
        assert!(!wait.broken());
        let heard = ahead.by_ref().take_while(|sound| *sound != 0.).count();
        assert!((RATE as usize * 7 / 2..=RATE as usize * 4).contains(&heard), "{heard}");
        // Then it stays silent, and says so, however long that is.
        assert!(ahead.by_ref().take(20 * RATE as usize).all(|sound| sound == 0.));
        assert!(wait.waiting() && wait.broken());
        // What was heard can be heard again.
        ahead.try_seek(Duration::from_secs(2)).unwrap();
        assert!(!wait.broken());
        assert!(place(next_sound(&mut ahead)).abs_diff(2 * RATE as usize) <= 1);
    }

    #[test]
    fn a_song_that_broke_off_can_be_heard_again_from_its_beginning() {
        for (name, bytes) in SONGS.into_iter().filter(|(name, _)| !name.contains("M4A")) {
            let (server, song) = begun(bytes, bytes.len() * 3 / 4, Some(bytes.len() as u64), None);
            // First, as some of these are too short to begin with before their end.
            server.send(None).unwrap();
            assert!(song.wait().is_err());
            // An Ogg page that is not all here says nothing.
            let Ok(mut ahead) = Ahead::new(&song) else {
                assert!(name.contains("Opus") || name == "Vorbis", "{name}");
                continue;
            };
            for _ in 0..2 {
                ahead.try_seek(Duration::ZERO).unwrap();
                next_sound(&mut ahead);
                assert!(!ahead.wait().broken(), "{name}");
            }
        }
    }

    #[test]
    fn a_song_that_is_over_can_be_gone_back_in() {
        let bytes = long_song(2);
        let (server, song) = begun(&bytes, bytes.len(), None, None);
        // Opened before it is known to be whole.
        let mut ahead = Ahead::new(&song).unwrap();
        drop(server);
        assert_eq!(ahead.by_ref().filter(|sound| *sound != 0.).count(), 2 * RATE as usize);
        ahead.try_seek(Duration::from_secs(1)).unwrap();
        assert!(place(next_sound(&mut ahead)).abs_diff(RATE as usize) <= 1);
    }

    #[test]
    fn what_is_no_song_is_an_error() {
        let page = [b"<!doctype html>".as_slice(), &[b' '; 500]].concat();
        let (server, song) = begun(&page, page.len(), None, None);
        drop(server);
        assert!(Ahead::new(&song).is_err());
        // And one that breaks off before there is any sound says why.
        let bytes = long_song(1);
        let (server, song) = begun(&bytes, 64, Some(bytes.len() as u64), None);
        server.send(None).unwrap();
        assert!(Ahead::new(&song).is_ok_and(|ahead| !ahead.ready.is_empty() || ahead.last.is_some()) || song.broken().is_some());
    }

    #[test]
    fn the_threads_end_with_the_sound() {
        let bytes = long_song(8);
        // One waits for bytes, the other for room to put its sound.
        for here in [secs_of(2.5), bytes.len()] {
            let (server, song) = begun(&bytes, here, None, None);
            let ahead = Ahead::new(&song).unwrap();
            drop(song);
            drop(ahead);
            let began = Instant::now();
            while server.send(Some(vec![0; 10])).is_ok() {
                assert!(began.elapsed() < Duration::from_secs(5), "still fetching");
                std::thread::sleep(Duration::from_millis(1));
            }
        }
    }
}
