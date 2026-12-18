//! The control socket accepts both legacy EOF requests and persistent framed clients.

use crate::audio;
use crate::controller::{Action, Controller, KeyPress, Reply, ResultReply, VolumeKey};
use crate::shell::{Anchor, Command, Control};
use crate::soloist::{Media, Transport};
use std::io::{self, BufRead, BufReader, Cursor, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

const MAX_CLIENTS: usize = 32;
const MAX_LINE: usize = 4096;
const READ_TICK: Duration = Duration::from_millis(25);
const SPECTRUM_TICK: Duration = Duration::from_millis(50);
const DEADLINE: Duration = Duration::from_secs(4);
const INVALID: &str = "Invalid audio control request.";

pub fn start(visual: Control, controller: Controller) -> io::Result<PathBuf> {
    let path = audio::control_socket_path();
    let _ = std::fs::remove_file(&path);
    let listener = UnixListener::bind(&path)?;
    std::thread::Builder::new().name("oureq-socket".into()).spawn(move || {
        let clients = Arc::new(AtomicUsize::new(0));
        for stream in listener.incoming().flatten() {
            if clients.fetch_add(1, Ordering::Relaxed) >= MAX_CLIENTS {
                clients.fetch_sub(1, Ordering::Relaxed);
                continue;
            }
            let slot = ClientSlot(Arc::clone(&clients));
            let visual = visual.clone();
            let controller = controller.clone();
            let _ = std::thread::Builder::new().name("oureq-client".into()).spawn(move || {
                let _slot = slot;
                let _ = client(stream, &visual, &controller);
            });
        }
    })?;
    Ok(path)
}

struct ClientSlot(Arc<AtomicUsize>);
impl Drop for ClientSlot {
    fn drop(&mut self) { self.0.fetch_sub(1, Ordering::Relaxed); }
}

struct Connection(Arc<AtomicBool>);
impl Drop for Connection {
    fn drop(&mut self) { self.0.store(false, Ordering::Release); }
}

fn client(stream: UnixStream, visual: &Control, controller: &Controller) -> io::Result<()> {
    stream.set_read_timeout(Some(Duration::from_secs(1)))?;
    stream.set_write_timeout(Some(Duration::from_secs(1)))?;
    let mut input = BufReader::new(stream);
    let mut line = Vec::new();
    let first = read_line(&mut input, &mut line)?;
    if first && line == b"stream\n" {
        input.get_ref().set_read_timeout(Some(READ_TICK))?;
        return framed(input, line, visual, controller);
    }
    if first && line == b"keys\n" {
        input.get_ref().set_read_timeout(None)?;
        return keys(input, line, controller);
    }
    if first {
        while read_line(&mut input, &mut line)? {}
    }
    if let Ok(message) = std::str::from_utf8(&line) {
        legacy(input.get_mut(), message.trim(), visual, controller)?;
    }
    Ok(())
}

/// Like read_until, but bounded, and any partial frame remains buffered on timeout.
fn read_line(input: &mut BufReader<UnixStream>, line: &mut Vec<u8>) -> io::Result<bool> {
    loop {
        let chunk = input.fill_buf()?;
        if chunk.is_empty() { return Ok(false); }
        let end = chunk.iter().position(|&byte| byte == b'\n');
        let length = end.map_or(chunk.len(), |index| index + 1);
        if line.len() + length > MAX_LINE {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "OurEQ request is too long."));
        }
        line.extend_from_slice(&chunk[..length]);
        input.consume(length);
        if end.is_some() { return Ok(true); }
    }
}

