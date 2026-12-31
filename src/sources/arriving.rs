//! A song that can be played while it is still being fetched.
//!
//! [`Arriving`] is that song. A thread of its own writes down what the server
//! sends, from the beginning on, and a `Reader` gives it to a decoder, which
//! waits where it asks for bytes that are not here yet. So there is never a
//! gap in what is here: whatever lies before a place that was heard can be
//! heard again without asking the server. A server that gives parts of a file
//! is asked for the rest of the song where a connection broke. The one other
//! part that is asked for is the end of a song that has its index there, as it
//! cannot be played without that.
//!
//! Once the song is whole it goes into the song cache, and is read from there.
//! When nobody has it any more, the fetching pauses, and the song stays for a
//! while ([`Recent`]) or is let go of.

use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};
use std::ops::Range;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use anyhow::{Result, anyhow, bail};

use super::Codec;
use super::recent::{Place, Recent};

/// The bytes of a reply, as they come.
pub(crate) type Body = Box<dyn Read + Send>;

/// Asks for a part of the song, from one byte up to another. `None` when the
/// server sends something else than that part.
pub(crate) type Part = Box<dyn Fn(Range<u64>) -> Result<Option<Body>> + Send>;

/// A reply that has begun to come.
pub(crate) struct Incoming {
    pub body: Body,
    /// Its length in bytes, where the server says it first.
    pub length: Option<u64>,
    /// How to ask for a part of it, where the server gives parts.
    pub part: Option<Part>,
}

impl Incoming {
    /// Read on until `head` holds `enough` bytes, or all there is.
    pub fn read_until(&mut self, head: &mut Vec<u8>, enough: usize) -> io::Result<()> {
        let mut piece = [0u8; 16 * 1024];
        while head.len() < enough {
            match self.body.read(&mut piece)? {
                0 => break,
                read => head.extend_from_slice(&piece[..read]),
            }
        }
        Ok(())
    }
}

/// How far ahead of what is coming the index of a song may lie and still be
/// waited for, in bytes. For one further on the server is asked.
const NEAR: u64 = 256 * 1024;

/// How long a song that nobody has any more stays, to be there if it is played
/// again: it is one tap on "next" too many, or one step back in the queue.
const STAYS: Duration = Duration::from_secs(10 * 60);
/// How long its connection is kept for it, with nothing read from it, where
/// the server gives no parts. After that it is let go of: it could not go on.
const LINE_STAYS: Duration = if cfg!(test) { Duration::from_millis(200) } else { Duration::from_secs(60) };

/// How long to wait before each new try after a connection broke, in
/// milliseconds. The last holds for every try after it.
const AGAIN_AFTER: [u64; 5] = if cfg!(test) { [5; 5] } else { [250, 1000, 2000, 4000, 8000] };
/// How long at most while a listener sits in silence.
const SILENT_FOR: Duration = Duration::from_secs(2);
/// A song of which nothing came for this long is given up.
const GIVE_UP_AFTER: Duration = if cfg!(test) { Duration::from_millis(100) } else { Duration::from_secs(60) };

const LOST: &str = "The connection to the server was lost.";

/// How long after the index of a song did not come it is asked for again.
const REACH_AGAIN: Duration = Duration::from_secs(2);

/// A song held in memory, whole.
#[derive(Clone)]
pub(crate) struct Whole(Arc<Vec<u8>>);

impl AsRef<[u8]> for Whole {
    fn as_ref(&self) -> &[u8] {
        &self.0
    }
}

/// Why a song will not come any further.
#[derive(Clone, Debug, PartialEq)]
pub struct Broken {
    /// In words for the listener.
    pub why: String,
    /// All that the server had to send came, and it is not all of the song: a
    /// copy whose converter stopped part-way. Asked for again it would come
    /// the same, so the song's own file is what to ask for.
    pub cut_short: bool,
}

enum Held {
    /// As long as the song from the start where its length is known, and
    /// growing where it is not.
    Coming(Vec<u8>),
    Whole(Whole),
    File(PathBuf),
}

struct State {
    held: Held,
    /// The stretches that are here, in order, none touching the next.
    here: Vec<Range<u64>>,
    length: Option<u64>,
    /// About how long it will be, where the server did not say.
    expected: Option<u64>,
    /// Whether parts can be asked for.
    parts: bool,
    /// Where a decoder waits.
    wanted: Option<u64>,
    /// Whether the place it waits for is fetched before what lies between.
    reaches: bool,
    /// Set once no more bytes come.
    end: Option<Result<(), Broken>>,
    /// Set once all is done, the song cache included.
    over: bool,
    /// How many have the song.
    users: usize,
    /// When the last of them let go of it.
    left: Option<Instant>,
    /// Whether it stays for a while then, and its connection with it.
    stays: bool,
    line_stays: bool,
    /// It was skipped before any of it was heard.
    skipped: bool,
    /// It is let go of, or in the song cache: not to be had from here.
    gone: bool,
}

impl State {
    /// For how long nobody has had it. `None` while somebody has.
    fn idle(&self) -> Option<Duration> {
        (self.users == 0).then(|| self.left.map_or(Duration::ZERO, |left| left.elapsed()))
    }

    /// For how much longer it stays, now that nobody has it.
    fn stays_for(&self, idle: Duration) -> Option<Duration> {
        STAYS.checked_sub(idle).filter(|left| self.stays && !left.is_zero())
    }
}

pub(super) struct Shared {
    state: Mutex<State>,
    more: Condvar,
}

impl Shared {
    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn wait<'a>(&self, state: MutexGuard<'a, State>, at_most: Duration) -> MutexGuard<'a, State> {
        self.more.wait_timeout(state, at_most).unwrap_or_else(PoisonError::into_inner).0
    }

    /// When the last of its users let go of it, and how many bytes of memory
    /// it takes meanwhile. `None` while somebody has it.
    pub fn left(&self) -> Option<(Instant, usize)> {
        let state = self.state();
        let bytes = match &state.held {
            // Room that nothing was written to yet is not taken.
            Held::Coming(_) => state.here.iter().map(|range| range.end - range.start).sum::<u64>() as usize,
            Held::Whole(whole) => whole.0.len(),
            Held::File(_) => 0,
        };
        state.left.filter(|_| state.users == 0 && !state.gone).map(|left| (left, bytes))
    }

    pub fn is_whole(&self) -> bool {
        !matches!(self.state().held, Held::Coming(_))
    }

    /// Whether it is of use to keep its connection. Where the server gives
    /// parts, the rest is asked for when the song is played again: a
    /// connection that nothing is read from still fills up, and takes that
    /// from the song that is on.
    pub fn needs_line(&self) -> bool {
        let state = self.state();
        !state.parts && !state.skipped && matches!(state.held, Held::Coming(_))
    }

    /// Whether it is to stay, now that nobody has it, and its connection.
    pub fn keep(&self, stays: bool, line: bool) {
        let mut state = self.state();
        if state.users == 0 {
            (state.stays, state.line_stays) = (stays, line);
            self.more.notify_all();
        }
    }
}

