//! Listening together: a group on a Jellyfin server, whose members share one
//! queue and hear it in step. Jellyfin calls it SyncPlay.
//!
//! The server keeps the queue and tells every member what to do and when, by
//! its own clock. Before a song begins, or goes on from another place, it
//! waits until each member says that it is there. This works out from what the
//! server says what to do here, and what to tell it. It touches neither the
//! network (`sources::groups` does) nor the sound.

use std::collections::{HashSet, VecDeque};
use std::time::{Duration, Instant};

use crate::config::Repeat;
use crate::library::{Locator, Track};
use crate::words::plural;

/// The server's time: so many times 100 nanoseconds since 1970.
pub type Ticks = i64;
pub(crate) const SECOND: Ticks = 10_000_000;

/// The most songs a group is started with, and the most it is given: the web
/// player of Jellyfin reads no more than 300.
pub const SHARED_AT_MOST: usize = 200;
pub const QUEUED_AT_MOST: usize = 300;

/// How long the others are held up by this member, which then catches up.
const HOLDS_UP: Duration = Duration::from_secs(5);
/// How long this member waits for the others, all of whom ought to have given
/// up by then, before it has the group go on without them.
const WAITS: Duration = Duration::from_secs(7);
/// How long the sound may be missing in the middle of a song before the
/// others are asked to wait.
const STALLS: Duration = Duration::from_secs(1);
/// Silent at no more than this from a place is at it.
const THERE: Duration = Duration::from_millis(30);
/// Further apart than this over a second, the song is started anew at its
/// exact place. That is a moment of silence, so not for less.
const TOGETHER: Duration = Duration::from_millis(80);
/// How many looks are taken for that, and how long after a start.
const LOOKS: usize = 10;
const SETTLES: Duration = Duration::from_millis(500);
/// Further apart than this is not worth a second look.
const ASTRAY: Duration = Duration::from_secs(1);
/// How far ahead a start is set that nobody waits for.
const LEAD: Duration = Duration::from_millis(250);
/// This close to a song's end it is as good as over.
const NEAR_THE_END: Duration = Duration::from_secs(3);
/// How often a song that will not play here is tried, and how long apart.
const TRIES: u8 = 3;
const TRY_AGAIN: Duration = Duration::from_secs(3);
/// How long the server has to answer a wish about the queue. It refuses a song
/// that somebody in the group may not hear without a word.
const ANSWERS: Duration = Duration::from_secs(5);
/// How long it has to let somebody in.
const LETS_IN: Duration = Duration::from_secs(10);
/// How long a line that is lost is tried to get back.
const GIVES_UP: Duration = Duration::from_secs(90);
/// With so long between two looks the phone had the app asleep.
const ASLEEP: Duration = Duration::from_secs(3);

fn ticks(time: Duration) -> Ticks {
    (time.as_nanos() / 100) as Ticks
}

fn time(ticks: Ticks) -> Duration {
    Duration::from_nanos(ticks.max(0) as u64 * 100)
}

// ---- What the server says ----------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum State {
    /// Nothing plays.
    Idle,
    /// Somebody is not there yet.
    Waiting,
    Paused,
    Playing,
}

/// A group on a server.
#[derive(Clone, Debug, PartialEq)]
pub struct Group {
    pub source_id: String,
    pub id: String,
    pub name: String,
    /// The names of those in it, each once.
    pub people: Vec<String>,
    pub state: State,
}

/// A place in the shared queue, by the id the server gave it. The same song
/// can have several.
#[derive(Clone, Debug, PartialEq)]
pub struct Entry {
    pub id: String,
    /// The id of the song.
    pub song: String,
}

/// Why the server sends the queue.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reason {
    New,
    Current,
    Next,
    Previous,
    Removed,
    Moved,
    Added,
    AddedNext,
    Mode,
}

/// The queue as the server has it.
#[derive(Clone, Debug, PartialEq)]
pub struct Shared {
    pub reason: Reason,
    /// When it was last changed.
    pub changed: Ticks,
    pub entries: Vec<Entry>,
    pub at: Option<usize>,
    /// How far into the song the group is.
    pub place: Duration,
    pub plays: bool,
    pub shuffled: bool,
    pub repeat: Repeat,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum What {
    Play,
    Pause,
    Seek,
    Stop,
}

/// What everybody is to do at a moment.
#[derive(Clone, Debug, PartialEq)]
pub struct Order {
    pub what: What,
    pub entry: String,
    pub when: Ticks,
    pub place: Duration,
    /// When it was given.
    pub given: Ticks,
}

/// The server was asked for its time.
#[derive(Clone, Copy, Debug)]
pub struct Look {
    pub asked: Instant,
    /// When the question came there, and when the answer left.
    pub came: Ticks,
    pub went: Ticks,
    pub answered: Instant,
}

/// Why something asked for was not done.
#[derive(Clone, Debug, PartialEq)]
pub enum Refusal {
    /// The account may not do that.
    Forbidden,
    /// The server could not be reached, or did not take it.
    Failed(String),
}

#[derive(Clone, Debug)]
pub enum News {
    /// The line to the server stands, and it listens.
    Connected,
    /// The line is gone, and with it the place in the group.
    Lost,
    Time(Look),
    Joined(Group),
    Came(String),
    Went(String),
    /// The server has this member in no group.
    Out,
    /// There is no such group.
    Gone,
    /// The group has songs this member may not hear.
    Denied,
    State { state: State, why: String },
    Queue(Shared),
    Order(Order),
    Refused { ask: Ask, why: Refusal },
}

/// Some people by name, and the rest of them as a number.
pub fn names<'a>(people: impl IntoIterator<Item = &'a str>) -> String {
    const NAMED: usize = 3;
    let people: Vec<&str> = people.into_iter().collect();
    let mut named = people.iter().take(NAMED).copied().collect::<Vec<_>>().join(", ");
    if people.len() > NAMED {
        named.push_str(&format!(", {} more", people.len() - NAMED));
    }
    named
}

// ---- What the server is told -------------------------------------------

#[derive(Clone, Debug, PartialEq)]
pub enum Ask {
    New { name: String },
    Join(String),
    Leave,
    /// Play these songs in place of the queue, beginning with the one `at`.
    Share { songs: Vec<String>, at: usize, place: Duration },
    Add { songs: Vec<String>, next: bool },
    /// Go to this entry.
    Current(String),
    Move { entry: String, to: usize },
    Remove(String),
    Play,
    Pause,
    Seek(Duration),
    /// The song after this entry, which has to be the one that is on.
    Next(String),
    Previous(String),
    Repeat(Repeat),
    Shuffle(bool),
    /// The sound has stopped here for want of the rest of the song.
    Buffering { entry: String, when: Ticks, place: Duration },
    /// The song is here, silent at this place.
    Ready { entry: String, when: Ticks, place: Duration },
    /// Whether the others are to go on without this member.
    IgnoreWait(bool),
}

// ---- What is done here ---------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Sound {
    /// Nothing is loaded, or it would not play.
    Nothing,
    /// It is on its way: being fetched, or short of what comes at its place.
    Coming,
    Paused,
    /// It sounds, or will at the moment it was told to.
    Playing,
    /// The song has run to its end.
    Over,
}

/// How things stand here.
#[derive(Clone, Debug)]
pub struct Here {
    /// The entry whose song was last put on.
    pub entry: Option<String>,
    pub at: Duration,
    pub sound: Sound,
    /// The length of the group's song, zero where it is not known.
    pub length: Duration,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Step {
    Keep,
    /// Put the group's song on, silent at this place.
    Load(Duration),
    /// Be silent, at this place.
    Hold(Duration),
    /// Sound from this place, at this moment.
    Start { from: Duration, at: Instant },
    /// Nothing plays in the group.
    Rest,
    /// It is over with this group: see `Together::end`.
    Leave,
}

/// Something to tell the person.
#[derive(Clone, Debug, PartialEq)]
pub enum Notice {
    Came(String),
    Went(String),
    /// Songs were not taken into the queue.
    NotAdded,
    /// Nor was one's own queue, when the group was started.
    NotShared,
    /// The group's song will not play here.
    CannotPlay,
    /// Something asked for did not reach the server.
    NotDone,
}

impl Notice {
    pub fn text(&self) -> String {
        match self {
            Self::Came(name) => format!("{name} joined"),
            Self::Went(name) => format!("{name} left"),
            Self::NotAdded => "Not added: somebody in the group can't play it.".into(),
            Self::NotShared => "Your queue could not be shared. Some of its songs may be gone from the server.".into(),
            Self::CannotPlay => "This song could not be played here. The group goes on.".into(),
            Self::NotDone => "The server could not be reached. Try again.".into(),
        }
    }
}

/// Why this member is no longer in the group.
#[derive(Clone, Debug, PartialEq)]
pub enum End {
    /// There is no such group any more.
    Gone,
    Denied,
    /// The account may not join groups, or start them.
    MayNot { start: bool },
    /// The server did not answer, or the line to it was lost for good.
    NoAnswer,
}

impl End {
    pub fn text(&self) -> &'static str {
        match self {
            Self::Gone => "The group is over.",
            Self::Denied => "The group plays songs your account can't.",
            Self::MayNot { start: true } => "Your account on this server may not start groups.",
            Self::MayNot { start: false } => "Your account on this server may not join groups.",
            Self::NoAnswer => "The connection to the group was lost.",
        }
    }
}

// ---- A queue for a group ---------------------------------------------------

/// What of one's own queue a group is started with.
#[derive(Clone, Debug, PartialEq)]
pub struct Offer {
    /// The ids of the songs.
    pub songs: Vec<String>,
    pub at: usize,
    pub place: Duration,
    /// How many were left out, as they are from elsewhere.
    pub strange: usize,
    /// And how many as they were too many.
    pub over: usize,
}

/// The ids of those songs that are of this server, and how many are not.
pub fn fit<'a>(songs: impl IntoIterator<Item = &'a Track>, source_id: &str) -> (Vec<String>, usize) {
    let (mut ids, mut strange) = (Vec::new(), 0);
    for song in songs {
        match id_on(song, source_id) {
            Some(id) => ids.push(id),
            None => strange += 1,
        }
    }
    (ids, strange)
}

fn id_on(song: &Track, source_id: &str) -> Option<String> {
    match &song.locator {
        Locator::Jellyfin(id) if song.source_id == source_id => Some(id.clone()),
        _ => None,
    }
}

/// What to say of `left` songs of `all` that cannot be played in a group, as
/// they are from elsewhere.
pub fn strange(left: usize, all: usize) -> Option<String> {
    match left {
        0 => None,
        _ if left == all => Some("Only songs from this Jellyfin can be played in a group.".into()),
        _ => Some(format!("{}.", from_elsewhere(left))),
    }
}

fn from_elsewhere(songs: usize) -> String {
    match songs {
        1 => "1 song from another source was left out".into(),
        many => format!("{} from other sources were left out", plural(many, "song")),
    }
}

/// What to say of songs there is no room for.
pub fn no_room(songs: usize) -> String {
    format!("The group's queue is full. {} {} left out.", plural(songs, "song"), if songs == 1 { "was" } else { "were" })
}

impl Offer {
    /// What of this queue a group on this server can be started with, for a
    /// song that is `place` in. What is before the playing song goes along, as
    /// far as there is room.
    pub fn of(queue: &[Track], at: usize, place: Duration, source_id: &str) -> Self {
        let of_it = |(n, track)| Some((n, id_on(track, source_id)?));
        let fit: Vec<(usize, String)> = queue.iter().enumerate().filter_map(of_it).collect();
        let strange = queue.len() - fit.len();
        let begin = fit.iter().position(|(n, _)| *n >= at).unwrap_or(0);
        let place = if fit.get(begin).is_some_and(|(n, _)| *n == at) { place } else { Duration::ZERO };
        let first = begin.min(fit.len().saturating_sub(SHARED_AT_MOST));
        let over = fit.len().saturating_sub(SHARED_AT_MOST);
        let songs = fit.into_iter().skip(first).take(SHARED_AT_MOST).map(|(_, id)| id).collect();
        Self { songs, at: begin - first, place, strange, over }
    }

    /// What to say of the songs that did not come along.
    pub fn left_out(&self) -> Option<String> {
        let strange = (self.strange > 0).then(|| from_elsewhere(self.strange));
        match (strange, self.over) {
            (None, 0) => None,
            (Some(strange), 0) => Some(format!("{strange}.")),
            (None, over) => Some(format!("A group begins with {SHARED_AT_MOST} songs at most, so {over} were left out.")),
            (Some(strange), over) => {
                Some(format!("{strange}, and {over} more: a group begins with {SHARED_AT_MOST} at most."))
            }
        }
    }
}

