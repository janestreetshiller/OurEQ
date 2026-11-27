# OurEQ

A standalone equalizer for this machine's output. One Rust binary, one
frameless panel, ten nodes, and the audio path owned by the application.

## What it is

- Ten nodes: low shelf, eight peaks, high shelf (each node can also be a low
  or high pass). Output trim, click-free bypass, and a preset row.
- The response curve, the analyzer and the audio all come from the same DSP
  (`src/dsp`), so what is drawn is what is heard.
- Drag a node to move it in frequency and gain; wheel over a node widens or
  narrows its Q; Tab walks nodes; arrows nudge (Shift + arrows change Q);
  B bypasses; R flattens.
- The application installs its own sink, moves the default output onto it, and
  puts everything back when it quits, when the audio path fails, or when it is
  told to stop. Nothing runs in the background once it exits.

## Run

    oureq              open the panel (takes the output while it runs)
    oureq --toggle     show or hide a running panel
    oureq --quit       stop and restore the output
    oureq --restore    restore the output if a panel was killed
    oureq --hidden     start with the panel hidden

State lives in `~/.local/share/oureq/session.json`; saved presets live in
`~/.local/share/oureq/presets/`.

## Build

    cargo build --release

Cross build for the station (aarch64) from the hub:

    CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_LINKER=clang \
    RUSTFLAGS="-Clink-arg=--target=aarch64-linux-gnu \
      -Clink-arg=--sysroot=$HOME/Dependencies/aarch64-sysroot \
      -Clink-arg=-fuse-ld=lld \
      -Clink-arg=-B$(dirname "$(rustc --print target-libdir)")/bin/gcc-ld" \
    cargo build --release --target aarch64-unknown-linux-gnu

`clang` must drive the link; passing `ld.lld` directly produces a binary that
segfaults at startup on the station.

## License

IBM Plex Sans is bundled under the SIL Open Font License (`assets/`).