/// The end of the stretch that holds this place, or `None` when it is not here.
fn here_until(here: &[Range<u64>], at: u64) -> Option<u64> {
    here.iter().find(|range| range.contains(&at)).map(|range| range.end)
}

/// The first stretch that is missing at or after `from`.
fn missing(here: &[Range<u64>], from: u64, length: u64) -> Option<Range<u64>> {
    let start = here_until(here, from).unwrap_or(from);
    let end = here.iter().map(|range| range.start).find(|begin| *begin > start).unwrap_or(length);
    (start < length).then_some(start..end)
}

fn add(here: &mut Vec<Range<u64>>, new: Range<u64>) {
    let (mut start, mut end) = (new.start, new.end);
    here.retain(|range| {
        let apart = range.end < start || range.start > end;
        if !apart {
            (start, end) = (start.min(range.start), end.max(range.end));
        }
        apart
    });
    let at = here.partition_point(|range| range.start < start);
    here.insert(at, start..end);
}

/// Has the song fetched for as long as somebody has it.
struct Handle {
    shared: Arc<Shared>,
    recent: Option<Recent>,
}

impl Handle {
    /// `None` when the song can no longer be had.
    fn new(shared: Arc<Shared>, recent: Option<Recent>) -> Option<Self> {
        let mut state = shared.state();
        if state.gone || matches!(state.end, Some(Err(_))) || (state.users == 0 && state.left.is_some() && !state.stays) {
            return None;
        }
        state.users += 1;
        (state.left, state.line_stays, state.skipped) = (None, true, false);
        shared.more.notify_all();
        drop(state);
        Some(Self { shared, recent })
    }
}

impl Drop for Handle {
    fn drop(&mut self) {
        let mut state = self.shared.state();
        state.users -= 1;
        let last = state.users == 0;
        if last {
            state.left = Some(Instant::now());
        }
        drop(state);
        self.shared.more.notify_all();
        if let Some(recent) = self.recent.as_ref().filter(|_| last) {
            recent.trim();
        }
    }
}

/// A song on its way from a server, which can be played meanwhile
/// ([`crate::player::Audio::arriving`]). Every copy of this is the same song.
/// With the last one dropped the fetching pauses, and the song stays for some
/// minutes: [`super::song`] gives it out again as far as it has come.
#[derive(Clone)]
pub struct Arriving {
    handle: Arc<Handle>,
    codec: Option<Codec>,
}

/// What is done with a song once all of it is here.
pub(crate) struct Ending {
    /// Puts right what could not be known before the end. It may change
    /// bytes, but not how many there are: a decoder is reading them.
    pub mend: Box<dyn FnOnce(&mut [u8]) + Send>,
    /// Whether it is all of the song.
    pub check: Box<dyn FnOnce(&Whole) -> Result<(), Broken> + Send>,
    /// Puts it into the song cache and says where, if it is to go there.
    pub keep: Box<dyn FnOnce(&Whole) -> Option<PathBuf> + Send>,
}

impl Arriving {
    /// Go on fetching what has begun to come. `head` is what was read of it.
    /// `place`: what it is known by among the songs played recently. Without
    /// one it goes when it is let go of.
    pub(crate) fn start(
        head: Vec<u8>,
        incoming: Incoming,
        codec: Option<Codec>,
        limit: u64,
        ending: Ending,
        place: Option<Place>,
    ) -> Result<Self> {
        let Incoming { body, length, part } = incoming;
        if length.is_some_and(|length| length > limit) {
            bail!("The server's file is too large to be a song.");
        }
        // A length that is not kept to must not cut off what has come.
        let length = length.filter(|length| *length >= head.len() as u64);
        let at = head.len() as u64;
        let bytes = match length {
            None => head,
            Some(length) => {
                // Asked for first, as running out of memory cannot be caught afterwards.
                Vec::<u8>::new().try_reserve_exact(length as usize).map_err(|_| anyhow!("There is no room in memory for this song."))?;
                let mut bytes = vec![0; length as usize];
                bytes[..head.len()].copy_from_slice(&head);
                bytes
            }
        };
        let part = part.filter(|_| length.is_some());
        let state = State {
            held: Held::Coming(bytes),
            here: if at > 0 { vec![0..at] } else { Vec::new() },
            length,
            expected: place.as_ref().and_then(|place| place.expected),
            parts: part.is_some(),
            wanted: None,
            reaches: false,
            end: None,
            over: false,
            users: 0,
            left: None,
            stays: place.is_some(),
            line_stays: true,
            skipped: false,
            gone: false,
        };
        let shared = Arc::new(Shared { state: Mutex::new(state), more: Condvar::new() });
        let recent = place.as_ref().map(|place| place.recent.clone());
        let handle = Handle::new(shared.clone(), recent.clone()).ok_or_else(|| anyhow!("this song is gone already"))?;
        let song = Self { handle: Arc::new(handle), codec };
        if let Some(place) = place {
            place.take(&shared, codec);
        }
        let fetching = Fetching { shared: shared.clone(), recent: recent.clone(), body: Some(body), at, until: length, part, limit, no_reach_before: None };
        if let Err(err) = std::thread::Builder::new().name("song".into()).spawn(move || fetching.run(ending)) {
            if let Some(recent) = recent {
                recent.forget(&shared);
            }
            return Err(err.into());
        }
        Ok(song)
    }

    /// A song that was let go of a while ago, or that somebody has.
    pub(super) fn again(shared: &Arc<Shared>, recent: &Recent, codec: Option<Codec>) -> Option<Self> {
        let handle = Handle::new(shared.clone(), Some(recent.clone()))?;
        Some(Self { handle: Arc::new(handle), codec })
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.handle.shared.state()
    }