// ---- The server's clock ------------------------------------------------------

/// The server's time, told by this device's monotonic clock: its own time of
/// day may be wrong by any amount, and may be set while a song plays.
pub struct Clock {
    /// Where this device's clock is counted from.
    base: Instant,
    /// What the server's clock said at `base`, and by how much that can be off.
    looks: VecDeque<(Ticks, Ticks)>,
}

impl Clock {
    /// How many answers count.
    const KEPT: usize = 8;

    pub fn new(now: Instant) -> Self {
        Self { base: now, looks: VecDeque::new() }
    }

    fn here(&self, moment: Instant) -> Ticks {
        match moment.checked_duration_since(self.base) {
            Some(after) => ticks(after),
            None => -ticks(self.base - moment),
        }
    }

    pub fn saw(&mut self, look: Look) {
        let (asked, answered) = (self.here(look.asked), self.here(look.answered));
        let off = ((look.came - asked) + (look.went - answered)) / 2;
        let unsure = (((answered - asked) - (look.went - look.came)) / 2).max(0);
        // No two answers can be that far apart, unless one of the clocks was
        // set, or this one stood still while the device slept.
        const SLACK: Ticks = SECOND / 20;
        if self.best().is_some_and(|(best, by)| (best - off).abs() > by + unsure + SLACK) {
            self.looks.clear();
        }
        self.looks.push_back((off, unsure));
        if self.looks.len() > Self::KEPT {
            self.looks.pop_front();
        }
    }

    /// The answer that was quickest to come: it leaves the least to guess.
    fn best(&self) -> Option<(Ticks, Ticks)> {
        self.looks.iter().min_by_key(|(_, unsure)| *unsure).copied()
    }

    pub fn now(&self, now: Instant) -> Option<Ticks> {
        self.best().map(|(off, _)| off + self.here(now))
    }

    /// How long a word takes to the server.
    pub fn ping(&self) -> Option<Duration> {
        self.best().map(|(_, unsure)| time(unsure))
    }

    /// A moment of the server's as one of this device's.
    pub fn moment(&self, when: Ticks, now: Instant) -> Option<Instant> {
        let ahead = when - self.now(now)?;
        Some(if ahead >= 0 { now + time(ahead) } else { now.checked_sub(time(-ahead)).unwrap_or(now) })
    }
}

// ---- A member --------------------------------------------------------------

/// How one gets into a group.
pub enum Way {
    /// Join the one with this id.
    Join(String),
    Start { name: String, offer: Offer },
}

/// Where the group is in its song.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Mark {
    Still(Duration),
    /// It was at `from` at the moment `since`, or will be.
    Moves { from: Duration, since: Ticks },
}

/// The server waits to hear that the song is here.
#[derive(Clone, Copy, Debug)]
struct Owed {
    since: Instant,
    told: Option<Instant>,
    /// Not to be said before this: it did not get through.
    not_before: Option<Instant>,
}

/// Songs that were asked to be put in the queue.
struct Wish {
    when: Instant,
    /// The first of them.
    song: String,
    next: bool,
    /// To be gone to once they are in.
    play: bool,
}

/// This member of a group.
pub struct Together {
    /// The name the user signs in with.
    me: String,
    clock: Clock,
    way: Way,
    /// Since when an answer is waited for, while not in the group.
    waits: Instant,
    inside: bool,
    lost: Option<Instant>,
    minded: Instant,
    group: Option<Group>,
    /// Who has left since the server last listed its groups.
    left: Vec<String>,
    end: Option<End>,

    queue: Vec<Entry>,
    at: Option<usize>,
    /// Goes up whenever one of the two changes.
    rev: u64,
    /// Both as the server last sent them: a song that is moved here goes at once.
    sent_queue: (Vec<Entry>, Option<usize>),
    changed: Ticks,
    shuffled: bool,
    repeat: Repeat,
    /// The queue was sent since the group was joined.
    told_queue: bool,
    /// When the last order was given, and one for a song that is yet to come.
    given: Ticks,
    early: Option<Order>,

    mark: Option<Mark>,
    /// Whether the group plays, or will once everybody is there.
    goes: bool,
    owed: Option<Owed>,
    /// The others do not wait for this member.
    ignored: bool,
    /// The ones who are not there have been gone on without.
    pressed: bool,
    /// The queue has run out.
    over: bool,
    /// Silent here while the others play.
    rests: bool,
    /// Pause was pressed here, and the server has yet to say so to all.
    hushed: Option<Instant>,

    /// The entry that was last put on, when, and how often without success.
    tried: Option<(String, Instant, u8)>,
    failed: bool,
    /// How often the song was sent to the place it is to be silent at.
    sent: u8,
    /// It has sounded since it was last started.
    sounded: bool,
    stalls: Option<Instant>,
    started: Option<Instant>,
    /// How far ahead of the group the last looks were, in seconds.
    looks: VecDeque<f32>,
    /// What counts as together. More where starting anew did not help.
    close: Duration,
    corrected: bool,
    /// When the song after this entry was asked for.
    asked_next: Option<(String, Instant)>,
    /// Where skipping by hand has got to, ahead of the server.
    aim: Option<(usize, Instant)>,
    wishes: VecDeque<Wish>,
    /// Since when one's own queue is on its way to the group.
    shares: Option<Instant>,

    asks: Vec<Ask>,
    notices: Vec<Notice>,
}

impl Together {
    /// `me` is the name of the user on the server.
    pub fn new(me: &str, way: Way, now: Instant) -> Self {
        Self {
            me: me.to_string(),
            clock: Clock::new(now),
            way,
            waits: now,
            inside: false,
            lost: None,
            minded: now,
            group: None,
            left: Vec::new(),
            end: None,
            queue: Vec::new(),
            at: None,
            rev: 0,
            sent_queue: (Vec::new(), None),
            changed: Ticks::MIN,
            shuffled: false,
            repeat: Repeat::Off,
            told_queue: false,
            given: Ticks::MIN,
            early: None,
            mark: None,
            goes: false,
            owed: None,
            ignored: false,
            pressed: false,
            over: false,
            rests: false,
            hushed: None,
            tried: None,
            failed: false,
            sent: 0,
            sounded: false,
            stalls: None,
            started: None,
            looks: VecDeque::new(),
            close: TOGETHER,
            corrected: false,
            asked_next: None,
            aim: None,
            wishes: VecDeque::new(),
            shares: None,
            asks: Vec::new(),
            notices: Vec::new(),
        }
    }

    // ---- What is known -------------------------------------------------

    /// The group, once one is in it.
    pub fn group(&self) -> Option<&Group> {
        self.group.as_ref()
    }

    /// Whether one is in a group and knows what it has in its queue.
    pub fn is_settled(&self) -> bool {
        let nothing_on = self.group.as_ref().is_some_and(|group| group.state == State::Idle);
        self.group.is_some() && self.shares.is_none() && (self.told_queue || nothing_on)
    }

    /// The names of the others in it.
    pub fn others(&self) -> Vec<&str> {
        let me = self.me.to_lowercase();
        let people = self.group.iter().flat_map(|group| &group.people);
        people.filter(|name| name.to_lowercase() != me).map(String::as_str).collect()
    }

    /// Who is in it, in words: "sam, noor and you".
    pub fn who(&self) -> String {
        match &self.others()[..] {
            [] => "Only you".into(),
            others => format!("{} and you", names(others.iter().copied())),
        }
    }

    pub fn queue(&self) -> &[Entry] {
        &self.queue
    }

    pub fn at(&self) -> Option<usize> {
        self.at
    }

    /// Goes up whenever the queue or the place in it changes.
    pub fn rev(&self) -> u64 {
        self.rev
    }

    /// The place of the song that will follow by itself.
    pub fn next_up(&self) -> Option<usize> {
        let at = self.at?;
        match self.repeat {
            Repeat::One => Some(at),
            _ if at + 1 < self.queue.len() => Some(at + 1),
            Repeat::All => Some(0),
            Repeat::Off => None,
        }
    }

    fn set_queue(&mut self, queue: Vec<Entry>, at: Option<usize>) {
        if (&self.queue, self.at) != (&queue, at) {
            (self.queue, self.at) = (queue, at);
            self.rev += 1;
        }
    }

    /// The entry that is on.
    pub fn entry(&self) -> Option<&Entry> {
        self.queue.get(self.at?)
    }

    pub fn is_shuffled(&self) -> bool {
        self.shuffled
    }

    pub fn repeat(&self) -> Repeat {
        self.repeat
    }

    /// Whether the group plays, or will as soon as everybody is there, and
    /// this member with it: what a play button goes by.
    pub fn is_going(&self) -> bool {
        self.goes && !self.over && !self.rests && self.hushed.is_none()
    }

    /// Whether the line to the group is down.
    pub fn is_lost(&self) -> bool {
        self.lost.is_some()
    }

    pub fn end(&self) -> Option<&End> {
        self.end.as_ref()
    }

    /// Where the group is in its song by now.
    pub fn place(&self, now: Instant) -> Duration {
        match self.mark {
            None => Duration::ZERO,
            Some(Mark::Still(place)) => place,
            Some(Mark::Moves { from, since }) => from + self.clock.now(now).map_or(Duration::ZERO, |now| time(now - since)),
        }
    }

    /// What the server is to be told, in this order.
    pub fn asks(&mut self) -> Vec<Ask> {
        std::mem::take(&mut self.asks)
    }

    pub fn notices(&mut self) -> Vec<Notice> {
        std::mem::take(&mut self.notices)
    }

    /// The groups of the server, as it lists them now: who is in this one is
    /// told there more exactly than by who comes and goes.
    pub fn seen(&mut self, groups: &[Group]) {
        let Some(own) = &mut self.group else { return };
        let Some(group) = groups.iter().find(|group| group.source_id == own.source_id && group.id == own.id) else { return };
        // The list may be quicker than the word that somebody came. One who
        // has just left is still in it with another device.
        let new = group.people.iter().filter(|name| !own.people.contains(name) && !self.left.contains(name));
        self.notices.extend(new.cloned().map(Notice::Came));
        own.people.clone_from(&group.people);
        self.left.clear();
    }

    // ---- What is heard -------------------------------------------------

    pub fn hear(&mut self, news: News, now: Instant) {
        match news {
            News::Connected => self.come_in(now),
            News::Lost => self.line_lost(now),
            News::Time(look) => self.clock.saw(look),
            News::Joined(group) => self.joined(group),
            News::Came(name) => {
                let Some(group) = &mut self.group else { return };
                if !group.people.contains(&name) {
                    group.people.push(name.clone());
                    self.notices.push(Notice::Came(name));
                }
            }
            News::Went(name) => {
                let Some(group) = &mut self.group else { return };
                group.people.retain(|other| *other != name);
                self.left.push(name.clone());
                self.notices.push(Notice::Went(name));
            }
            // Before one is in, it is about a group one was in earlier.
            News::Out if !self.inside => {}
            News::Out => {
                self.inside = false;
                self.come_in(now);
            }
            News::Gone => self.end = Some(End::Gone),
            News::Denied => self.end = Some(End::Denied),
            News::State { state, why } => self.state_is(state, &why),
            News::Queue(shared) => self.queue_is(shared, now),
            News::Order(order) => self.ordered(order),
            News::Refused { ask, why } => self.refused(ask, why, now),
        }
    }

    fn come_in(&mut self, now: Instant) {
        self.waits = now;
        self.asks.push(match &self.way {
            Way::Join(id) => Ask::Join(id.clone()),
            Way::Start { name, .. } => Ask::New { name: name.clone() },
        });
    }

    fn line_lost(&mut self, now: Instant) {
        if self.group.is_none() {
            // It never stood.
            self.end = Some(End::NoAnswer);
            return;
        }
        self.inside = false;
        self.lost.get_or_insert(now);
        // Nobody waits for word any more, and no answer comes.
        (self.owed, self.hushed, self.shares) = (None, None, None);
        self.wishes.clear();
        self.asks.clear();
    }

