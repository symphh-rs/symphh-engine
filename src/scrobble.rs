//! Telling a track's server about the listening to it: that the track is on,
//! and when enough of it has been heard to count as played ("scrobbling").
//!
//! Enough is half the track or four minutes, whichever comes first. That is
//! the rule Last.fm set, and the one Navidrome's own player goes by.

use std::sync::mpsc;
use std::cell::Cell;
use std::time::{Duration, Instant};

use crate::config::SourceConfig;
use crate::library::{Locator, Track, TrackKey};
use crate::sources::PlayReport;

/// This much of a track heard counts as played, however long the track is.
const LONG_ENOUGH: Duration = Duration::from_secs(4 * 60);

/// A server works out for itself where a song that plays has got to. Once
/// that is wrong by more than this, it is told again.
const ASTRAY: Duration = Duration::from_millis(500);
/// But not more often than this.
const TELL_AGAIN: Duration = Duration::from_secs(1);

/// What a server was last told of a song.
#[derive(Clone, Copy)]
struct Told {
    at: Duration,
    sounding: bool,
    speed: f32,
    when: Instant,
}

/// The listening to one track of a server, from when it started to sound.
pub struct Listening {
    pub track: TrackKey,
    /// The track's length in seconds, 0 when it is not known.
    secs: u32,
    /// When it started to sound, in milliseconds since 1970.
    started: u64,
    /// Where in the track playback was at the last look.
    at: Duration,
    /// How much of the track has sounded. Pauses add nothing, and neither
    /// does what was skipped over.
    heard: Duration,
    /// Whether it has been said that the track counts as played.
    counted: bool,
    /// What its server takes to be so.
    told: Option<Told>,
}

impl Listening {
    /// A track starts to sound, `at` this point in it, `now` in milliseconds
    /// since 1970.
    pub fn begin(track: &Track, at: Duration, now: u64) -> Self {
        Self { track: track.key(), secs: track.secs, started: now, at, heard: Duration::ZERO, counted: false, told: None }
    }

    /// Whether there is a server to tell about it. A file on this computer
    /// has none; it is followed all the same, for the record kept here of
    /// what was played.
    pub fn for_server(&self) -> bool {
        !matches!(self.track.locator, Locator::File(_))
    }

    /// Playback has got to `position` by playing. Says so, once, when the
    /// track has been heard for long enough to count as played. An earlier
    /// position than the last is not believed: the player gives one while a
    /// track before this one fades out, and after this one has run out.
    pub fn reached(&mut self, position: Duration) -> Option<PlayReport> {
        if position > self.at {
            self.heard += position - self.at;
            self.at = position;
        }
        let half = self.secs > 0 && self.heard * 2 >= Duration::from_secs(self.secs as u64);
        if self.counted || !(half || self.heard >= LONG_ENOUGH) {
            return None;
        }
        self.counted = true;
        Some(PlayReport::Played { started: self.started })
    }

    /// Playback was moved to `position` by hand: nothing in between was heard.
    pub fn moved_to(&mut self, position: Duration) {
        self.at = position;
    }

    /// The track played to its end, which the last look at the player came
    /// a moment before.
    pub fn ended(&mut self) -> Option<PlayReport> {
        if self.secs == 0 {
            return None;
        }
        self.reached(Duration::from_secs(self.secs as u64))
    }

    /// The server was told just now where the track stands, and whether it
    /// sounds at all, at this speed.
    pub fn said(&mut self, sounding: bool, speed: f32, now: Instant) {
        self.told = Some(Told { at: self.at, sounding, speed, when: now });
    }

    /// Whether the server, going by what it was told, has the track at
    /// another place than it is at: it was moved by hand, had to wait for more
    /// of itself, or goes at another speed. `still` puts that right.
    pub fn astray(&self, position: Duration, sounding: bool, speed: f32, now: Instant) -> bool {
        let Some(told) = self.told else { return false };
        let since = now.saturating_duration_since(told.when);
        if since < TELL_AGAIN {
            return false;
        }
        let there = if told.sounding { told.at + since.mul_f32(told.speed) } else { told.at };
        sounding != told.sounding || speed != told.speed || there.abs_diff(position) > ASTRAY
    }

