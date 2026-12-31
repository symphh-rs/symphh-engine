//! A song that can be played while it is still being fetched.
//!
//! [`Arriving`] is that song. A thread of its own writes down what the server
//! sends, and a `Reader` gives it to a decoder, which waits where it asks for
//! bytes that are not here yet. A server that gives parts of a file is asked
//! for the part a decoder waits for, so that a jump ahead need not wait for
//! all that lies between, and for the rest of the song where a connection
//! broke. Once the song is whole it goes into the song cache, and is read from
//! there. When nobody has the song any more, the fetching stops.

use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};
use std::ops::Range;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use anyhow::{Result, anyhow, bail};

use super::Codec;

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

/// How far ahead of what is coming a decoder's wish may lie and still be
/// waited for: as far as the line gets in this time. For anything further the
/// server is asked anew, which takes about as long.
const NEAR: Duration = Duration::from_millis(500);
/// The same in bytes, for a line whose speed is not known yet.
const NEAR_AT_FIRST: u64 = 256 * 1024;
/// How long a line is looked at before its speed counts as known.
const MEASURE: Duration = Duration::from_millis(200);

/// How long to wait before each new try after a connection broke, in
/// milliseconds. The last holds for every try after it.
const AGAIN_AFTER: [u64; 5] = if cfg!(test) { [5; 5] } else { [250, 1000, 2000, 4000, 8000] };
/// How long at most while a listener sits in silence.
const SILENT_FOR: Duration = Duration::from_secs(2);
/// A song of which nothing came for this long is given up.
const GIVE_UP_AFTER: Duration = if cfg!(test) { Duration::from_millis(100) } else { Duration::from_secs(60) };

const LOST: &str = "The connection to the server was lost.";

/// How long a failed jump keeps the next one from being tried.
const JUMP_AGAIN: Duration = Duration::from_secs(2);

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
    /// Whether parts can be asked for.
    parts: bool,
    /// Where a decoder waits.
    wanted: Option<u64>,
    /// Set once no more bytes come.
    end: Option<Result<(), Broken>>,
    /// Set once all is done, the song cache included.
    over: bool,
    /// Nobody has the song any more.
    dropped: bool,
}

struct Shared {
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
struct Handle(Arc<Shared>);

impl Drop for Handle {
    fn drop(&mut self) {
        self.0.state().dropped = true;
        self.0.more.notify_all();
    }
}

/// A song on its way from a server, which can be played meanwhile
/// ([`crate::player::Audio::arriving`]). Every copy of this is the same song.
/// With the last one dropped, the fetching stops and nothing is kept.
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
    pub(crate) fn start(head: Vec<u8>, incoming: Incoming, codec: Option<Codec>, limit: u64, ending: Ending) -> Result<Self> {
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
            parts: part.is_some(),
            wanted: None,
            end: None,
            over: false,
            dropped: false,
        };
        let shared = Arc::new(Shared { state: Mutex::new(state), more: Condvar::new() });
        let fetching = Fetching { shared: shared.clone(), body: Some(body), at, until: length, part, limit, no_jump_before: None, since: (Instant::now(), 0) };
        std::thread::Builder::new().name("song".into()).spawn(move || fetching.run(ending))?;
        Ok(Self { handle: Arc::new(Handle(shared)), codec })
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.handle.0.state()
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
        let mut state = self.state();
        while !state.over {
            state = self.handle.0.wait(state, Duration::from_secs(1));
        }
        state.end.clone().unwrap_or(Ok(()))
    }

    pub(crate) fn codec(&self) -> Option<Codec> {
        self.codec
    }

    /// Whether a decoder can go anywhere in it without waiting for all that
    /// lies before: it is whole, or the server gives parts of it.
    pub(crate) fn can_jump(&self) -> bool {
        let state = self.state();
        state.length.is_some() && (state.parts || !matches!(state.held, Held::Coming(_)))
    }

    /// Reads it from the start. `stop` ends any wait with an error.
    pub(crate) fn reader(&self, stop: Arc<AtomicBool>) -> Reader {
        Reader { shared: self.handle.0.clone(), at: 0, file: None, stop }
    }
}

/// The thread's side of it.
struct Fetching {
    shared: Arc<Shared>,
    /// What is coming, from `at` up to `until`.
    body: Option<Body>,
    at: u64,
    until: Option<u64>,
    part: Option<Part>,
    limit: u64,
    no_jump_before: Option<Instant>,
    /// When `body` began, and how much of it has come.
    since: (Instant, u64),
}

/// What to do next.
enum Step {
    Read,
    Ask(Range<u64>),
    /// Nothing comes, and no part can be asked for.
    Stuck,
    Whole,
    Dropped,
}

