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
clamps the surface under it. At the current Date-widget standard (14 px body),
the panel is 520×596 logical pixels: curve, selected-band inspector, six-point
strip, quick modes and preset picker, master volume and EQ trim. Text and geometry follow the shell's font
base size together. It redraws at 60 frames a second while open, rasterising
horizontal bands across the machine's cores; `oureq --bench` prints its frame cost.
Folded, it idles on the state-write tick instead of drawing.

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
- Omarchy's volume keys and output slider follow the named OurEQ playback
  stream to the physical device. Their value, mute and the panel's master fader
  therefore refer to the same output, not to the unity EQ sink.
- The bar wheel sends a *relative* step which the application measures against
  the live device level, so a stale state file cannot turn one notch into a
  jump.
- The faders are grabbed, not jumped: pressing the track away from the cap
  changes nothing, and only moving the pointer does. The wheel moves the volume
  in 5% steps and the output gain in 0.5 dB steps; `Alt` makes either fine.
  Double-clicking the gain row returns the output gain to unity.
- `M` or the `MUTE` button mutes the physical device. The panel and Omarchy
  read that same mute, and quitting never unmutes into sound.

The `0 dB` row under the mixer is manual output trim, separate from the physical
master volume. It does not move when a band is boosted. `LIMIT` enables or
disables overload protection; it never normalizes a curve in advance.

## The equalizer

Six nodes: low shelf, four peaks, high shelf; any node can also be a low or
high pass. Output gain, click-free bypass, per-node solo, A/B against the
untouched signal, undo/redo, and drag-to-reorder bands.

Flat, Bass, Voice and Night switch in one click without changing master volume
or mute. The adjacent picker retains every built-in and saved preset. Node types
are direct multiple-choice buttons, not another menu. The inspector shows only
Hz, dB and Q; explanations stay out of the working composition.

Older ten-node sessions, profiles and presets migrate when read. Up to six
active filters retain their parameters exactly; flat nodes are dropped first.
If more than six filters are active, the strongest six are retained, prioritizing
pass filters and an active solo, in their original order. Such a dense old shape
necessarily changes. New saves and exports contain six nodes.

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
- Boosting a band applies its requested gain. There is no automatic output cut
  that cancels a boost or turns unrelated frequencies down. Old automatic-gain
  preferences are ignored when saved profiles or presets load.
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
- Channel **power**, not PCM averages, is combined. Out-of-phase stereo
  therefore remains visible instead of cancelling before the analyzer.
- Above 500 Hz, a 2048-point Hann window with a 1024-sample hop follows
  transients promptly. Bass retains 8192-point resolution with a 2048-sample hop.
  Power-domain smoothing uses an 8 ms attack and 150 ms release, derived from
  the real sample rate. Bass needs more history; no playback delay is added.
- Levels are **dBFS RMS**: a full-scale sine reads −3.0 dBFS, a half-scale sine
  −9.0 dBFS. The display floor is −60 dBFS and is labelled on the plot.
- The analyzer fixture starts in **L/R**, with **Mix** and **M/S** one click
  away. Paired bars have matching legends; wheel over the view buttons to cycle.
  These display choices do not alter EQ, master gain or undo history.
- Mix averages every channel's power. L/R uses the first stereo pair.
  Mid = (L + R) / 2 and Side = (L − R) / 2; their powers sum to stereo mean power.
- The phase-correlation meter uses recent, DC-removed stereo covariance:
  +1 is mono, 0 uncorrelated and −1 opposite phase. Silence or a near-silent
  channel has no defined coefficient and displays a dash, not a fabricated zero.
- Bars measure the actual sound passing through the EQ, not Spotify's clock
  or a decorative beat animation. Other playing applications belong to that mix.
- The curve grid is the same ISO third-octave series, with labels at 20, 50,
  100, 200, 500, 1k, 2k, 5k, 10k and 20k. Gain lines are drawn every 3 dB,
  labelled every 6 dB, with 0 dB carrying more weight.

