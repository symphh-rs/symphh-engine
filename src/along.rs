//! Listening along: playing what somebody else on the same server plays, in
//! step with them. Their server is asked now and then what they play and how
//! far in they are (`sources::Watch`); this works out what to do here to stay
//! with them. It touches neither the network nor the sound.

use std::time::{Duration, Instant};

use crate::library::TrackKey;
use crate::sources::Listener;

/// No further apart than this counts as together. Moving to the exact place
/// is heard as a small gap, so it is done only where it is worth that.
const TOGETHER: Duration = Duration::from_millis(500);
/// Further apart than this, they went to another place in the song. Anything
/// less is believed only when a second look says so too.
const MOVED: Duration = Duration::from_secs(2);
/// How long a song is left alone after it was put on, and after it was moved,
/// before its place is judged: the sound takes a moment to get there.
const SETTLES_ONCE_ON: Duration = Duration::from_millis(1200);
const SETTLES_ONCE_MOVED: Duration = Duration::from_secs(3);
/// This close to a song's end it is left to run out.
const NEAR_THE_END: Duration = Duration::from_secs(3);
/// Without a sign of them for this long, they have stopped. Between two songs
/// there is none either, for as long as the next takes to arrive.
const GONE: Duration = Duration::from_secs(15);
/// And on the player they were on for this long, they may be on another.
const ELSEWHERE: Duration = Duration::from_secs(5);
/// How often a song that will not play here is tried, and how long apart.
const TRIES: u8 = 3;
const TRY_AGAIN: Duration = Duration::from_secs(5);

/// What the player here is doing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Sound {
    /// Nothing is loaded: it has not been put on, or has run out.
    Nothing,
    /// It is on its way, or waits for more of itself to arrive.
    Coming,
    Paused,
    Playing,
}

/// The song that is on here, and how far into it playback is.
#[derive(Clone, Debug)]
pub struct Here {
    pub song: Option<TrackKey>,
    pub at: Duration,
    pub sound: Sound,
}

/// What is to be done here to stay with them.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Step {
    Keep,
    /// Show their song, without playing it: they have paused it.
    Show,
    /// Put their song on, from `Along::place` at the moment it starts.
    Start,
    Seek(Duration),
    Pause,
    /// Go on after a pause, from this place.
    GoOn(Duration),
    /// They have stopped: there is nobody left to listen along with.
    Leave,
}

/// Somebody who is listened along with.
pub struct Along {
    theirs: Listener,
    /// Since when they are listened along with.
    since: Instant,
    /// Paused here, by hand. They play on, and are caught up with later.
    paused_here: bool,
    /// When the song was last put on or moved, and how long it then settles.
    moved: Option<(Instant, Duration)>,
    /// Whether what was last heard of them has yet to be held against the
    /// place here, and how many times in a row the two were apart.
    unjudged: bool,
    apart: u8,
    /// The song last put on, when, and how often in a row without success.
    tried: Option<(TrackKey, Instant, u8)>,
}

impl Along {
    /// Listen along with them from `now` on. What is known of them may be
    /// some time old by then.
    pub fn with(theirs: Listener, now: Instant) -> Self {
        Self { theirs, since: now, paused_here: false, moved: None, unjudged: true, apart: 0, tried: None }
    }

    /// What they play, as it was last heard.
    pub fn theirs(&self) -> &Listener {
        &self.theirs
    }

    pub fn is_with(&self, other: &Listener) -> bool {
        self.theirs.source_id == other.source_id && self.theirs.user == other.user && self.theirs.player == other.player
    }

    pub fn paused_here(&self) -> bool {
        self.paused_here
    }

    pub fn pause_here(&mut self, paused: bool) {
        self.paused_here = paused;
        // Whoever presses Play wants it tried now.
        self.tried = None;
    }

    /// Take in who listens to what now. Somebody with two players is followed
    /// to the one that plays; while both do, the one they were on stays. That
    /// one is not in the list between two songs, which is no reason to change.
    pub fn hear(&mut self, listeners: &[Listener]) {
        let them = |other: &&Listener| other.source_id == self.theirs.source_id && other.user == self.theirs.user;
        let same = |other: &&Listener| other.player == self.theirs.player;
        let still_there = listeners.iter().filter(them).any(|other| same(&other));
        let gone = |now: Instant| now.saturating_duration_since(self.theirs.seen) > ELSEWHERE;
        let found = listeners
            .iter()
            .filter(them)
            .filter(|other| same(other) || (!other.paused && (still_there || gone(other.seen))))
            .max_by_key(|other| (!other.paused, other.player == self.theirs.player));
        let Some(found) = found else { return };
        // They jumped: what the sound here did last has nothing to do with it.
        let both_play = !found.paused && !self.theirs.paused && found.track.key() == self.theirs.track.key();
        if both_play && self.place(found.seen).abs_diff(found.at) > MOVED + found.unsure + self.theirs.unsure {
            self.moved = None;
        }
        self.theirs = found.clone();
        self.unjudged = true;
    }