impl Fetching {
    fn run(mut self, ending: Ending) {
        let fetched = self.fetch();
        // The connection goes back before the rest is done.
        self.body = None;
        let mut state = self.shared.state();
        if state.dropped {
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

    /// How far the line gets in the time that is worth waiting, in bytes.
    fn near(&self) -> u64 {
        let (began, got) = self.since;
        match began.elapsed() {
            time if time < MEASURE => NEAR_AT_FIRST,
            time => (got as f64 * NEAR.as_secs_f64() / time.as_secs_f64()) as u64,
        }
    }

    fn step(&self) -> Step {
        let state = self.shared.state();
        if state.dropped {
            return Step::Dropped;
        }
        let Some(length) = state.length else {
            return if self.body.is_some() { Step::Read } else { Step::Stuck };
        };
        let Some(first) = missing(&state.here, 0, length) else { return Step::Whole };
        // It has come to a stretch that is here already.
        let going = self.body.is_some()
            && self.until.is_none_or(|until| self.at < until)
            && here_until(&state.here, self.at).is_none();
        if self.part.is_some()
            && let Some(wanted) = state.wanted.filter(|at| *at < length && here_until(&state.here, *at).is_none())
            && !(going && wanted.checked_sub(self.at).is_some_and(|ahead| ahead <= self.near()))
            && self.no_jump_before.is_none_or(|when| Instant::now() >= when)
            && let Some(hole) = missing(&state.here, wanted, length)
        {
            return Step::Ask(hole);
        }
        if going {
            return Step::Read;
        }
        if self.part.is_none() {
            return Step::Stuck;
        }
        // What follows is played before what was jumped over.
        Step::Ask(missing(&state.here, self.at, length).unwrap_or(first))
    }

    /// Fetch until the song is whole. The error is why it will not be, in
    /// words for the listener.
    fn fetch(&mut self) -> Result<(), String> {
        let mut piece = vec![0u8; 64 * 1024];
        let (mut tries, mut last) = (0, Instant::now());
        loop {
            let trouble = match self.step() {
                Step::Whole | Step::Dropped => return Ok(()),
                Step::Stuck => return Err(LOST.into()),
                Step::Ask(range) => match self.part.as_ref().map(|part| part(range.clone())) {
                    Some(Ok(Some(body))) => {
                        (self.body, self.at, self.until) = (Some(body), range.start, Some(range.end));
                        self.since = (Instant::now(), 0);
                        continue;
                    }
                    // It said it gives parts, and does not.
                    Some(Ok(None)) | None => {
                        self.part = None;
                        self.shared.state().parts = false;
                        continue;
                    }
                    Some(Err(err)) if self.body.is_some() => {
                        log::warn!("could not jump ahead in a song: {err:#}");
                        self.no_jump_before = Some(Instant::now() + JUMP_AGAIN);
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
            while !state.dropped {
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
        self.since.1 += read as u64;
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
    stop: Arc<AtomicBool>,
}

impl Read for Reader {
    fn read(&mut self, into: &mut [u8]) -> io::Result<usize> {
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
            let song = Arriving::start(whole[..100].to_vec(), Incoming { body, length, part: None }, None, 1 << 30, plain()).unwrap();
            let mut reader = reader(&song);
            let mut got = vec![0; 60_000];
            server.send(Some(whole[100..60_000].to_vec())).unwrap();
            reader.read_exact(&mut got).unwrap();
            assert!(got == whole[..60_000]);
            assert!(!song.is_over() && song.size() == length && !song.can_jump());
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
            assert!(song.can_jump());
        }
    }

    #[test]
    fn a_place_far_ahead_is_asked_for_and_the_gap_is_filled_after() {
        let whole = song(3_000_000);
        let (part, asked) = parts_of(&whole);
        let (server, body) = fed();
        let incoming = Incoming { body, length: Some(whole.len() as u64), part: Some(part) };
        let song = Arriving::start(whole[..1000].to_vec(), incoming, None, 1 << 30, plain()).unwrap();
        assert!(song.can_jump());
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

    #[test]
    fn a_broken_connection_is_taken_up_where_it_broke() {
        let whole = song(300_000);
        let (part, asked) = parts_of(&whole);
        let (server, body) = fed();
        let incoming = Incoming { body, length: Some(whole.len() as u64), part: Some(part) };
        let song = Arriving::start(Vec::new(), incoming, None, 1 << 30, plain()).unwrap();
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
        let song = Arriving::start(Vec::new(), Incoming { body, length: Some(9), part: Some(part) }, None, 1 << 30, plain()).unwrap();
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
            let song = Arriving::start(Vec::new(), Incoming { body, length: Some(1000), part }, None, 1 << 30, plain()).unwrap();
            server.send(Some(whole[..400].to_vec())).unwrap();
            server.send(None).unwrap();
            assert!(song.wait().is_err());
            assert!(!song.can_jump());
            // What came can still be read, and then the error comes.
            let (mut reader, mut got) = (reader(&song), Vec::new());
            assert!(reader.read_to_end(&mut got).is_err());
            assert!(got == whole[..400]);
        }
    }

    #[test]
    fn nothing_more_is_fetched_for_nobody() {
        let (server, body) = fed();
        let song = Arriving::start(vec![1], Incoming { body, length: None, part: None }, None, 1 << 30, plain()).unwrap();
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
        let song = Arriving::start(Vec::new(), Incoming { body, length: None, part: None }, None, 1 << 30, plain()).unwrap();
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
        let song = Arriving::start(Vec::new(), Incoming { body, length: None, part: None }, None, 1 << 30, ending).unwrap();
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
        let song = Arriving::start(Vec::new(), reply, None, 1 << 30, plain()).unwrap();
        let mut got = Vec::new();
        reader(&song).read_to_end(&mut got).unwrap();
        assert!(got == whole);
        assert_eq!(server.ranges(), [None, Some("bytes=123456-899999".to_string())]);
    }

    #[test]
    fn a_length_no_song_has_is_refused() {
        let (_server, body) = fed();
        assert!(Arriving::start(Vec::new(), Incoming { body, length: Some(1 << 40), part: None }, None, 1 << 30, plain()).is_err());
    }
}