    pub fn started(&self) -> PlayReport {
        PlayReport::Started { at: self.at }
    }

    /// It was paused, or goes on after a pause.
    pub fn paused(&self, paused: bool) -> PlayReport {
        PlayReport::Paused { at: self.at, paused }
    }

    /// Nothing has changed since the server was last told.
    pub fn still(&self, paused: bool) -> PlayReport {
        PlayReport::Still { at: self.at, paused }
    }

    /// It is over: it ended, or something else was put on.
    pub fn over(&self) -> PlayReport {
        PlayReport::Stopped { at: self.at }
    }
}

/// Something to tell a server.
struct Job {
    source: SourceConfig,
    song: Locator,
    what: PlayReport,
    /// Whether the song plays as a copy its server converts.
    converted: bool,
    speed: f32,
    /// When this was so.
    since: Instant,
}

/// What the sending thread is handed.
enum Order {
    Tell(Job),
    /// Say so once all before it is told.
    Done(mpsc::Sender<()>),
}

/// Sends what servers are to be told, one thing after another in the order
/// given, away from the main thread: a server that is slow holds nothing up.
pub struct Reporter {
    orders: mpsc::Sender<Order>,
    speed: Cell<f32>,
}

impl Reporter {
    pub fn start() -> Self {
        Self::sending_with(|job| {
            // It may have waited for others before it: the song went on.
            let what = job.what.later(job.since.elapsed().mul_f32(job.speed));
            if let Err(err) = crate::sources::report(&job.source, &job.song, what, job.converted, job.speed) {
                log::warn!("telling a server what is playing: {err:#}");
            }
        })
    }

    fn sending_with(send: impl Fn(Job) + Send + 'static) -> Self {
        let (orders, waiting) = mpsc::channel();
        let sender = std::thread::Builder::new().name("play reports".into()).spawn(move || {
            for order in waiting {
                match order {
                    Order::Tell(job) => send(job),
                    // Whoever asked may have waited long enough.
                    Order::Done(told) => _ = told.send(()),
                }
            }
        });
        if let Err(err) = sender {
            log::warn!("servers will not be told what is playing: {err}");
        }
        Self { orders, speed: Cell::new(1.) }
    }

    /// The speed songs are played at from now on, 1.0 being their own.
    pub fn set_speed(&self, speed: f32) {
        self.speed.set(speed);
    }

    pub fn tell(&self, source: &SourceConfig, locator: &Locator, what: PlayReport, converted: bool) {
        let (source, song, speed) = (source.clone(), locator.clone(), self.speed.get());
        let _ = self.orders.send(Order::Tell(Job { source, song, what, converted, speed, since: Instant::now() }));
    }

