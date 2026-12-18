# OurEQ

OurEQ extends Omarchy's **Audio** control with a full-width master fader,
per-application EQ bypass, and a six-band equalizer with a 31-band analyzer
and per-output presets. It replaces the standalone OurEQ bar icon and the
stock Audio entry with one control in the same place.

## Install

From the Omarchy plugin marketplace, or:

```sh
omarchy plugin add https://github.com/janestreetshiller/OurEQ --enable
```

A few seconds after the widget is added, a small window asks
**"Finish setting up OurEQ now?"**. Press **Enter**. It downloads the
checksum-verified OurEQ engine for your machine (x86_64 or aarch64), seats it
in Omarchy's Audio slot and starts it. No password is needed. Pressed "No"?
Run `bash ~/.config/omarchy/plugins/oureq.bar/install.sh` later. Until setup
runs, the widget shows Omarchy's stock Audio control.

Without the marketplace, paste this into a terminal:

```sh
curl -fsSL https://raw.githubusercontent.com/janestreetshiller/OurEQ/v1.9.0/install.sh -o /tmp/oureq-install.sh
bash /tmp/oureq-install.sh
```

Or download the archive for your architecture from
[Releases](https://github.com/janestreetshiller/OurEQ/releases/latest), unpack
it, and run `bash install.sh`. The installer verifies the release checksum,
installs under `~/.local` (override with `PREFIX=`), seats OurEQ in Omarchy's
existing Audio slot, wires the media keys, and starts the user service. It
needs no root password, only an Omarchy/Hyprland session with PipeWire, Python 3,
systemd-user, and `curl`/`tar`.

Remove it with `bash ~/.local/share/ouros/audio/uninstall.sh` (or
`bash uninstall.sh` from an unpacked release). A marketplace install also
needs `omarchy plugin remove oureq.bar` afterwards.
Omarchy's stock Audio control returns to its original place. Saved presets and
output profiles under `~/.local/share/oureq` are kept.

The repository root is also a valid Omarchy plugin folder
(`omarchy plugin validate .`); the release installer installs the engine and
the `oureq.bar` widget together so neither is left half-configured.

## What changed in 1.9.0

- The audio path runs through a native PipeWire filter graph with a private
  session-recovery guard; the bar self-heals and retries the enabled engine
  instead of leaving the stock slider in place.
- Passive pass filters gain 12, 24, 36 and 48 dB/oct slopes, and an optional
  convolution reverb adds mix, decay and tone controls.
- **Set up Spotify** walks through the owner's Soloist key in a temporary
  terminal, keeping the key off command lines and in the private env file.
- The bar speaker icon draws live output level in three waves and drops the
  unreachable card that never shipped.
- One-command installation and removal now configure the Audio slot, bindings,
  service and plugin atomically with rollback.

## Shape

Open **Audio** from the Omarchy bar to open OurEQ's own sound card at the
top right. Its header, theme and opening/closing motion follow the shell;
opening another bar card closes OurEQ. Escape folds it without stopping
audio processing. No separate Spotify desktop application is required.

Keyboard shortcuts (listed below) only apply once the panel has the keyboard,
which happens after a click inside it.

The editor follows the shell's font scale. Its curve, selected-band inspector,
six-point strip, modes, presets, and manual EQ trim keep their own space.
It redraws at 60 frames a second while open, rasterising
horizontal bands across the machine's cores; `oureq --bench` prints its frame cost.
Folded, it idles on the state-write tick instead of drawing.

## The mixer

The master fader controls the selected output's real level and mute. The bar
wheel, the fader, the volume keys, and the `oureq` CLI use the same mixer.
Each volume-key tap changes 1%; holding Shift changes 5%. The editor's wheel
and arrow controls use the same increments. Holding a key glides by elapsed
time, not keyboard repeat. Larger moves are ramped through the same mixer.
Volume keys and the bar wheel show Omarchy's transient volume measurement
without opening a second mixer or adding another bar icon.
At rest the main volume track shows measured audio activity; hovering or
dragging exposes the precise fader. Silence stays still.

The systemd user service keeps the audio controller running when the editor
and Audio card are closed. The card sends control changes over a persistent
connection; drawing the editor does not run the mixer or hold up commands.

The routing sink and OurEQ playback stream stay at unity. A restart or
output change does not turn the routing path into another volume control.
The physical output keeps its own level; the engine does not increase it
during start or hand-back.

Per-application exclusion uses `oureq --source-eq <id> off` (and `on` to
restore EQ), with IDs available in `oureq --status`. Excluded sources use
the same selected output and master volume. Speaker protection stays in
both paths.

The editor's `0 dB` row is manual output trim, separate from the physical
master volume. It does not move when a band is boosted. `LIMIT` enables or
disables overload protection; it never normalizes a curve in advance.

## The equalizer

Six nodes: low shelf, four peaks, high shelf; any node can also be a low or
high pass. Output gain, click-free bypass, per-node solo, A/B against the
untouched signal, undo/redo, and drag-to-reorder bands.

Flat, Bass, Voice and Night switch in one click without changing master volume
or mute. The adjacent picker retains every built-in and saved preset. The
selected band's frequency, gain and Q have rotary controls and editable values;
hold Alt for fine adjustment. Filter type, audition and compare are in the
header menu. Pass filters correctly disable their unused gain control.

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
- Omarchy's media keys use the same playback and local Pause cut as the
  Audio card for an active Soloist session. Otherwise they target Spotify
  Desktop, not another app, and never take over a remote Connect session.
- **Open in Ouros** opens OurTunes in the installed Ouros workspace, not a
  second Spotify client. **Get Ouros** opens the official download page when
  Ouros isn't installed.
- OurEQ is the system output master, not the Spotify Connect receiver's
  protocol volume. The installed Soloist offers no external-volume backend.
  Its native source gain is not mirrored into or forcibly reset by OurEQ.
- `Unlink Spotify` clears the key and stops the service. Playback hands back to
  whatever Spotify last used.
- The Audio card shows the current track, artist, artwork and available
  transport. When multiple players are available, select the provider name
  to switch which one the card controls. This does not transfer playback
  or replace the Spotify-specific hardware media keys.
- The heart checks and updates the current Spotify track through Ouros Music
  Tools. A confirmed heart reflects your Spotify library, not a local list.
  If the account isn't connected, use **Connect Spotify** to open the same
  Ouros Music profile. Soloist remains the lossless receiver; liking a track
  doesn't change playback or the selected output.
- The spectrum strip shows real EQ audio. Select it to open the full editor,
  or switch EQ off while keeping the same output and master volume.
- Playback uses Soloist's local connection, without blocking the editor.
  Play/Pause responds on mouse press or Space in the editor and shows the
  requested state immediately.
  A quick second press replaces the pending choice; a rejected command
  restores the observed state and shows the error. Play on an inactive
  receiver activates it before starting playback.
  On PipeWire, Pause cuts the dedicated Spotify playback stream after EQ
  while Spotify catches up. Other apps keep playing at their own levels.
  Play fades in as audio returns and smooths short Spotify startup dropouts.

## Presets and outputs

Six built-ins (Flat, Bass Lift, Vocal Presence, Headphones, Loudness, Late
Night) plus saved presets. The preset menu saves, renames, deletes, imports and
exports; exports go to `~/.local/share/oureq/exports/`. Presets live in
`~/.local/share/oureq/presets/`, one JSON file each.

Each output keeps its own shape in `~/.local/share/oureq/profiles.json`, so the
Volt 1 and the built-in speakers do not have to share one curve. Choose
**Output** in the card header to see connected devices and the selected output.
Choosing a device switches playback and loads its curve without changing
either device's volume or mute. An output without a saved curve starts flat.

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
| `R` | reset the shape |
| `Ctrl+Z`, `Ctrl+Shift+Z` | undo, redo |
| `?` | every shortcut, over the curve |
| `Escape` | close a menu, then fold |

## Run

    oureq --show              open the equalizer editor
    oureq --hide              fold the editor, keep the audio running
    oureq --volume 65         set the output's level to 65%
    oureq --volume-step -5    step it, measured against the live level
    oureq --mute-toggle       toggle the output's mute
    oureq --set-output SINK   select an output without changing its level
    oureq --source-eq ID off  bypass EQ for a source listed by --status
    oureq --band-kind 2 low_pass
    oureq --band-slope 2 48   set a pass filter's slope in dB/oct
    oureq --level -6          set the manual output trim in dB
    oureq --reverb 0.2 1.8 0.5
    oureq --solo 2 | off      audition one band
    oureq --limiter on | off
    oureq --analyze input | output
    oureq --media play-pause  control the active media source
    oureq --setup-spotify     connect Spotify with your own Soloist key
    oureq --bypass            flip bypass without opening the panel
    oureq --quit              stop and restore the output
    oureq --restore           put the output back after a run that was killed
    oureq --status            print the state the bar item reads
    oureq --bench [frames]    render the panel offscreen and print its frame cost
    oureq --headless          run the audio path with no panel

State lives in `~/.local/share/oureq/session.json`; the live status the bar item
reads is `$XDG_RUNTIME_DIR/oureq.state`, which includes `volume` and `muted`.

## The bar item

The installer puts `oureq.bar` in the native Omarchy Audio slot, not a second
bar button. The custom card owns the equalizer, master and playback controls;
the **Output** picker selects the playback device. Soloist supplies playback and current
track information without a resident Spotify GUI. Liked Songs uses the same
short-lived account backend and profile as Ouros's Spotify web application.

People and agents edit the same live settings. `oureq --status` includes
the complete EQ settings; these commands update the open card and saved
output profile without changing the physical master:

    oureq --band 4 1000 3 1   # band 4: 1 kHz, +3 dB, Q 1; keep its filter type
    oureq --level -2          # manual output trim, independent of master volume
    oureq --eq off
    oureq --limiter on

Band indices are 1–6. Invalid frequency, gain, Q or non-finite values are
rejected without changing the curve.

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

OurEQ remains the working equalizer and output master. The optional convolution
reverb in 1.9.0 is the first stage of OurMixer, sharing the same native PipeWire
path, limiter and per-output profiles.

## Build

Requirements are a Rust 2024 toolchain, Python 3, the `libpipewire-0.3`
development package, and the usual GPUI/Wayland build libraries.

    cargo build --locked --release
    cargo test --release
    python3 packaging/test_setup.py
    tools/package.sh          # native x86_64 or aarch64 archive + SHA-256

Run the native audio acceptance suites against a private PipeWire server when
the PipeWire, WirePlumber and D-Bus tools are installed:

    python3 tests/native_audio.py "$PWD/target/release/oureq"

`cargo test --release` covers DSP behavior, snapping, Q rules, pass slopes,
reverb, limiting, presets, per-output profiles, panel interactions, the mixer,
process lifetime and watchdog recovery against stand-in audio tools. The
`tests/native_*.py` suites exercise real PCM and control commands on a private
PipeWire server. `packaging/test_setup.py` covers one-click activation,
rollback and the stock-Audio restoration path.

## Layout

    src/main.rs        commands, control socket, watchdog, process lifetime
    src/shell.rs       layer-shell drop-down, wl_shm frames, pointer and keyboard
    src/paint.rs       the CPU rasteriser for egui's meshes
    src/ui.rs          the panel: layout, interaction, menus, snapshot
    src/theme.rs       the Omarchy palette and the shell typeface
    src/soloist.rs     Spotify Soloist: detection, linking and playback
    src/audio.rs       native PipeWire graph, sessions, mixer, profiles, recovery
    src/dsp/           biquads, cascade, limiter, reverb, RTA analyzer, presets
    src/linux.rs       Omarchy commands, control socket, watchdog, lifetime
    Bar.qml            the native Omarchy Audio replacement (repo root is the plugin)
    packaging/         activation, launcher, keys, Spotify transport and user service
    install.sh         one-step installer; uninstall.sh restores stock Audio
    tools/             preview, measurement, packaging

## License

OurEQ is MIT licensed (`LICENSE`). IBM Plex Sans is bundled under the SIL Open
Font License (`assets/`) for machines that have no fontconfig match.