    /// It was skipped before any of it was heard, so nobody will miss it.
    pub(super) fn skip(&self) {
        self.state().skipped = true;
    }

    /// Whether no more of it comes: it is whole, or broken off.
    pub fn is_over(&self) -> bool {
        self.state().over
    }

    /// Why it broke off, if it did.
    pub fn broken(&self) -> Option<Broken> {
        self.state().end.clone()?.err()
    }

    /// Its place in the song cache, once it is there.
    pub fn file(&self) -> Option<PathBuf> {
        match &self.state().held {
            Held::File(path) => Some(path.clone()),
            _ => None,
        }
    }

    /// How much of it is here, from its beginning on, as a part of the whole:
    /// 1 when all of it is. For a song whose size the server did not say this
    /// is a guess. `None` where there is nothing to guess from.
    pub fn loaded(&self) -> Option<f32> {
        let state = self.state();
        if !matches!(state.held, Held::Coming(_)) {
            return Some(1.);
        }
        let here = here_until(&state.here, 0).unwrap_or(0) as f64;
        let part = |whole: u64| (whole > 0).then(|| (here / whole as f64) as f32);
        match state.length {
            Some(length) => part(length),
            None => part(state.expected?).map(|part| part.min(0.99)),
        }
    }

    /// Its size in bytes, once that is known.
    pub fn size(&self) -> Option<u64> {
        self.state().length
    }

    /// How many bytes of memory it takes, or will take once it is whole.
    /// Nothing once it is read from the song cache.
    pub fn in_memory(&self) -> usize {
        let state = self.state();
        match &state.held {
            Held::Coming(bytes) => bytes.len(),
            Held::Whole(whole) => whole.0.len(),
            Held::File(_) => 0,
        }
    }

    /// Wait until no more of it comes.
    pub fn wait(&self) -> Result<(), Broken> {
        self.wait_unless(&AtomicBool::new(false)).unwrap_or(Ok(()))
    }

    /// The same, or `None` once `stop` is set.
    pub(crate) fn wait_unless(&self, stop: &AtomicBool) -> Option<Result<(), Broken>> {
        let mut state = self.state();
        while !state.over {
            if stop.load(Ordering::Relaxed) {
                return None;
            }
            state = self.handle.shared.wait(state, LOOK);
        }
        Some(state.end.clone().unwrap_or(Ok(())))
    }

    pub(crate) fn codec(&self) -> Option<Codec> {
        self.codec
    }

    /// Whether all of it is here, so that a decoder can go anywhere in it.
    pub(crate) fn is_whole(&self) -> bool {
        self.handle.shared.is_whole()
    }

    /// Whether the server can be asked for parts of it.
    pub(crate) fn gives_parts(&self) -> bool {
        self.state().parts
    }

    /// While this is on, a place that a decoder asks for is fetched before all
    /// that lies between.
    pub(crate) fn reach(&self, on: bool) {
        self.state().reaches = on;
        self.handle.shared.more.notify_all();
    }

    /// Reads it from the start. `stop` ends any wait with an error.
    pub(crate) fn reader(&self, stop: Arc<AtomicBool>) -> Reader {
        Reader { shared: self.handle.shared.clone(), at: 0, file: None, table: None, stop }
    }

    /// For a FLAC file: reads it without the table of places in it, and says
    /// how much of it is here. With these its decoder looks for a place in what
    /// is here first, and goes on from the end of that. With the table or the
    /// real length it would look in what has yet to come. `None` for any other
    /// format.
    pub(crate) fn flac_reader(&self, stop: Arc<AtomicBool>) -> Option<(Reader, u64)> {
        let state = self.state();
        let Held::Coming(bytes) = &state.held else { return None };
        let here = here_until(&state.here, 0)?;
        let table = flac_table(bytes.get(..here as usize)?)?;
        drop(state);
        Some((Reader { table, ..self.reader(stop) }, here))
    }
}

/// Where the block with the table of places begins in a FLAC file, if there is
/// one. The outer `None`: it is no such file, or not all of its head is here.
fn flac_table(bytes: &[u8]) -> Option<Option<u64>> {
    const TABLE: u8 = 3;
    let mut at = bytes.starts_with(b"fLaC").then_some(4)?;
    loop {
        let [kind, size @ ..] = *bytes.get(at..at + 4)?.first_chunk::<4>()?;
        if kind & 0x7f == TABLE {
            return Some(Some(at as u64));
        }
        at += 4 + u32::from_be_bytes([0, size[0], size[1], size[2]]) as usize;
        if kind & 0x80 != 0 {
            return (at < bytes.len()).then_some(None);
        }
    }
}

/// The thread's side of it.
struct Fetching {
    shared: Arc<Shared>,
    recent: Option<Recent>,
    /// What is coming, from `at` up to `until`.
    body: Option<Body>,
    at: u64,
    until: Option<u64>,
    part: Option<Part>,
    limit: u64,
    no_reach_before: Option<Instant>,
}

/// What to do next.
enum Step {
    Read,
    Ask(Range<u64>),
    /// Nothing comes, and no part can be asked for.
    Stuck,
    Whole,
    /// Nobody has the song: wait for so long at most, and look again.
    Rest(Duration),
    /// And its connection is not to be kept.
    HangUp,
    Gone,
}

impl Fetching {
    fn run(mut self, ending: Ending) {
        self.see_to_it(ending);
        self.stay();
        if let Some(recent) = &self.recent {
            recent.forget(&self.shared);
        }
    }

    /// Keep a song that is held in memory for as long as it is to be had.
    fn stay(&self) {
        const LONG: Duration = Duration::from_secs(3600);
        let mut state = self.shared.state();
        while self.recent.is_some() && matches!((&state.held, &state.end), (Held::Whole(_), Some(Ok(())))) {
            let more = match state.idle() {
                None => Some(LONG),
                Some(idle) => state.stays_for(idle),
            };
            let Some(more) = more else { break };
            state = self.shared.wait(state, more);
        }
        state.gone = true;
    }

