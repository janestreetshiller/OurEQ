# OurEQ design notes

## One mixer, one volume

The panel has exactly one volume: `VOL`. It is the output's level — the same
sink the system volume keys and the shell's indicator move. The device itself is
held at unity while the equalizer runs, and the mixer's level is written back to
the device when the equalizer stops, so starting, working and quitting never
change the loudness.

`TRIM` is not a second volume. It is the equalizer's output gain, the preamp a
boosted shape needs, and `AUTO` prints the cut auto gain is applying. They are
labelled apart and live apart.

## Cautious volume

The output must never be louder because of something the application did, and
must never jump. The rules, in order:

1. The physical device keeps its own level. The equalizer sink is a pass-through
   at unity; the panel's fader moves the device directly. The application never
   raises the device on its own, so stop, crash, unplug and a failed start are
   all level-neutral.
2. A device whose level cannot be read is not taken over at all.
3. Every change walks to its target in 2% steps. No single command moves the
   output by more than that.
4. Relative steps are measured against the live level, never a cached state.
5. The system keys move the pass-through; that change is moved onto the device
   once and the pass-through returns to unity, so the keys can only take the
   level down from where the fader left it.
6. A fader is grabbed, not jumped: a press away from the cap changes nothing
   until the pointer moves.
7. The mute follows the device; quitting never unmutes into sound.
8. The limiter and auto gain can only cut; the curve cannot clip itself.
9. There is one path and it follows the device: the sink, capture, playback,
   DSP and analyzer all use the output's own rate and channel count, so nothing
   is resampled by a constant the code picked. One `OutputFormat` carries it.
10. There is one mixer type and one fader walk. A level is read, walked,
    muted or put back to unity through `Mixer`; no call site invents its own
    steps or its own sink.

## Frame budget

The panel draws at 60 fps while open, on a deadline rather than on every
compositor event, and stops drawing when folded. The analyzer, the meter and
the fader caps are the reason; 30 fps reads as a stutter on a hi-dpi panel.

The frame is a hi-dpi buffer rasterised on the CPU. It is split into horizontal
bands across the available cores, opaque spans are written without blending,
triangles are filled by exact per-row spans, and the analyzer updates at ~43 Hz
over a long window. `oureq --bench` is the receipt on the machine that runs it.

## Squared chrome

Cards, menus, buttons, switches, fader caps and the bar mark are square. The
panel is part of the bar's chrome; it does not imitate a floating window and it
does not borrow the compositor's window rounding. One corner constant: zero.

## One type scale

Every string in the panel is set from five sizes:

| Size | Role |
| --- | --- |
| 9 px | uppercase section labels, axis numbers, safety flags |
| 10 px | menu metadata, status, help rows |
| 11 px | values, menu rows, device line |
| 12 px | the selected band's readout |
| 14 px | the product name |

No ad-hoc size is allowed outside that list. Spacing sits on a 4 px rhythm;
rows are 22, 24, 26 or 28 px.

## One place per value

A value is printed once, where it belongs:

- the selected band's frequency, gain and Q live on the readout line; a chip
  over another node prints that node's values while the pointer is on it, and a
  chip never prints the band the readout already carries;
- the preset's name appears in the preset row only — the sub line carries the
  output and the Spotify source, not a second copy of the preset;
- the limiter and clip flags live over the meter they describe;
- the auto-gain cut lives on the `AUTO` control that applies it.

Nothing overlaps: each row owns its rectangle, labels are truncated to their
own width, and hover feedback never draws a second copy of a printed value.

## Simplified values

Values are printed at the precision a person can use, not at the precision the
float happens to have: integer percent for volume, one decimal for dB, one
decimal for Q and for a peak's width in octaves, one decimal for kilohertz under
10 kHz and whole kilohertz above. Zero is printed as `0 dB`, not `+0.0 dB`.

## One status line, not tips

Anything that explains a control — a node's frequency, gain, Q and width, the
level under the pointer, a preset's device, a shortcut — belongs on the readout
line above the band strip, or on the node chip while another node is under the
pointer. It falls back to the selected band. No floating tips, no info cards, no
boxes that open to explain a control. The panel stays quiet: graph, mixer, one
line of type.