    fn joined(&mut self, group: Group) {
        (self.inside, self.lost, self.told_queue) = (true, None, false);
        (self.changed, self.given, self.early) = (Ticks::MIN, Ticks::MIN, None);
        self.goes = matches!(group.state, State::Playing | State::Waiting);
        let way = std::mem::replace(&mut self.way, Way::Join(group.id.clone()));
        if let Way::Start { offer: Offer { songs, at, place, .. }, .. } = way
            && !songs.is_empty()
        {
            self.shares = Some(self.waits);
            self.asks.push(Ask::Share { songs, at, place });
        }
        self.group = Some(group);
        if self.rests {
            self.have_them_go_on();
        }
    }

    fn state_is(&mut self, state: State, why: &str) {
        if let Some(group) = &mut self.group {
            group.state = state;
        }
        self.goes = match (state, why) {
            (State::Playing, _) | (State::Waiting, "Unpause") => true,
            (State::Paused | State::Idle, _) | (State::Waiting, "Pause") => false,
            (State::Waiting, _) => self.goes,
        };
    }

    fn queue_is(&mut self, shared: Shared, now: Instant) {
        // The same once more is the answer to a word about the wrong entry.
        let again = shared.changed == self.changed;
        if shared.changed < self.changed || (again && shared.reason != Reason::Current) {
            return;
        }
        let before = self.entry().map(|entry| entry.id.clone());
        let known: HashSet<String> = self.queue.iter().map(|entry| entry.id.clone()).collect();
        let first = !std::mem::replace(&mut self.told_queue, true);
        self.changed = shared.changed;
        let at = shared.at.filter(|at| *at < shared.entries.len());
        self.sent_queue = (shared.entries.clone(), at);
        self.set_queue(shared.entries, at);
        (self.shuffled, self.repeat) = (shared.shuffled, shared.repeat);
        self.grant_wish(shared.reason, &known);

        let Some(entry) = self.entry().map(|entry| entry.id.clone()) else {
            (self.mark, self.owed, self.goes) = (None, None, false);
            return;
        };
        let begins = matches!(shared.reason, Reason::New | Reason::Current | Reason::Next | Reason::Previous);
        if !begins && before.as_ref() == Some(&entry) {
            return;
        }
        self.aim = None;
        (self.over, self.hushed, self.asked_next) = (false, None, None);
        if before.as_ref() != Some(&entry) {
            (self.tried, self.failed) = (None, false);
        }
        // As it was when one came in, or a song that somebody has chosen.
        self.goes = if first && self.shares.is_none() || again { self.goes } else { begins || shared.plays || self.goes };
        if shared.reason == Reason::New {
            self.shares = None;
        }
        // A playing group does not wait for a song that takes the place of
        // one taken out. The server tells the exact place to whoever is there.
        self.set_mark(match shared.plays {
            true => Mark::Moves { from: shared.place, since: shared.changed },
            false => Mark::Still(shared.place),
        });
        self.owe(now);
        if let Some(order) = self.early.take_if(|order| order.entry == entry) {
            self.carry_out(order);
        }
    }

    /// See whether songs that were wished for are in now.
    fn grant_wish(&mut self, reason: Reason, known: &HashSet<String>) {
        let next = match reason {
            Reason::Added => false,
            Reason::AddedNext => true,
            _ => return,
        };
        let new = |wish: &Wish| self.queue.iter().find(|entry| !known.contains(&entry.id) && entry.song == wish.song);
        let found = self.wishes.iter().enumerate().filter(|(_, wish)| wish.next == next).find_map(|(n, wish)| Some((n, new(wish)?.id.clone())));
        let Some((n, entry)) = found else { return };
        if self.wishes.remove(n).is_some_and(|wish| wish.play) {
            self.asks.push(Ask::Current(entry));
        }
    }

    fn ordered(&mut self, order: Order) {
        if order.given < self.given {
            return;
        }
        self.given = order.given;
        if order.what == What::Stop {
            (self.mark, self.owed, self.goes, self.hushed) = (None, None, false, None);
        } else if self.entry().is_some_and(|entry| entry.id == order.entry) {
            self.carry_out(order);
        } else {
            self.early = Some(order);
        }
    }

    fn carry_out(&mut self, order: Order) {
        self.hushed = None;
        match order.what {
            What::Play => {
                self.set_mark(Mark::Moves { from: order.place, since: order.when });
                (self.owed, self.goes, self.over, self.pressed) = (None, true, false, false);
            }
            // Also where the group only waits for somebody: `goes` is told apart.
            What::Pause => self.set_mark(Mark::Still(order.place)),
            What::Seek => {
                self.set_mark(Mark::Still(order.place));
                self.over = false;
                let since = self.owed.map(|owed| owed.since);
                self.owed = None;
                self.owe(since.unwrap_or(self.minded));
            }
            What::Stop => {}
        }
    }

    fn refused(&mut self, ask: Ask, why: Refusal, now: Instant) {
        match ask {
            Ask::New { .. } | Ask::Join(_) if why == Refusal::Forbidden => {
                self.end = Some(End::MayNot { start: matches!(ask, Ask::New { .. }) });
            }
            Ask::New { .. } | Ask::Join(_) if self.group.is_none() => self.end = Some(End::NoAnswer),
            // The line is most likely down as well, and is taken up again.
            Ask::New { .. } | Ask::Join(_) | Ask::Leave | Ask::Buffering { .. } | Ask::IgnoreWait(_) => {}
            Ask::Ready { .. } => {
                if let Some(owed) = &mut self.owed {
                    (owed.told, owed.not_before) = (None, Some(now + Duration::from_secs(1)));
                }
            }
            ask => {
                match ask {
                    Ask::Pause => self.hushed = None,
                    Ask::Move { .. } | Ask::Remove(_) => {
                        let (queue, at) = self.sent_queue.clone();
                        self.set_queue(queue, at);
                    }
                    Ask::Add { songs, next } => {
                        let wish = self.wishes.iter().position(|wish| wish.next == next && songs.first() == Some(&wish.song));
                        wish.map(|n| self.wishes.remove(n));
                    }
                    _ => self.aim = None,
                }
                if self.lost.is_none() {
                    self.notices.push(Notice::NotDone);
                }
            }
        }
    }

    fn set_mark(&mut self, mark: Mark) {
        if self.mark != Some(mark) {
            self.mark = Some(mark);
            (self.sent, self.started, self.stalls, self.corrected) = (0, None, None, false);
            self.looks.clear();
        }
    }

    /// The server waits to hear from this member.
    fn owe(&mut self, since: Instant) {
        self.pressed = false;
        if self.rests {
            self.have_them_go_on();
            return;
        }
        if std::mem::take(&mut self.ignored) {
            self.asks.push(Ask::IgnoreWait(false));
        }
        self.owed = Some(Owed { since, told: None, not_before: None });
    }

    /// Do not hold the others up. That ends with the next song or jump.
    fn have_them_go_on(&mut self) {
        self.owed = None;
        if self.inside && !std::mem::replace(&mut self.ignored, true) {
            self.asks.push(Ask::IgnoreWait(true));
        }
    }

    // ---- What to do ----------------------------------------------------

    /// What to do now. Each step is to be carried out: it is not said again
    /// unless it turns out not to have helped.
    pub fn step(&mut self, here: &Here, now: Instant) -> Step {
        self.watch_time(now);
        if self.end.is_some() {
            return Step::Leave;
        }
        let (Some(entry), Some(mark), false) = (self.entry().cloned(), self.mark, self.over) else {
            // On the way in it is one's own song that sounds.
            return if here.sound == Sound::Nothing || !self.is_settled() { Step::Keep } else { Step::Rest };
        };
        let on = here.entry.as_ref() == Some(&entry.id);
        if self.rests || self.hushed.is_some() {
            return if here.sound == Sound::Playing { Step::Hold(here.at) } else { Step::Keep };
        }
        if self.owed.is_some_and(|owed| owed.told.is_none() && now.saturating_duration_since(owed.since) >= HOLDS_UP) {
            self.have_them_go_on();
        }
        if self.clock.now(now).is_none() {
            return Step::Keep;
        }
        let place = self.place(now);
        if !here.length.is_zero() && place >= here.length && !(on && here.sound == Sound::Playing) {
            return match mark {
                // Everybody has been past the end for a while.
                Mark::Still(_) => {
                    self.have_them_go_on_if_owed();
                    self.ran_out(here)
                }
                Mark::Moves { .. } => self.follow(&entry, here, now),
            };
        }
        match here.sound {
            _ if !on => self.load(&entry, place, now),
            Sound::Nothing => self.load(&entry, place, now),
            Sound::Over if self.owed.is_some() || matches!(mark, Mark::Still(_)) => self.load(&entry, place, now),
            Sound::Over if here.length.is_zero() || place + NEAR_THE_END >= here.length => self.follow(&entry, here, now),
            Sound::Over => Step::Keep,
            Sound::Coming => self.wait(&entry, mark, place, now),
            Sound::Paused | Sound::Playing => self.be_there(&entry, mark, here, now),
        }
    }

    fn watch_time(&mut self, now: Instant) {
        let slept = now.saturating_duration_since(std::mem::replace(&mut self.minded, now)) >= ASLEEP;
        if slept {
            // None of it was time that somebody had to answer in.
            self.waits = now;
            self.lost = self.lost.map(|_| now);
            self.shares = self.shares.map(|_| now);
            self.wishes.iter_mut().for_each(|wish| wish.when = now);
        }
        let since = |when: Instant| now.saturating_duration_since(when);
        let given_up = match self.lost {
            Some(lost) => since(lost) >= GIVES_UP,
            None => !self.inside && since(self.waits) >= LETS_IN,
        };
        if given_up && self.end.is_none() {
            self.end = Some(End::NoAnswer);
        }
        self.hushed = self.hushed.filter(|when| since(*when) < TRY_AGAIN);
        let late = self.wishes.front().is_some_and(|wish| since(wish.when) >= ANSWERS);
        if late {
            self.wishes.pop_front();
            self.notices.push(Notice::NotAdded);
        }
        if self.shares.is_some_and(|when| since(when) >= ANSWERS) {
            self.shares = None;
            self.notices.push(Notice::NotShared);
        }
    }

    fn have_them_go_on_if_owed(&mut self) {
        if self.owed.is_some() {
            self.have_them_go_on();
        }
    }

    fn load(&mut self, entry: &Entry, place: Duration, now: Instant) -> Step {
        let before = self.tried.take().filter(|(tried, ..)| *tried == entry.id);
        let tries = match before {
            Some((id, when, tries)) if tries >= TRIES || now.saturating_duration_since(when) < TRY_AGAIN => {
                self.tried = Some((id, when, tries));
                if tries >= TRIES && !std::mem::replace(&mut self.failed, true) {
                    self.notices.push(Notice::CannotPlay);
                    self.have_them_go_on();
                }
                return Step::Keep;
            }
            before => before.map_or(0, |(.., tries)| tries),
        };
        self.tried = Some((entry.id.clone(), now, tries + 1));
        self.sounded = false;
        Step::Load(place)
    }

    /// The song, or what comes next of it, is not here yet.
    fn wait(&mut self, entry: &Entry, mark: Mark, place: Duration, now: Instant) -> Step {
        let plays = matches!(mark, Mark::Moves { .. }) && self.sounded && self.inside && !self.ignored;
        if !plays {
            return Step::Keep;
        }
        if now.saturating_duration_since(*self.stalls.get_or_insert(now)) >= STALLS {
            let when = self.clock.now(now).unwrap_or_default();
            self.asks.push(Ask::Buffering { entry: entry.id.clone(), when, place });
            // The server stops them where they are at this moment.
            self.set_mark(Mark::Still(place));
            self.owe(now);
        }
        Step::Keep
    }

    /// The song is here, and is to be where the group is.
    fn be_there(&mut self, entry: &Entry, mark: Mark, here: &Here, now: Instant) -> Step {
        (self.tried, self.stalls) = (None, None);
        let playing = here.sound == Sound::Playing;
        self.sounded |= playing;
        if let Mark::Still(place) = mark {
            // A seek may land beside the place, and then it is no use to try for ever.
            if playing || (here.at.abs_diff(place) > THERE && self.sent < 3) {
                self.sent += 1;
                self.sounded = false;
                return Step::Hold(place);
            }
        }
        self.say_ready(entry, here, now);
        match mark {
            Mark::Still(_) => {
                let told = self.owed.and_then(|owed| owed.told);
                let long = told.is_some_and(|told| now.saturating_duration_since(told) >= WAITS);
                if long && self.goes && self.inside && !std::mem::replace(&mut self.pressed, true) {
                    self.asks.push(Ask::Play);
                }
                Step::Keep
            }
            Mark::Moves { .. } => {
                self.owed = None;
                if playing { self.judge(mark, here, now) } else { self.start(mark, here, now) }
            }
        }
    }

