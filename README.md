# OurEQ

A menu bar drop-down equalizer **and mixer** for this machine's output: ten
nodes, a 31-band analyzer, one volume, per-output presets, and the audio path
owned by the application. One Rust binary, `oureq`, and a three-fader mark in
the Omarchy bar.

## Shape

The panel is a `zwlr_layer_shell_v1` surface, not a window. It is created on the
overlay layer, anchored to the top edge of the output its bar item lives on, with
no exclusive zone and keyboard interactivity `OnDemand`. That is what makes it a
drop-down rather than a floating window:

- the bar owns where it appears, so the panel is placed under the item that
  opened it and never enters the tiling layout;
- opening it does not resize or move any other window, and it does not take the
  keyboard, so the owner keeps working in whatever they were in;
- clicking the item again, pressing Escape, or clicking away folds it back up;
  folding is not quitting.

Keyboard shortcuts (listed below) only apply once the panel has the keyboard,
which happens after a click inside it.

The picker for where the panel goes is the bar item itself: the widget sends its
own screen rectangle with `--toggle --at x,y,w,h,screen`, and the application
clamps the surface under it. The panel is 400×464 logical pixels, sized for a
readable curve, the band strip, the mixer and one row of secondary controls,
and redraws at 60 frames a second while it is open. The frame is rasterised in
horizontal bands across the machine's cores, so a hi-dpi 800×928 buffer keeps
its budget; `oure q --bench` prints the panel's frame cost and ceiling on the
machine it runs on. Folded, it idles on the state-write tick instead of
drawing

## The mixer

The panel has one volume. `VOL` is the physical output's own level — the same
number the device's volume shows, and the number the owner hears. Not a copy,
not a second stage.

- The equalizer sink is a pass-through at unity. The physical device keeps the
  level it already had, and the panel's fader moves that level directly.
  Stopping, crashing, unplugging or a failed start cannot leave the device
  louder than the owner put it, because the application never raises it on its
  own.
- A device whose level cannot be read is not taken over at all.
- Every fader move walks to its target in 2% steps, never in one jump.
- The system volume keys move the equalizer sink; those changes are moved onto
  the device once and the pass-through returns to unity. The keys can take the
  level down from where the fader left it and can mute, but they cannot invent a
  level above the device's own.
- The bar wheel sends a *relative* step which the application measures against
  the live device level, so a stale state file cannot turn one notch into a
  jump.
- The faders are grabbed, not jumped: pressing the track away from the cap
  changes nothing, and only moving the pointer does. The wheel moves the volume
  in 5% steps and the output gain in 0.5 dB steps; `Alt` makes either fine.
  Double-clicking the gain row returns the output gain to unity.
- `M` or the `MUTE` button mutes the device. The mute travels through the
  equalizer sink so the panel and the system agree, and quitting leaves the
  device muted rather than unmuting into sound.

The `0 dB` row under the mixer is the equalizer's output gain (trim), not a
second volume: it is the preamp a boosted shape needs, and `AUTO` shows the cut
that auto gain is applying.

## The equalizer

Ten nodes: low shelf, eight peaks, high shelf; any node can also be a low or
high pass. Output gain, click-free bypass, per-node solo, A/B against the
untouched signal, undo/redo, and drag-to-reorder bands.

- **Q is constrained by the node type**, because a control that can be dragged
  into a value the filter does not have is a lie:

  | Node | Q range | Starts at |
  | --- | --- | --- |
  | Peak | 0.20 – 18.00 | 1.00 |
  | Low / high shelf | 0.30 – 1.50 | 0.70 |
  | Low / high pass | 0.30 – 8.00 | 0.71 (Butterworth) |

  Switching type keeps a Q that fits the new type and otherwise starts at that
  type's default. Every peak prints its Q with the width that Q means at the
  −3 dB points (`Q 1.0 · 1.4 oct`), which is the number a console labels.
- **Auto gain** watches the curve's largest lift and trims the output so a
  boosted shape cannot clip by itself; the applied cut is on `AUTO`. The cut is
  computed once per shape change, not once per audio block.
- A **limiter** holds the output at full scale with instant attack and a slow
  release, and the panel prints `LIM −x.x` over the meter while it is actually
  reducing, or `CLIP` when the peak meter has clipped.
- The peak meter holds a clip for a moment after it happens.
- The analyzer shows either side of the DSP (`IN` or `OUT`).
- The response curve, the analyzer and the audio all come from the same DSP
  (`src/dsp`), so what is drawn is what is heard.