    fn see_to_it(&mut self, ending: Ending) {
        let fetched = self.fetch();
        // The connection goes back before the rest is done.
        self.body = None;
        let mut state = self.shared.state();
        if state.gone {
            return;
        }
        if let Err(why) = fetched {
            state.end = Some(Err(Broken { why, cut_short: false }));
            state.over = true;
            self.shared.more.notify_all();
            return;
        }
        let mut bytes = match &mut state.held {
            Held::Coming(bytes) => std::mem::take(bytes),
            _ => Vec::new(),
        };
        (ending.mend)(&mut bytes);
        // One that came without its length was given room as it grew.
        bytes.shrink_to_fit();
        let whole = Whole(Arc::new(bytes));
        state.held = Held::Whole(whole.clone());
        self.shared.more.notify_all();
        drop(state);

        let checked = (ending.check)(&whole);
        let good = checked.is_ok();
        self.shared.state().end = Some(checked);
        self.shared.more.notify_all();

        // Written without the lock: it may take a second on a slow card.
        let kept = if good { (ending.keep)(&whole) } else { None };
        let mut state = self.shared.state();
        if let Some(path) = kept {
            state.held = Held::File(path);
        }
        state.over = true;
        self.shared.more.notify_all();
    }

    fn step(&self) -> Step {
        let mut state = self.shared.state();
        if state.length.is_some_and(|length| missing(&state.here, 0, length).is_none()) {
            return Step::Whole;
        }
        if let Some(idle) = state.idle() {
            let line = self.body.is_some() && state.line_stays && idle < LINE_STAYS;
            return match state.stays_for(idle) {
                Some(_) if line => Step::Rest(LINE_STAYS - idle),
                Some(more) if self.part.is_some() && self.body.is_none() => Step::Rest(more),
                Some(_) if self.part.is_some() => Step::HangUp,
                _ => {
                    state.gone = true;
                    Step::Gone
                }
            };
        }
        let Some(length) = state.length else {
            return if self.body.is_some() { Step::Read } else { Step::Stuck };
        };
        let first = missing(&state.here, 0, length).unwrap_or(length..length);
        // It has come to a stretch that is here already.
        let going = self.body.is_some()
            && self.until.is_none_or(|until| self.at < until)
            && here_until(&state.here, self.at).is_none();
        if state.reaches
            && self.part.is_some()
            && let Some(wanted) = state.wanted.filter(|at| *at < length && here_until(&state.here, *at).is_none())
            && !(going && wanted.checked_sub(self.at).is_some_and(|ahead| ahead <= NEAR))
            && self.no_reach_before.is_none_or(|when| Instant::now() >= when)
            && let Some(hole) = missing(&state.here, wanted, length)
        {
            return Step::Ask(hole);
        }
        match going {
            true => Step::Read,
            false if self.part.is_none() => Step::Stuck,
            false => Step::Ask(first),
        }
    }

    /// Fetch until the song is whole. The error is why it will not be, in
    /// words for the listener.
    fn fetch(&mut self) -> Result<(), String> {
        let mut piece = vec![0u8; 64 * 1024];
        let (mut tries, mut last) = (0, Instant::now());
        loop {
            let trouble = match self.step() {
                Step::Whole | Step::Gone => return Ok(()),
                Step::Rest(at_most) => {
                    let state = self.shared.state();
                    if state.users == 0 {
                        drop(self.shared.wait(state, at_most));
                    }
                    // The rest it had is no silence of the server.
                    (tries, last) = (0, Instant::now());
                    continue;
                }
                Step::HangUp => {
                    self.body = None;
                    continue;
                }
                Step::Stuck => return Err(LOST.into()),
                Step::Ask(range) => match self.part.as_ref().map(|part| part(range.clone())) {
                    Some(Ok(Some(body))) => {
                        (self.body, self.at, self.until) = (Some(body), range.start, Some(range.end));
                        continue;
                    }
                    // It said it gives parts, and does not.
                    Some(Ok(None)) | None => {
                        self.part = None;
                        self.shared.state().parts = false;
                        continue;
                    }
                    Some(Err(err)) if self.body.is_some() => {
                        log::warn!("could not get the index of a song: {err:#}");
                        self.no_reach_before = Some(Instant::now() + REACH_AGAIN);
                        continue;
                    }
                    Some(Err(err)) => format!("{err:#}"),
                },
                Step::Read => match self.read(&mut piece) {
                    Ok(true) => {
                        (tries, last) = (0, Instant::now());
                        continue;
                    }
                    Ok(false) => return Ok(()),
                    Err(why) => why,
                },
            };
            self.body = None;
            // The first new try is made however long the silence before it was.
            let again = self.part.is_some() && (tries == 0 || last.elapsed() < GIVE_UP_AFTER);
            // Said once at its beginning and once at its end, not at every try.
            if tries == 0 || !again {
                log::warn!("a song stopped coming, {}: {trouble}", if again { "asking for the rest" } else { "for good" });
            }
            if !again {
                return Err(LOST.into());
            }
            let (began, pause) = (Instant::now(), Duration::from_millis(AGAIN_AFTER[tries.min(AGAIN_AFTER.len() - 1)]));
            tries += 1;
            let mut state = self.shared.state();
            while state.users > 0 {
                let pause = if state.wanted.is_some() { pause.min(SILENT_FOR) } else { pause };
                let Some(left) = pause.checked_sub(began.elapsed()).filter(|left| !left.is_zero()) else { break };
                state = self.shared.wait(state, left);
            }
        }
    }

    /// Read a piece and write it down. False at the end of a song that did
    /// not say how long it is.
    fn read(&mut self, piece: &mut [u8]) -> Result<bool, String> {
        let Some(body) = &mut self.body else { return Err("nothing is coming".into()) };
        let room = self.until.map_or(piece.len() as u64, |until| (until - self.at).min(piece.len() as u64)) as usize;
        let read = body.read(&mut piece[..room]).map_err(|err| err.to_string())?;
        if read == 0 {
            if self.until.is_some() {
                return Err("the connection was closed".into());
            }
            self.shared.state().length = Some(self.at);
            return Ok(false);
        }
        let to = self.at + read as u64;
        if to > self.limit {
            return Err("it is too large to be a song".into());
        }
        let mut state = self.shared.state();
        if let Held::Coming(bytes) = &mut state.held {
            let at = self.at as usize;
            if bytes.len() < at + read {
                bytes.resize(at + read, 0);
            }
            bytes[at..at + read].copy_from_slice(&piece[..read]);
        }
        add(&mut state.here, self.at..to);
        drop(state);
        self.shared.more.notify_all();
        self.at = to;
        Ok(true)
    }
}

/// How often a wait looks whether it is to stop.
const LOOK: Duration = Duration::from_millis(100);