    /// How far into their song they are by now.
    pub fn place(&self, now: Instant) -> Duration {
        self.theirs.place(now)
    }

    fn near_the_end(&self, place: Duration) -> bool {
        let secs = self.theirs.track.secs as u64;
        secs > 0 && place + NEAR_THE_END >= Duration::from_secs(secs)
    }

    /// What to do now. Each step is to be carried out: it is not said again
    /// unless it turns out not to have helped.
    pub fn step(&mut self, here: &Here, now: Instant) -> Step {
        if now.saturating_duration_since(self.theirs.seen.max(self.since)) > GONE {
            return Step::Leave;
        }
        let sounds = matches!(here.sound, Sound::Playing | Sound::Coming);
        if self.paused_here {
            return self.pause(sounds);
        }
        if here.song.as_ref() != Some(&self.theirs.track.key()) {
            return if self.theirs.paused { Step::Show } else { self.start(now) };
        }
        if self.theirs.paused {
            return self.pause(sounds);
        }
        let place = self.place(now);
        match here.sound {
            // It ran out here, a moment before it does there.
            Sound::Nothing if self.near_the_end(place) => Step::Keep,
            Sound::Nothing => self.start(now),
            Sound::Coming => Step::Keep,
            Sound::Paused => {
                self.moved = Some((now, SETTLES_ONCE_ON));
                Step::GoOn(place)
            }
            Sound::Playing => self.judge(place, here.at, now),
        }
    }

    fn pause(&mut self, sounds: bool) -> Step {
        if !sounds {
            return Step::Keep;
        }
        // A song that was still on its way did not fail: it was called off.
        self.tried = None;
        Step::Pause
    }

    fn start(&mut self, now: Instant) -> Step {
        let song = self.theirs.track.key();
        let before = self.tried.take().filter(|(tried, ..)| *tried == song);
        let tries = match before {
            Some((song, when, tries)) if tries >= TRIES || now.saturating_duration_since(when) < TRY_AGAIN => {
                self.tried = Some((song, when, tries));
                return Step::Keep;
            }
            before => before.map_or(0, |(.., tries)| tries),
        };
        self.tried = Some((song, now, tries + 1));
        self.moved = Some((now, SETTLES_ONCE_ON));
        self.apart = 0;
        Step::Start
    }