Nothing is left behind when the process ends: quitting restores the output, a
`SIGTERM` restores it, and a hard kill is covered by a watchdog child that holds
the output until its parent's pipe closes. `--restore` cleans up after a machine
that lost power, and a launch recovers before it installs its own sink.

## Measurement

The analyzer is a measurement, not a decoration:

The output picker prints each device's own format (`44.1k · 2ch`), read from
the sink, and the pipeline follows it: the equalizer sink is
created at the device's own sample rate and channel count (read from its sink
specification), `parec` and `pacat` are told the same, and the DSP is
constructed at that rate. A 44.1 kHz interface stays at 44.1 kHz end to end; a
flat, bypassed shape is sample-identical by capture.

- **31 one-third-octave bands**, the ISO 266 / IEC 61260 preferred centres from
  20 Hz to 20 kHz, with band edges at the geometric means between them. A 1 kHz
  tone lights the 1 kHz band.
- Each FFT bin belongs to exactly one band and band power is summed, not
  peak-picked. An 8192-point Hann window with a 1024-sample hop gives a ~43 Hz
  update at a 44.1 kHz output, so the bars move at UI speed instead of in
  186 ms steps.
- Levels are **dBFS RMS**: a full-scale sine reads −3.0 dBFS, a half-scale sine
  −9.0 dBFS. The display floor is −60 dBFS and is labelled on the plot.
- The curve grid is the same ISO third-octave series, with labels at 20, 50,
  100, 200, 500, 1k, 2k, 5k, 10k and 20k. Gain lines are drawn every 3 dB,
  labelled every 6 dB, with 0 dB carrying more weight.

Dragging a node snaps to octave and third-octave centres, to 0 dB and to
half-decibel steps. `Alt` turns snapping off and resolves to a tenth of a
decibel. Dragging a node's small side handles changes its Q; the wheel over a
node widens or narrows it inside that type's range.

## Spotify, lossless

`Soloist` is a headless Spotify Connect player: it decodes Spotify (including
the lossless tier) and hands the stream to PipeWire. OurEQ does not touch that
decode. The equalizer runs on the float mix after it, nothing is re-encoded, and
the mixer is the only level applied.

- `⋯ → Link Spotify…` asks for the Soloist API key, writes it to
  `~/.config/soloist/env` with mode 600, installs the user service if it is
  missing, restarts it, and waits until Spotify accepts the login. It reports the
  device name Spotify will show.
- Soloist's own volume is pinned to unity. If Spotify's app changes the device
  volume, that change is moved into the mixer once and Soloist returns to 100 —
  one attenuator, one number, in both directions.
- `Unlink Spotify` clears the key and stops the service. Playback hands back to
  whatever Spotify last used.
- The panel's `Spotify` line appears only while linked; the ⋯ menu shows the
  current track.

## Presets and outputs

Six built-ins (Flat, Bass Lift, Vocal Presence, Headphones, Loudness, Late
Night) plus saved presets. The preset menu saves, renames, deletes, imports and
exports; exports go to `~/.local/share/oureq/exports/`. Presets live in
`~/.local/share/oureq/presets/`, one JSON file each.

Each output keeps its own shape in `~/.local/share/oureq/profiles.json`, so the
Volt 1 and the built-in speakers do not have to share one curve. The output
picker in the panel's `⋯` menu switches playback without dropping the equalizer
sink and loads that output's profile.

## Keys

| Key | What it does |
| --- | --- |
| `Tab` | next node |
| `←` `→` | frequency |
| `↑` `↓` | gain |
| `Shift` + `↑` `↓` | Q |
| `Alt` | fine, no snapping |
| `1`–`5` | node type (peak, low shelf, high shelf, low pass, high pass) |
| `B` | bypass |
| `S` | solo the selected node |
| `A` | compare with the untouched signal |
| `M` | mute the output |
| `R` | reset the shape |
| `Ctrl+Z`, `Ctrl+Shift+Z` | undo, redo |
| `?` | every shortcut, over the curve |
| `Escape` | close a menu, then fold |

## Run

    oureq                     open the panel (takes the output while it runs)
    oureq --toggle [--at x,y,w,h,screen]
                              fold or unfold a running panel; with an anchor and
                              nothing running, start with it open under the bar
    oureq --volume 65         set the output's level to 65%
    oureq --volume-step -5    step it, measured against the live level
    oureq --hide              fold the panel, keep the audio running
    oureq --bypass            flip bypass without opening the panel
    oureq --quit              stop and restore the output
    oureq --restore           put the output back after a run that was killed
    oureq --status            print the state the bar item reads
    oureq --bench [frames]    render the panel offscreen and print its frame cost
    oureq --headless          run the audio path with no panel