Mixer and device polling runs outside the UI thread. A late read cannot undo a
newer fader or mute change.

Filter coefficients and trim move smoothly over 10 ms while retaining filter
history, including during rapid edits. Processing uses double-precision
coefficients and state; stereo limiting applies one gain to the complete frame.
Requested boosts retain their gain and unrelated frequencies retain their level.
The limiter reduces gain only when the rendered signal would exceed full scale.

Dragging a node snaps to octave and third-octave centres, to 0 dB and to
half-decibel steps. `Alt` turns snapping off and resolves to a tenth of a
decibel. Dragging a node's small side handles changes its Q; the wheel over a
node widens or narrows it inside that type's range.

## Spotify, lossless

`Soloist` is a headless Spotify Connect player: it decodes Spotify (including
the lossless tier) and hands the stream to PipeWire. OurEQ does not touch that
decode. The equalizer runs on the float mix after it; nothing is re-encoded.

- `⋯ → Link Spotify…` asks for the Soloist API key, writes it to
  `~/.config/soloist/env` with mode 600, installs the user service if it is
  missing, restarts it, and waits until Spotify accepts the login. It reports the
  device name Spotify will show.
- Soloist's source gain remains native to Soloist. OurEQ observes it and does
  not repeatedly multiply it into the master or force it back to 100%.
- **Unified Soloist gain is not implemented.** The installed Soloist maps its
  Connect volume bidirectionally to its own PipeWire stream. A true single-gain
  integration needs an external-volume backend that targets the physical
  master without attenuating that stream. The published binary exposes no such
  option, and its public repository contains no implementation source.
  Relabeling the source or resetting its slider would not solve that constraint.
- `Unlink Spotify` clears the key and stops the service. Playback hands back to
  whatever Spotify last used.
- The header stays focused on OurEQ. Click the track line (or `⋯ → Spotify`)
  for an orderly playback popover with previous, play/pause, next and connection
  settings. Track and artist share the output line; the physical output remains
  visible at its right. No permanent player controls, card or second master volume.
- Playback comes from Soloist's local WebSocket events on one background
  worker, not blocking CLI calls during rendering. Buttons follow observed
  state, disable while a command is pending, and show command failures rather
  than pretending playback changed. Play on an inactive receiver activates it
  before starting playback. Link and unlink also run outside the drawing thread.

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

Chrome is **squared**: cards, menus, buttons, switches and fader caps. Typography
uses the Date widget's fontconfig `monospace` family and the shell's type tokens,
including theme values and `~/.config/omarchy/shell.toml` overrides. At a 14 px
base, caption / small body / body / subtitle / title are 12 / 13 / 14 / 15 / 16 px.
Panel geometry and pointer coordinates scale with that base; text is not squeezed
into the former 9 px layout. Reopening reloads the theme and fonts.

The selected band's identity follows its graph node, strip slot and inspector.
Frequency, gain and Q belong to that inspector, with fine adjustment available
without leaving the curve. Visual emphasis describes the selected filter, not
an extra decorative display.

## OurMixer

OurMixer is the next expansion: reverb, FX and broader sound shaping, composed
around this same master volume and output path. OurEQ remains the working EQ;
reverb and FX remain the expansion direction, not features claimed in this release.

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
panel|shaped|presets|more|spotify|stereo|mid-side|keys`) and then, on a private headless
wlroots compositor, captures it as a drop-down over a window and folded again.

    tools/measure.sh

plays a 1 kHz tone into the equalizer sink, captures what reaches a private
probe sink with the panel folded, and prints the level for a flat shape, a
+6 dB node, a −6 dB node and bypass. It puts the machine's output back when it
finishes.

`cargo test` covers the snapping grid, Q ranges per node type, the peak width
formula, solo, bypass, direct band gain, the limiter, undo/redo, reordering, presets,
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