/// A single compositor pipe preserves edge order and owns its current hold.
/// No command waits for the mixer: release and EOF can withdraw a hold even
/// while the worker is inside an audio-server call.
fn keys(mut input: BufReader<UnixStream>, mut line: Vec<u8>, controller: &Controller) -> io::Result<()> {
    let mut held: Option<(VolumeKey, Connection)> = None;
    let mut pressed = [false; 2];
    loop {
        line.clear();
        if !read_line(&mut input, &mut line)? { return Ok(()); }
        let (down, key, index, step) = match line.as_slice() {
            b"press up\n" => (true, VolumeKey::Up, 0, 1),
            b"press down\n" => (true, VolumeKey::Down, 1, 1),
            b"press up 5\n" => (true, VolumeKey::Up, 0, 5),
            b"press down 5\n" => (true, VolumeKey::Down, 1, 5),
            b"release up\n" => (false, VolumeKey::Up, 0, 1),
            b"release down\n" => (false, VolumeKey::Down, 1, 1),
            b"mute\n" => {
                controller.send(Action::KeyMute, None).map_err(io::Error::other)?;
                continue;
            }
            _ => return Err(io::Error::new(io::ErrorKind::InvalidData, INVALID)),
        };
        if pressed[index] == down { continue; }
        pressed[index] = down;
        if down {
            drop(held.take()); // Withdraw the previous direction before the new tap.
            let lease = Connection(Arc::new(AtomicBool::new(true)));
            let action = Action::KeyPress(KeyPress {
                key, step, started: Instant::now(), held: Arc::clone(&lease.0),
            });
            controller.send(action, None).map_err(io::Error::other)?;
            held = Some((key, lease));
        } else if held.as_ref().is_some_and(|(active, _)| *active == key) {
            held = None;
        }
    }
}

fn framed(mut input: BufReader<UnixStream>, mut line: Vec<u8>, visual: &Control, controller: &Controller) -> io::Result<()> {
    let mut panel_open = None;
    let connected = Connection(Arc::new(AtomicBool::new(true)));
    let mut previous = None;
    let mut key_seen = controller.key_level().map(|(sequence, _)| sequence);
    let mut media_seen = controller.key_media().map(|(sequence, _)| sequence);
    let mut spectrum_due = None::<Instant>;
    let mut volume = None::<(u64, mpsc::Receiver<ResultReply>)>;
    line.clear();
    loop {
        let open = visual.open.load(Ordering::Relaxed);
        if panel_open != Some(open) {
            writeln!(input.get_mut(), "panel-open {}", u8::from(open))?;
            panel_open = Some(open);
        }
        if let Some((id, result)) = &volume {
            match result.try_recv() {
                Ok(result) => { write_frame(input.get_mut(), *id, result)?; volume = None; }
                Err(mpsc::TryRecvError::Disconnected) => volume = None,
                Err(mpsc::TryRecvError::Empty) => {}
            }
        }
        if let Some((sequence, level)) = controller.key_level() && key_seen != Some(sequence) {
            write_key_level(input.get_mut(), level)?;
            key_seen = Some(sequence);
        }
        if let Some((sequence, osd)) = controller.key_media() && media_seen != Some(sequence) {
            write_key_media(input.get_mut(), &osd)?;
            media_seen = Some(sequence);
        }
        let now = Instant::now();
        if spectrum_due.is_some_and(|due| now >= due) {
            if let Some(bands) = controller.frame.compact_spectrum(now) {
                write_spectrum(input.get_mut(), bands)?;
            }
            spectrum_due = Some(now + SPECTRUM_TICK);
        }
        match read_line(&mut input, &mut line) {
            Ok(true) => {}
            Ok(false) => return Ok(()),
            Err(error) if matches!(error.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut) => continue,
            Err(error) => return Err(error),
        }
        let Ok(frame) = std::str::from_utf8(&line) else { return Ok(()); };
        let (id, command) = fields(frame.trim());
        let Ok(id) = id.parse::<u64>() else { return Ok(()); };
        if previous.is_some_and(|previous| id <= previous) {
            write_frame(input.get_mut(), id, Err("Request IDs must increase.".into()))?;
        } else {
            previous = Some(id);
            let (verb, args) = fields(command);
            if verb == "show" || verb == "hide" {
                let result = match (verb, args) {
                    ("hide", "") => { visual.send(Command::Hide); Ok(None) }
                    ("show", "") => { visual.send(Command::Show(None)); Ok(None) }
                    ("show", args) => match args.strip_prefix("at=").and_then(Anchor::parse) {
                        Some(anchor) => { visual.send(Command::Show(Some(anchor))); Ok(None) }
                        None => Err(INVALID.into()),
                    },
                    _ => Err(INVALID.into()),
                };
                write_frame(input.get_mut(), id, result)?;
            } else if verb == "watch" {
                let result = match args {
                    "on" => { spectrum_due = Some(Instant::now()); Ok(None) }
                    "off" => { spectrum_due = None; Ok(None) }
                    _ => Err(INVALID.into()),
                };
                write_frame(input.get_mut(), id, result)?;
            } else if verb == "spotify" {
                let transport = match args {
                    "play" => Some(Transport::Play),
                    "pause" => Some(Transport::Pause),
                    "next" => Some(Transport::Next),
                    "previous" => Some(Transport::Previous),
                    _ => None,
                };
                let result = transport.ok_or_else(|| INVALID.into())
                    .and_then(|command| controller.spotify_command(command)).map(|()| None);
                write_frame(input.get_mut(), id, result)?;
            } else if let Some(action) = parse(verb, args) {
                let errors_only = matches!(action, Action::Volume(_));
                let (tx, rx) = mpsc::sync_channel(1);
                let reply = Reply { tx, errors_only, connected: Some(Arc::clone(&connected.0)) };
                match controller.send(action, Some(reply)) {
                    Ok(_) if errors_only => volume = Some((id, rx)),
                    Ok(_) => {
                        let result = wait_reply(&rx)?;
                        write_frame(input.get_mut(), id, result)?;
                    }
                    Err(error) => write_frame(input.get_mut(), id, Err(error))?,
                }
            } else {
                write_frame(input.get_mut(), id, Err(INVALID.into()))?;
            }
        }
        line.clear();
    }
}

