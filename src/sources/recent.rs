//! The songs that were played a moment ago, kept as far as they had come.
//!
//! One tap on "next" too many, and the song that was on would have to be
//! fetched again from its beginning. So a song that everybody let go of stays
//! for some minutes with its fetching paused, and is there when it is asked
//! for again. They leak away: the one that was left longest ago goes first,
//! when the others need the room or its time is over.
//!
//! A song in the song cache is found there and needs none of this.

use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use super::arriving::{Arriving, Shared};
use super::{Arrived, Codec};

/// How much memory they may take together: one long high-resolution FLAC, or
/// four or five ordinary ones.
const ROOM: usize = if cfg!(test) { 1_000_000 } else { 160 * 1024 * 1024 };
/// How many of them keep their connection to the server for a moment, of
/// those that cannot be asked for in parts.
const LINES: usize = 2;

struct Kept {
    name: String,
    arrived: Arrived,
    codec: Option<Codec>,
    song: Arc<Shared>,
}

/// Every song on its way, and those that are held in memory: the ones somebody
/// has, and the ones that were left. Each is taken out by its own thread.
#[derive(Clone, Default)]
pub(crate) struct Recent(Arc<Mutex<Vec<Kept>>>);

/// What a song is known by here.
pub(crate) struct Place {
    pub recent: Recent,
    pub name: String,
    pub arrived: Arrived,
    /// About how many bytes it will have, where its server does not say.
    pub expected: Option<u64>,
}

impl Place {
    pub(super) fn take(self, song: &Arc<Shared>, codec: Option<Codec>) {
        let Self { recent, name, arrived, .. } = self;
        recent.kept().push(Kept { name, arrived, codec, song: song.clone() });
    }
}

impl Recent {
    fn kept(&self) -> MutexGuard<'_, Vec<Kept>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The song of this name, as far as it has come. `whole`: only if all of
    /// it is here.
    pub fn find(&self, name: &str, whole: bool) -> Option<(Arriving, Arrived)> {
        let kept = self.kept();
        let mut fits = kept.iter().rev().filter(|kept| kept.name == name && (!whole || kept.song.is_whole()));
        fits.find_map(|kept| {
            let song = Arriving::again(&kept.song, self, kept.codec)?;
            let bytes = song.size().unwrap_or(kept.arrived.bytes);
            Some((song, Arrived { bytes, ..kept.arrived.clone() }))
        })
    }

    /// See which of the songs nobody has can stay.
    pub(super) fn trim(&self) {
        let kept = self.kept();
        let mut left: Vec<_> = kept.iter().filter_map(|kept| kept.song.left().map(|(when, bytes)| (when, bytes, &kept.song))).collect();
        left.sort_by_key(|(when, ..)| std::cmp::Reverse(*when));
        let (mut taken, mut lines) = (0, 0);
        for (_, bytes, song) in left {
            taken += bytes;
            let line = song.needs_line() && lines < LINES;
            lines += line as usize;
            song.keep(taken <= ROOM, line);
        }
    }

    pub(super) fn forget(&self, song: &Arc<Shared>) {
        self.kept().retain(|kept| !Arc::ptr_eq(&kept.song, song));
    }

    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.kept().len()
    }
}