/// Reads an arriving song, and waits where it is not here yet.
pub(crate) struct Reader {
    shared: Arc<Shared>,
    at: u64,
    /// The song in the cache, once it is read from there.
    file: Option<File>,
    /// Where a block begins that is to be passed over.
    table: Option<u64>,
    stop: Arc<AtomicBool>,
}

impl Read for Reader {
    fn read(&mut self, into: &mut [u8]) -> io::Result<usize> {
        let from = self.at;
        let read = self.read_on(into)?;
        if let Some(at) = self.table.and_then(|table| table.checked_sub(from))
            && let Some(kind) = into[..read].get_mut(at as usize)
        {
            // Room left free, as a decoder takes it.
            *kind = (*kind & 0x80) | 1;
        }
        Ok(read)
    }
}

impl Reader {
    fn read_on(&mut self, into: &mut [u8]) -> io::Result<usize> {
        if into.is_empty() {
            return Ok(0);
        }
        let shared = self.shared.clone();
        let mut state = shared.state();
        loop {
            if self.stop.load(Ordering::Relaxed) {
                state.wanted = None;
                return Err(io::Error::other("no longer wanted"));
            }
            if self.file.is_none() && let Held::File(path) = &state.held {
                let mut file = File::open(path)?;
                file.seek(SeekFrom::Start(self.at))?;
                self.file = Some(file);
            }
            if let Some(file) = &mut self.file {
                drop(state);
                let read = file.read(into)?;
                self.at += read as u64;
                return Ok(read);
            }
            let bytes: &[u8] = match &state.held {
                Held::Coming(bytes) => bytes,
                Held::Whole(whole) => whole.as_ref(),
                Held::File(_) => &[],
            };
            if let Some(end) = here_until(&state.here, self.at)
                && let Some(here) = bytes.get(self.at as usize..end as usize)
            {
                let read = here.len().min(into.len());
                into[..read].copy_from_slice(&here[..read]);
                self.at += read as u64;
                state.wanted = None;
                return Ok(read);
            }
            match &state.end {
                Some(Ok(())) => return Ok(0),
                // At its end, where all that was sent is read.
                Some(Err(broken)) if broken.cut_short => return Ok(0),
                Some(Err(broken)) => return Err(io::Error::other(broken.why.clone())),
                None => {}
            }
            state.wanted = Some(self.at);
            state = shared.wait(state, LOOK);
        }
    }
}

impl Seek for Reader {
    fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
        let from_the_end = |by: i64| {
            let mut state = self.shared.state();
            loop {
                if let Some(length) = state.length {
                    return Ok(length.checked_add_signed(by));
                }
                if state.end.is_some() || self.stop.load(Ordering::Relaxed) {
                    return Err(io::Error::other("the song's length is not known"));
                }
                state = self.shared.wait(state, LOOK);
            }
        };
        let at = match to {
            SeekFrom::Start(at) => Some(at),
            SeekFrom::Current(by) => self.at.checked_add_signed(by),
            SeekFrom::End(by) => from_the_end(by)?,
        };
        self.at = at.ok_or_else(|| io::Error::from(io::ErrorKind::InvalidInput))?;
        if let Some(file) = &mut self.file {
            file.seek(SeekFrom::Start(self.at))?;
        }
        Ok(self.at)
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::sync::mpsc::{Receiver, Sender, channel};

    /// A body that gives what is sent into it: bytes, or a break.
    struct Fed {
        pieces: Receiver<Option<Vec<u8>>>,
        left: Vec<u8>,
    }

    impl Read for Fed {
        fn read(&mut self, into: &mut [u8]) -> io::Result<usize> {
            if self.left.is_empty() {
                match self.pieces.recv() {
                    Ok(Some(piece)) => self.left = piece,
                    Ok(None) => return Err(io::Error::other("the line broke")),
                    Err(_) => return Ok(0),
                }
            }
            let read = self.left.len().min(into.len());
            into[..read].copy_from_slice(&self.left[..read]);
            self.left.drain(..read);
            Ok(read)
        }
    }

    pub(crate) fn fed() -> (Sender<Option<Vec<u8>>>, Body) {
        let (sender, pieces) = channel();
        (sender, Box::new(Fed { pieces, left: Vec::new() }))
    }

    /// The whole of a reply.
    pub(crate) fn all_of(mut incoming: Incoming) -> Vec<u8> {
        let mut bytes = Vec::new();
        incoming.body.read_to_end(&mut bytes).unwrap();
        bytes
    }

    /// A server on this machine that has one file, whatever it is asked for.
    pub(crate) struct FileServer {
        pub base: String,
        asked: Arc<Mutex<Vec<String>>>,
    }

    impl FileServer {
        /// `parts`: whether it gives parts of the file. `breaks`: how many
        /// bytes the first reply stops after, with the line cut.
        pub fn start(file: Vec<u8>, parts: bool, breaks: Option<usize>) -> Self {
            use std::io::Write as _;
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let base = format!("http://{}", listener.local_addr().unwrap());
            let asked = Arc::new(Mutex::new(Vec::new()));
            let (kept, file) = (asked.clone(), Arc::new(file));
            std::thread::spawn(move || {
                for (nth, stream) in listener.incoming().enumerate() {
                    let Ok(mut stream) = stream else { continue };
                    let (kept, file) = (kept.clone(), file.clone());
                    std::thread::spawn(move || {
                        let mut request = Vec::new();
                        let mut piece = [0u8; 4096];
                        while !request.windows(4).any(|four| four == b"\r\n\r\n") {
                            match stream.read(&mut piece) {
                                Ok(read) if read > 0 => request.extend_from_slice(&piece[..read]),
                                _ => return,
                            }
                        }
                        let request = String::from_utf8_lossy(&request).into_owned();
                        let range = range_in(&request).filter(|_| parts);
                        kept.lock().unwrap().push(request);
                        let (first, last) = range.unwrap_or((0, file.len() - 1));
                        let status = if range.is_some() { "206 Partial Content" } else { "200 OK" };
                        let mut head = format!("HTTP/1.1 {status}\r\ncontent-type: audio/flac\r\nconnection: close\r\n");
                        head += &format!("content-length: {}\r\n", last + 1 - first);
                        if parts {
                            head += "accept-ranges: bytes\r\n";
                        }
                        if range.is_some() {
                            head += &format!("content-range: bytes {first}-{last}/{}\r\n", file.len());
                        }
                        let end = breaks.filter(|_| nth == 0).unwrap_or(last + 1);
                        let _ = stream.write_all((head + "\r\n").as_bytes());
                        let _ = stream.write_all(&file[first..end]);
                    });
                }
            });
            Self { base, asked }
        }