    fn say_ready(&mut self, entry: &Entry, here: &Here, now: Instant) {
        let Some(owed) = self.owed.as_mut().filter(|owed| owed.told.is_none() && owed.not_before.is_none_or(|when| now >= when)) else {
            return;
        };
        owed.told = Some(now);
        let when = self.clock.now(now).unwrap_or_default();
        self.asks.push(Ask::Ready { entry: entry.id.clone(), when, place: here.at });
    }

    /// Have the song sound with the group's.
    fn start(&mut self, mark: Mark, here: &Here, now: Instant) -> Step {
        // It was told to, and the sound takes a moment to get going.
        if self.started.is_some_and(|started| now < started + Duration::from_secs(1)) {
            return Step::Keep;
        }
        let (Mark::Moves { from, since }, Some(server)) = (mark, self.clock.now(now)) else { return Step::Keep };
        let (from, at) = match self.clock.moment(since, now).filter(|_| since > server) {
            Some(at) => (from, at),
            None => (self.place(now + LEAD), now + LEAD),
        };
        if !here.length.is_zero() && from >= here.length {
            return Step::Keep;
        }
        self.started = Some(at);
        self.sounded = false;
        self.looks.clear();
        Step::Start { from, at }
    }

    /// Whether the song here is close enough to the group's.
    fn judge(&mut self, mark: Mark, here: &Here, now: Instant) -> Step {
        if self.started.is_some_and(|started| now < started + SETTLES) {
            return Step::Keep;
        }
        let anew = |this: &mut Self| {
            this.started = None;
            this.start(mark, here, now)
        };
        if let (Mark::Moves { since, .. }, Some(server)) = (mark, self.clock.now(now))
            && since > server
        {
            return anew(self);
        }
        self.looks.push_back(here.at.as_secs_f32() - self.place(now).as_secs_f32());
        if self.looks.len() > LOOKS {
            self.looks.pop_front();
        }
        let astray = self.looks.len() >= 3 && self.looks.iter().rev().take(3).all(|look| look.abs() > ASTRAY.as_secs_f32());
        if astray {
            return anew(self);
        }
        if self.looks.len() < LOOKS {
            return Step::Keep;
        }
        let apart = Duration::from_secs_f32((self.looks.iter().sum::<f32>() / LOOKS as f32).abs());
        // By the first of these after it was started anew.
        let corrected = std::mem::take(&mut self.corrected);
        if apart <= self.close {
            return Step::Keep;
        }
        if corrected && apart < ASTRAY {
            // That did not help, so it is the output here that says it so.
            self.close = apart.mul_f32(1.25);
            return Step::Keep;
        }
        self.corrected = true;
        anew(self)
    }

    /// The song is over: have the group go on to the next one.
    fn follow(&mut self, entry: &Entry, here: &Here, now: Instant) -> Step {
        let more = self.repeat != Repeat::Off || self.at.is_some_and(|at| at + 1 < self.queue.len());
        if !more {
            return self.ran_out(here);
        }
        // Everybody asks for it, and the server heeds the first.
        let asked = self.asked_next.as_ref().is_some_and(|(asked, when)| {
            *asked == entry.id && now.saturating_duration_since(*when) < TRY_AGAIN
        });
        if self.inside && !asked {
            self.asked_next = Some((entry.id.clone(), now));
            self.asks.push(Ask::Next(entry.id.clone()));
        }
        Step::Keep
    }

    fn ran_out(&mut self, here: &Here) -> Step {
        (self.over, self.goes, self.sounded) = (true, false, false);
        if here.sound == Sound::Nothing { Step::Keep } else { Step::Rest }
    }

    // ---- What the person wants -----------------------------------------
    //
    // All of it is for the whole group, and there is nobody to ask while the
    // line is down.

    /// Whether the server can be asked. Says so where not.
    fn is_reached(&mut self) -> bool {
        if self.is_lost() {
            self.notices.push(Notice::NotDone);
        }
        !self.is_lost()
    }

    fn want(&mut self, ask: Option<Ask>) {
        if let Some(ask) = ask
            && self.is_reached()
        {
            self.asks.push(ask);
        }
    }

    pub fn play(&mut self, now: Instant) {
        let rested = std::mem::take(&mut self.rests);
        self.hushed = None;
        if self.over {
            // Where it stands there is nothing to go on with.
            let next = self.at.and_then(|at| self.queue.get(at + 1)).or(self.entry());
            self.want(next.map(|entry| Ask::Current(entry.id.clone())));
        } else if !(rested && self.goes) {
            self.want(Some(Ask::Play));
        }
        self.minded = self.minded.max(now);
    }

    pub fn pause(&mut self, now: Instant) {
        if self.is_lost() {
            self.rest();
            return;
        }
        self.hushed = Some(now);
        self.asks.push(Ask::Pause);
    }

    /// Be silent here and let the others play on, as for a call. `play` comes
    /// back in where they are by then.
    pub fn rest(&mut self) {
        self.rests = true;
        self.have_them_go_on();
    }

    /// The call is over: be with the others again, whatever they do.
    pub fn come_back(&mut self) {
        self.rests = false;
    }

    /// Whether this member is silent while the others may play.
    pub fn is_resting(&self) -> bool {
        self.rests
    }

    pub fn seek(&mut self, to: Duration) {
        let again = self.entry().filter(|_| self.over).map(|entry| Ask::Current(entry.id.clone()));
        self.want(Some(again.unwrap_or(Ask::Seek(to))));
    }

    /// Go to a place in the queue.
    pub fn go_to(&mut self, place: usize) {
        self.want(self.queue.get(place).map(|entry| Ask::Current(entry.id.clone())));
    }

    /// Go to the next song, and round at the end. Pressed again before the
    /// server has answered, it goes one further.
    pub fn next(&mut self, now: Instant) {
        self.forget_aim(now);
        let Some(from) = self.skips_from() else { return };
        let to = if from + 1 < self.queue.len() { from + 1 } else { 0 };
        // By `Next` several who skip at once skip one song. With one song on
        // repeat the server would begin it again.
        let plain = self.aim.is_none() && to > from && self.repeat != Repeat::One && !self.over;
        self.skip(to, plain.then_some(Ask::Next as fn(String) -> Ask), now);
    }

    /// Go to the song before, or with `restart` to the beginning of this one.
    pub fn previous(&mut self, restart: bool, now: Instant) {
        self.forget_aim(now);
        if restart && self.aim.is_none() {
            self.seek(Duration::ZERO);
            return;
        }
        let Some(from) = self.skips_from() else { return };
        let to = if from == 0 { self.queue.len() - 1 } else { from - 1 };
        let plain = self.aim.is_none() && to < from && self.repeat != Repeat::One && !self.over;
        self.skip(to, plain.then_some(Ask::Previous as fn(String) -> Ask), now);
    }

    /// The server has had its time to go there.
    fn forget_aim(&mut self, now: Instant) {
        self.aim = self.aim.filter(|(_, when)| now.saturating_duration_since(*when) < TRY_AGAIN);
    }

    fn skips_from(&self) -> Option<usize> {
        self.aim.map(|(aim, _)| aim).or(self.at).filter(|at| *at < self.queue.len())
    }

    fn skip(&mut self, to: usize, plain: Option<fn(String) -> Ask>, now: Instant) {
        let on = self.entry().map(|entry| entry.id.clone());
        self.aim = Some((to, now));
        match (plain, on) {
            (Some(ask), Some(on)) => self.want(Some(ask(on))),
            _ => self.go_to(to),
        }
    }

    /// Put songs in the queue, right after the playing one or at the end.
    /// Tells how many there is no room for, if any.
    pub fn add(&mut self, songs: Vec<String>, next: bool, now: Instant) -> Option<usize> {
        self.wish(songs, next, false, now)
    }

    /// Play songs at once, the rest of the queue after them.
    pub fn play_now(&mut self, songs: Vec<String>, now: Instant) -> Option<usize> {
        self.wish(songs, true, true, now)
    }

    fn wish(&mut self, mut songs: Vec<String>, next: bool, play: bool, now: Instant) -> Option<usize> {
        let all = songs.len();
        songs.truncate(QUEUED_AT_MOST.saturating_sub(self.queue.len()));
        let left_out = all - songs.len();
        if let Some(song) = songs.first().cloned()
            && self.is_reached()
        {
            self.wishes.push_back(Wish { when: now, song, next, play });
            self.asks.push(Ask::Add { songs, next });
        }
        (left_out > 0).then_some(left_out)
    }

    // These two are done here at once too, or a row that is let go of would
    // spring back for as long as the server takes.

    /// Move a song to another place in the queue.
    pub fn move_to(&mut self, from: usize, to: usize) {
        if from == to || from.max(to) >= self.queue.len() || !self.is_reached() {
            return;
        }
        let on = self.entry().cloned();
        let mut queue = self.queue.clone();
        let moved = queue.remove(from);
        self.asks.push(Ask::Move { entry: moved.id.clone(), to });
        queue.insert(to, moved);
        let at = on.and_then(|on| queue.iter().position(|entry| *entry == on));
        self.set_queue(queue, at);
    }

    /// Take a song out of the queue. The playing one stays.
    pub fn remove(&mut self, place: usize) {
        if self.at == Some(place) || place >= self.queue.len() || !self.is_reached() {
            return;
        }
        let mut queue = self.queue.clone();
        self.asks.push(Ask::Remove(queue.remove(place).id));
        let at = self.at.map(|at| if place < at { at - 1 } else { at });
        self.set_queue(queue, at);
    }

    // These two hold here at once, so that they can be pressed again before
    // the server has answered.

    pub fn toggle_shuffle(&mut self) {
        if !self.is_reached() {
            return;
        }
        self.shuffled = !self.shuffled;
        self.asks.push(Ask::Shuffle(self.shuffled));
    }

