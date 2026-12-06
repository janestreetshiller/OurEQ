# OurEQ design notes

## One mixer, one volume

Omarchy Audio shows one master volume: the selected output's own level and
mute. Its fader, wheel, keys and CLI go through the OurEQ mixer. The EQ path
stays at unity; no device level is saved back on exit.

Each playback application has exactly one route to that output. Excluded
applications skip the EQ but still use the same master and platform speaker
protection. Capture and playback endpoints are explicitly pinned: the
speaker monitor is never an input to OurEQ.
Microphone capture is outside the playback path. After a bridge stall,
the EQ drops queued complete capture blocks, emits silence, then fades
back in, rather than playing the old burst. It does not change the
platform's speaker protection or ask the drawing thread for audio.

`TRIM` is manual EQ output gain, separate from the physical master volume.
Band boosts never trigger a static output cut. `LIMIT` is a working on/off
control for protection against actual rendered overloads.

## Cautious volume

The application never raises the physical master gain on its own. Requested
EQ boosts are intentional and must not be canceled by automatic normalization:

1. The physical device keeps its own level. The equalizer sink is a pass-through
   at unity; the panel's fader moves the device directly. The application never
   raises the device on its own, so stop, crash, unplug and a failed start are
   all level-neutral.
2. A device whose level cannot be read is not taken over at all.
3. Every change walks to its target in 2% steps. No single command moves the
   output by more than that.
4. Relative steps are measured against the live level, never a cached state.
5. System keys and the shell's output slider both delegate to OurEQ. They do
   not adjust EQ input gain or maintain an independent volume value.
6. A fader is grabbed, not jumped: a press away from the cap changes nothing
   until the pointer moves.
7. The mute follows the device; quitting never unmutes into sound.
8. The optional limiter catches actual overloads; it never anticipates them by cutting a requested curve.
9. The EQ path follows the chosen device. The sink, capture, playback, DSP
   and analyzer use the output's rate and channel count; one `OutputFormat`
   carries it.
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

The Date widget is the reference: fontconfig `monospace`, with the shell's
theme and user `[font]` tokens. At the owner's current 14 px base:

| Token | Size | Role |
| --- | --- | --- |
| caption | 12 px | axes, section labels |
| body-small | 13 px | metadata, status |
| body | 14 px | values, menus |
| subtitle | 15 px | band controls |
| title | 16 px | product name |

The 520×596 reference composition and pointer mapping scale with the font base.
Per-token overrides retain the shell's exact rounded sizes. Spacing stays on a
4 px rhythm; larger type receives larger controls, not clipped old rectangles.

## One place per value

A value is printed once, where it belongs:

- the selected band's frequency, gain and Q live in its inspector, with the
  same band identity used by the graph and strip;
- the preset's name appears in the preset row only — the sub line carries the
  output and the Spotify source, not a second copy of the preset;
- the limiter and clip flags live over the meter they describe;
- manual output trim lives on its fader; limiter state lives on `LIMIT`.

Nothing overlaps: each row owns its rectangle, labels are truncated to their
own width, and hover feedback never draws a second copy of a printed value.

## Simplified values

Values are printed at the precision a person can use, not at the precision the
float happens to have: integer percent for volume, one decimal for dB, one
decimal for Q and for a peak's width in octaves, one decimal for kilohertz under
10 kHz and whole kilohertz above. Zero is printed as `0 dB`, not `+0.0 dB`.

## Quiet visual hierarchy

The selected filter gets visual emphasis on the graph; the analyzer remains
real measured audio. The inspector owns precision adjustments. Keep master
volume distinct from EQ trim. No extra meters, animated decoration or
competing copies of settings.

Four direct modes (Flat, Bass, Voice, Night) and five direct filter-type choices
replace routine menu navigation. The graph has six points. Static explanatory
captions are omitted; units and values remain in their controls.

The graph is a curated analyzer fixture: Mix, L/R and M/S views, a direct
IN/OUT tap and a measured correlation indicator. Channel power is never collapsed
by averaging stereo PCM. Every lane shares the same ISO frequency and dBFS axes;
view changes never write an audio setting. No invented beat or random animation.

The header belongs to OurEQ alone. Track and output share the existing subline;
the track's disclosure opens a dedicated playback popover, not a row of header
buttons. Transport and connection settings stay together there.
Player events arrive off the drawing thread. An accepted command is not an
observed playback change, so no optimistic play/pause state is drawn.

## OurMixer

OurMixer is the next product expansion: reverb, FX and broader auditory shaping
around the same output and master gain. This direction stays in the design notes,
not as roadmap copy or inactive controls in the working panel.
