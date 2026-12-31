# Crates kept here

## symphonia-codec-aac

A copy of the crate of that name at 0.5.5, the AAC decoder of Symphonia
(github.com/pdeljanov/Symphonia, MPL-2.0), as published on crates.io. rodio
decodes with it. `Cargo.toml` names it under `[patch.crates-io]`.

It is here for one change, in `src/aac/mod.rs`: the published decoder refuses
a song with more than two channels (as 0.6.1 still does), and this one plays
those with 3, 5 and 6 (3.0, 5.0 and 5.1), each channel written to its place
in the order FLAC and Vorbis have, which is what `src/channels.rs` goes by.
Still refused: four channels, which in AAC are left, right, centre and back
centre and which sympHH would take for four corners; and 7.1, which encoders
describe with a program config element that the decoder does not read. Every
line of ours is marked `// sympHH:`. The files stay under the MPL, as their
headers say.

The untouched crate and the change to it are separate commits in the history
of github.com/symphh-rs/sympHH-desktop, where this folder came from:
`git log -p -- vendor/symphonia-codec-aac` there shows only what was changed.

It is checked by the tests in `src/player.rs` named for AAC, on the short
songs in `src/testdata`, which come from two encoders (ffmpeg's and
Fraunhofer's) and in two wrappings (M4A and raw AAC).

A patch counts only in the package being built. A program that uses the
engine names this folder in its own `[patch.crates-io]` (see the README at
the top of this repository).

When rodio moves to another Symphonia: see whether that decoder plays more
than two channels by itself. If it does, and in the same order, this folder
and its line in `Cargo.toml` can go; if not, copy the new version here and
put the marked lines back.

## symphonia

A copy of the crate of that name at 0.5.5, Symphonia's own crate
(github.com/pdeljanov/Symphonia, MPL-2.0), as published on crates.io. It
decodes nothing itself: it gathers Symphonia's readers and decoders and keeps
the list of them that rodio picks from. `Cargo.toml` names it under
`[patch.crates-io]`.

It is here for one change: Opus is on that list. Symphonia 0.5 reads Ogg Opus
files and has no decoder for what is in them, its list is fixed inside this
crate, and rodio 0.23 uses that list and no other. The change is in two
places, each marked `sympHH:`: a dependency on `symphh-opus` in `Cargo.toml`,
and one line in `register_enabled_codecs` in `src/lib.rs`. The files stay
under the MPL.

The untouched crate and the change to it are separate commits in the history
of github.com/symphh-rs/sympHH-desktop, where this folder came from:
`git log -p -- vendor/symphonia` there shows only what was changed.

A program that uses the engine names this folder in its own
`[patch.crates-io]`, as it does the AAC decoder's. `symphh-opus` needs no line
there: this crate names it by its path.

When rodio moves to another Symphonia: if that one decodes Opus by itself,
this folder, `symphh-opus` and their lines in `Cargo.toml` can go, once the
tests named for Opus in `src/player.rs` pass without them. If it does not,
copy the new version here and put the marked lines back. And if rodio by then
takes its list of decoders from the program that uses it, this copy can go
and the list be made in `src/player.rs`.

## symphh-opus

Not a copy but ours: an Opus decoder for Symphonia, around the `opus1` crate
(github.com/RealEffect/opus1, BSD-3-Clause, Rust with no C). It reads the
stream's first packet, decodes at 48 kHz, applies the gain that packet asks
for, puts the channels of a surround song where `src/channels.rs` expects
them (Opus has Vorbis's order, Symphonia has WAV's), and cuts off what is not
the song: the encoder's lead-in at the start and the padding of the last
packet. Symphonia's Ogg reader marks neither reliably for Opus, so both are
worked out from the packet's place in the stream. A stream it could not play
with every channel in its place is refused.

`opus1` is pinned to exactly 0.3.0. It was chosen on 2026-12-30 by a
comparison with libopus, the reference decoder, after two other Rust decoders
failed it: on twelve songs, stereo, mono and 5.1, from 24 to 320 kbps, its
output was 135 dB or more below the music away from libopus's, and it was
faster. `opus-decoder` 0.1.1 and `opus-rs` 0.1.42 cut every sample off at
full scale, which libopus does not do and which sympHH's levelling and
limiter are there to deal with.

Before the pin is moved, make that comparison again: decode some loud songs
with the new version, and with
`ffmpeg -request_sample_fmt flt -c:a libopus -i song.opus -f f32le ref.raw`
(without `-request_sample_fmt flt` ffmpeg decodes to 16 bits and clips), drop
the pre-skip from the first, and see that the difference stays some 130 dB
below the music.

It is checked by its own tests (`cargo test -p symphh-opus`) and by the tests
named for Opus in `src/player.rs`, on the short songs in `src/testdata`.
