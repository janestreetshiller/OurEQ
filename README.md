# OurEQ

A menu bar drop-down equalizer for this machine's output: ten nodes, an
analyzer, per-output presets, and the audio path owned by the application. One
Rust binary, `oureq`, and a three-fader mark in the Omarchy bar.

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
clamps the surface under it.

## Audio

The application installs a private sink (`ouros_eq`), moves the default output
onto it, and runs `parec` → DSP → `pacat` as children. The panel is only the
view: folding it leaves the equalizer running, and quitting puts the output back
where it found it.

- Ten nodes: low shelf, eight peaks, high shelf; any node can also be a low or
  high pass. Output trim, click-free bypass, per-node solo, A/B against the
  untouched signal, undo/redo, and drag-to-reorder bands.
- Auto gain watches the curve's largest lift and trims the output so a boosted
  shape cannot clip by itself; the applied cut is on the AUTO control.
- A limiter holds the output at full scale with instant attack and a slow
  release, and the panel says `LIM −x.x` while it is actually reducing.
- The peak meter holds a clip for a moment after it happens.
- The analyzer shows either side of the DSP (`IN` or `OUT`).
- The response curve, the analyzer and the audio all come from the same DSP
  (`src/dsp`), so what is drawn is what is heard.

Nothing is left behind when the process ends: quitting restores the output, a
`SIGTERM` restores it, and a hard kill is covered by a watchdog child that holds
the output until its parent's pipe closes. `--restore` cleans up after a machine
that lost power, and a launch recovers before it installs its own sink.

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

With the pointer: drag a node to move it (snapping to octave and third-octave
centres, 0 dB and half-decibel steps), drag the small handles either side for Q,
roll the wheel over a node for Q, double-click to reset it. The band rail below
the curve drags to reorder the nodes, and every node prints its values while the
pointer is on it.

## Presets and outputs

Six built-ins (Flat, Bass Lift, Vocal Presence, Headphones, Loudness, Late
Night) plus saved presets. The preset menu saves, renames, deletes, imports and
exports; exports go to `~/.local/share/oureq/exports/`. Presets live in
`~/.local/share/oureq/presets/`, one JSON file each.

Each output keeps its own shape in `~/.local/share/oureq/profiles.json`, so the
Volt 1 and the built-in speakers do not have to share one curve. The output
picker in the panel's `⋯` menu switches playback without dropping the equalizer
sink and loads that output's profile.

## Run

    oureq                     open the panel (takes the output while it runs)
    oureq --toggle [--at x,y,w,h,screen]
                              fold or unfold a running panel; with an anchor and
                              nothing running, start with it open under the bar
    oureq --hide              fold the panel, keep the audio running
    oureq --bypass            flip bypass without opening the panel
    oureq --quit              stop and restore the output
    oureq --restore           put the output back after a run that was killed
    oureq --status            print the state the bar item reads
    oureq --headless          run the audio path with no panel

State lives in `~/.local/share/oureq/session.json`; the live status the bar item
reads is `$XDG_RUNTIME_DIR/oureq.state`.

## The bar item

`plugin/oureq.bar/` is the Omarchy bar widget: three faders that dim when the
equalizer is bypassed or not running, light with the theme's foreground while it
shapes, and open the panel underneath themselves. Left click toggles the panel,
right click toggles bypass. Install it by copying the directory to
`~/.config/omarchy/plugins/` and enabling it (`omarchy plugin enable
oureq.bar --section right`).

## Look

The panel follows the running Omarchy theme: `colors.toml` and `shell.toml` from
`~/.local/state/omarchy/current/theme` supply the surface, accent, border and
text, Hyprland's `decoration:rounding` decides the corners (sharp on Omarchy's
default), and the shell's own typeface is used. The theme is re-read every time
the panel opens, so switching themes applies without a restart.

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
panel|shaped|presets|kinds|more|keys`) and then, on a private headless wlroots
compositor, captures it as a drop-down over a window and folded again.

    tools/measure.sh

plays a 1 kHz tone into the equalizer sink, captures what reaches a private
probe sink with the panel folded, and prints the level for a flat shape, a
+6 dB node, a −6 dB node and bypass. It puts the machine's output back when it
finishes.

`cargo test` covers the snapping grid, solo, bypass, auto gain, the limiter,
undo/redo, reordering, presets, per-output profiles, the panel's layout and
interactions (menu, drag, wheel, double-click, keys) and — against stand-in audio
tools, so no audio server is needed — quitting, `SIGKILL`, `--restore` and the
recovery that runs before a launch installs its sink.

## Layout

    src/main.rs        commands, control socket, watchdog, process lifetime
    src/shell.rs       layer-shell drop-down, wl_shm frames, pointer and keyboard
    src/paint.rs       the CPU rasteriser for egui's meshes
    src/ui.rs          the panel: layout, interaction, menus, snapshot
    src/theme.rs       the Omarchy theme as the panel uses it
    src/audio.rs       private sink, pipeline, sessions, profiles, recovery
    src/dsp/           biquads, cascade, limiter, analyzer, snapping, history
    plugin/oureq.bar/  the Omarchy bar widget
    tools/             preview and measurement

## License

IBM Plex Sans is bundled under the SIL Open Font License (`assets/`) for machines
that have no fontconfig match.