    /// Whether the song here is close enough to theirs.
    fn judge(&mut self, place: Duration, at: Duration, now: Instant) -> Step {
        // By as much as the answer was on its way, their place is a guess.
        let apart = place.abs_diff(at).saturating_sub(self.theirs.unsure);
        if apart <= TOGETHER {
            self.apart = 0;
            self.tried = None;
            return Step::Keep;
        }
        let settling = self.moved.is_some_and(|(when, settles)| now.saturating_duration_since(when) < settles);
        if settling || self.near_the_end(place) || !std::mem::take(&mut self.unjudged) {
            return Step::Keep;
        }
        self.apart += 1;
        if apart < MOVED && self.apart < 2 {
            return Step::Keep;
        }
        self.apart = 0;
        self.moved = Some((now, SETTLES_ONCE_MOVED));
        Step::Seek(place)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(secs: f32) -> Duration {
        Duration::from_secs_f32(secs)
    }

    /// Sam plays this song of 200 seconds, `place` in, as heard at `seen`.
    fn sam(song: &str, place: f32, seen: Instant) -> Listener {
        let track = serde_json::from_value(serde_json::json!({
            "source_id": "src", "locator": {"Subsonic": song},
            "title": song, "artist": "Art", "album": "Alb", "album_artist": "Art",
            "disc": 1, "number": 1, "secs": 200, "added": 0, "cover": null, "cover_id": null,
        }))
        .unwrap();
        Listener {
            source_id: "src".into(),
            user: "sam".into(),
            player: "symphh".into(),
            track,
            paused: false,
            at: at(place),
            speed: 1.,
            seen,
            unsure: Duration::ZERO,
        }
    }

    fn here(song: &str, place: f32, sound: Sound) -> Here {
        Here { song: Some(sam(song, 0., Instant::now()).track.key()), at: at(place), sound }
    }

    #[test]
    fn their_song_is_put_on_and_then_left_alone() {
        let start = Instant::now();
        let mut along = Along::with(sam("a", 30., start), start);
        let nothing = Here { song: None, at: Duration::ZERO, sound: Sound::Nothing };
        assert_eq!(along.step(&nothing, start), Step::Start);
        // While it is on its way they go on, and it starts where they are by then.
        assert_eq!(along.step(&here("a", 0., Sound::Coming), start + at(0.5)), Step::Keep);
        assert_eq!(along.place(start + at(2.)), at(32.));
        assert_eq!(along.step(&here("a", 31.8, Sound::Playing), start + at(2.)), Step::Keep);
    }

    #[test]
    fn their_next_song_follows() {
        let start = Instant::now();
        let mut along = Along::with(sam("a", 30., start), start);
        along.hear(&[sam("b", 0.2, start + at(1.))]);
        assert_eq!(along.step(&here("a", 31., Sound::Playing), start + at(1.)), Step::Start);
    }

    #[test]
    fn they_pause_and_go_on() {
        let start = Instant::now();
        let mut along = Along::with(sam("a", 30., start), start);
        along.hear(&[Listener { paused: true, ..sam("a", 31., start + at(1.)) }]);
        let now = start + at(1.1);
        assert_eq!(along.step(&here("a", 31.1, Sound::Playing), now), Step::Pause);
        assert_eq!(along.step(&here("a", 31.1, Sound::Paused), now), Step::Keep);
        // Time does not pass for a song that is paused.
        assert_eq!(along.place(start + at(9.)), at(31.));
        along.hear(&[sam("a", 31., start + at(10.))]);
        assert_eq!(along.step(&here("a", 31.1, Sound::Paused), start + at(10.5)), Step::GoOn(at(31.5)));
    }

    #[test]
    fn a_song_they_have_paused_is_shown_and_starts_when_they_go_on() {
        let start = Instant::now();
        let mut along = Along::with(Listener { paused: true, ..sam("a", 30., start) }, start);
        assert_eq!(along.step(&here("mine", 5., Sound::Playing), start), Step::Show);
        assert_eq!(along.step(&here("a", 30., Sound::Nothing), start), Step::Keep);
        along.hear(&[sam("a", 30., start + at(4.))]);
        assert_eq!(along.step(&here("a", 30., Sound::Nothing), start + at(4.)), Step::Start);
    }

    #[test]
    fn a_pause_here_lasts_whatever_they_do() {
        let start = Instant::now();
        let mut along = Along::with(sam("a", 30., start), start);
        along.pause_here(true);
        assert_eq!(along.step(&here("a", 30., Sound::Playing), start), Step::Pause);
        // Also one that came before the song did.
        assert_eq!(along.step(&here("a", 0., Sound::Coming), start), Step::Pause);
        assert_eq!(along.step(&here("a", 30., Sound::Paused), start + at(5.)), Step::Keep);
        along.hear(&[sam("b", 1., start + at(8.))]);
        assert_eq!(along.step(&here("a", 30., Sound::Paused), start + at(8.)), Step::Keep);
        // Going on lands where they are, in the song they have got to.
        along.pause_here(false);
        assert_eq!(along.step(&here("a", 30., Sound::Paused), start + at(9.)), Step::Start);
        assert_eq!(along.place(start + at(9.)), at(2.));
    }

    #[test]
    fn they_go_to_another_place_in_the_song() {
        let start = Instant::now();
        let mut along = Along::with(sam("a", 30., start), start);
        assert_eq!(along.step(&here("a", 30., Sound::Playing), start), Step::Keep);
        along.hear(&[sam("a", 120., start + at(1.))]);
        assert_eq!(along.step(&here("a", 31., Sound::Playing), start + at(1.)), Step::Seek(at(120.)));
        // The sound needs a moment to get there.
        along.hear(&[sam("a", 121., start + at(2.))]);
        assert_eq!(along.step(&here("a", 32., Sound::Playing), start + at(2.)), Step::Keep);
        // Back to the beginning, as a song on repeat goes.
        along.hear(&[sam("a", 0.5, start + at(80.))]);
        assert_eq!(along.step(&here("a", 198., Sound::Playing), start + at(80.)), Step::Seek(at(0.5)));
    }

    #[test]
    fn several_jumps_in_a_row_are_followed_at_once() {
        let start = Instant::now();
        let mut along = Along::with(sam("a", 30., start), start);
        along.hear(&[sam("a", 36., start + at(1.))]);
        assert_eq!(along.step(&here("a", 31., Sound::Playing), start + at(1.)), Step::Seek(at(36.)));
        // They have moved on again. The sound here is still settling, but it
        // is not what is astray.
        along.hear(&[sam("a", 52., start + at(2.))]);
        assert_eq!(along.step(&here("a", 37., Sound::Playing), start + at(2.)), Step::Seek(at(52.)));
        along.hear(&[sam("a", 53., start + at(3.))]);
        assert_eq!(along.step(&here("a", 50., Sound::Playing), start + at(3.)), Step::Keep);
    }

    #[test]
    fn a_small_distance_is_closed_once_it_is_seen_twice() {
        let start = Instant::now();
        let mut along = Along::with(sam("a", 30., start), start);
        let behind = |secs: f32| here("a", 30. + secs - 0.9, Sound::Playing);
        assert_eq!(along.step(&behind(0.), start), Step::Keep);
        // Looking again at the same answer says nothing new.
        assert_eq!(along.step(&behind(0.1), start + at(0.1)), Step::Keep);
        along.hear(&[sam("a", 31., start + at(1.))]);
        assert_eq!(along.step(&behind(1.), start + at(1.)), Step::Seek(at(31.)));
        // Less than half a second apart is together.
        along.hear(&[sam("a", 40., start + at(10.))]);
        assert_eq!(along.step(&here("a", 39.6, Sound::Playing), start + at(10.)), Step::Keep);
        along.hear(&[sam("a", 41., start + at(11.))]);
        assert_eq!(along.step(&here("a", 40.6, Sound::Playing), start + at(11.)), Step::Keep);
    }

    #[test]
    fn a_slow_answer_does_not_move_the_song() {
        let start = Instant::now();
        let mut along = Along::with(sam("a", 30., start), start);
        // Two seconds either way is all that is known, so 2.3 apart is nothing to go by.
        for second in 1..6 {
            let seen = start + at(second as f32);
            along.hear(&[Listener { unsure: at(2.), ..sam("a", 32.3 + second as f32, seen) }]);
            assert_eq!(along.step(&here("a", 30. + second as f32, Sound::Playing), seen), Step::Keep);
        }
    }

    #[test]
    fn a_song_that_ran_out_is_not_put_on_again_for_its_last_moments() {
        let start = Instant::now();
        let mut along = Along::with(sam("a", 198., start), start);
        assert_eq!(along.step(&here("a", 0., Sound::Nothing), start), Step::Keep);
        assert_eq!(along.step(&here("a", 0., Sound::Nothing), start + at(5.)), Step::Keep);
        // They have put the same song on again.
        along.hear(&[sam("a", 0.3, start + at(6.))]);
        assert_eq!(along.step(&here("a", 0., Sound::Nothing), start + at(6.)), Step::Start);
    }

    #[test]
    fn a_song_on_repeat_is_put_on_every_time() {
        let mut now = Instant::now();
        let mut along = Along::with(sam("a", 0., now), now);
        for _ in 0..6 {
            along.hear(&[sam("a", 0., now)]);
            assert_eq!(along.step(&here("a", 0., Sound::Nothing), now), Step::Start);
            assert_eq!(along.step(&here("a", 2., Sound::Playing), now + at(2.)), Step::Keep);
            now += at(200.);
        }
    }

    #[test]
    fn a_song_that_will_not_play_here_is_given_up() {
        let start = Instant::now();
        let mut along = Along::with(sam("a", 0., start), start);
        let mut starts = 0;
        for tenth in 0..600 {
            let now = start + at(tenth as f32 / 10.);
            along.hear(&[sam("a", tenth as f32 / 10., now)]);
            starts += (along.step(&here("a", 0., Sound::Nothing), now) == Step::Start) as u8;
        }
        assert_eq!(starts, TRIES);
        // Their next song has its own chance.
        along.hear(&[sam("b", 0., start + at(60.))]);
        assert_eq!(along.step(&here("a", 0., Sound::Nothing), start + at(60.)), Step::Start);
    }

    #[test]
    fn a_pause_before_the_song_sounds_is_no_failed_try() {
        let start = Instant::now();
        let mut along = Along::with(sam("a", 0., start), start);
        for second in 0..5 {
            let now = start + at(second as f32);
            along.hear(&[sam("a", second as f32, now)]);
            assert_eq!(along.step(&here("a", 0., Sound::Nothing), now), Step::Start);
            along.hear(&[Listener { paused: true, ..sam("a", second as f32, now) }]);
            assert_eq!(along.step(&here("a", 0., Sound::Coming), now), Step::Pause);
        }
        // Nor is one made here.
        along.hear(&[sam("a", 5., start + at(5.))]);
        for second in 5..9 {
            let now = start + at(second as f32);
            assert_eq!(along.step(&here("a", 0., Sound::Nothing), now), Step::Start);
            along.pause_here(true);
            along.pause_here(false);
        }
    }

    #[test]
    fn they_have_stopped_once_there_was_no_sign_of_them_for_a_while() {
        let start = Instant::now();
        let mut along = Along::with(sam("a", 30., start), start);
        // Between two songs they are not in the list.
        along.hear(&[]);
        assert_eq!(along.step(&here("a", 44., Sound::Playing), start + at(14.)), Step::Keep);
        assert_eq!(along.step(&here("a", 46., Sound::Playing), start + at(15.1)), Step::Leave);
    }

    #[test]
    fn they_are_followed_to_the_player_that_plays() {
        let start = Instant::now();
        let on = |player: &str, song: &str, paused| Listener { player: player.into(), paused, ..sam(song, 1., start) };
        let mut along = Along::with(on("desktop", "a", false), start);
        along.hear(&[on("phone", "b", false), on("desktop", "a", false)]);
        assert_eq!(along.theirs().player, "desktop", "both play: the one they were on");
        along.hear(&[on("phone", "b", false), on("desktop", "a", true)]);
        assert_eq!(along.theirs().player, "phone");
        // Somebody else, or somebody of that name on another server, is not them.
        along.hear(&[
            Listener { user: "noor".into(), ..on("phone", "c", false) },
            Listener { source_id: "other".into(), ..on("phone", "d", false) },
        ]);
        assert_eq!(along.theirs().track.title, "b");
    }

    #[test]
    fn between_two_songs_they_are_not_looked_for_elsewhere() {
        let start = Instant::now();
        let on = |player: &str, song: &str, paused, secs: f32| {
            Listener { player: player.into(), paused, ..sam(song, 1., start + at(secs)) }
        };
        let mut along = Along::with(on("desktop", "a", false, 0.), start);
        // Their phone has something paused since this morning, and a tablet plays.
        along.hear(&[on("phone", "b", true, 1.), on("tablet", "c", false, 1.)]);
        assert_eq!(along.theirs().player, "desktop");
        along.hear(&[on("phone", "b", true, 2.), on("desktop", "d", false, 2.)]);
        assert_eq!(along.theirs().track.title, "d");
        // Gone for longer, they have changed to another one that plays.
        along.hear(&[on("phone", "b", true, 8.)]);
        assert_eq!(along.theirs().player, "desktop");
        along.hear(&[on("phone", "b", true, 9.), on("tablet", "c", false, 9.)]);
        assert_eq!(along.theirs().player, "tablet");
        // With only the paused one left, they have stopped.
        along.hear(&[on("phone", "b", true, 25.)]);
        assert_eq!(along.step(&here("c", 17., Sound::Playing), start + at(25.)), Step::Leave);
    }

    #[test]
    fn joining_on_old_news_waits_for_newer() {
        let start = Instant::now();
        // The list was last asked for 18 seconds ago.
        let now = start + at(18.);
        let mut along = Along::with(sam("a", 30., start), now);
        assert_eq!(along.step(&here("a", 0., Sound::Nothing), now), Step::Start);
        assert_eq!(along.place(now), at(48.));
        assert_eq!(along.step(&here("a", 62., Sound::Playing), now + at(14.)), Step::Keep);
        assert_eq!(along.step(&here("a", 64., Sound::Playing), now + at(15.1)), Step::Leave);
    }

    #[test]
    fn their_speed_counts() {
        let start = Instant::now();
        let along = Along::with(Listener { speed: 1.5, ..sam("a", 30., start) }, start);
        assert_eq!(along.place(start + at(10.)), at(45.));
        // Never past the song's end.
        assert_eq!(along.place(start + at(500.)), at(200.));
    }
}
