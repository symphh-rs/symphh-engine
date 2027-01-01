//! What was played on this computer: each song that counted as played, how
//! often, and when last. Home shows it; nothing else depends on it.

use serde::{Deserialize, Serialize};

use crate::library::TrackKey;

/// A song that was played, by the key that finds it again after a sync.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Played {
    pub track: TrackKey,
    /// How many times it counted as played.
    pub count: u32,
    /// When it last did, in seconds since 1970.
    pub last: i64,
}

/// Every song that was played, in no order.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct History {
    pub played: Vec<Played>,
}

impl History {
    /// A song counted as played, `now` in seconds since 1970.
    pub fn record(&mut self, track: &TrackKey, now: i64) {
        match self.played.iter_mut().find(|played| played.track == *track) {
            Some(played) => {
                played.count = played.count.saturating_add(1);
                // A clock that was set back does not make this the earlier play.
                played.last = played.last.max(now);
            }
            None => self.played.push(Played { track: track.clone(), count: 1, last: now }),
        }
    }

    /// The record as it was written to disk, or an empty one if that cannot
    /// be read: it is not worth refusing to start for.
    pub fn parse(text: &str) -> Self {
        serde_json::from_str(text).unwrap_or_default()
    }
}

#[cfg(test)]
mod tests {
    use super::{History, Played};
    use crate::library::{Locator, TrackKey};

    fn key(id: &str) -> TrackKey {
        TrackKey { source_id: "s".into(), locator: Locator::Subsonic(id.into()) }
    }

    #[test]
    fn a_play_is_counted_and_dated() {
        let mut history = History::default();
        history.record(&key("a"), 100);
        history.record(&key("b"), 150);
        history.record(&key("a"), 200);
        assert_eq!(
            history.played,
            [Played { track: key("a"), count: 2, last: 200 }, Played { track: key("b"), count: 1, last: 150 }]
        );
        // The clock set back does not make an older play the last one.
        history.record(&key("a"), 50);
        assert_eq!(history.played[0], Played { track: key("a"), count: 3, last: 200 });
        // Counting does not run over.
        history.played[0].count = u32::MAX;
        history.record(&key("a"), 300);
        assert_eq!(history.played[0].count, u32::MAX);
        history.played[0].count = 3;
        history.played[0].last = 200;
        // What is written is read back the same.
        assert_eq!(History::parse(&serde_json::to_string(&history).unwrap()), history);
    }

    #[test]
    fn a_record_that_cannot_be_read_is_empty() {
        for damaged in ["", "{", "[1, 2]", r#"{"played": "yes"}"#, r#"{"played": [{"track": 1}]}"#] {
            assert_eq!(History::parse(damaged), History::default(), "{damaged:?}");
        }
        assert_eq!(History::parse("{}"), History::default());
    }
}
