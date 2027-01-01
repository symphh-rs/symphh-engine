//! sympHH's engine: the sources, the library, what is listened to and the
//! sound, with no window. The desktop program and the phone app are built
//! on it.
//!
//! # What a program built on the engine must do
//!
//! - **Name two patches in its own `Cargo.toml`,** `symphonia-codec-aac` and
//!   `symphonia`. The engine plays AAC songs with more than two channels by a
//!   changed copy of Symphonia's decoder, and Opus by a changed copy of
//!   Symphonia's own crate that has a decoder for it on its list. A patch
//!   counts only in the package being built. Without the first those AAC songs
//!   are refused; without the second Opus is not played, neither a file nor
//!   the copy a server is asked for. `README.md` has the lines.
//! - **Say what it is, before anything else of the engine is used:**
//!   [`program::set_client`] with its name and version, or servers are told
//!   the engine's version. On a phone also [`config::set_dirs`], with the
//!   folders the system gives the app, and [`program::set_device`]. Each is
//!   called once; its own documentation says what a late call does.
//! - **Look after a song that is still arriving.** [`sources::song`] hands a
//!   song over as it begins to come, and it plays while the rest does. The
//!   rest can stop coming: [`player::Player::broken_off`] tells when the
//!   listener has come to where it broke, and the program asks for the song
//!   again and goes on from there. After [`sources::Broken::cut_short`] it
//!   asks for the song's own file, not for a converted copy.
//! - **In a group, do what it is told to, and when.** [`together::Together`]
//!   says what a member of a group on a Jellyfin server has to do; the program
//!   hands it all that [`sources::groups::Line`] hears, passes on what it asks,
//!   and takes its steps ten times a second. [`player::Player::load`],
//!   [`player::Player::is_ready`] and [`player::Player::resume_at`] are for that.
//! - **On Android, initialise `ndk-context`** with the Java VM and the app's
//!   context before [`player::Player::open`]. cpal asks for them as it opens
//!   an output, and panics where there are none. Android 8.0 (API 26) is the
//!   oldest that works.
//! - **Not call `play` or `seek` on a [`player::Player`] whose output has
//!   stopped.** They never return then. [`player::Player::output_lost`] tells
//!   of an output that is gone, though not yet of every failure of one; an
//!   interruption on iOS, such as a call, the app has to know of by itself.
//!   [`player::Player`] says more.

mod ahead;
pub mod along;
pub mod artist;
pub mod audio_info;
pub mod autoeq;
pub mod channels;
pub mod config;
pub mod dictionary;
pub mod equaliser;
mod given;
pub mod history;
pub mod home;
pub mod library;
pub mod limiter;
pub mod player;
pub mod program;
pub mod resample;
pub mod romanize;
pub mod scrobble;
pub mod secrets;
pub mod sources;
pub mod stretch;
pub mod together;
pub mod visualizer;
pub mod words;