fn wait_reply(result: &mpsc::Receiver<ResultReply>) -> io::Result<ResultReply> {
    result.recv_timeout(DEADLINE).map_err(|error| io::Error::other(error.to_string()))
}

fn write_frame(stream: &mut UnixStream, id: u64, result: ResultReply) -> io::Result<()> {
    match result {
        Ok(Some(level)) => writeln!(stream, "{id} ok {} {}", level.percent, u8::from(level.muted)),
        Ok(None) => writeln!(stream, "{id} ok"),
        Err(error) => writeln!(stream, "{id} error {}", error.split_whitespace().collect::<Vec<_>>().join(" ")),
    }
}

fn write_key_level(stream: &mut UnixStream, level: crate::controller::Level) -> io::Result<()> {
    writeln!(stream, "key-volume {} {}", level.percent, u8::from(level.muted))
}

fn write_key_media(stream: &mut UnixStream, osd: &crate::controller::MediaOsd) -> io::Result<()> {
    let clean = osd.message.split_whitespace().collect::<Vec<_>>().join(" ");
    writeln!(stream, "key-media {} {}", osd.icon, clean)
}

fn write_spectrum(stream: &mut UnixStream, bands: [u8; audio::COMPACT_BANDS]) -> io::Result<()> {
    let mut bytes = [0u8; b"spectrum\n".len() + 4 * audio::COMPACT_BANDS];
    let mut frame = Cursor::new(bytes.as_mut_slice());
    frame.write_all(b"spectrum")?;
    for band in bands { write!(frame, " {band}")?; }
    frame.write_all(b"\n")?;
    let length = frame.position() as usize;
    stream.write_all(&bytes[..length])
}

fn legacy(stream: &mut UnixStream, message: &str, visual: &Control, controller: &Controller) -> io::Result<()> {
    let (verb, args) = fields(message);
    let anchor = || args.strip_prefix("at=").and_then(Anchor::parse);
    match verb {
        "toggle" => visual.send(Command::Toggle(anchor())),
        "show" => visual.send(Command::Show(anchor())),
        "hide" => visual.send(Command::Hide),
        "quit" => controller.quit(),
        "status" => stream.write_all(audio::read_state().as_bytes())?,
        "media" => {
            let result = Media::parse(args).ok_or_else(|| INVALID.to_owned())
                .and_then(|command| {
                    let osd = controller.spotify.media_osd(command);
                    controller.spotify.send_media(command).map(|sent| sent.then_some(osd))
                });
            match result {
                Ok(Some((icon, message))) => {
                    controller.record_key_media(icon, message);
                    stream.write_all(b"ok")?;
                }
                Ok(None) => stream.write_all(b"inactive")?,
                Err(error) => write!(stream, "error {error}")?,
            }
        }
        "volume" => {
            if let Some(action) = parse(verb, args)
                && let Err(error) = controller.send(action, None)
            {
                write!(stream, "error {error}")?;
            }
        }
        "volume-step" | "set-output" | "source-eq" | "mute-toggle" | "band" | "band-kind" | "band-slope" | "solo" | "bypass" | "eq" | "level" | "reverb" | "limiter" | "analyze" => {
            let result = if let Some(action) = parse(verb, args) {
                let (tx, rx) = mpsc::sync_channel(1);
                match controller.send(action, Some(Reply { tx, errors_only: false, connected: None })) {
                    Ok(_) => wait_reply(&rx)?,
                    Err(error) => Err(error),
                }
            } else {
                Err(INVALID.into())
            };
            match result {
                Ok(Some(level)) if verb == "volume-step" => write!(stream, "ok {}", level.percent)?,
                Ok(_) => {
                    if verb == "bypass" && args.is_empty() { visual.send(Command::Hide); }
                    stream.write_all(b"ok")?;
                }
                Err(error) => write!(stream, "error {error}")?,
            }
        }
        _ => {}
    }
    Ok(())
}