    /// Wait until all of it is told, but no longer than this: for an app that
    /// is about to close.
    pub fn finish(&self, at_most: Duration) {
        let (done, told) = mpsc::channel();
        if self.orders.send(Order::Done(done)).is_ok() {
            let _ = told.recv_timeout(at_most);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Some moment, in milliseconds since 1970.
    const NOW: u64 = 1_766_900_000_000;

    fn song(locator: serde_json::Value, secs: u32) -> Track {
        serde_json::from_value(serde_json::json!({
            "source_id": "src", "locator": locator,
            "title": "Song", "artist": "Art", "album": "Alb", "album_artist": "Art",
            "disc": 1, "number": 1, "secs": secs, "added": 0, "cover": null, "cover_id": null,
        }))
        .unwrap()
    }

    /// The listening to a server's song of this length, from its start.
    fn listening(secs: u32) -> Listening {
        Listening::begin(&song(serde_json::json!({"Subsonic": "s1"}), secs), Duration::ZERO, NOW)
    }

    fn at(secs: f32) -> Duration {
        Duration::from_secs_f32(secs)
    }

    const PLAYED: Option<PlayReport> = Some(PlayReport::Played { started: NOW });

    #[test]
    fn a_track_counts_as_played_once_half_of_it_was_heard() {
        let mut listening = listening(100);
        assert_eq!(listening.reached(at(49.9)), None);
        assert_eq!(listening.reached(at(50.)), PLAYED);
        // Said once.
        assert_eq!(listening.reached(at(99.)), None);
        assert_eq!(listening.ended(), None);
    }

    #[test]
    fn a_long_track_counts_after_four_minutes() {
        let mut listening = listening(600);
        assert_eq!(listening.reached(at(239.)), None);
        assert_eq!(listening.reached(at(240.)), PLAYED);
    }

    #[test]
    fn a_track_of_unknown_length_counts_after_four_minutes() {
        let mut listening = listening(0);
        assert_eq!(listening.reached(at(1.)), None);
        assert_eq!(listening.reached(at(239.)), None);
        assert_eq!(listening.ended(), None, "where its end is, is not known");
        assert_eq!(listening.reached(at(240.)), PLAYED);
    }

    #[test]
    fn what_was_skipped_over_was_not_heard() {
        let mut listening = listening(100);
        assert_eq!(listening.reached(at(10.)), None);
        listening.moved_to(at(80.));
        // Ten seconds at the start and twenty at the end.
        assert_eq!(listening.ended(), None);
        // Back to the start and on: what is heard again counts again.
        listening.moved_to(at(0.));
        assert_eq!(listening.reached(at(19.)), None);
        assert_eq!(listening.reached(at(20.)), PLAYED);
    }

    #[test]
    fn a_pause_adds_nothing() {
        let mut listening = listening(100);
        assert_eq!(listening.reached(at(49.)), None);
        // The player still says where it stopped, or where a track before this one was.
        assert_eq!(listening.reached(at(49.)), None);
        assert_eq!(listening.reached(at(0.)), None);
        assert_eq!(listening.reached(at(49.5)), None);
        assert_eq!(listening.reached(at(50.)), PLAYED);
    }

    #[test]
    fn a_track_that_ran_out_is_over_at_its_end() {
        let mut listening = listening(100);
        assert_eq!(listening.reached(at(98.7)), PLAYED);
        assert_eq!(listening.over(), PlayReport::Stopped { at: at(98.7) });
        // The last look at the player came a moment before the end.
        assert_eq!(listening.ended(), None);
        assert_eq!(listening.over(), PlayReport::Stopped { at: at(100.) });

        // One so short that it ran out before a look found it half heard.
        let mut short = self::listening(3);
        assert_eq!(short.reached(at(1.2)), None);
        assert_eq!(short.ended(), PLAYED);
    }

    #[test]
    fn says_where_the_track_stands() {
        // Taken up where the last run left it, thirty seconds in.
        let track = song(serde_json::json!({"Jellyfin": "i1"}), 100);
        let mut listening = Listening::begin(&track, at(30.), NOW);
        assert_eq!(listening.track, track.key());
        assert_eq!(listening.started(), PlayReport::Started { at: at(30.) });
        assert_eq!(listening.reached(at(42.9)), None);
        assert_eq!(listening.paused(true), PlayReport::Paused { at: at(42.9), paused: true });
        assert_eq!(listening.paused(false), PlayReport::Paused { at: at(42.9), paused: false });
        assert_eq!(listening.still(true), PlayReport::Still { at: at(42.9), paused: true });
        assert_eq!(listening.over(), PlayReport::Stopped { at: at(42.9) });
        // Half of it heard, counted from where it was taken up.
        assert_eq!(listening.reached(at(79.9)), None);
        assert_eq!(listening.reached(at(80.)), PLAYED);
    }

    #[test]
    fn closing_waits_for_the_last_word_but_not_for_ever() {
        let source: SourceConfig = serde_json::from_value(serde_json::json!({
            "id": "src", "kind": {"type": "subsonic", "url": "http://music.test", "username": "me"},
        }))
        .unwrap();
        let (sent, arrived) = mpsc::channel();
        let reporter = Reporter::sending_with(move |job: Job| {
            std::thread::sleep(Duration::from_millis(if job.what == (PlayReport::Stopped { at: at(2.) }) { 5000 } else { 40 }));
            let _ = sent.send(job.what);
        });
        let tell = |secs: f32| reporter.tell(&source, &Locator::Subsonic("s1".into()), PlayReport::Stopped { at: at(secs) }, false);
        tell(0.);
        tell(1.);
        reporter.finish(Duration::from_secs(4));
        assert_eq!(arrived.try_iter().count(), 2);
        // A server that does not answer does not keep the app open.
        let asked = Instant::now();
        tell(2.);
        reporter.finish(Duration::from_millis(60));
        assert!(asked.elapsed() < Duration::from_secs(2));
    }

    #[test]
    fn a_report_that_waited_is_brought_up_to_date() {
        let by = at(0.3);
        assert_eq!(PlayReport::Started { at: at(1.) }.later(by), PlayReport::Started { at: at(1.) + by });
        let still = |secs: f32, paused| PlayReport::Still { at: at(secs), paused };
        assert_eq!(still(1., false).later(by), PlayReport::Still { at: at(1.) + by, paused: false });
        // Nothing moves on that does not play.
        for unmoved in [still(1., true), PlayReport::Stopped { at: at(1.) }, PlayReport::Played { started: NOW }] {
            assert_eq!(unmoved.later(by), unmoved);
        }
    }

    #[test]
    fn notices_when_the_server_has_the_track_at_another_place() {
        let start = Instant::now();
        let mut listening = listening(100);
        assert!(!listening.astray(at(50.), true, 1., start + at(9.)), "it was told nothing");
        listening.said(true, 1., start);
        // It plays on as the server takes it to.
        assert!(!listening.astray(at(10.3), true, 1., start + at(10.)));
        // It was moved, or stood still for want of more.
        assert!(listening.astray(at(40.), true, 1., start + at(10.)));
        assert!(listening.astray(at(9.), true, 1., start + at(10.)));
        assert!(listening.astray(at(10.), false, 1., start + at(10.)), "it is silent");
        // Several moves in a row are told once they are done with.
        assert!(!listening.astray(at(40.), true, 1., start + at(0.9)));
        // At another speed the two would part sooner or later.
        assert!(listening.astray(at(1.5), true, 1.25, start + at(1.5)));
        listening.moved_to(at(4.));
        listening.said(true, 1.25, start + at(3.));
        assert!(!listening.astray(at(16.5), true, 1.25, start + at(13.)));
        // What is paused stays where it is.
        listening.said(false, 1.25, start + at(13.));
        assert!(!listening.astray(at(4.), false, 1.25, start + at(60.)));
        assert!(listening.astray(at(30.), false, 1.25, start + at(60.)));
    }

    #[test]
    fn a_file_on_this_computer_is_followed_but_has_no_server_to_tell() {
        let file = song(serde_json::json!({"File": "/music/song.flac"}), 100);
        let mut on_disk = Listening::begin(&file, Duration::ZERO, NOW);
        assert!(!on_disk.for_server());
        assert!(listening(100).for_server());
        // It counts as played like any other, for the record kept here.
        assert_eq!(on_disk.reached(at(49.)), None);
        assert_eq!(on_disk.reached(at(50.)), PLAYED);
    }

    #[test]
    fn reports_go_out_one_after_another_in_the_order_given() {
        let (sent, arrived) = mpsc::channel();
        let reporter = Reporter::sending_with(move |job: Job| {
            // The first takes its time: the ones after it wait their turn.
            if job.what == (PlayReport::Started { at: at(0.) }) {
                std::thread::sleep(Duration::from_millis(50));
            }
            let _ = sent.send((job.source.id, job.song, job.what, job.speed, std::thread::current().id()));
        });
        let source: SourceConfig = serde_json::from_value(serde_json::json!({
            "id": "src", "kind": {"type": "subsonic", "url": "https://m.example", "username": "me"},
        }))
        .unwrap();
        let song = Locator::Subsonic("s1".into());
        let told = [PlayReport::Started { at: at(0.) }, PlayReport::Played { started: NOW }, PlayReport::Stopped { at: at(100.) }];
        reporter.set_speed(1.5);
        for what in told {
            reporter.tell(&source, &song, what, false);
        }
        for what in told {
            let (id, locator, got, speed, thread) = arrived.recv_timeout(Duration::from_secs(5)).expect("a report");
            assert_eq!((id.as_str(), &locator, got, speed), ("src", &song, what, 1.5));
            assert_ne!(thread, std::thread::current().id(), "not on the thread that asked");
        }
    }
}
