# symphh-engine

The engine of [sympHH](https://github.com/symphh-rs/sympHH-desktop), a music
player for local folders, Navidrome and other Subsonic servers, and Jellyfin.
This is everything the player does that needs no window, as a Rust library:

- **Sources and the library.** Reading folders and servers, one library across
  them, search, covers, playlists a server keeps.
- **The sound.** Decoding, an equaliser, volume levelling from ReplayGain,
  crossfade, gapless playback, a resampler, a limiter, and the mix of surround
  songs down to stereo. Songs play at a quarter to four times their speed, at
  their own pitch (with
  [timestretch](https://github.com/robmorgan/timestretch-rs)) or with the pitch
  moving along. Opus is played too, stereo, mono and surround.
- **The equaliser.** Ten fixed bands, or up to forty that stand anywhere as
  peaks and shelves. It reads profiles made for Equalizer APO, and finds and
  fetches those for headphones from
  [AutoEq](https://github.com/jaakkopasanen/AutoEq) (by Jaakko Pasanen, MIT).
- **Songs that play while they arrive.** A song from a server begins as soon
  as its first second is here. It is fetched from its beginning on, so whatever
  was heard can be gone back to at once, and `Song::loaded()` says how much of
  it is here. A download that breaks off is taken up where it stopped. A song
  that is skipped before it began is given up, and its connection closed.
- **Songs that were on a moment ago.** A song that is left stays for ten
  minutes with its download paused, up to 160 MB of them together. Asked for
  again, it goes on from where it was. One from a server that cannot send the
  rest by itself, such as a copy still being converted, stays for a minute.
- **Streaming format.** A Subsonic or Jellyfin server can be asked for a
  smaller copy of a song, in Opus, AAC or MP3 at a chosen bitrate, in place of
  the song's own file.
- **Lyrics.** From files, tags, servers and lrclib.net; timed lines; readings
  for Chinese, Japanese and Korean, with furigana from a Japanese dictionary;
  translation.
- **Listening with others.** What somebody else on the same Navidrome server
  plays, followed in step (`along`), and the groups of a Jellyfin server, whose
  members share a queue and hear it at the same moment (`together`).
- **What is kept.** Settings, sources, the saved queue, likes and playlists,
  the play record, sign-in tokens, and telling a server what was played.

It has no user interface and draws nothing. The desktop app is built on GPUI
and a phone app is being made; the engine is what they are meant to share.

This is early software, taken out of the desktop app's repository on
2026-12-30. Its interface is whatever the desktop app needed and will change.
It is developed and tested on Linux. Nothing has been built for Windows,
macOS, Android or iOS from this repository yet.

Like sympHH itself, nearly all of this code was written by AI (Claude) under
its owner's direction. Every commit says so in a co-author line.

## Using it

```toml
[dependencies]
symphh-engine = { git = "https://github.com/symphh-rs/symphh-engine" }

# The engine plays some songs with changed copies of Symphonia's crates
# (vendor/README.md), and a patch only counts in the package being built.
[patch.crates-io]
# Without this, AAC songs with more than two channels are refused.
symphonia-codec-aac = { git = "https://github.com/symphh-rs/symphh-engine" }
# Without this, Opus is not played: Symphonia has no decoder for it.
symphonia = { git = "https://github.com/symphh-rs/symphh-engine" }
```

Before anything else, a program says what it is called and which version it
is. Servers and the sites asked for lyrics and covers are told so; without it
they are told `symphh` and the version of the engine.

```rust
symphh_engine::program::set_client("symphh", env!("CARGO_PKG_VERSION"));
```

A program on a phone also tells the engine where its files go and what kind of
device it is:

```rust
symphh_engine::config::set_dirs(symphh_engine::config::Dirs { config, data, cache });
symphh_engine::program::set_device("Phone");
```

A desktop program needs neither of these two: the engine then uses the system's
usual folders, with `symphh` under each.

Five more things to know:

- On Android, `ndk-context` has to be initialised with the Java VM and the
  app's context before `Player::open()`, or opening the output panics. Android
  8.0 (API 26) is the oldest that works.
- `Player::play` and `Player::seek` never return on an output that has stopped.
  Ask `output_lost()` first, and on iOS do not call them during an interruption
  such as a phone call, which the engine is not told of. `output_lost()` does
  not tell of every failure of an output yet; the documentation of `Player`
  says which.
- A paused player goes on feeding its output silence. A phone should not:
  `Player::close_output()` closes it with everything loaded kept, and
  `reopen_output()` carries on.

- In a group of a Jellyfin server (`together`) everybody starts a song at the
  same moment. `Player::load` has it ready without a sound, `is_ready` tells
  when enough of it is here, and `Player::resume_at` starts it exactly then.
- A song from a server may still be arriving while it plays. When it stops
  coming for good, `Player::broken_off()` says so once the listener has reached
  that place: ask for the song again and go on from there. `Player::waiting()`
  tells that it is silent because the rest is late.

Sign-in tokens go to the system keychain on Linux, macOS and Windows, and to
a file only the user can read where there is no keychain to use. A password
is never stored.

## Testing

```bash
cargo test
```

The tests read Japanese with the real IPADIC dictionary, so the first run
downloads it. They need no sound card, no keychain and no server.

The Opus decoder kept in `vendor/symphh-opus` has tests of its own, which the
command above does not run:

```bash
cargo test --manifest-path vendor/symphh-opus/Cargo.toml
```

## Licence

GNU General Public License, version 3. See [LICENSE](LICENSE).

`vendor/symphonia-codec-aac` and `vendor/symphonia` are changed copies of
crates under the Mozilla Public License 2.0 and stay under it, as their file
headers say.