fn fields(message: &str) -> (&str, &str) {
    message.split_once(' ').map_or((message, ""), |(verb, rest)| (verb, rest.trim()))
}

fn parse(verb: &str, args: &str) -> Option<Action> {
    match verb {
        "band" => {
            let mut values = args.split_whitespace();
            let index = values.next()?.parse::<usize>().ok()?.checked_sub(1)?;
            let freq = values.next()?.parse::<f32>().ok()?;
            let gain = values.next()?.parse::<f32>().ok()?;
            let q = values.next()?.parse::<f32>().ok()?;
            if values.next().is_some() { return None; }
            Some(Action::Band(index, freq, gain, q))
        }
        "band-kind" => {
            let mut values = args.split_whitespace();
            let index = values.next()?.parse::<usize>().ok()?.checked_sub(1)?;
            let kind = match values.next()? {
                "low_shelf" => crate::dsp::eq::BandKind::LowShelf,
                "peaking" => crate::dsp::eq::BandKind::Peaking,
                "high_shelf" => crate::dsp::eq::BandKind::HighShelf,
                "low_pass" => crate::dsp::eq::BandKind::LowPass,
                "high_pass" => crate::dsp::eq::BandKind::HighPass,
                _ => return None,
            };
            if values.next().is_some() { return None; }
            Some(Action::BandKind(index, kind))
        }
        "band-slope" => {
            let mut values = args.split_whitespace();
            let index = values.next()?.parse::<usize>().ok()?.checked_sub(1)?;
            let slope = values.next()?.parse::<u8>().ok()?;
            if values.next().is_some() { return None; }
            Some(Action::BandSlope(index, slope))
        }
        "solo" => Some(Action::Solo(if args == "off" {
            None
        } else {
            Some(args.parse::<usize>().ok()?.checked_sub(1)?)
        })),
        "eq" => Some(Action::Bypass(Some(match args {
            "on" => false, "off" => true, _ => return None,
        }))),
        "analyze" => Some(Action::Analyze(match args {
            "input" => crate::dsp::Analysis::Pre,
            "output" => crate::dsp::Analysis::Post,
            _ => return None,
        })),
        "level" => Some(Action::LevelDb(args.parse().ok()?)),
        "reverb" => {
            let mut values = args.split_whitespace();
            let mix = values.next()?.parse().ok()?;
            let decay_seconds = values.next()?.parse().ok()?;
            let tone = values.next()?.parse().ok()?;
            if values.next().is_some() { return None; }
            Some(Action::Reverb(crate::dsp::eq::ReverbSettings { mix, decay_seconds, tone }))
        }
        "limiter" => Some(Action::Limiter(match args {
            "on" => true, "off" => false, _ => return None,
        })),
        "volume" => Some(Action::Volume(args.parse::<u8>().ok()?.min(100))),
        "volume-step" => {
            let percent: f32 = args.parse().ok()?;
            percent.is_finite().then(|| Action::VolumeStep(percent.clamp(-100.0, 100.0)))
        }
        "set-output" if !args.is_empty() && !args.contains(char::is_whitespace) => Some(Action::Output(args.to_owned())),
        "source-eq" => {
            let (id, state) = fields(args);
            let enabled = match state { "on" => true, "off" => false, _ => return None };
            Some(Action::SourceEq(id.parse().ok()?, enabled))
        }
        "mute-toggle" if args.is_empty() => Some(Action::MuteToggle),
        "bypass" => Some(Action::Bypass(match args {
            "" => None,
            "on" => Some(true),
            "off" => Some(false),
            _ => return None,
        })),
        _ => None,
    }
}