        /// The requests so far.
        pub fn asked(&self) -> Vec<String> {
            self.asked.lock().unwrap().clone()
        }

        /// The part each of them asked for.
        pub fn ranges(&self) -> Vec<Option<String>> {
            let part = |request: &String| {
                let mut lines = request.lines().filter_map(|line| line.split_once(": "));
                lines.find(|(name, _)| name.eq_ignore_ascii_case("range")).map(|(_, value)| value.to_string())
            };
            self.asked().iter().map(part).collect()
        }
    }

    fn range_in(request: &str) -> Option<(usize, usize)> {
        let (_, range) = request.split_once("bytes=")?;
        let (first, last) = range.lines().next()?.split_once('-')?;
        Some((first.parse().ok()?, last.parse().ok()?))
    }

    /// Nothing to put right, nothing to check, nowhere to keep it.
    pub(crate) fn plain() -> Ending {
        Ending { mend: Box::new(|_| {}), check: Box::new(|_| Ok(())), keep: Box::new(|_| None) }
    }

    fn song(len: usize) -> Vec<u8> {
        (0..len).map(|i| (i * 7 % 251) as u8).collect()
    }

    fn reader(song: &Arriving) -> Reader {
        song.reader(Arc::default())
    }

    /// The parts that were asked for.
    type Asked = Arc<Mutex<Vec<Range<u64>>>>;

    /// Gives any part of `song` at once, and writes down which.
    fn parts_of(song: &[u8]) -> (Part, Asked) {
        let asked = Asked::default();
        let (song, kept) = (song.to_vec(), asked.clone());
        let part = move |range: Range<u64>| {
            kept.lock().unwrap().push(range.clone());
            let part = song[range.start as usize..range.end as usize].to_vec();
            Ok(Some(Box::new(io::Cursor::new(part)) as Body))
        };
        (Box::new(part), asked)
    }

    #[test]
    fn stretches_are_kept_in_order_and_joined() {
        let mut here = Vec::new();
        for new in [10..20, 40..50, 0..5, 20..30, 4..11] {
            add(&mut here, new);
        }
        assert_eq!(here, [0..30, 40..50]);
        assert_eq!((here_until(&here, 29), here_until(&here, 30), here_until(&here, 40)), (Some(30), None, Some(50)));
        assert_eq!(missing(&here, 0, 60), Some(30..40));
        assert_eq!(missing(&here, 35, 60), Some(35..40));
        assert_eq!(missing(&here, 45, 60), Some(50..60));
        assert_eq!(missing(&here, 45, 50), None);
    }

    #[test]
    fn what_has_come_is_read_before_the_rest_is_there() {
        let whole = song(200_000);
        for length in [Some(whole.len() as u64), None] {
            let (server, body) = fed();
            let song = Arriving::start(whole[..100].to_vec(), Incoming { body, length, part: None }, None, 1 << 30, plain(), None).unwrap();
            let mut reader = reader(&song);
            let mut got = vec![0; 60_000];
            server.send(Some(whole[100..60_000].to_vec())).unwrap();
            reader.read_exact(&mut got).unwrap();
            assert!(got == whole[..60_000]);
            assert!(!song.is_over() && song.size() == length && !song.is_whole());
            // The rest comes while it is waited for.
            let waits = std::thread::spawn(move || {
                let mut rest = Vec::new();
                reader.read_to_end(&mut rest).map(|_| rest)
            });
            server.send(Some(whole[60_000..].to_vec())).unwrap();
            drop(server);
            assert!(waits.join().unwrap().unwrap() == whole[60_000..]);
            assert_eq!(song.wait(), Ok(()));
            assert_eq!((song.size(), song.in_memory()), (Some(200_000), 200_000));
            assert!(song.is_whole());
        }
    }

    #[test]
    fn a_place_far_ahead_comes_in_its_turn() {
        let whole = song(3_000_000);
        let (part, asked) = parts_of(&whole);
        let (server, body) = fed();
        let incoming = Incoming { body, length: Some(whole.len() as u64), part: Some(part) };
        let song = Arriving::start(whole[..1000].to_vec(), incoming, None, 1 << 30, plain(), None).unwrap();
        let mut reader = reader(&song);
        reader.seek(SeekFrom::End(-10)).unwrap();
        let mut last = [0; 10];
        let waits = std::thread::spawn(move || reader.read_exact(&mut last).map(|()| last));
        for piece in whole[1000..].chunks(500_000) {
            std::thread::sleep(Duration::from_millis(5));
            assert!(!waits.is_finished());
            server.send(Some(piece.to_vec())).unwrap();
        }
        assert_eq!(waits.join().unwrap().unwrap(), whole[whole.len() - 10..]);
        assert_eq!(song.wait(), Ok(()));
        assert!(asked.lock().unwrap().is_empty(), "{asked:?}");
    }