State lives in `~/.local/share/oureq/session.json`; the live status the bar item
reads is `$XDG_RUNTIME_DIR/oureq.state`, which includes `volume` and `muted`.

## The bar item

`plugin/oureq.bar/` is the Omarchy bar widget: three faders that dim when the
equalizer is bypassed or not running, light with the theme's foreground while it
shapes, and open the panel underneath themselves. Left click toggles the panel,
right click toggles bypass, and the wheel moves the mixer by 5%. Install it by
copying the directory to `~/.config/omarchy/plugins/` and enabling it
(`omarchy plugin enable oureq.bar --section right`).

## Look

The panel follows the running Omarchy theme for colour: `colors.toml` and
`shell.toml` from `~/.local/state/omarchy/current/theme` supply the surface,
accent, border and text, and the shell's own typeface is used. The theme is
re-read every time the panel opens, so switching themes applies without a
restart.

Chrome is **squared**: cards, menus, buttons, switches, fader caps and the bar
mark all have square corners by design. One type scale sets every string in the
panel — 9 px labels and axis numbers, 10 px status and menu metadata, 11 px
values and menu rows, 12 px band readout, 14 px product name — so nothing is
sized by feel. Spacing sits on a 4 px rhythm and controls are laid out so no label sits
under another; a value is printed once, in the one place that owns it.

## Install

From an unpacked release directory:

    ./install.sh                # binary, desktop entry, icon, bar widget

    tools/package.sh            # build dist/oureq-<version>-<arch>.tar.gz

The tarball holds the binary, `oureq-open`, the desktop entry, the icon, the bar
widget and the installer; `sha256sum -c` against the `.sha256` file verifies it.
The first launch takes the output through the equalizer; quitting hands it back
at the mixer's level.

## Build

    cargo build --release
    cargo test --release

Cross build for the station (aarch64) from the hub:

    CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_LINKER=clang \
    RUSTFLAGS="-Clink-arg=--target=aarch64-linux-gnu \
      -Clink-arg=--sysroot=$HOME/Dependencies/aarch64-sysroot \
      -Clink-arg=-fuse-ld=lld \
      -Clink-arg=-B$(dirname "$(rustc --print target-libdir)")/bin/gcc-ld" \
    cargo build --release --target aarch64-unknown-linux-gnu

`clang` must drive the link; passing `ld.lld` directly produces a binary that
segfaults at startup on the station.

## Seeing and proving it

    tools/preview.sh /tmp/oureq-shots

renders the panel offscreen (`oureq --snapshot <file.ppm> --view
panel|shaped|presets|more|spotify|kinds|keys`) and then, on a private headless
wlroots compositor, captures it as a drop-down over a window and folded again.

    tools/measure.sh

plays a 1 kHz tone into the equalizer sink, captures what reaches a private
probe sink with the panel folded, and prints the level for a flat shape, a
+6 dB node, a −6 dB node and bypass. It puts the machine's output back when it
finishes.

`cargo test` covers the snapping grid, Q ranges per node type, the peak width
formula, solo, bypass, auto gain, the limiter, undo/redo, reordering, presets,
per-output profiles, the ISO RTA bands and their dBFS calibration, the panel's
layout and interactions (menu, drag, wheel, double-click, keys, faders, mute),
and — against stand-in audio tools, so no audio server is needed — the mixer
carrying the device level, quitting, `SIGKILL`, `--restore` and the recovery that
runs before a launch installs its sink.

## Layout

    src/main.rs        commands, control socket, watchdog, process lifetime
    src/shell.rs       layer-shell drop-down, wl_shm frames, pointer and keyboard
    src/paint.rs       the CPU rasteriser for egui's meshes
    src/ui.rs          the panel: layout, interaction, menus, snapshot
    src/theme.rs       the Omarchy palette and the shell typeface
    src/soloist.rs     Spotify Soloist: detection, linking, pinned volume
    src/audio.rs       private sink, pipeline, sessions, mixer, profiles, recovery
    src/dsp/           biquads, cascade, limiter, RTA analyzer, snapping, history
    plugin/oureq.bar/  the Omarchy bar widget
    packaging/         installer, launcher, desktop entry
    tools/             preview, measurement, packaging

## License

IBM Plex Sans is bundled under the SIL Open Font License (`assets/`) for machines
that have no fontconfig match.