    /// Off, then all, then one.
    pub fn cycle_repeat(&mut self) {
        if !self.is_reached() {
            return;
        }
        self.repeat = match self.repeat {
            Repeat::Off => Repeat::All,
            Repeat::All => Repeat::One,
            Repeat::One => Repeat::Off,
        };
        self.asks.push(Ask::Repeat(self.repeat));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MIDNIGHT: Ticks = 17_988_000_000 * SECOND;

    fn s(secs: f64) -> Duration {
        Duration::from_secs_f64(secs)
    }

    /// The server's clock so many seconds into a test.
    fn server(secs: f64) -> Ticks {
        MIDNIGHT + (secs * SECOND as f64).round() as Ticks
    }

    fn group(state: State, people: &[&str]) -> Group {
        let people = people.iter().map(|name| name.to_string()).collect();
        Group { source_id: "src".into(), id: "g".into(), name: "sam's group".into(), people, state }
    }

    /// A queue whose entry "a1" is of the song "a", and so on.
    fn queue(reason: Reason, changed: f64, entries: &[&str], at: usize) -> Shared {
        Shared {
            reason,
            changed: server(changed),
            entries: entries.iter().map(|id| Entry { id: id.to_string(), song: id[..1].to_string() }).collect(),
            at: (!entries.is_empty()).then_some(at),
            place: Duration::ZERO,
            plays: false,
            shuffled: false,
            repeat: Repeat::Off,
        }
    }

    fn order(what: What, entry: &str, when: f64, place: f64, given: f64) -> News {
        News::Order(Order { what, entry: entry.into(), when: server(when), place: s(place), given: server(given) })
    }

    /// A member, and a player that does at once what it is told.
    struct Trial {
        it: Together,
        began: Instant,
        here: Here,
        /// Where the sound is heard from, and since when.
        plays: Option<(Duration, Instant)>,
        /// The song takes its time to come.
        slow: bool,
        steps: Vec<Step>,
    }

    impl Trial {
        fn new(way: Way) -> Self {
            let began = Instant::now() + s(1000.);
            let here = Here { entry: None, at: Duration::ZERO, sound: Sound::Nothing, length: s(200.) };
            let mut trial = Self { it: Together::new("me", way, began), began, here, plays: None, slow: false, steps: Vec::new() };
            trial.hear(0., News::Time(Look { asked: began, came: server(0.), went: server(0.), answered: began }));
            trial
        }

        /// In a group of sam's that plays `a1` of `a1 b1 c1` since a moment ago.
        fn inside() -> Self {
            let mut trial = Self::new(Way::Join("g".into()));
            trial.hear(0., News::Connected);
            trial.hear(0., News::Joined(group(State::Playing, &["sam", "me"])));
            trial.hear(0., News::Queue(Shared { place: s(10.), ..queue(Reason::New, -10., &["a1", "b1", "c1"], 0) }));
            trial.go(0.);
            trial.go(0.1);
            trial.hear(0.2, order(What::Play, "a1", 0.7, 10., 0.2));
            trial.go(0.2);
            trial.go(0.7);
            trial.it.asks();
            trial.it.notices();
            trial.steps.clear();
            trial
        }

        fn now(&self, secs: f64) -> Instant {
            self.began + s(secs)
        }

        fn hear(&mut self, secs: f64, news: News) {
            self.it.hear(news, self.now(secs));
        }

        /// Look, and do what is to be done.
        fn go(&mut self, secs: f64) -> Step {
            let now = self.now(secs);
            if let Some((from, since)) = self.plays {
                self.here.at = from + now.saturating_duration_since(since);
                if self.here.at >= self.here.length {
                    (self.here.at, self.here.sound, self.plays) = (self.here.length, Sound::Over, None);
                }
            }
            let step = self.it.step(&self.here, now);
            match step {
                Step::Load(place) => {
                    self.here.entry = self.it.entry().map(|entry| entry.id.clone());
                    self.here.at = place;
                    self.here.sound = if self.slow { Sound::Coming } else { Sound::Paused };
                    self.plays = None;
                }
                Step::Hold(place) => {
                    self.here.at = place;
                    self.here.sound = if self.slow { Sound::Coming } else { Sound::Paused };
                    self.plays = None;
                }
                Step::Start { from, at } => {
                    self.here.at = from;
                    self.here.sound = Sound::Playing;
                    self.plays = Some((from, at));
                }
                Step::Rest => (self.here.sound, self.plays) = (Sound::Nothing, None),
                Step::Keep | Step::Leave => {}
            }
            if step != Step::Keep {
                self.steps.push(step);
            }
            step
        }

        /// Look ten times a second from one moment to another.
        fn run(&mut self, from: f64, to: f64) -> Vec<Step> {
            self.steps.clear();
            let tenths = ((to - from) * 10.).round() as usize;
            for tenth in 0..=tenths {
                self.go(from + tenth as f64 / 10.);
            }
            std::mem::take(&mut self.steps)
        }

        fn ready(entry: &str, when: f64, place: f64) -> Ask {
            Ask::Ready { entry: entry.into(), when: server(when), place: s(place) }
        }
    }

    // ---- The clock ----

    #[test]
    fn the_servers_time_is_taken_from_the_quickest_answer() {
        let began = Instant::now();
        let mut clock = Clock::new(began);
        assert_eq!(clock.now(began), None);
        // The server is 100 s ahead. The first answer took a second to come back.
        let look = |asked: f64, there: f64, back: f64| Look {
            asked: began + s(asked),
            came: server(100. + asked + there),
            went: server(100. + asked + there),
            answered: began + s(asked + there + back),
        };
        clock.saw(look(0., 0.1, 1.));
        let off = |clock: &Clock| (clock.now(began + s(50.)).unwrap() - server(150.)) as f64 / SECOND as f64;
        assert!((off(&clock) - -0.45).abs() < 0.001, "half a second of it is a guess: {}", off(&clock));
        clock.saw(look(2., 0.02, 0.02));
        assert!(off(&clock).abs() < 0.001);
        clock.saw(look(3., 0.3, 0.1));
        assert!(off(&clock).abs() < 0.001, "a slower one changes nothing");
        assert_eq!(clock.ping(), Some(s(0.02)));
        // Only the last eight count.
        for n in 0..8 {
            clock.saw(look(10. + n as f64, 0.1, 0.1));
        }
        assert_eq!(clock.ping(), Some(s(0.1)));
    }

    #[test]
    fn a_clock_that_stood_still_in_sleep_is_set_anew() {
        let began = Instant::now();
        let mut clock = Clock::new(began);
        let look = |here: f64, there: f64, took: f64| Look {
            asked: began + s(here),
            came: server(there),
            went: server(there),
            answered: began + s(here + took),
        };
        clock.saw(look(0., 0., 0.01));
        // The phone slept for an hour that its clock knows nothing of.
        clock.saw(look(5., 3605., 0.2));
        let now = clock.now(began + s(5.1)).unwrap();
        assert!((now - server(3605.)).abs() < SECOND / 100, "{}", now - server(3605.));
    }

    #[test]
    fn a_moment_there_is_a_moment_here() {
        let began = Instant::now();
        let mut clock = Clock::new(began);
        clock.saw(Look { asked: began, came: server(7.), went: server(7.), answered: began });
        assert_eq!(clock.moment(server(9.5), began + s(1.)), Some(began + s(2.5)));
        // One from before this computer was even switched on is at least past.
        assert!(clock.moment(0, began + s(1.)).unwrap() <= began + s(1.));
    }

    // ---- Getting in ----

    #[test]
    fn joining_gets_the_song_ready_says_so_and_starts_with_the_others() {
        let mut trial = Trial::new(Way::Join("g".into()));
        assert_eq!(trial.go(0.), Step::Keep);
        assert!(trial.it.asks().is_empty(), "not before the line stands");
        trial.hear(0., News::Connected);
        assert_eq!(trial.it.asks(), [Ask::Join("g".into())]);
        trial.hear(0.1, News::Joined(group(State::Playing, &["sam", "me"])));
        assert_eq!(trial.it.group().unwrap().name, "sam's group");
        assert!(trial.it.is_going(), "they wait only for this member");
        trial.hear(0.1, News::Queue(Shared { place: s(30.), ..queue(Reason::New, -99., &["a1", "b1"], 1) }));
        assert_eq!(trial.go(0.1), Step::Load(s(30.)));
        assert!(trial.it.asks().is_empty());
        assert_eq!(trial.go(0.2), Step::Keep);
        assert_eq!(trial.it.asks(), [Trial::ready("b1", 0.2, 30.)]);
        // It is said once.
        assert_eq!(trial.go(0.3), Step::Keep);
        assert!(trial.it.asks().is_empty());
        trial.hear(0.4, order(What::Play, "b1", 0.9, 30., 0.4));
        assert_eq!(trial.go(0.4), Step::Start { from: s(30.), at: trial.now(0.9) });
        assert_eq!(trial.run(0.5, 3.), []);
        assert!(trial.it.notices().is_empty());
    }

    #[test]
    fn a_group_is_started_with_ones_own_queue() {
        let offer = Offer { songs: vec!["a".into(), "b".into()], at: 1, place: s(12.), strange: 0, over: 0 };
        let mut trial = Trial::new(Way::Start { name: "me's group".into(), offer });
        trial.hear(0., News::Connected);
        assert_eq!(trial.it.asks(), [Ask::New { name: "me's group".into() }]);
        trial.hear(0.1, News::Joined(group(State::Idle, &["me"])));
        assert_eq!(trial.it.asks(), [Ask::Share { songs: vec!["a".into(), "b".into()], at: 1, place: s(12.) }]);
        trial.hear(0.2, News::Queue(Shared { place: s(12.), ..queue(Reason::New, 0.2, &["a1", "b1"], 1) }));
        assert!(trial.it.is_going(), "setting a queue starts it");
        assert_eq!(trial.go(0.2), Step::Load(s(12.)));
        // The line breaks. The group is joined then, and not started again.
        trial.hear(1., News::Lost);
        trial.hear(2., News::Connected);
        assert!(trial.it.asks().contains(&Ask::Join("g".into())));
        trial.hear(2.1, News::Joined(group(State::Paused, &["me"])));
        assert!(!trial.it.asks().iter().any(|ask| matches!(ask, Ask::Share { .. })));
    }

    #[test]
    fn ones_own_song_goes_on_until_one_is_in() {
        let offer = Offer { songs: vec!["a".into()], at: 0, place: s(12.), strange: 0, over: 0 };
        for way in [Way::Join("g".into()), Way::Start { name: "me's group".into(), offer }] {
            let mut trial = Trial::new(way);
            trial.here.sound = Sound::Playing;
            assert_eq!(trial.run(0., 0.5), [], "the line is being opened");
            trial.hear(0.5, News::Connected);
            assert_eq!(trial.run(0.5, 1.), [], "the server has yet to answer");
            trial.hear(1., News::Joined(group(State::Playing, &["sam", "me"])));
            assert_eq!(trial.run(1., 1.5), [], "and to say what is on");
            trial.hear(1.5, News::Queue(Shared { place: s(5.), ..queue(Reason::New, 1.5, &["a1"], 0) }));
            assert!(trial.it.is_settled());
            assert!(matches!(trial.go(1.5), Step::Load(_)));
        }
        // In one where nothing is on, one's own is over all the same.
        let mut trial = Trial::new(Way::Join("g".into()));
        trial.here.sound = Sound::Playing;
        trial.hear(0., News::Connected);
        trial.hear(0., News::Joined(group(State::Idle, &["sam", "me"])));
        assert_eq!(trial.go(0.), Step::Rest);
    }

    #[test]
    fn joining_a_paused_group_stays_silent() {
        let mut trial = Trial::new(Way::Join("g".into()));
        trial.hear(0., News::Connected);
        trial.hear(0., News::Joined(group(State::Paused, &["sam"])));
        trial.hear(0., News::Queue(Shared { place: s(5.), ..queue(Reason::New, -9., &["a1"], 0) }));
        assert!(!trial.it.is_going());
        assert_eq!(trial.run(0., 1.), [Step::Load(s(5.))]);
        trial.hear(1., order(What::Pause, "a1", 1., 5., 1.));
        trial.hear(1., News::State { state: State::Paused, why: "Ready".into() });
        assert_eq!(trial.run(1., 20.), [], "and nobody is pressed to go on");
        assert!(!trial.it.asks().contains(&Ask::Play));
    }

    #[test]
    fn a_group_that_cannot_be_joined_is_left() {
        for (news, end) in [
            (News::Gone, End::Gone),
            (News::Denied, End::Denied),
            (News::Refused { ask: Ask::Join("g".into()), why: Refusal::Forbidden }, End::MayNot { start: false }),
        ] {
            let mut trial = Trial::new(Way::Join("g".into()));
            trial.hear(0., News::Connected);
            trial.hear(0.1, news);
            assert_eq!(trial.go(0.1), Step::Leave);
            assert_eq!(trial.it.end(), Some(&end));
        }
        // Or one the server says nothing about.
        let mut trial = Trial::new(Way::Join("g".into()));
        trial.hear(0., News::Connected);
        assert_eq!(trial.run(0., 9.), []);
        assert_eq!(trial.run(9., 11.)[0], Step::Leave);
        assert_eq!(trial.it.end(), Some(&End::NoAnswer));
    }

    // ---- What the others do ----

    #[test]
    fn a_pause_is_at_the_same_place_for_all() {
        let mut trial = Trial::inside();
        trial.hear(5., order(What::Pause, "a1", 5., 14.3, 5.));
        trial.hear(5., News::State { state: State::Paused, why: "Pause".into() });
        assert_eq!(trial.run(5., 8.), [Step::Hold(s(14.3))]);
        assert!(!trial.it.is_going());
        assert!(trial.it.asks().is_empty(), "nobody waits for word");
        trial.hear(9., order(What::Play, "a1", 9.5, 14.3, 9.));
        assert!(trial.it.is_going());
        assert_eq!(trial.run(9., 12.), [Step::Start { from: s(14.3), at: trial.now(9.5) }]);
    }

    #[test]
    fn after_a_jump_they_go_on_once_everybody_is_there() {
        let mut trial = Trial::inside();
        trial.hear(5., order(What::Seek, "a1", 5., 100., 5.));
        assert!(trial.it.is_going());
        assert_eq!(trial.go(5.), Step::Hold(s(100.)));
        assert_eq!(trial.go(5.1), Step::Keep);
        assert_eq!(trial.it.asks(), [Trial::ready("a1", 5.1, 100.)]);
        // Somebody else is not there yet: the server says to wait.
        trial.hear(5.2, order(What::Pause, "a1", 5.2, 100., 5.2));
        assert_eq!(trial.run(5.2, 6.), []);
        assert!(trial.it.is_going(), "it is only a moment");
        trial.hear(6., order(What::Play, "a1", 6.5, 100., 6.));
        assert_eq!(trial.go(6.), Step::Start { from: s(100.), at: trial.now(6.5) });
    }

    #[test]
    fn another_song_is_put_on_from_its_beginning() {
        let mut trial = Trial::inside();
        trial.hear(5., News::Queue(queue(Reason::Next, 5., &["a1", "b1", "c1"], 1)));
        assert_eq!(trial.run(5., 5.5), [Step::Load(Duration::ZERO)]);
        assert_eq!(trial.it.asks(), [Trial::ready("b1", 5.1, 0.)]);
        // An order still about the song before is not for this one.
        trial.hear(5.5, order(What::Play, "a1", 5.9, 70., 5.5));
        assert_eq!(trial.run(5.5, 6.), []);
    }

    #[test]
    fn songs_added_moved_and_taken_out_leave_the_playing_one_alone() {
        let mut trial = Trial::inside();
        for (n, (reason, entries, at)) in [
            (Reason::Added, &["a1", "b1", "c1", "d1"][..], 0),
            (Reason::Moved, &["d1", "a1", "b1", "c1"][..], 1),
            (Reason::Removed, &["a1", "b1", "c1"][..], 0),
            (Reason::AddedNext, &["a1", "a2", "b1", "c1"][..], 0),
        ]
        .into_iter()
        .enumerate()
        {
            let at_secs = 5. + n as f64;
            trial.hear(at_secs, News::Queue(Shared { plays: true, place: s(14.), ..queue(reason, at_secs, entries, at) }));
            assert_eq!(trial.go(at_secs), Step::Keep, "{reason:?}");
            assert_eq!(trial.it.queue().len(), entries.len());
            assert_eq!(trial.it.at(), Some(at));
        }
        assert!(trial.it.asks().is_empty());
    }

    #[test]
    fn with_the_playing_song_taken_out_another_one_plays_on() {
        let mut trial = Trial::inside();
        // The server does not wait here: it plays from this moment.
        trial.hear(5., News::Queue(Shared { plays: true, ..queue(Reason::Removed, 5., &["b1", "c1"], 0) }));
        assert_eq!(trial.go(5.), Step::Load(Duration::ZERO));
        let Step::Start { from, at } = trial.go(5.1) else { panic!("it goes on: {:?}", trial.steps) };
        assert!((at - trial.began).as_secs_f64() - from.as_secs_f64() - 5. < 0.001, "{from:?}");
        // The server is asked for the exact place, by saying that it is here.
        assert!(matches!(&trial.it.asks()[..], [Ask::Ready { entry, .. }] if entry == "b1"));
    }

    #[test]
    fn old_news_is_not_believed() {
        let mut trial = Trial::inside();
        trial.hear(5., News::Queue(queue(Reason::Next, 5., &["a1", "b1", "c1"], 1)));
        trial.hear(5., News::Queue(queue(Reason::Added, 4., &["a1", "b1", "c1", "d1"], 0)));
        assert_eq!((trial.it.at(), trial.it.queue().len()), (Some(1), 3));
        trial.run(5., 5.5);
        trial.hear(6., order(What::Play, "b1", 6.5, 0., 6.));
        trial.hear(6., order(What::Pause, "b1", 5.6, 0., 5.6));
        assert_eq!(trial.go(6.), Step::Start { from: Duration::ZERO, at: trial.now(6.5) });
    }

    #[test]
    fn a_word_about_the_wrong_song_is_said_again_about_the_right_one() {
        let mut trial = Trial::inside();
        trial.hear(5., News::Queue(queue(Reason::Next, 5., &["a1", "b1"], 1)));
        trial.run(5., 5.2);
        assert_eq!(trial.it.asks().len(), 1);
        // The server sends the queue once more, as it was.
        trial.hear(5.3, News::Queue(queue(Reason::Current, 5., &["a1", "b1"], 1)));
        assert_eq!(trial.run(5.3, 5.6), []);
        assert_eq!(trial.it.asks().len(), 1);
    }

    #[test]
    fn it_is_told_who_comes_and_goes() {
        let mut trial = Trial::inside();
        trial.hear(5., News::Came("noor".into()));
        // Back after a lost line: nobody saw them leave.
        trial.hear(6., News::Came("noor".into()));
        assert_eq!(trial.it.group().unwrap().people, ["sam", "me", "noor"]);
        trial.hear(7., News::Went("sam".into()));
        assert_eq!(trial.it.group().unwrap().people, ["me", "noor"]);
        assert_eq!(trial.it.notices().iter().map(Notice::text).collect::<Vec<_>>(), ["noor joined", "sam left"]);
        assert_eq!(trial.it.others(), ["noor"]);
        // Somebody in it with two devices is still there without one of them.
        trial.it.seen(&[group(State::Playing, &["me", "noor", "sam"])]);
        assert_eq!(trial.it.others(), ["noor", "sam"]);
    }

    #[test]
    fn whoever_is_first_seen_in_the_list_is_told_of_too() {
        let mut trial = Trial::inside();
        trial.it.seen(&[group(State::Playing, &["sam", "me", "noor"])]);
        // What the line has to say of it comes a moment later.
        trial.hear(5., News::Came("noor".into()));
        assert_eq!(trial.it.notices(), [Notice::Came("noor".into())]);
        // One who is in it twice has left with one device only.
        trial.hear(6., News::Went("noor".into()));
        trial.it.seen(&[group(State::Playing, &["sam", "me", "noor"])]);
        assert_eq!(trial.it.notices(), [Notice::Went("noor".into())]);
        assert_eq!(trial.it.others(), ["sam", "noor"]);
    }

    // ---- Waiting for somebody ----

    #[test]
    fn nobody_is_held_up_by_one_who_is_not_told_the_time() {
        let mut trial = Trial::new(Way::Join("g".into()));
        trial.it.clock = Clock::new(trial.began);
        trial.hear(0., News::Connected);
        trial.hear(0., News::Joined(group(State::Playing, &["sam", "me"])));
        trial.hear(0., News::Queue(queue(Reason::New, -9., &["a1"], 0)));
        trial.it.asks();
        trial.run(0., 6.);
        assert_eq!(trial.it.asks(), [Ask::IgnoreWait(true)]);
    }

    #[test]
    fn the_others_are_held_up_for_five_seconds_at_most() {
        let mut trial = Trial::inside();
        trial.slow = true;
        trial.hear(5., News::Queue(queue(Reason::Next, 5., &["a1", "b1", "c1"], 1)));
        trial.run(5., 9.8);
        assert!(trial.it.asks().is_empty());
        trial.run(9.9, 10.5);
        assert_eq!(trial.it.asks(), [Ask::IgnoreWait(true)]);
        trial.hear(10.6, order(What::Play, "b1", 11.1, 0., 10.6));
        assert_eq!(trial.run(10.6, 15.), []);
        // It is here at last, and is joined to where they are by now.
        trial.here.sound = Sound::Paused;
        let Step::Start { from, at } = trial.go(15.1) else { panic!("{:?}", trial.steps) };
        assert!((at - trial.now(11.1)).abs_diff(from) < s(0.001), "from {from:?}");
        assert!(at > trial.now(15.1));
        // With the next song they wait for this member again.
        trial.slow = false;
        trial.it.asks();
        trial.hear(20., News::Queue(queue(Reason::Next, 20., &["a1", "b1", "c1"], 2)));
        trial.run(20., 20.3);
        assert_eq!(trial.it.asks(), [Ask::IgnoreWait(false), Trial::ready("c1", 20.1, 0.)]);
    }

    #[test]
    fn a_song_that_stops_for_want_of_more_has_the_others_wait() {
        let mut trial = Trial::inside();
        trial.run(0.8, 5.);
        (trial.here.sound, trial.plays) = (Sound::Coming, None);
        trial.run(5.1, 6.);
        assert!(trial.it.asks().is_empty(), "not for a hiccup");
        trial.run(6.1, 6.3);
        let asks = trial.it.asks();
        let [Ask::Buffering { entry, place, .. }] = &asks[..] else { panic!("{asks:?}") };
        assert_eq!(entry, "a1");
        // Where the others have got to by then, as that is where they stop.
        assert!(place.abs_diff(s(15.5)) < s(0.2), "{place:?}");
        // The rest comes, and the song goes on by itself from where it stood.
        (trial.here.sound, trial.plays) = (Sound::Playing, Some((trial.here.at, trial.now(8.))));
        assert_eq!(trial.go(8.), Step::Hold(*place));
        trial.go(8.1);
        assert!(matches!(&trial.it.asks()[..], [Ask::Ready { place: said, .. }] if said == place));
    }

    #[test]
    fn the_group_goes_on_without_one_who_never_gets_there() {
        let mut trial = Trial::inside();
        trial.hear(5., order(What::Seek, "a1", 5., 100., 5.));
        trial.run(5., 11.5);
        assert_eq!(trial.it.asks(), [Trial::ready("a1", 5.1, 100.)]);
        trial.run(11.6, 13.);
        assert_eq!(trial.it.asks(), [Ask::Play], "which makes the server start without them");
        // Not when somebody has pressed pause meanwhile: that would play on.
        let mut trial = Trial::inside();
        trial.hear(5., order(What::Seek, "a1", 5., 100., 5.));
        trial.hear(6., News::State { state: State::Waiting, why: "Pause".into() });
        assert!(!trial.it.is_going());
        trial.run(5., 20.);
        assert!(!trial.it.asks().contains(&Ask::Play));
    }

    #[test]
    fn a_song_that_will_not_play_here_does_not_stop_the_others() {
        let mut trial = Trial::inside();
        trial.hear(5., News::Queue(queue(Reason::Next, 5., &["a1", "b1", "c1"], 1)));
        let mut tried = 0;
        for tenth in 50..400 {
            let step = trial.go(tenth as f64 / 10.);
            tried += (matches!(step, Step::Load(_))) as u8;
            trial.here.sound = Sound::Nothing;
        }
        assert_eq!(tried, TRIES);
        assert!(trial.it.asks().contains(&Ask::IgnoreWait(true)));
        assert_eq!(trial.it.notices(), [Notice::CannotPlay]);
        // The next one has its own chance.
        trial.hear(40., News::Queue(queue(Reason::Next, 40., &["a1", "b1", "c1"], 2)));
        assert_eq!(trial.go(40.), Step::Load(Duration::ZERO));
    }

    // ---- Ends ----

    #[test]
    fn at_a_songs_end_the_next_is_asked_for_once() {
        let mut trial = Trial::inside();
        trial.here.length = s(20.);
        assert_eq!(trial.run(10.5, 12.), []);
        assert_eq!(trial.here.sound, Sound::Over);
        assert_eq!(trial.it.asks(), [Ask::Next("a1".into())]);
        assert!(trial.it.is_going());
        // It did not get through: once more after a while.
        trial.run(12.1, 14.5);
        assert_eq!(trial.it.asks(), [Ask::Next("a1".into())]);
    }

    #[test]
    fn at_the_queues_end_it_is_quiet_until_play_is_pressed() {
        let mut trial = Trial::inside();
        trial.here.length = s(20.);
        trial.hear(5., News::Queue(Shared { plays: true, ..queue(Reason::Moved, 5., &["b1", "a1"], 1) }));
        assert_eq!(trial.run(10.5, 15.), [Step::Rest]);
        assert!(trial.it.asks().is_empty() && !trial.it.is_going());
        trial.it.play(trial.now(15.));
        assert_eq!(trial.it.asks(), [Ask::Current("a1".into())], "as Play alone gets no answer there");
        // With something added since, it goes on with that.
        trial.hear(16., News::Queue(Shared { plays: true, ..queue(Reason::Added, 16., &["b1", "a1", "c1"], 1) }));
        trial.it.play(trial.now(16.));
        assert_eq!(trial.it.asks(), [Ask::Current("c1".into())]);
    }

    #[test]
    fn a_song_on_repeat_begins_again_as_the_same_entry() {
        let mut trial = Trial::inside();
        trial.here.length = s(20.);
        trial.hear(5., News::Queue(Shared { plays: true, repeat: Repeat::One, ..queue(Reason::Mode, 5., &["a1"], 0) }));
        trial.run(10.5, 11.);
        assert_eq!(trial.it.asks(), [Ask::Next("a1".into())]);
        trial.hear(11., News::Queue(Shared { repeat: Repeat::One, ..queue(Reason::Next, 11., &["a1"], 0) }));
        assert_eq!(trial.run(11., 11.5), [Step::Load(Duration::ZERO)]);
        assert_eq!(trial.it.asks(), [Trial::ready("a1", 11.1, 0.)]);
    }

    #[test]
    fn a_group_past_the_end_of_its_queue_holds_nobody_up() {
        let mut trial = Trial::new(Way::Join("g".into()));
        trial.hear(0., News::Connected);
        trial.hear(0., News::Joined(group(State::Playing, &["sam"])));
        // The server lets the place run on past the song's end.
        trial.hear(0., News::Queue(Shared { place: s(950.), ..queue(Reason::New, -950., &["a1"], 0) }));
        assert_eq!(trial.run(0., 3.), []);
        assert_eq!(trial.it.asks(), [Ask::Join("g".into()), Ask::IgnoreWait(true)]);
        assert!(!trial.it.is_going());
    }

    #[test]
    fn a_group_that_is_stopped_rests() {
        let mut trial = Trial::inside();
        trial.hear(5., order(What::Stop, "a1", 5., 0., 5.));
        assert_eq!(trial.run(5., 6.), [Step::Rest]);
        assert!(!trial.it.is_going());
        trial.it.play(trial.now(6.));
        assert_eq!(trial.it.asks(), [Ask::Play]);
        // An empty queue is as quiet.
        let mut trial = Trial::inside();
        trial.hear(5., News::Queue(queue(Reason::Removed, 5., &[], 0)));
        assert_eq!(trial.run(5., 6.), [Step::Rest]);
        assert_eq!(trial.it.entry(), None);
    }

    // ---- What is done here ----

    #[test]
    fn a_pause_is_felt_at_once() {
        let mut trial = Trial::inside();
        trial.run(0.8, 5.);
        trial.it.pause(trial.now(5.));
        assert_eq!(trial.it.asks(), [Ask::Pause]);
        assert!(!trial.it.is_going());
        assert!(matches!(trial.go(5.), Step::Hold(_)));
        trial.hear(5.2, order(What::Pause, "a1", 5.2, 14.5, 5.2));
        trial.hear(5.2, News::State { state: State::Paused, why: "Pause".into() });
        assert_eq!(trial.run(5.2, 8.), [Step::Hold(s(14.5))]);
        // The server never heard of it, and so the group plays on.
        let mut trial = Trial::inside();
        trial.run(0.8, 5.);
        trial.it.pause(trial.now(5.));
        trial.go(5.);
        trial.hear(5.5, News::Refused { ask: Ask::Pause, why: Refusal::Failed("gone".into()) });
        assert!(trial.it.is_going());
        assert!(matches!(trial.go(5.6), Step::Start { .. }));
        assert_eq!(trial.it.notices(), [Notice::NotDone]);
    }

    #[test]
    fn a_song_from_the_library_is_put_behind_the_playing_one_and_gone_to() {
        let mut trial = Trial::inside();
        // It is in the queue already, and further back.
        trial.it.play_now(vec!["c".into()], trial.now(5.));
        assert_eq!(trial.it.asks(), [Ask::Add { songs: vec!["c".into()], next: true }]);
        trial.hear(5.1, News::Queue(Shared { plays: true, ..queue(Reason::AddedNext, 5.1, &["a1", "c2", "b1", "c1"], 0) }));
        assert_eq!(trial.it.asks(), [Ask::Current("c2".into())]);
        trial.run(5.1, 20.);
        assert!(trial.it.notices().is_empty());
    }

    #[test]
    fn somebody_elses_song_is_not_taken_for_ones_own() {
        let mut trial = Trial::inside();
        trial.it.play_now(vec!["d".into(), "e".into()], trial.now(5.));
        trial.it.asks();
        trial.hear(5.1, News::Queue(Shared { plays: true, ..queue(Reason::AddedNext, 5.1, &["a1", "x1", "b1", "c1"], 0) }));
        assert!(trial.it.asks().is_empty());
        trial.hear(5.2, News::Queue(Shared { plays: true, ..queue(Reason::AddedNext, 5.2, &["a1", "d1", "e1", "x1", "b1", "c1"], 0) }));
        assert_eq!(trial.it.asks(), [Ask::Current("d1".into())]);
    }

    #[test]
    fn songs_the_server_refuses_without_a_word_are_told() {
        let mut trial = Trial::inside();
        assert!(trial.it.add(vec!["d".into()], false, trial.now(5.)).is_none());
        trial.run(5., 9.8);
        assert!(trial.it.notices().is_empty());
        trial.run(9.9, 12.);
        assert_eq!(trial.it.notices(), [Notice::NotAdded]);
        // Added ones are not missed.
        trial.it.add(vec!["d".into()], false, trial.now(12.));
        trial.hear(12.1, News::Queue(Shared { plays: true, ..queue(Reason::Added, 12.1, &["a1", "b1", "c1", "d1"], 0) }));
        trial.run(12., 20.);
        assert!(trial.it.notices().is_empty());
    }

    #[test]
    fn a_queue_is_not_made_longer_than_every_app_can_read() {
        let mut trial = Trial::inside();
        let many = |n: usize| (0..n).map(|n| format!("x{n}")).collect::<Vec<_>>();
        assert_eq!(trial.it.add(many(400), false, trial.now(5.)), Some(103));
        assert!(matches!(&trial.it.asks()[..], [Ask::Add { songs, .. }] if songs.len() == 297));
        assert_eq!(trial.it.play_now(many(10), trial.now(5.)), None);
    }

    #[test]
    fn skipping_by_hand_goes_to_the_next_entry_whatever_is_on_repeat() {
        let mut trial = Trial::inside();
        trial.it.next(trial.now(5.));
        assert_eq!(trial.it.asks(), [Ask::Next("a1".into())]);
        // Pressed again before the server has answered.
        trial.it.next(trial.now(5.05));
        assert_eq!(trial.it.asks(), [Ask::Current("c1".into())]);
        trial.it.next(trial.now(5.1));
        assert_eq!(trial.it.asks(), [Ask::Current("a1".into())], "round at the end, as in one's own queue");
        let mut trial = Trial::inside();
        trial.hear(5., News::Queue(Shared { plays: true, repeat: Repeat::One, ..queue(Reason::Mode, 5., &["a1", "b1", "c1"], 1) }));
        trial.it.next(trial.now(6.));
        assert_eq!(trial.it.asks(), [Ask::Current("c1".into())]);
        trial.hear(6.1, News::Queue(Shared { repeat: Repeat::One, ..queue(Reason::Current, 6.1, &["a1", "b1", "c1"], 2) }));
        trial.it.previous(false, trial.now(6.2));
        trial.it.previous(true, trial.now(9.5));
        assert_eq!(trial.it.asks()[..], [Ask::Current("b1".into()), Ask::Seek(Duration::ZERO)]);
    }

    fn ids(trial: &Trial) -> String {
        trial.it.queue().iter().map(|entry| entry.id.as_str()).collect::<Vec<_>>().join(" ")
    }

    #[test]
    fn a_song_that_is_moved_or_taken_out_goes_at_once() {
        let mut trial = Trial::inside();
        let rev = trial.it.rev();
        trial.it.move_to(2, 0);
        assert_eq!((ids(&trial).as_str(), trial.it.at()), ("c1 a1 b1", Some(1)));
        assert_ne!(trial.it.rev(), rev);
        trial.it.move_to(1, 2);
        assert_eq!((ids(&trial).as_str(), trial.it.at()), ("c1 b1 a1", Some(2)));
        trial.it.remove(0);
        assert_eq!((ids(&trial).as_str(), trial.it.at()), ("b1 a1", Some(1)));
        trial.it.remove(1);
        assert_eq!(ids(&trial), "b1 a1", "the playing one stays");
        assert_eq!(
            trial.it.asks(),
            [Ask::Move { entry: "c1".into(), to: 0 }, Ask::Move { entry: "a1".into(), to: 2 }, Ask::Remove("c1".into())]
        );
        // The server says the same, which changes nothing any more.
        let rev = trial.it.rev();
        trial.hear(5., News::Queue(Shared { plays: true, ..queue(Reason::Removed, 5., &["b1", "a1"], 1) }));
        assert_eq!(trial.it.rev(), rev);
        assert_eq!(trial.go(5.), Step::Keep);
        // What it never heard of is taken back.
        trial.it.move_to(0, 1);
        trial.hear(6., News::Refused { ask: Ask::Move { entry: "b1".into(), to: 1 }, why: Refusal::Failed("gone".into()) });
        assert_eq!((ids(&trial).as_str(), trial.it.at()), ("b1 a1", Some(1)));
        assert_eq!(trial.it.notices(), [Notice::NotDone]);
    }

    #[test]
    fn it_is_known_what_comes_next() {
        let mut trial = Trial::inside();
        assert_eq!(trial.it.next_up(), Some(1));
        let mut mode = |changed: f64, at, repeat| {
            trial.hear(changed, News::Queue(Shared { plays: true, repeat, ..queue(Reason::Mode, changed, &["a1", "b1", "c1"], at) }));
            trial.it.next_up()
        };
        assert_eq!(mode(5., 2, Repeat::Off), None);
        assert_eq!(mode(6., 2, Repeat::All), Some(0));
        assert_eq!(mode(7., 1, Repeat::One), Some(1));
    }

    #[test]
    fn after_a_call_one_comes_back_without_making_the_others_play() {
        let mut trial = Trial::inside();
        trial.it.rest();
        trial.go(5.);
        trial.it.asks();
        trial.hear(6., order(What::Pause, "a1", 6., 15., 6.));
        trial.hear(6., News::State { state: State::Paused, why: "Pause".into() });
        trial.it.come_back();
        assert_eq!(trial.run(6., 8.), [Step::Hold(s(15.))]);
        assert!(trial.it.asks().is_empty() && !trial.it.is_going());
    }

    #[test]
    fn repeat_and_shuffle_can_be_pressed_twice_in_a_row() {
        let mut trial = Trial::inside();
        trial.it.cycle_repeat();
        trial.it.cycle_repeat();
        trial.it.toggle_shuffle();
        trial.it.toggle_shuffle();
        assert_eq!(
            trial.it.asks(),
            [Ask::Repeat(Repeat::All), Ask::Repeat(Repeat::One), Ask::Shuffle(true), Ask::Shuffle(false)]
        );
        // What the server says holds.
        trial.hear(5., News::Queue(Shared { plays: true, repeat: Repeat::All, ..queue(Reason::Mode, 5., &["a1", "b1", "c1"], 0) }));
        assert_eq!(trial.it.repeat(), Repeat::All);
    }

    #[test]
    fn a_member_can_be_silent_while_the_others_play_on() {
        let mut trial = Trial::inside();
        trial.run(0.8, 5.);
        // A call comes in.
        trial.it.rest();
        assert!(matches!(trial.go(5.), Step::Hold(_)));
        assert_eq!(trial.it.asks(), [Ask::IgnoreWait(true)]);
        assert!(!trial.it.is_going());
        trial.hear(20., News::Queue(queue(Reason::Next, 20., &["a1", "b1", "c1"], 1)));
        trial.hear(20.2, order(What::Play, "b1", 20.7, 0., 20.2));
        assert_eq!(trial.run(20., 30.), []);
        assert!(trial.it.asks().is_empty(), "and nobody waits for it");
        // Play is for coming back in, as they play already.
        trial.it.play(trial.now(30.));
        assert!(trial.it.asks().is_empty() && trial.it.is_going());
        assert!(matches!(trial.go(30.), Step::Load(place) if place.abs_diff(s(9.3)) < s(0.5)), "{:?}", trial.steps);
        assert!(matches!(trial.go(30.1), Step::Start { .. }));
    }

    // ---- In step ----

    #[test]
    fn a_small_distance_is_let_be_and_a_larger_one_closed() {
        let mut trial = Trial::inside();
        trial.run(0.8, 3.);
        let shift = |trial: &mut Trial, by: f64| {
            let (from, since) = trial.plays.unwrap();
            trial.plays = Some(if by < 0. { (from, since + s(-by)) } else { (from + s(by), since) });
        };
        shift(&mut trial, -0.05);
        assert_eq!(trial.run(3., 20.), []);
        shift(&mut trial, -0.1);
        let steps = trial.run(20., 30.);
        let [Step::Start { from, at }] = steps[..] else { panic!("{steps:?}") };
        // The group was at ten seconds at 0.7.
        assert!((at - trial.now(0.7)).abs_diff(from - s(10.)) < s(0.001), "{from:?}");
        // One wild look is no reason.
        trial.here.at += s(0.3);
        let (from, since) = trial.plays.unwrap();
        trial.plays = Some((from + s(0.3), since));
        trial.go(31.);
        trial.plays = Some((from, since));
        assert_eq!(trial.run(31.1, 40.), []);
    }

    #[test]
    fn every_drift_is_closed_but_not_what_an_output_only_says() {
        let mut trial = Trial::inside();
        trial.run(0.8, 3.);
        // The sound drops out now and then, and is behind by that.
        for at in [3., 20., 40.] {
            let (from, since) = trial.plays.unwrap();
            trial.plays = Some((from, since + s(0.15)));
            assert!(matches!(trial.run(at, at + 10.)[..], [Step::Start { .. }]), "at {at}");
        }
        // An output that says it is behind wherever it is started: once is
        // tried, and then it is believed to be there, in the next songs too.
        let mut trial = Trial::inside();
        let mut behind = |from: f64, to: f64| {
            let mut starts = 0;
            for tenth in (from * 10.) as usize..(to * 10.) as usize {
                let now = tenth as f64 / 10.;
                if let Some((from, since)) = trial.plays {
                    let at = from + trial.now(now).saturating_duration_since(since);
                    let here = Here { at: at.saturating_sub(s(0.12)), ..trial.here.clone() };
                    if let Step::Start { from, at } = trial.it.step(&here, trial.now(now)) {
                        starts += 1;
                        trial.plays = Some((from, at));
                    }
                } else {
                    trial.go(now);
                }
            }
            starts
        };
        assert_eq!(behind(1., 30.), 1);
        assert_eq!(behind(30., 60.), 0);
    }

    #[test]
    fn a_start_that_came_late_is_made_up_for() {
        let mut trial = Trial::inside();
        trial.hear(5., order(What::Pause, "a1", 5., 14.3, 5.));
        trial.run(5., 6.);
        // The order to go on took two seconds to come.
        trial.hear(8., order(What::Play, "a1", 6.5, 14.3, 6.));
        let Step::Start { from, at } = trial.go(8.) else { panic!("{:?}", trial.steps) };
        assert!(at > trial.now(8.) && (at - trial.now(6.5)).abs_diff(from - s(14.3)) < s(0.001));
    }

    // ---- A lost line ----

    #[test]
    fn a_lost_line_lets_the_song_play_on_and_is_taken_up_again() {
        let mut trial = Trial::inside();
        trial.run(0.8, 5.);
        trial.hear(5., News::Lost);
        assert!(trial.it.is_lost());
        assert_eq!(trial.run(5., 30.), []);
        trial.hear(30., News::Connected);
        assert_eq!(trial.it.asks(), [Ask::Join("g".into())]);
        trial.hear(30.1, News::Joined(group(State::Playing, &["sam", "me"])));
        // The queue is as it was, and still it is news.
        trial.hear(30.1, News::Queue(Shared { place: s(39.3), ..queue(Reason::New, -10., &["a1", "b1", "c1"], 0) }));
        assert_eq!(trial.run(30.1, 30.3), [Step::Hold(s(39.3))]);
        assert_eq!(trial.it.asks(), [Trial::ready("a1", 30.2, 39.3)]);
        assert!(!trial.it.is_lost());
    }

    #[test]
    fn without_a_line_pause_is_for_oneself_and_nothing_else_is_promised() {
        let mut trial = Trial::inside();
        trial.run(0.8, 5.);
        trial.hear(5., News::Lost);
        trial.it.pause(trial.now(6.));
        assert!(!trial.it.is_going());
        assert!(matches!(trial.run(6., 20.)[..], [Step::Hold(_)]), "and it stays so");
        // Play is for coming back in, as the others play on.
        trial.it.play(trial.now(20.));
        assert!(trial.it.is_going() && matches!(trial.go(20.), Step::Start { .. }));
        assert!(trial.it.notices().is_empty());
        let asks: [fn(&mut Together, Instant); 4] = [
            |it, now| it.next(now),
            |it, _| it.seek(s(3.)),
            |it, _| it.move_to(0, 2),
            |it, _| it.toggle_shuffle(),
        ];
        for ask in asks {
            ask(&mut trial.it, trial.began);
            assert_eq!(trial.it.notices(), [Notice::NotDone]);
        }
        trial.it.add(vec!["d".into()], false, trial.now(21.));
        assert_eq!(trial.it.notices(), [Notice::NotDone]);
        assert!(trial.it.asks().is_empty());
        assert_eq!((ids(&trial).as_str(), trial.it.is_shuffled()), ("a1 b1 c1", false), "nothing looks as if it were done");
        // Silent here when the line is back, it does not hold the others up.
        trial.it.pause(trial.now(22.));
        trial.hear(23., News::Connected);
        trial.it.asks();
        trial.hear(23., News::Joined(group(State::Playing, &["sam", "me"])));
        assert_eq!(trial.it.asks(), [Ask::IgnoreWait(true)]);
    }

    #[test]
    fn a_song_that_ends_while_the_line_is_lost_waits_for_it() {
        let mut trial = Trial::inside();
        trial.here.length = s(20.);
        trial.hear(5., News::Lost);
        trial.run(5., 15.);
        assert!(trial.it.asks().is_empty());
        assert_eq!(trial.here.sound, Sound::Over);
        trial.hear(15., News::Connected);
        trial.hear(15., News::Joined(group(State::Playing, &["sam", "me"])));
        trial.hear(15., News::Queue(Shared { place: s(3.), ..queue(Reason::New, 12., &["a1", "b1", "c1"], 1) }));
        assert_eq!(trial.go(15.), Step::Load(s(3.)));
    }

    #[test]
    fn a_line_lost_for_good_ends_it_but_not_in_sleep() {
        let mut trial = Trial::inside();
        trial.hear(5., News::Lost);
        assert!(trial.run(5., 94.).iter().all(|step| *step != Step::Leave));
        assert!(trial.run(94.1, 96.).contains(&Step::Leave));
        assert_eq!(trial.it.end(), Some(&End::NoAnswer));
        // The phone had the app asleep for an hour: then the time begins anew.
        let mut trial = Trial::inside();
        trial.hear(5., News::Lost);
        trial.go(5.);
        assert_ne!(trial.go(3605.), Step::Leave);
        trial.hear(3606., News::Connected);
        assert_eq!(trial.it.asks(), [Ask::Join("g".into())]);
        trial.hear(3606.5, News::Gone);
        assert_eq!(trial.go(3606.5), Step::Leave);
        assert_eq!(trial.it.end(), Some(&End::Gone));
    }

    #[test]
    fn thrown_out_by_the_server_it_asks_to_be_let_in_again() {
        let mut trial = Trial::inside();
        trial.hear(5., News::Out);
        assert_eq!(trial.it.asks(), [Ask::Join("g".into())]);
        assert_ne!(trial.go(5.), Step::Leave);
        trial.hear(5.1, News::Gone);
        assert_eq!(trial.go(5.1), Step::Leave);
    }

    // ---- In words ----

    #[test]
    fn people_are_named_as_far_as_there_is_room() {
        let named = |people: &[&str]| names(people.iter().copied());
        assert_eq!(named(&["sam"]), "sam");
        assert_eq!(named(&["sam", "noor", "alex"]), "sam, noor, alex");
        assert_eq!(named(&["sam", "noor", "alex", "kim", "lou"]), "sam, noor, alex, 2 more");
        let mut trial = Trial::inside();
        assert_eq!(trial.it.who(), "sam and you");
        trial.hear(5., News::Came("noor".into()));
        assert_eq!(trial.it.who(), "sam, noor and you");
        trial.hear(5., News::Went("noor".into()));
        trial.hear(5., News::Went("sam".into()));
        assert_eq!(trial.it.who(), "Only you");
    }

    // ---- A queue for a group ----

    fn song(source: &str, id: &str) -> Track {
        serde_json::from_value(serde_json::json!({
            "source_id": source, "locator": {"Jellyfin": id}, "title": id, "artist": "Art", "album": "Alb",
            "album_artist": "Art", "disc": 1, "number": 1, "secs": 200, "added": 0, "cover": null, "cover_id": null,
        }))
        .unwrap()
    }

    #[test]
    fn songs_from_elsewhere_are_left_out_of_a_group() {
        let queue = [song("else", "x"), song("src", "a"), song("else", "y"), song("src", "b"), song("src", "c")];
        let offer = |at| {
            let offer = Offer::of(&queue, at, s(30.), "src");
            (offer.songs.concat(), offer.at, offer.place, offer.strange, offer.over)
        };
        assert_eq!(offer(3), ("abc".into(), 1, s(30.), 2, 0));
        // One of those is on: the song after it is begun with, from its start.
        assert_eq!(offer(2), ("abc".into(), 1, Duration::ZERO, 2, 0));
        assert_eq!(offer(0), ("abc".into(), 0, Duration::ZERO, 2, 0));
        // And with none after it, the first.
        let queue = [song("src", "a"), song("else", "y")];
        assert_eq!(Offer::of(&queue, 1, s(30.), "src").at, 0);
        assert!(Offer::of(&[song("else", "y")], 0, s(1.), "src").songs.is_empty());
    }

    #[test]
    fn songs_from_elsewhere_are_not_added_and_that_is_said() {
        let (here, else_) = (song("src", "a"), song("else", "x"));
        assert_eq!(fit([&here, &else_, &here], "src"), (vec!["a".to_string(), "a".into()], 1));
        assert_eq!(strange(0, 3), None);
        assert_eq!(strange(1, 3).unwrap(), "1 song from another source was left out.");
        assert_eq!(strange(2, 3).unwrap(), "2 songs from other sources were left out.");
        assert_eq!(strange(1, 1).unwrap(), "Only songs from this Jellyfin can be played in a group.");
        assert_eq!(no_room(1), "The group's queue is full. 1 song was left out.");
        assert_eq!(no_room(1200), "The group's queue is full. 1,200 songs were left out.");
    }

    #[test]
    fn one_is_settled_in_a_group_once_its_queue_is_known() {
        let mut trial = Trial::new(Way::Join("g".into()));
        trial.hear(0., News::Connected);
        trial.hear(0., News::Joined(group(State::Paused, &["sam"])));
        assert!(!trial.it.is_settled());
        trial.hear(0., News::Queue(queue(Reason::New, -9., &["a1"], 0)));
        assert!(trial.it.is_settled());
        // The server sends none to a group that has nothing on.
        let mut trial = Trial::new(Way::Join("g".into()));
        trial.hear(0., News::Joined(group(State::Idle, &["sam"])));
        assert!(trial.it.is_settled());
        // One's own is on its way to a new group.
        let offer = Offer { songs: vec!["a".into()], at: 0, place: Duration::ZERO, strange: 0, over: 0 };
        let mut trial = Trial::new(Way::Start { name: "g".into(), offer });
        trial.hear(0., News::Joined(group(State::Idle, &["me"])));
        assert!(!trial.it.is_settled());
        assert!(trial.run(0., 6.).is_empty());
        assert!(trial.it.is_settled(), "it was refused");
        assert_eq!(trial.it.notices(), [Notice::NotShared]);
    }

    #[test]
    fn no_more_songs_are_shared_than_every_app_can_read() {
        let queue: Vec<Track> = (0..500).map(|n| song("src", &n.to_string())).collect();
        for (at, first) in [(0, 0), (120, 120), (480, 300)] {
            let offer = Offer::of(&queue, at, s(1.), "src");
            assert_eq!((offer.songs.len(), offer.over), (200, 300));
            assert_eq!(offer.songs[0], first.to_string());
            assert_eq!(offer.songs[offer.at], at.to_string());
        }
    }

    #[test]
    fn it_is_said_what_was_left_out() {
        let said = |strange, over| Offer { songs: vec!["a".into()], at: 0, place: Duration::ZERO, strange, over }.left_out();
        assert_eq!(said(0, 0), None);
        assert_eq!(said(1, 0).unwrap(), "1 song from another source was left out.");
        assert_eq!(said(5, 0).unwrap(), "5 songs from other sources were left out.");
        assert_eq!(said(0, 300).unwrap(), "A group begins with 200 songs at most, so 300 were left out.");
        assert_eq!(said(5, 300).unwrap(), "5 songs from other sources were left out, and 300 more: a group begins with 200 at most.");
    }
}