    #[test]
    fn an_index_at_the_end_is_asked_for_and_the_rest_comes_in_order_after() {
        let whole = song(3_000_000);
        let (part, asked) = parts_of(&whole);
        let (server, body) = fed();
        let incoming = Incoming { body, length: Some(whole.len() as u64), part: Some(part) };
        let song = Arriving::start(whole[..1000].to_vec(), incoming, None, 1 << 30, plain(), None).unwrap();
        assert!(song.gives_parts());
        song.reach(true);
        let mut reader = reader(&song);
        reader.seek(SeekFrom::End(-10)).unwrap();
        let mut last = [0; 10];
        let waits = std::thread::spawn(move || reader.read_exact(&mut last).map(|()| last));
        // The first connection still gives a little now and then.
        while !waits.is_finished() {
            let _ = server.send(Some(whole[1000..1001].to_vec()));
            std::thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(waits.join().unwrap().unwrap(), whole[whole.len() - 10..]);
        assert_eq!(song.wait(), Ok(()));
        let asked = asked.lock().unwrap().clone();
        assert_eq!(asked[0], 2_999_990..3_000_000);
        assert_eq!((asked.len(), asked[1].end), (2, 2_999_990), "{asked:?}");
    }

    /// A song among recent ones, of which nothing has come but `head`.
    fn placed(recent: &Recent, name: &str, head: &[u8], incoming: Incoming) -> Arriving {
        let arrived = super::super::Arrived { codec: None, bytes: 0, converted: false, fell_back: false };
        let place = Place { recent: recent.clone(), name: name.into(), arrived, expected: Some(1000) };
        Arriving::start(head.to_vec(), incoming, None, 1 << 30, plain(), Some(place)).unwrap()
    }

    /// Wait for something that another thread does.
    fn soon(what: &str, is: impl Fn() -> bool) {
        let began = Instant::now();
        while !is() {
            assert!(began.elapsed() < Duration::from_secs(5), "{what}");
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    /// Whether the connection is closed. It gives another byte to see that,
    /// as a read that waits for one cannot be ended.
    fn hung_up(server: &Sender<Option<Vec<u8>>>, whole: &[u8], next: &std::cell::Cell<usize>) -> bool {
        let at = next.replace(next.get() + 1);
        server.send(Some(vec![whole[at]])).is_err()
    }

    #[test]
    fn a_song_that_was_left_goes_on_where_it_was() {
        let whole = song(500_000);
        // Where the rest can be asked for, no connection waits for that.
        for gives_parts in [true, false] {
            let recent = Recent::default();
            let (part, asked) = parts_of(&whole);
            let (server, body) = fed();
            let part = Some(part).filter(|_| gives_parts);
            let song = placed(&recent, "a", &whole[..200_000], Incoming { body, length: Some(500_000), part });
            assert_eq!(song.loaded(), Some(0.4));
            drop(song);
            let next = std::cell::Cell::new(200_000);
            if gives_parts {
                soon("it holds on to its connection", || hung_up(&server, &whole, &next));
            }
            assert!(asked.lock().unwrap().is_empty(), "nothing is fetched for nobody");
            assert!(recent.find("b", false).is_none() && recent.find("a", true).is_none());
            let (song, arrived) = recent.find("a", false).unwrap();
            // It may have gone on by now, but not from the beginning.
            assert!(song.loaded() >= Some(0.4) && arrived.bytes == 500_000);
            let _ = server.send(Some(whole[200_000..].to_vec()));
            let mut got = Vec::new();
            reader(&song).read_to_end(&mut got).unwrap();
            assert!(got == whole);
            let asked = asked.lock().unwrap().clone();
            assert_eq!(asked.len(), gives_parts as usize, "{asked:?}");
            assert!(asked.iter().all(|asked| asked.start >= 200_000 && asked.end == 500_000), "{asked:?}");
            // Whole, and in no file: it stays in memory, and comes back at once.
            assert_eq!(song.wait(), Ok(()));
            drop(song);
            let (song, _) = recent.find("a", true).unwrap();
            assert!(song.is_over() && song.loaded() == Some(1.));
        }
    }

    #[test]
    fn a_song_that_is_skipped_before_it_sounds_goes_at_once() {
        // The beginning of a FLAC, which says that more has to come.
        let whole = [&b"fLaC\x00\x00\x00\x22"[..], &[0; 500]].concat();
        let recent = Recent::default();
        let (server, body) = fed();
        let song = super::super::Song::Arriving(placed(&recent, "a", &whole[..20], Incoming { body, length: Some(508), part: None }));
        let waiting = super::super::Waiting::default();
        let stop = waiting.stop();
        let opens = std::thread::spawn(move || song.open_unless(&stop).err().map(|err| err.to_string()));
        std::thread::sleep(Duration::from_millis(50));
        assert!(!opens.is_finished(), "it waits for the rest");
        let began = Instant::now();
        drop(waiting);
        assert_eq!(opens.join().unwrap().as_deref(), Some(super::super::GIVEN_UP));
        assert!(began.elapsed() < Duration::from_secs(1), "{:?}", began.elapsed());
        let next = std::cell::Cell::new(20);
        soon("it holds on to its connection", || hung_up(&server, &whole, &next));
        soon("it stays", || recent.len() == 0);
    }

    #[test]
    fn a_song_is_the_same_one_for_everybody() {
        let recent = Recent::default();
        let (server, body) = fed();
        let one = placed(&recent, "a", &[1], Incoming { body, length: None, part: None });
        let (two, _) = recent.find("a", false).unwrap();
        drop(one);
        server.send(Some(vec![2; 499])).unwrap();
        // With no length it is a guess, and never says that it is whole.
        soon("nothing more came", || two.loaded() == Some(0.5));
        server.send(Some(vec![2; 5000])).unwrap();
        soon("nothing more came", || two.loaded() == Some(0.99));
        drop(server);
        assert_eq!(two.wait(), Ok(()));
        assert_eq!((two.loaded(), two.size()), (Some(1.), Some(5500)));
    }

    #[test]
    fn songs_that_were_left_leak_away() {
        let recent = Recent::default();
        let part = |len: usize| Some(parts_of(&song(len)).0);
        // Without parts it could not go on once its connection is gone.
        let (_server, body) = fed();
        drop(placed(&recent, "no parts", &[1], Incoming { body, length: Some(9), part: None }));
        assert_eq!(recent.len(), 1);
        soon("a song that cannot go on stays", || recent.len() == 0);
        // The one that was left longest ago makes room for the others.
        for name in ["a", "b", "c"] {
            let (_, body) = fed();
            let song = placed(&recent, name, &song(400_000), Incoming { body, length: Some(500_000), part: part(500_000) });
            drop(song);
        }
        soon("nothing makes room", || recent.len() == 2);
        assert!(recent.find("a", false).is_none());
        assert!(recent.find("b", false).is_some() && recent.find("c", false).is_some());
        // One that broke off for good is not given out again.
        let (server, body) = fed();
        let broken = placed(&recent, "broken", &[1], Incoming { body, length: Some(9), part: None });
        server.send(None).unwrap();
        assert!(broken.wait().is_err());
        assert!(recent.find("broken", false).is_none());
    }

    #[test]
    fn the_table_of_places_in_a_flac_is_passed_over() {
        // An empty stream info, a table and a last block, then sound.
        let song = [&b"fLaC"[..], &[0, 0, 0, 2, 7, 7], &[3, 0, 0, 1, 9], &[0x84, 0, 0, 0], &[0xff; 50]].concat();
        assert_eq!(flac_table(&song), Some(Some(10)));
        let without = [&song[..10], &song[15..]].concat();
        assert_eq!(flac_table(&without), Some(None));
        assert_eq!((flac_table(&song[..9]), flac_table(b"OggS1234")), (None, None));
        let (_server, body) = fed();
        let arriving = Arriving::start(song.clone(), Incoming { body, length: Some(100), part: None }, None, 1 << 30, plain(), None).unwrap();
        for piece in [1, 3, 60] {
            let (mut reader, here) = arriving.flac_reader(Arc::default()).unwrap();
            assert_eq!(here, song.len() as u64);
            let mut got = vec![0; song.len()];
            got.chunks_mut(piece).for_each(|piece| reader.read_exact(piece).unwrap());
            assert_eq!((got[10], &got[..10], &got[11..]), (1, &song[..10], &song[11..]));
        }
    }

    #[test]
    fn a_broken_connection_is_taken_up_where_it_broke() {
        let whole = song(300_000);
        let (part, asked) = parts_of(&whole);
        let (server, body) = fed();
        let incoming = Incoming { body, length: Some(whole.len() as u64), part: Some(part) };
        let song = Arriving::start(Vec::new(), incoming, None, 1 << 30, plain(), None).unwrap();
        server.send(Some(whole[..1234].to_vec())).unwrap();
        server.send(None).unwrap();
        let mut got = Vec::new();
        reader(&song).read_to_end(&mut got).unwrap();
        assert!(got == whole);
        assert_eq!(*asked.lock().unwrap(), [1234..300_000]);
        // With a server that is gone for good, it is given up after a while.
        let (server, body) = fed();
        let tries = Arc::new(Mutex::new(0));
        let counted = tries.clone();
        let part: Part = Box::new(move |_| {
            *counted.lock().unwrap() += 1;
            bail!("no way there")
        });
        let song = Arriving::start(Vec::new(), Incoming { body, length: Some(9), part: Some(part) }, None, 1 << 30, plain(), None).unwrap();
        server.send(None).unwrap();
        assert_eq!(song.wait(), Err(Broken { why: LOST.into(), cut_short: false }));
        assert!((2..=20).contains(&*tries.lock().unwrap()), "{tries:?}");
        assert!(reader(&song).read_to_end(&mut Vec::new()).is_err());
    }

    #[test]
    fn a_server_without_parts_breaks_off_for_good() {
        let whole = song(1000);
        // One that never said it had them, one that said so and sends none.
        for part in [None, Some(Box::new(|_| Ok(None)) as Part)] {
            let (server, body) = fed();
            let song = Arriving::start(Vec::new(), Incoming { body, length: Some(1000), part }, None, 1 << 30, plain(), None).unwrap();
            server.send(Some(whole[..400].to_vec())).unwrap();
            server.send(None).unwrap();
            assert!(song.wait().is_err());
            assert!(!song.gives_parts());
            // What came can still be read, and then the error comes.
            let (mut reader, mut got) = (reader(&song), Vec::new());
            assert!(reader.read_to_end(&mut got).is_err());
            assert!(got == whole[..400]);
        }
    }

    #[test]
    fn nothing_more_is_fetched_for_nobody() {
        let (server, body) = fed();
        let song = Arriving::start(vec![1], Incoming { body, length: None, part: None }, None, 1 << 30, plain(), None).unwrap();
        let other = song.clone();
        drop(song);
        server.send(Some(vec![2])).unwrap();
        let mut two = [0; 2];
        reader(&other).read_exact(&mut two).unwrap();
        drop(other);
        // Its end of the line is let go of.
        let began = Instant::now();
        while server.send(Some(vec![3])).is_ok() {
            assert!(began.elapsed() < Duration::from_secs(5), "still fetching");
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    #[test]
    fn a_wait_can_be_stopped() {
        let (_server, body) = fed();
        let song = Arriving::start(Vec::new(), Incoming { body, length: None, part: None }, None, 1 << 30, plain(), None).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let mut reader = song.reader(stop.clone());
        let waits = std::thread::spawn(move || reader.read(&mut [0; 4]).is_err());
        std::thread::sleep(Duration::from_millis(20));
        stop.store(true, Ordering::Relaxed);
        assert!(waits.join().unwrap());
    }

    #[test]
    fn a_kept_song_is_read_from_its_file_and_leaves_memory() {
        let whole = song(50_000);
        let path = std::env::temp_dir().join(format!("symphh-arriving-{}", std::process::id()));
        let to = path.clone();
        let ending = Ending {
            mend: Box::new(|bytes| bytes[0] = 9),
            check: Box::new(|_| Ok(())),
            keep: Box::new(move |whole| std::fs::write(&to, whole.as_ref()).ok().map(|()| to)),
        };
        let body: Body = Box::new(io::Cursor::new(whole.clone()));
        let song = Arriving::start(Vec::new(), Incoming { body, length: None, part: None }, None, 1 << 30, ending, None).unwrap();
        // Begun while it was in memory, gone on with from the file.
        let mut reader = reader(&song);
        reader.read_exact(&mut [0; 100]).unwrap();
        assert_eq!(song.wait(), Ok(()));
        assert_eq!((song.file(), song.in_memory(), song.size()), (Some(path.clone()), 0, Some(50_000)));
        let mut rest = Vec::new();
        reader.read_to_end(&mut rest).unwrap();
        assert!(rest == whole[100..]);
        assert_eq!(std::fs::read(&path).unwrap()[0], 9);
        std::fs::remove_file(&path).unwrap();
    }

    #[test]
    fn a_song_is_whole_after_the_line_was_cut_over_http() {
        let whole = song(900_000);
        let server = FileServer::start(whole.clone(), true, Some(123_456));
        let agent = super::super::agent();
        let url = server.base.clone();
        let ask = move |part: Option<&str>| Ok(super::super::for_audio(agent.get(&url), true, part).call()?);
        let reply = super::super::incoming(ask(None).unwrap(), 1 << 30, ask);
        let song = Arriving::start(Vec::new(), reply, None, 1 << 30, plain(), None).unwrap();
        let mut got = Vec::new();
        reader(&song).read_to_end(&mut got).unwrap();
        assert!(got == whole);
        assert_eq!(server.ranges(), [None, Some("bytes=123456-899999".to_string())]);
    }

    #[test]
    fn a_length_no_song_has_is_refused() {
        let (_server, body) = fed();
        assert!(Arriving::start(Vec::new(), Incoming { body, length: Some(1 << 40), part: None }, None, 1 << 30, plain(), None).is_err());
    }
}
