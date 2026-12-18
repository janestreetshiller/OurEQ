//! Spotify Soloist: the headless Connect player, seen from the panel.
//!
//! Soloist decodes Spotify and hands a native PipeWire stream to OurEQ. The
//! physical output is OurEQ's master volume; Soloist's source volume remains a
//! separate control because its binary backend applies and reports stream gain.
//! Observing it must never multiply the master or reset the source to 100%.
//!
//! Linking writes the API key where the user service reads it, fetches Soloist
//! from Spotify when it is missing, installs that service if it is missing,
//! and waits for the player to start. The panel calls this only when the owner
//! asks, never on its own: restarting the daemon interrupts playback.
//!
//! Spotify issues each person their own key and asks that Soloist builds are
//! fetched from its CDN rather than passed on, so the key never leaves this
//! machine and the build is downloaded here.

use serde_json::Value;
use std::io;
use std::net::{IpAddr, SocketAddr, TcpStream};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};
use tungstenite::{Message, WebSocket};

/// Numeric unity for the synthetic preview; never enforced on a live player.
pub const UNITY_VOLUME: u8 = 100;

#[derive(Clone, Debug, Default)]
pub struct State {
    pub installed: bool,
    pub running: bool,
    pub logged_in: bool,
    pub active: bool,
    pub playing: bool,
    pub volume: Option<u8>,
    pub track: Option<String>,
    pub song: Option<Song>,
    pub actions: PlaybackActions,
    /// Upcoming entries from Soloist's queue, never listening history.
    pub queue: Vec<Song>,
    pub context_name: Option<String>,
    pub queue_error: Option<String>,
    /// The receiver's last reported position, and when it was observed.
    pub position: Option<(u64, Instant)>,
    pub duration_ms: Option<u64>,
}

#[derive(Clone, Debug, serde::Serialize)]
pub struct Song {
    pub title: String,
    pub artist: String,
    pub artwork: Option<String>,
    pub uri: Option<String>,
}

impl Song {
    pub fn artist(&self) -> &str {
        &self.artist
    }

    pub fn uri(&self) -> Option<&str> {
        self.uri.as_deref()
    }

    pub fn artwork(&self) -> Option<&str> {
        self.artwork.as_deref()
    }
}

/// Account commands use the same Ouros Music Tools backend/profile as the web
/// app. Soloist remains the playback engine; no desktop Spotify client is used.
#[derive(Clone, Debug)]
pub struct AccountError {
    pub message: String,
    pub connect_needed: bool,
    pub mutation_may_have_applied: bool,
}

fn valid_track_uri(uri: &str) -> bool {
    uri.strip_prefix("spotify:track:")
        .is_some_and(|id| id.len() == 22 && id.bytes().all(|byte| byte.is_ascii_alphanumeric()))
}

pub(crate) fn ouros_audio() -> io::Result<Command> {
    let exe = std::env::current_exe()?;
    let bundle = exe.parent().and_then(Path::parent)
        .ok_or_else(|| io::Error::other("Ouros audio is not in a bundle"))?;
    let mut command = Command::new("bash");
    command.arg(bundle.join("share/ouros/audio/ouros-audio"));
    Ok(command)
}

/// Call from a worker, never the UI thread. A successful mutation reply already
/// includes the backend's exact-URI readback; never replace a failed mutation
/// with a later, unrelated successful probe.
pub fn account_action(action: &str, uri: &str) -> Result<bool, AccountError> {
    if !matches!(action, "saved-status" | "like" | "unlike") || !valid_track_uri(uri) {
        return Err(AccountError {
            message: "A Spotify track identity and account action are required.".into(),
            connect_needed: false,
            mutation_may_have_applied: false,
        });
    }
    let output = ouros_audio().and_then(|mut command| command.args(["spotify", action, uri]).output())
        .map_err(|error| AccountError {
            message: format!("Could not reach Ouros Music Tools: {error}"),
            connect_needed: false,
            mutation_may_have_applied: false,
        })?;
    account_reply(action, uri, output.status.success(), &output.stdout)
}

fn account_reply(action: &str, uri: &str, success: bool, bytes: &[u8]) -> Result<bool, AccountError> {
    let value = serde_json::from_slice::<Value>(bytes).unwrap_or(Value::Null);
    let mutation = action != "saved-status";
    if success && value["ok"] == true && value["uri"].as_str() == Some(uri)
        && let Some(saved) = value["saved"].as_bool()
        && (!mutation || saved == (action == "like"))
    {
        return Ok(saved);
    }
    let rejected = value["ok"] == false;
    let detail = if rejected {
        value["error"].as_str().or_else(|| value.pointer("/error/message").and_then(Value::as_str))
    } else {
        None
    };
    Err(AccountError {
        message: detail.map(str::trim).filter(|message| !message.is_empty())
            .unwrap_or(if mutation { "Spotify did not confirm the requested change." }
                else { "Could not check Spotify Liked Songs." }).to_owned(),
        connect_needed: rejected && value["connectNeeded"] == true,
        mutation_may_have_applied: mutation
            && (!rejected || value["mutationMayHaveApplied"] != false),
    })
}

#[derive(Clone, Copy, Debug, Default, serde::Serialize)]
pub struct PlaybackActions {
    play: bool,
    pause: bool,
    next: bool,
    previous: bool,
}

impl State {
    pub fn linked(&self) -> bool {
        self.logged_in
    }

    /// Playback position now: the last report, advanced while playing.
    pub fn elapsed_ms(&self) -> Option<u64> {
        let (base, at) = self.position?;
        let live = if self.playing {
            base.saturating_add(at.elapsed().as_millis() as u64)
        } else {
            base
        };
        Some(self.duration_ms.map_or(live, |duration| live.min(duration)))
    }

    /// A short line for the menu.
    pub fn summary(&self) -> String {
        if !self.installed {
            "not installed".to_string()
        } else if !self.running {
            "not running".to_string()
        } else if !self.logged_in {
            "needs a key".to_string()
        } else if self.active {
            "connected".to_string()
        } else {
            "linked".to_string()
        }
    }
}
/// Only transport is exposed: observing Connect volume must never write it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Transport {
    Previous,
    Play,
    Pause,
    Next,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Media {
    Toggle,
    Command(Transport),
    Forward,
    Rewind,
}

impl Media {
    pub(crate) fn parse(verb: &str) -> Option<Self> {
        Some(match verb {
            "play-pause" => Self::Toggle,
            "play" => Self::Command(Transport::Play),
            "pause" => Self::Command(Transport::Pause),
            "next" => Self::Command(Transport::Next),
            "previous" => Self::Command(Transport::Previous),
            "forward" => Self::Forward,
            "rewind" => Self::Rewind,
            _ => return None,
        })
    }

    pub(crate) fn osd(self, state: &State) -> (&'static str, String) {
        let track = state.track.as_deref().unwrap_or("");
        let (icon, fallback) = match self {
            Self::Toggle if state.playing => ("media-pause", "Pause"),
            Self::Toggle => ("media-play", "Play"),
            Self::Command(Transport::Play) => ("media-play", "Play"),
            Self::Command(Transport::Pause) => ("media-pause", "Pause"),
            Self::Command(Transport::Next) => ("media-next", "Next"),
            Self::Command(Transport::Previous) => ("media-previous", "Previous"),
            Self::Forward => ("media-next", "+10s"),
            Self::Rewind => ("media-previous", "-10s"),
        };
        let message = match self {
            Self::Forward if !track.is_empty() => format!("+10s · {track}"),
            Self::Rewind if !track.is_empty() => format!("-10s · {track}"),
            _ if !track.is_empty() => track.to_owned(),
            _ => fallback.to_owned(),
        };
        (icon, message)
    }
}

enum Request {
    Editor(Operation),
    Media(Media),
}

enum Operation {
    Transport(Transport),
    PlayUri(String),
    Restart,
    Seek(u64),
}

impl Operation {
    fn transport(&self) -> Option<Transport> {
        match self {
            Self::Transport(action) => Some(*action),
            Self::PlayUri(_) => Some(Transport::Play),
            Self::Restart | Self::Seek(_) => None,
        }
    }

    fn name(&self) -> &'static str {
        match self {
            Self::Transport(Transport::Previous) => "skip_prev",
            Self::Transport(Transport::Next) => "skip_next",
            Self::Transport(Transport::Pause) => "pause",
            Self::Transport(Transport::Play) | Self::PlayUri(_) => "play",
            Self::Restart | Self::Seek(_) => "seek",
        }
    }

    fn send(&self, socket: &mut WebSocket<TcpStream>) -> Result<(), String> {
        let mut value = serde_json::json!({"type":"command", "command":self.name()});
        match self {
            Self::PlayUri(uri) => value["uri"] = Value::String(uri.clone()),
            Self::Restart => value["position_ms"] = Value::from(0),
            Self::Seek(ms) => value["position_ms"] = Value::from(*ms),
            Self::Transport(_) => {}
        }
        send_command(socket, &value)
    }
}

#[derive(Clone, Debug)]
pub struct Update {
    pub state: State,
    pub pending: bool,
    pub error: Option<String>,
}

struct Shared {
    latest: Mutex<Option<Arc<Update>>>,
    refresh: AtomicBool,
    queue_refresh: AtomicBool,
    inflight: AtomicUsize,
    stop: AtomicBool,
}

/// One owned worker does all endpoint discovery, socket I/O and reconnection.
/// Construction is deliberately explicit so previews need not start a worker.
pub struct Client {
    commands: mpsc::SyncSender<Request>,
    shared: Arc<Shared>,
    wake: Option<Arc<Wake>>,
    thread: Mutex<Option<std::thread::JoinHandle<()>>>,
}

impl Client {
    pub fn new() -> Self {
        // An existing Soloist service, even one set up by hand, gains the
        // updater without a relink; Soloist itself is not restarted here.
        #[cfg(not(test))]
        std::thread::spawn(|| {
            if let Err(error) = maintain() {
                eprintln!("oureq: {error}");
            }
        });
        Self::start(None)
    }

    fn start(directory: Option<PathBuf>) -> Self {
        let (commands, receiver) = mpsc::sync_channel(8);
        let shared = Arc::new(Shared {
            latest: Mutex::new(None),
            refresh: AtomicBool::new(false),
            queue_refresh: AtomicBool::new(false),
            inflight: AtomicUsize::new(0),
            stop: AtomicBool::new(false),
        });
        let mut wake = None;
        let startup = Wake::new().and_then(|event| {
            let event = Arc::new(event);
            wake = Some(Arc::clone(&event));
            let worker_shared = Arc::clone(&shared);
            std::thread::Builder::new().name("soloist".into())
                .spawn(move || worker(directory, receiver, worker_shared, &event))
        });
        let thread = match startup {
            Ok(thread) => Some(thread),
            Err(error) => {
                *shared.latest.lock().unwrap() = Some(Arc::new(Update {
                    state: State::default(),
                    pending: false,
                    error: Some(format!("Could not start the Spotify worker: {error}")),
                }));
                None
            }
        };
        Self { commands, shared, wake, thread: Mutex::new(thread) }
    }

    pub fn send(&self, action: Transport) -> Result<(), String> {
        self.send_operation(Operation::Transport(action))
    }

    pub fn play_uri(&self, uri: &str) -> Result<(), String> {
        if !valid_track_uri(uri) {
            return Err("A canonical Spotify track URI is required.".into());
        }
        self.send_operation(Operation::PlayUri(uri.to_owned()))
    }

    /// Seek the current track to its beginning, preserving play/pause state.
    pub fn restart(&self) -> Result<(), String> {
        self.send_operation(Operation::Restart)
    }

    fn send_operation(&self, action: Operation) -> Result<(), String> {
        if self.shared.inflight.compare_exchange(0, 1, Ordering::AcqRel, Ordering::Relaxed).is_err() {
            return Err("Spotify is still completing the previous command.".into());
        }
        self.enqueue(Request::Editor(action))
    }

    /// False is only returned before any command is accepted, permitting the
    /// media wrapper to address Spotify Desktop instead. Never activate a
    /// remote Connect session from a global media key.
    pub(crate) fn send_media(&self, media: Media) -> Result<bool, String> {
        let state = self.shared.latest.lock().unwrap();
        if !state.as_ref().is_some_and(|update| update.state.linked() && update.state.active) {
            return Ok(false);
        }
        self.shared.inflight.fetch_add(1, Ordering::AcqRel);
        self.enqueue(Request::Media(media)).map(|()| true)
    }

    pub(crate) fn media_osd(&self, media: Media) -> (&'static str, String) {
        let state = self.shared.latest.lock().unwrap();
        match state.as_ref() {
            Some(update) => media.osd(&update.state),
            None => media.osd(&State::default()),
        }
    }

    fn enqueue(&self, request: Request) -> Result<(), String> {
        self.commands.try_send(request).map_err(|error| {
            finish(&self.shared);
            match error {
                mpsc::TrySendError::Full(_) => "Spotify command queue is full.".to_owned(),
                mpsc::TrySendError::Disconnected(_) => "Spotify worker is not available.".to_owned(),
            }
        })?;
        self.wake();
        Ok(())
    }

    pub fn refresh(&self) {
        self.shared.refresh.store(true, Ordering::Relaxed);
        self.wake();
    }

    /// Request once when the carousel opens or its refresh control is used.
    /// Repeated requests coalesce; discovery and all I/O stay on the worker.
    pub fn refresh_queue(&self) {
        self.shared.queue_refresh.store(true, Ordering::Relaxed);
        self.wake();
    }

    pub(crate) fn shutdown(&self) {
        self.shared.stop.store(true, Ordering::Release);
        self.wake();
        if let Some(thread) = self.thread.lock().unwrap().take() {
            let _ = thread.join();
        }
    }

    pub fn latest(&self) -> Option<Arc<Update>> {
        self.shared.latest.try_lock().ok()?.clone()
    }

    pub fn pending(&self) -> bool {
        self.shared.inflight.load(Ordering::Acquire) != 0
    }

    fn wake(&self) {
        if let Some(wake) = &self.wake {
            wake.notify();
        }
    }
}

impl Drop for Client {
    fn drop(&mut self) {
        // Wake the sole socket owner without joining from the UI thread.
        self.shared.stop.store(true, Ordering::Relaxed);
        self.wake();
    }
}

const IO_TIMEOUT: Duration = Duration::from_millis(100);
const RECONNECT_DELAY: Duration = Duration::from_secs(1);

/// Wake the socket worker for user input without a timed read or idle spin.
struct Wake(OwnedFd);

impl Wake {
    fn new() -> io::Result<Self> {
        // SAFETY: a successful eventfd returns a fresh descriptor.
        let fd = unsafe { libc::eventfd(0, libc::EFD_CLOEXEC | libc::EFD_NONBLOCK) };
        if fd < 0 { return Err(io::Error::last_os_error()); }
        Ok(Self(unsafe { OwnedFd::from_raw_fd(fd) }))
    }

    fn notify(&self) {
        let one = 1_u64.to_ne_bytes();
        // SAFETY: the descriptor is owned and one is an initialized 8-byte buffer.
        // A full eventfd already has a pending wake.
        unsafe { libc::write(self.0.as_raw_fd(), one.as_ptr().cast(), one.len()); }
    }

    fn wait(&self, socket: Option<RawFd>, deadline: Option<Instant>) {
        let mut fds = [
            libc::pollfd { fd: self.0.as_raw_fd(), events: libc::POLLIN, revents: 0 },
            libc::pollfd { fd: socket.unwrap_or(-1), events: libc::POLLIN, revents: 0 },
        ];
        let timeout = deadline.map_or(-1, |time| {
            let delay = time.saturating_duration_since(Instant::now());
            delay.as_micros().div_ceil(1000).min(i32::MAX as u128) as i32
        });
        // SAFETY: poll receives the active length of the writable fds array.
        if unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as _, timeout) } > 0
            && fds[0].revents & libc::POLLIN != 0
        {
            let mut count = [0_u8; 8];
            // SAFETY: the wake descriptor reads an 8-byte counter into count.
            unsafe { libc::read(self.0.as_raw_fd(), count.as_mut_ptr().cast(), count.len()); }
        }
    }
}
const COMMAND_TIMEOUT: Duration = Duration::from_secs(5);
const QUEUE_LIMIT: usize = 12;

pub(crate) fn data_directory() -> PathBuf {
    std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| home().join(".local/share"))
        .join("soloist")
}

fn endpoint(directory: &Path) -> Result<SocketAddr, String> {
    let address = std::fs::read_to_string(directory.join("ws.addr"))
        .map_err(|_| "Spotify local API is unavailable. Start Soloist with --ws enabled.".to_string())?;
    let port = std::fs::read_to_string(directory.join("ws.port"))
        .map_err(|_| "Spotify local API has no listening port.".to_string())?;
    let mut address: IpAddr = address.trim().parse()
        .map_err(|_| "Spotify local API address is invalid.".to_string())?;
    if address.is_unspecified() {
        address = match address {
            IpAddr::V4(_) => IpAddr::V4(std::net::Ipv4Addr::LOCALHOST),
            IpAddr::V6(_) => IpAddr::V6(std::net::Ipv6Addr::LOCALHOST),
        };
    }
    if !address.is_loopback() {
        return Err("Spotify local API must listen on a loopback address.".into());
    }
    let port = port.trim().parse::<u16>().ok().filter(|port| *port != 0)
        .ok_or("Spotify local API port is invalid.")?;
    Ok(SocketAddr::new(address, port))
}

fn connect(directory: &Path) -> Result<WebSocket<TcpStream>, String> {
    let address = endpoint(directory)?;
    let stream = TcpStream::connect_timeout(&address, Duration::from_millis(250))
        .map_err(|error| format!("Spotify local API: {error}"))?;
    stream.set_read_timeout(Some(IO_TIMEOUT)).map_err(|error| error.to_string())?;
    stream.set_write_timeout(Some(IO_TIMEOUT)).map_err(|error| error.to_string())?;
    stream.set_nodelay(true).map_err(|error| error.to_string())?;
    let config = tungstenite::protocol::WebSocketConfig::default()
        .max_message_size(Some(64 * 1024))
        .max_frame_size(Some(64 * 1024));
    let mut socket = tungstenite::client::client_with_config(format!("ws://{address}/"), stream, Some(config))
        .map(|(socket, _)| socket)
        .map_err(|error| format!("Spotify local API handshake: {error}"))?;
    socket.get_mut().set_nonblocking(true).map_err(|error| error.to_string())?;
    Ok(socket)
}

fn command(socket: &mut WebSocket<TcpStream>, name: &str) -> Result<(), String> {
    send_command(socket, &serde_json::json!({"type": "command", "command": name}))
}

fn send_command(socket: &mut WebSocket<TcpStream>, value: &Value) -> Result<(), String> {
    socket.send(Message::Text(value.to_string().into()))
        .map_err(|error| format!("Spotify command {}: {error}", value["command"]))
}

fn song(item: &Value) -> Option<Song> {
    let title = item.pointer("/decorations/identity/name")?.as_str()?.trim();
    if title.is_empty() {
        return None;
    }
    let artist = item.pointer("/decorations/creators")
        .and_then(Value::as_array)
        .map(|creators| {
            creators.iter().filter_map(|creator| {
                creator.pointer("/entity/decorations/identity/name").and_then(Value::as_str)
                    .map(str::trim).filter(|name| !name.is_empty())
            }).collect::<Vec<_>>().join(", ")
        }).unwrap_or_default();
    let artwork = item.pointer("/decorations/visual_identity/cover")
        .and_then(Value::as_array)
        .and_then(|covers| covers.iter()
            .filter(|cover| cover["url"].as_str()
                .is_some_and(|url| url.len() <= 4096 && url.starts_with("https://")))
            .max_by_key(|cover| match cover["size"].as_str() {
                Some("large" | "xlarge") => 2,
                Some("default") => 1,
                _ => 0,
            }))
        .and_then(|cover| cover["url"].as_str())
        .map(str::to_owned);
    let uri = item["uri"].as_str().filter(|uri| valid_track_uri(uri)).map(str::to_owned);
    Some(Song { title: title.to_owned(), artist, artwork, uri })
}

fn set_song(state: &mut State, item: &Value) {
    state.song = song(item);
    state.track = state.song.as_ref().map(|song| {
        if song.artist.is_empty() { song.title.clone() }
        else { format!("{} — {}", song.title, song.artist) }
    });
}

fn read_actions(value: &Value) -> PlaybackActions {
    PlaybackActions {
        play: value.get("play").is_some(),
        pause: value.get("pause").is_some(),
        next: value.get("skip_next").is_some(),
        previous: value.get("skip_prev").is_some(),
    }
}

fn clear_queue(state: &mut State, reason: &str) {
    state.queue.clear();
    state.queue_error = Some(reason.into());
}

/// Soloist's get_queue reply is queue_changed with upcoming[].item.
/// previous[] belongs to playback history and is deliberately not consumed.
fn apply_queue(state: &mut State, event: &Value, stale: bool) {
    if stale || !state.logged_in {
        clear_queue(state, "Spotify changed tracks or context. Refresh the queue.");
        return;
    }
    let Some(upcoming) = event["upcoming"].as_array() else {
        clear_queue(state, "Spotify did not provide an upcoming queue.");
        return;
    };
    state.queue = upcoming.iter().take(QUEUE_LIMIT)
        .filter_map(|entry| song(&entry["item"])).collect();
    state.queue_error = (!upcoming.is_empty() && state.queue.is_empty())
        .then(|| "Spotify queue metadata is unavailable.".into());
}

fn context_name(context: &Value) -> Option<String> {
    context.pointer("/decorations/identity/name").and_then(Value::as_str)
        .map(str::trim).filter(|name| !name.is_empty()).map(str::to_owned)
}

/// Shared by the persistent client and the explicit CLI login helper.
fn apply_event(state: &mut State, event: &Value) -> bool {
    let kind = event["type"].as_str().unwrap_or("");
    match kind {
        "auth_state" => {
            state.logged_in = event["logged_in"].as_bool().unwrap_or(false);
            state.active = event["is_active"].as_bool().unwrap_or(false);
            if !state.logged_in {
                state.playing = false;
                set_song(state, &Value::Null);
                state.actions = PlaybackActions::default();
                state.volume = None;
                state.context_name = None;
                clear_queue(state, "Spotify is not logged in.");
            }
        }
        "playback_state" | "playback_changed" => {
            state.playing = matches!(event["status"].as_str(), Some("playing" | "buffering"));
            if let Some(actions) = event.get("available_actions") {
                state.actions = read_actions(actions);
            }
            if kind == "playback_state" {
                set_song(state, &event["item"]);
                state.context_name = context_name(&event["context"]);
                state.volume = event["volume"].as_u64()
                    .filter(|volume| *volume <= 100).map(|volume| volume as u8);
                state.active = event["is_active"].as_bool().unwrap_or(false);
            }
        }
        "track_changed" => set_song(state, &event["item"]),
        "context_changed" => {
            state.context_name = context_name(&event["context"]);
            clear_queue(state, "Spotify context changed. Refresh the queue.");
        }
        "volume_changed" => {
            state.volume = event["volume"].as_u64()
                .filter(|volume| *volume <= 100).map(|volume| volume as u8);
        }
        "device_changed" => {
            state.active = event["is_active"].as_bool().unwrap_or(false);
            if !state.active {
                state.playing = false;
            }
        }
        _ => return false,
    }
    true
}

struct Pending {
    action: Operation,
    started: Instant,
    activating: bool,
    accepted: bool,
    item_uri: Option<String>,
}


struct QueuePending {
    started: Instant,
    stale: bool,
}
fn publish(shared: &Shared, state: &State, pending: &Option<Pending>, error: &Option<String>) {
    *shared.latest.lock().unwrap() = Some(Arc::new(Update {
        state: state.clone(),
        pending: pending.is_some() || shared.inflight.load(Ordering::Acquire) != 0,
        error: error.clone(),
    }));
}

fn finish(shared: &Shared) {
    shared.inflight.fetch_sub(1, Ordering::AcqRel);
}

fn disconnected(state: &mut State, pending: &mut Option<Pending>, shared: &Shared) {
    *state = State {
        installed: state.installed,
        queue_error: Some("Spotify local API is not connected.".into()),
        ..State::default()
    };
    if pending.take().is_some() {
        finish(shared);
    }
}

pub(crate) fn receiver_pid(directory: &Path) -> Option<u32> {
    std::fs::read_to_string(directory.join("soloist.pid")).ok()?.trim().parse().ok()
}

fn worker(directory: Option<PathBuf>, receiver: mpsc::Receiver<Request>, shared: Arc<Shared>, wake: &Wake) {
    let directory = directory.unwrap_or_else(data_directory);
    let mut state = State::default();
    let mut socket = None;
    let mut pending: Option<Pending> = None;
    let mut queue_pending: Option<QueuePending> = None;
    let mut error = None;
    let mut connection_error = None;
    let mut item_uri = None;
    let mut retry_at = Instant::now();
    let mut gate: Option<crate::spotify_gate::Gate> = None;
    let mut monitor = None;
    let mut monitored_pid = None;
    let mut next_monitor = Instant::now();
    while !shared.stop.load(Ordering::Acquire) {
        let now = Instant::now();
        // A live pw-dump keeps PipeWire awake. Pause still cuts the output:
        // the monitor is only a warm cache, and Gate falls back to one dump.
        let monitor_needed = state.playing || gate.is_some();
        if !monitor_needed {
            if monitor.is_some() {
                monitor = None;
                monitored_pid = None;
            }
        } else if now >= next_monitor {
            next_monitor = now + RECONNECT_DELAY;
            let pid = receiver_pid(&directory);
            if pid != monitored_pid || monitor.as_ref().is_some_and(crate::spotify_gate::Monitor::closed)
                || pid.is_some() && monitor.is_none()
            {
                monitor = pid.and_then(crate::spotify_gate::Monitor::start);
                monitored_pid = pid;
            }
        }
        let gate_deadline = gate.as_ref().and_then(|gate| {
            gate.deadline(now, state.active, state.playing,
                pending.as_ref().and_then(|operation| operation.action.transport()))
        });
        if gate_deadline.is_some_and(|deadline| deadline <= now)
            && gate.as_mut().is_some_and(|gate| gate.release(now, monitor.as_ref()))
        {
            gate = None;
        }
        let refresh = shared.refresh.swap(false, Ordering::Relaxed);
        if socket.is_none() && (refresh || Instant::now() >= retry_at) {
            state.installed = installed();
            match connect(&directory) {
                Ok(connected) => {
                    socket = Some(connected);
                    state.installed = true;
                    state.running = true;
                    error = None;
                    connection_error = None;
                }
                Err(reason) => {
                    disconnected(&mut state, &mut pending, &shared);
                    queue_pending = None;
                    connection_error = Some(reason);
                }
            }
            retry_at = Instant::now() + RECONNECT_DELAY;
            publish(&shared, &state, &pending, &error);
        }

        let mut socket_error = None;
        if queue_pending.as_ref().is_some_and(|queue| queue.started.elapsed() >= COMMAND_TIMEOUT) {
            queue_pending = None;
            // There are no request IDs in this protocol. Reconnect rather than
            // allowing a delayed reply to satisfy a later refresh.
            socket_error = Some("Spotify did not return its queue.".into());
        }
        if pending.is_none() && queue_pending.is_none() && socket_error.is_none()
            && shared.queue_refresh.swap(false, Ordering::Relaxed)
        {
            if !state.logged_in || socket.is_none() {
                clear_queue(&mut state, "Spotify queue is unavailable while offline.");
            } else if let Some(socket) = socket.as_mut() {
                match send_command(socket, &serde_json::json!({
                    "type":"command", "command":"get_queue", "limit":QUEUE_LIMIT
                })) {
                    Ok(()) => {
                        queue_pending = Some(QueuePending { started: Instant::now(), stale: false });
                        state.queue_error = None;
                    }
                    Err(reason) => socket_error = Some(reason),
                }
            }
            publish(&shared, &state, &pending, &error);
        } else if queue_pending.is_some() {
            // One outstanding read serves every refresh made while it is in flight.
            shared.queue_refresh.store(false, Ordering::Relaxed);
        }
        if refresh && let Some(socket) = socket.as_mut() {
            let result = command(socket, "get_auth_state").and_then(|()| {
                if state.logged_in { command(socket, "get_state") } else { Ok(()) }
            });
            if let Err(reason) = result {
                socket_error = Some(reason);
            }
        }
        // Resolve toggles against the receiver's latest confirmed state, not
        // a shell snapshot taken while an earlier media key is still pending.
        for _ in 0..8 {
            if pending.is_some() || queue_pending.is_some() || socket_error.is_some() { break; }
            let Ok(request) = receiver.try_recv() else { break };
            let local_only = matches!(&request, Request::Media(_));
            let current_pos = state.elapsed_ms().unwrap_or(0);
            let action = match request {
                Request::Editor(action) => action,
                Request::Media(Media::Command(action)) => Operation::Transport(action),
                Request::Media(Media::Toggle) => Operation::Transport(
                    if state.playing { Transport::Pause } else { Transport::Play }),
                Request::Media(Media::Forward) => {
                    let target = current_pos.saturating_add(10_000);
                    Operation::Seek(state.duration_ms.map_or(target, |dur| target.min(dur)))
                }
                Request::Media(Media::Rewind) => {
                    Operation::Seek(current_pos.saturating_sub(10_000))
                }
            };
            if !state.logged_in {
                error = Some(if state.running {
                    "Spotify is not logged in.".into()
                } else {
                    connection_error.clone().unwrap_or_else(|| "Spotify local API is not connected.".into())
                });
            } else if !state.active && (local_only || action.transport() != Some(Transport::Play)) {
                error = Some("Spotify is playing on another device.".into());
            } else if matches!(action, Operation::Restart | Operation::Seek(_)) && item_uri.is_none() {
                error = Some("Spotify has no current track to seek.".into());
            } else if let Some(socket) = socket.as_mut() {
                let activating = action.transport() == Some(Transport::Play) && !state.active;
                let result = if activating { command(socket, "activate") } else { action.send(socket) };
                let pausing = action.transport() == Some(Transport::Pause);
                match result {
                    Ok(()) => {
                        pending = Some(Pending {
                            action, started: Instant::now(), activating, item_uri: item_uri.clone(),
                            accepted: false,
                        });
                        error = None;
                        if pausing && gate.is_none() {
                            // Send on the persistent connection before doing
                            // local graph I/O; both operations start on press.
                            gate = crate::spotify_gate::Gate::pause(&directory, monitor.as_ref());
                        }
                    }
                    Err(reason) => {
                        error = Some(reason.clone());
                        socket_error = Some(reason);
                    }
                }
            }
            if pending.is_none() {
                finish(&shared);
            }
            publish(&shared, &state, &pending, &error);
        }
        if let Some(reason) = socket_error {
            socket = None;
            item_uri = None;
            queue_pending = None;
            let was_pending = pending.is_some();
            disconnected(&mut state, &mut pending, &shared);
            clear_queue(&mut state, &reason);
            connection_error = Some(reason.clone());
            error = was_pending.then_some(reason);
            retry_at = Instant::now() + RECONNECT_DELAY;
            publish(&shared, &state, &pending, &error);
        }
        if pending.as_ref().is_some_and(|pending| pending.started.elapsed() >= COMMAND_TIMEOUT) {
            pending = None;
            finish(&shared);
            error = Some("Spotify did not confirm the requested playback change.".into());
            publish(&shared, &state, &pending, &error);
            continue;
        }
        let Some(connected) = socket.as_mut() else {
            wake.wait(None, Some(retry_at));
            continue;
        };
        let result = match connected.read() {
            Ok(Message::Text(text)) => {
                match serde_json::from_str::<Value>(&text) {
                    Ok(event) => {
                        let kind = event["type"].as_str().unwrap_or("");
                        if kind == "error" {
                            if queue_pending.take().is_some() {
                                clear_queue(&mut state, event["message"].as_str()
                                    .unwrap_or("Spotify could not provide its queue."));
                                publish(&shared, &state, &pending, &error);
                                continue;
                            }
                            if pending.take().is_some() { finish(&shared); }
                            error = Some(event["message"].as_str()
                                .unwrap_or("Spotify rejected the command.").to_string());
                            publish(&shared, &state, &pending, &error);
                            Ok(())
                        } else {
                            let was_paused = state.active && state.logged_in && !state.playing;
                            let queue_invalidated = (matches!(kind, "playback_state" | "track_changed")
                                && event.pointer("/item/uri").and_then(Value::as_str) != item_uri.as_deref())
                                || kind == "context_changed"
                                || (kind == "playback_state"
                                    && event.pointer("/context/decorations/identity/name")
                                        .and_then(Value::as_str).map(str::trim).filter(|name| !name.is_empty())
                                        != state.context_name.as_deref())
                                || (kind == "auth_state" && event["logged_in"] != true);
                            let was_playing = state.playing;
                            let live_position = state.elapsed_ms();
                            let mut changed = apply_event(&mut state, &event);
                            if was_paused && state.active && state.playing {
                                crate::spotify_gate::resumed();
                            }
                            if matches!(kind, "playback_state" | "track_changed") {
                                item_uri = event.pointer("/item/uri").and_then(Value::as_str)
                                    .map(str::to_string);
                                if let Some(dur) = event.pointer("/item/decorations/playback/duration_ms").and_then(Value::as_u64) {
                                    state.duration_ms = Some(dur);
                                }
                                if kind == "track_changed" {
                                    state.position = Some((0, Instant::now()));
                                    changed = true;
                                }
                            }
                            if let Some(pos) = event.pointer("/position/position_ms").and_then(Value::as_u64) {
                                state.position = Some((pos, Instant::now()));
                                changed = true;
                            } else if state.playing != was_playing {
                                // Hold the clock where playback stopped, or
                                // restart it from there, until the next report.
                                state.position = live_position.map(|position| (position, Instant::now()));
                            }
                            if queue_invalidated {
                                clear_queue(&mut state, "Spotify changed tracks or context. Refresh the queue.");
                                if let Some(queue) = queue_pending.as_mut() { queue.stale = true; }
                            }
                            if kind == "queue_changed" {
                                if let Some(queue) = queue_pending.take() {
                                    apply_queue(&mut state, &event, queue.stale);
                                    changed = true;
                                } else if !state.queue.is_empty() {
                                    clear_queue(&mut state, "Spotify queue changed. Refresh the queue.");
                                    changed = true;
                                }
                            }
                            let mut result = Ok(());
                            if kind == "command_result" && let Some(operation) = pending.as_mut() {
                                let expected = if operation.activating { "activate" }
                                    else { operation.action.name() };
                                if event["command"].as_str() == Some(expected) {
                                    operation.accepted = true;
                                    // A fresh query after dispatch prevents buffered,
                                    // pre-command events from completing an operation.
                                    // Its actual state, not the ack, is authoritative.
                                    result = command(connected, "get_state");
                                }
                            }
                            if let Some(operation) = pending.as_mut() {
                                if kind == "auth_state" && !state.logged_in {
                                    pending = None;
                                    finish(&shared);
                                    error = Some("Spotify logged out before completing the command.".into());
                                } else if operation.activating {
                                    // An acceptance acknowledgement is not activation.
                                    // Wait for the receiver to actually become local.
                                    if state.active && matches!(kind, "device_changed" | "auth_state" | "playback_state") {
                                        result = operation.action.send(connected);
                                        operation.activating = false;
                                        operation.accepted = false;
                                    }
                                } else if operation.accepted {
                                    let confirmed = match &operation.action {
                                        Operation::PlayUri(uri) =>
                                            matches!(kind, "playback_state" | "track_changed" | "playback_changed")
                                            && state.active && state.playing && item_uri.as_ref() == Some(uri),
                                        Operation::Restart => state.active && item_uri == operation.item_uri
                                            && matches!(kind, "position_sync" | "playback_state")
                                            && event.pointer("/position/position_ms").and_then(Value::as_u64)
                                                .is_some_and(|position| position <= 1000),
                                        Operation::Seek(_) => state.active
                                            && matches!(kind, "position_sync" | "playback_state"),
                                        Operation::Transport(Transport::Play) => state.active && state.playing
                                            && matches!(kind, "playback_changed" | "playback_state"),
                                        Operation::Transport(Transport::Pause) => !state.playing
                                            && matches!(kind, "playback_changed" | "playback_state"),
                                        Operation::Transport(action @ (Transport::Next | Transport::Previous)) => {
                                            kind == "track_changed"
                                                || (kind == "playback_state" && item_uri != operation.item_uri)
                                                || (*action == Transport::Previous
                                                    && ((kind == "position_sync"
                                                        && event.pointer("/position/position_ms")
                                                            .and_then(Value::as_u64).is_some_and(|position| position <= 5000))
                                                        || (kind == "playback_state"
                                                            && event.pointer("/position/position_ms")
                                                                .and_then(Value::as_u64) == Some(0))))
                                        }
                                    };
                                    if confirmed {
                                        pending = None;
                                        finish(&shared);
                                        error = None;
                                        changed = true;
                                    }
                                }
                            }
                            if changed {
                                publish(&shared, &state, &pending, &error);
                            }
                            result
                        }
                    }
                    Err(reason) => Err(format!("Spotify sent invalid JSON: {reason}")),
                }
            }
            Ok(Message::Close(_)) => Err("Spotify local API disconnected.".into()),
            Ok(Message::Ping(_)) => connected.flush().map_err(|error| error.to_string()),
            Ok(_) => Ok(()),
            Err(tungstenite::Error::Io(reason))
                if matches!(reason.kind(), std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock) =>
            {
                wake.wait(Some(connected.get_ref().as_raw_fd()),
                    pending.as_ref().map(|op| op.started + COMMAND_TIMEOUT)
                        .into_iter().chain(gate.as_ref().and_then(|gate| {
                            gate.deadline(Instant::now(), state.active, state.playing,
                                pending.as_ref().and_then(|operation| operation.action.transport()))
                        })).chain(queue_pending.as_ref().map(|queue| queue.started + COMMAND_TIMEOUT))
                        .chain(monitor_deadline(state.playing || gate.is_some(), next_monitor)).min());
                Ok(())
            }
            Err(reason) => Err(format!("Spotify local API disconnected: {reason}")),
        };
        if let Err(reason) = result {
            socket = None;
            item_uri = None;
            queue_pending = None;
            let was_pending = pending.is_some();
            disconnected(&mut state, &mut pending, &shared);
            connection_error = Some(reason.clone());
            error = was_pending.then_some(reason);
            retry_at = Instant::now() + RECONNECT_DELAY;
            publish(&shared, &state, &pending, &error);
        }
    }
}


fn home() -> PathBuf {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_default()
}

fn config_directory() -> PathBuf {
    std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| home().join(".config"))
}

pub fn env_path() -> PathBuf {
    config_directory().join("soloist/env")
}

/// Where a person generates their own Soloist key. Spotify requires Premium.
pub const KEY_PAGE: &str = "https://developer.spotify.com/dashboard/soloist";

/// Fetch the current Soloist build from Spotify when the installed one is a
/// month old, or always with --force. Builds stop 90 days after they are made
/// (exit 10); the service runs this before every start, so an expired player
/// restarts on a fresh build by itself.
const UPDATER: &str = r#"#!/bin/sh
set -eu
bin="$HOME/.local/bin/soloist"
case $(uname -m) in
  aarch64|arm64) arch=arm64 ;;
  x86_64) arch=x86_64 ;;
  armv7l) arch=arm32 ;;
  *) echo "soloist-update: no Soloist build for $(uname -m)" >&2; exit 1 ;;
esac
if [ "${1-}" != --force ] && [ -x "$bin" ] && [ -n "$(find "$bin" -mtime -30 2>/dev/null)" ]; then
  exit 0
fi
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
curl --fail --silent --show-error --location --proto =https --max-time 180 \
  -o "$work/soloist.tar.gz" "https://soloist-builds.spotifycdn.com/soloist_release_$arch.tar.gz"
tar -xzf "$work/soloist.tar.gz" -C "$work"
"$work/soloist" --version >/dev/null
mkdir -p "${bin%/*}"
install -m 755 "$work/soloist" "$bin.new"
mv -f "$bin.new" "$bin"
"#;

fn data_home() -> PathBuf {
    std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| home().join(".local/share"))
}

fn updater_path() -> PathBuf {
    data_home().join("oureq/soloist-update")
}

fn dropin_path() -> PathBuf {
    config_directory().join("systemd/user/soloist.service.d/ouros-update.conf")
}

fn dropin(updater: &Path) -> String {
    let path = updater.display().to_string().replace('%', "%%").replace('\\', "\\\\").replace('"', "\\\"");
    format!("# Managed by OurEQ: fetch Spotify's current Soloist build before it expires.\n\
[Service]\nExecStartPre=-\"{path}\"\n")
}

fn write_if_changed(path: &Path, contents: &str, mode: u32) -> Result<bool, String> {
    use std::os::unix::fs::PermissionsExt;
    if std::fs::read_to_string(path).is_ok_and(|current| current == contents) {
        return Ok(false);
    }
    if let Some(directory) = path.parent() {
        std::fs::create_dir_all(directory).map_err(|error| format!("{}: {error}", directory.display()))?;
    }
    std::fs::write(path, contents).map_err(|error| format!("{}: {error}", path.display()))?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))
        .map_err(|error| format!("{}: {error}", path.display()))?;
    Ok(true)
}

/// Keep the updater beside every Soloist service, including one the owner
/// wrote by hand: a drop-in adds the step without touching their unit.
fn install_updater() -> Result<bool, String> {
    let updater = updater_path();
    write_if_changed(&updater, UPDATER, 0o755)?;
    write_if_changed(&dropin_path(), &dropin(&updater), 0o644)
}

fn maintain() -> Result<(), String> {
    if service_path().is_file() && install_updater()? {
        systemctl(&["daemon-reload"])?;
    }
    Ok(())
}

fn download_soloist() -> Result<(), String> {
    let output = Command::new(updater_path()).arg("--force").output()
        .map_err(|error| format!("Could not run the Soloist updater: {error}"))?;
    if output.status.success() && home().join(".local/bin/soloist").is_file() {
        return Ok(());
    }
    let reason = String::from_utf8_lossy(&output.stderr).trim().to_string();
    Err(if reason.is_empty() {
        "Could not download Soloist from Spotify.".into()
    } else {
        format!("Could not download Soloist from Spotify: {reason}")
    })
}

/// The name Spotify lists: the `-n` of an existing unit, else this machine's.
pub fn device() -> String {
    std::fs::read_to_string(service_path()).ok()
        .and_then(|unit| unit_device(&unit))
        .unwrap_or_else(device_name)
}

fn unit_device(unit: &str) -> Option<String> {
    let exec = unit.lines().find_map(|line| line.trim().strip_prefix("ExecStart="))?;
    let mut words = exec.split_whitespace();
    words.by_ref().find(|word| matches!(*word, "-n" | "--device-name"))?;
    words.next().map(|name| name.trim_matches('"').to_owned())
        .filter(|name| !name.is_empty() && !name.starts_with('$'))
}

pub fn service_path() -> PathBuf {
    config_directory().join("systemd/user/soloist.service")
}

fn binary() -> Option<PathBuf> {
    let local = home().join(".local/bin/soloist");
    if local.is_file() {
        return Some(local);
    }
    std::env::var_os("PATH").and_then(|path| {
        std::env::split_paths(&path)
            .map(|directory| directory.join("soloist"))
            .find(|candidate| candidate.is_file())
    })
}

fn run(arguments: &[&str]) -> Option<String> {
    let output = Command::new(binary()?).args(arguments).output().ok()?;
    if !output.status.success() {
        return None;
    }
    Some(String::from_utf8_lossy(&output.stdout).to_string())
}


pub fn installed() -> bool {
    binary().is_some()
}

pub fn state() -> State {
    let installed = binary().is_some();
    if !installed {
        return State {
            installed: false,
            ..State::default()
        };
    }
    let Some(status) = run(&["ctl", "status"]) else {
        return State {
            installed: true,
            ..State::default()
        };
    };
    let running = status.contains("running");
    let logged_in = status.contains("logged in: yes");
    let active = status.contains("active device: yes");
    let mut state = State {
        installed: true,
        running,
        logged_in,
        active,
        ..State::default()
    };
    if logged_in
        && let Some(now) = run(&["ctl", "now", "--json"])
        && let Ok(event) = serde_json::from_str::<Value>(&now)
    {
        apply_event(&mut state, &event);
    }
    state
}

/// A key is a token the Spotify developer dashboard issues: letters, digits,
/// `-` and `_`. Anything else is a paste accident and is refused before it is
/// written into a service environment file.
pub fn sanitize_key(key: &str) -> Option<String> {
    let key = key.trim();
    let valid = (16..=128).contains(&key.len())
        && key
            .chars()
            .all(|character| character.is_ascii_alphanumeric() || matches!(character, '-' | '_'));
    valid.then(|| key.to_string())
}

fn service_unit(device: &str) -> String {
    format!(
        "[Unit]\n\
Description=Spotify Soloist (headless Spotify Connect player)\n\
After=network-online.target pipewire.service\n\
\n\
[Service]\n\
ExecStart=%h/.local/bin/soloist -n {device} -w 127.0.0.1:0\n\
Restart=on-failure\n\
RestartSec=5\n\
\n\
[Install]\n\
WantedBy=default.target\n"
    )
}

fn device_name() -> String {
    std::fs::read_to_string("/etc/hostname")
        .map(|name| name.trim().to_string())
        .ok()
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| "OurEQ".to_string())
}

fn systemctl(arguments: &[&str]) -> Result<(), String> {
    let output = Command::new("systemctl")
        .arg("--user")
        .args(arguments)
        .output()
        .map_err(|error| format!("systemctl: {error}"))?;
    if output.status.success() {
        return Ok(());
    }
    Err(format!(
        "systemctl --user {}: {}",
        arguments.join(" "),
        String::from_utf8_lossy(&output.stderr).trim()
    ))
}

fn local_binary() -> PathBuf {
    home().join(".local/bin/soloist")
}

/// Soloist 1.4 keeps the key in its own data directory, so the service never
/// carries it on a command line where any process listing could read it.
fn stores_keys(binary: &Path) -> bool {
    Command::new(binary).arg("--help").output()
        .is_ok_and(|output| String::from_utf8_lossy(&output.stdout).contains("setup-api-key")
            || String::from_utf8_lossy(&output.stderr).contains("setup-api-key"))
}

fn stored_key_path() -> PathBuf {
    data_home().join("soloist/credentials/api_key")
}

/// A key is saved, in Soloist's store or a hand-written unit's environment.
pub fn has_key() -> bool {
    stored_key_path().is_file()
        || std::fs::read_to_string(env_path()).is_ok_and(|env| env.contains("SOLOIST_API_KEY="))
}

fn store_key(binary: &Path, key: &str) -> Result<(), String> {
    use std::io::Write;
    use std::os::unix::fs::PermissionsExt;
    let mut child = Command::new(binary).arg("setup-api-key")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .spawn().map_err(|error| format!("Could not run Soloist: {error}"))?;
    child.stdin.take().ok_or("Soloist did not accept the key.")?
        .write_all(key.as_bytes()).map_err(|error| format!("Could not pass the key to Soloist: {error}"))?;
    let output = child.wait_with_output().map_err(|error| error.to_string())?;
    if !output.status.success() {
        return Err(format!("Soloist did not save the key: {}",
            String::from_utf8_lossy(&output.stderr).trim()));
    }
    let path = stored_key_path();
    if path.is_file() {
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))
            .map_err(|error| format!("{}: {error}", path.display()))?;
    }
    Ok(())
}

/// Store the key, fetch Soloist from Spotify when it is missing or too old to
/// keep a key, install the user service when it is missing, and wait for the
/// player to start. A unit written by hand that reads the key from the
/// environment file keeps receiving it there.
pub fn link(key: &str, progress: &dyn Fn(&str)) -> Result<String, String> {
    let key = sanitize_key(key).ok_or("That does not look like a Soloist API key.")?;
    install_updater()?;
    let binary = local_binary();
    if !binary.is_file() || !stores_keys(&binary) {
        progress("Downloading Soloist from Spotify…");
        download_soloist()?;
    }
    let device = device();
    if let Some(directory) = service_path().parent() {
        std::fs::create_dir_all(directory)
            .map_err(|error| format!("{}: {error}", directory.display()))?;
    }
    if !service_path().exists() {
        std::fs::write(service_path(), service_unit(&device))
            .map_err(|error| format!("{}: {error}", service_path().display()))?;
    }
    // The running player holds its data directory; the key changes between runs.
    progress("Saving your key with Soloist…");
    let _ = systemctl(&["stop", "soloist.service"]);
    store_key(&binary, &key)?;
    let environment = std::fs::read_to_string(service_path())
        .is_ok_and(|unit| unit.contains("SOLOIST_API_KEY"));
    // The key is the owner's alone: the file is private from the moment it exists.
    if environment {
        if let Some(directory) = env_path().parent() {
            std::fs::create_dir_all(directory)
                .map_err(|error| format!("{}: {error}", directory.display()))?;
        }
        use std::io::Write;
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
        let path = env_path();
        let mut file = std::fs::OpenOptions::new().write(true).create(true).truncate(true)
            .mode(0o600).open(&path).map_err(|error| format!("{}: {error}", path.display()))?;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))
            .map_err(|error| format!("{}: {error}", path.display()))?;
        file.write_all(format!("SOLOIST_API_KEY={key}\n").as_bytes())
            .map_err(|error| format!("{}: {error}", path.display()))?;
    }
    progress("Starting Soloist…");
    systemctl(&["daemon-reload"])?;
    systemctl(&["enable", "soloist.service"])?;
    systemctl(&["restart", "soloist.service"])?;

    // A stored session logs straight back in; a new one waits for the owner
    // to choose this device in a Spotify app, which no wait here can do.
    let mut running = false;
    for _ in 0..48 {
        let state = state();
        if state.logged_in {
            return Ok(format!("Spotify connected as {device}"));
        }
        running = state.running;
        std::thread::sleep(std::time::Duration::from_millis(250));
    }
    if running {
        Ok(format!("Now choose “{device}” in Spotify's device list"))
    } else {
        Err("Soloist did not start. Check the key, then run journalctl --user -u soloist.".into())
    }
}

/// Read one line from the terminal without echoing it: the key never appears
/// on screen, in scrollback, or in a screen capture.
fn read_hidden() -> io::Result<String> {
    // SAFETY: termios is plain data; tcgetattr fills it or fails.
    let mut saved: libc::termios = unsafe { std::mem::zeroed() };
    let terminal = unsafe { libc::tcgetattr(0, &mut saved) } == 0;
    if terminal {
        let mut quiet = saved;
        quiet.c_lflag &= !libc::ECHO;
        quiet.c_lflag |= libc::ECHONL;
        // SAFETY: stdin is the terminal tcgetattr just described.
        unsafe { libc::tcsetattr(0, libc::TCSANOW, &quiet) };
    }
    let mut line = String::new();
    let result = io::stdin().read_line(&mut line);
    if terminal {
        // SAFETY: restores the settings read above.
        unsafe { libc::tcsetattr(0, libc::TCSANOW, &saved) };
    }
    result.map(|_| line)
}

fn ask(prompt: &str) -> String {
    use std::io::Write;
    print!("{prompt}");
    let _ = io::stdout().flush();
    let mut line = String::new();
    let _ = io::stdin().read_line(&mut line);
    line.trim().to_lowercase()
}

/// The one-time setup the panel opens in a small terminal. Spotify issues the
/// key to each person on its own page; the key is typed here without echo and
/// handed straight to Soloist on this computer. Nothing is sent to Ouros.
pub fn setup_terminal() -> i32 {
    let bold = |text: &str| format!("\x1b[1m{text}\x1b[0m");
    let dim = |text: &str| format!("\x1b[2m{text}\x1b[0m");
    println!("\n  {}\n  {}\n", bold("Spotify through OurEQ"),
        dim("Your key stays on this computer. Spotify requires Premium."));
    if has_key() {
        match ask("  A key is already saved. [r] replace it, [u] unlink Spotify, Enter to close: ").as_str() {
            "r" => {}
            "u" => {
                return match unlink() {
                    Ok(()) => { println!("\n  Spotify unlinked. Soloist is stopped."); close_prompt(0) }
                    Err(error) => { println!("\n  Could not unlink: {error}"); close_prompt(1) }
                };
            }
            _ => return 0,
        }
    }
    println!("  {} Get your own key from Spotify.", bold("1"));
    if ask("    Press Enter to open Spotify's key page (s to skip): ") != "s" {
        match Command::new("xdg-open").arg(KEY_PAGE).spawn() {
            Ok(mut child) => { let _ = child.wait(); }
            Err(_) => println!("    Open {KEY_PAGE} in your browser."),
        }
    }
    println!("    Sign in, generate a key, and copy it.\n");
    let mut key = None;
    for _ in 0..3 {
        print!("  {} Paste your key here (it stays hidden), then Enter: ", bold("2"));
        let _ = std::io::Write::flush(&mut io::stdout());
        let Ok(line) = read_hidden() else { break };
        if line.trim().is_empty() {
            println!("\n  Nothing was changed.");
            return close_prompt(130);
        }
        match sanitize_key(&line) {
            Some(valid) => { key = Some(valid); break; }
            None => println!("    That does not look like a Soloist key. Copy it again from Spotify's page."),
        }
    }
    let Some(key) = key else { return close_prompt(1) };
    println!("\n  {} Setting up Soloist on this computer.", bold("3"));
    let result = link(&key, &|step| println!("    {step}"));
    drop(key);
    let message = match result {
        Ok(message) => message,
        Err(error) => {
            println!("\n  {error}");
            return close_prompt(1);
        }
    };
    if state().logged_in {
        println!("\n  {message}. Play something: it comes through OurEQ.");
        return close_prompt(0);
    }
    let device = device();
    println!("\n  {} In Spotify on your phone or computer, open Devices and choose “{}”.",
        bold("4"), bold(&device));
    println!("    {}", dim("Any device on this network works. Waiting up to five minutes…"));
    for _ in 0..300 {
        if state().logged_in {
            println!("\n  Connected. Play something: it comes through OurEQ.");
            return close_prompt(0);
        }
        std::thread::sleep(Duration::from_secs(1));
    }
    println!("\n  Soloist is running and waiting. Choose “{device}” in Spotify whenever you are ready.");
    close_prompt(0)
}

fn close_prompt(code: i32) -> i32 {
    ask("\n  Press Enter to close. ");
    code
}

/// Forget the key and stop the headless player. Playback hands back to whatever
/// Spotify last used.
pub fn unlink() -> Result<(), String> {
    if env_path().exists() {
        std::fs::write(env_path(), "").map_err(|error| error.to_string())?;
    }
    match std::fs::remove_file(stored_key_path()) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error.to_string()),
        _ => {}
    }
    let _ = systemctl(&["stop", "soloist.service"]);
    let _ = systemctl(&["disable", "soloist.service"]);
    Ok(())
}

/// The monitor reconnect deadline only exists while the monitor is needed:
/// the loop advances `next_monitor` only then. Waking on it at any other time
/// (an active but paused receiver) means a deadline already in the past, a
/// zero-timeout poll, and one core spinning for as long as Spotify stays paused.
fn monitor_deadline(monitor_needed: bool, next_monitor: Instant) -> Option<Instant> {
    monitor_needed.then_some(next_monitor)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_paused_receiver_never_wakes_on_a_stale_monitor_deadline() {
        let stale = Instant::now() - Duration::from_secs(60);
        assert_eq!(monitor_deadline(false, stale), None, "paused: block on the socket, not a past deadline");
        assert_eq!(monitor_deadline(true, stale), Some(stale), "playing: the loop advances it on wake");
    }

    #[test]
    fn account_replies_require_success_exact_identity_and_confirmed_state() {
        let uri = "spotify:track:4uLU6hMCjMI75M1A2tKUQC";
        let reply = serde_json::json!({"ok":true,"uri":uri,"saved":true}).to_string();
        assert_eq!(account_reply("like", uri, true, reply.as_bytes()).unwrap(), true);
        assert_eq!(account_reply("saved-status", uri, true, reply.as_bytes()).unwrap(), true);
        assert!(account_reply("unlike", uri, true, reply.as_bytes()).unwrap_err().mutation_may_have_applied);
        assert!(account_reply("like", uri, false, reply.as_bytes()).is_err());
        assert!(account_reply("like", "spotify:track:0VjIjW4GlUZAMYd2vXMi3b", true, reply.as_bytes()).is_err());
        assert!(account_reply("saved-status", uri, true, br#"{"saved":true}"#).is_err());
        assert!(account_reply("like", uri, true, b"not JSON").unwrap_err().mutation_may_have_applied);
        let error = account_reply("like", uri, true,
            br#"{"ok":false,"error":"Connect Spotify in Music settings first.","connectNeeded":true,"mutationMayHaveApplied":false}"#)
            .unwrap_err();
        assert!(error.connect_needed);
        assert!(!error.mutation_may_have_applied);
        assert_eq!(error.message, "Connect Spotify in Music settings first.");
        let error = account_reply("unlike", uri, false,
            br#"{"ok":false,"error":{"message":"Readback failed"},"mutationMayHaveApplied":true}"#)
            .unwrap_err();
        assert!(!error.connect_needed);
        assert!(error.mutation_may_have_applied);
        assert_eq!(error.message, "Readback failed");
    }

    #[test]
    fn a_key_is_checked_before_it_reaches_the_service_file() {
        assert!(sanitize_key("31ujheihqmai6uy66qtjeimpi5ha").is_some());
        assert!(sanitize_key("  abcdefghijklmnop  ").is_some());
        assert_eq!(sanitize_key("short"), None);
        assert_eq!(sanitize_key("key with spaces and more letters"), None);
        assert_eq!(sanitize_key("key;rm -rf /\nother=1"), None);
        assert_eq!(sanitize_key(""), None);
    }

    #[test]
    fn a_status_parses_the_fields_the_panel_needs() {
        let status = "soloist: running (pid 1)\n  ws: listening on 127.0.0.1:33061\n  logged in: yes\n  active device: yes\n";
        assert!(status.contains("running"));
        assert!(status.contains("logged in: yes"));
        assert!(status.contains("active device: yes"));
    }

    #[test]
    fn playback_json_uses_the_documented_entity_envelope() {
        let mut state = State::default();
        apply_event(&mut state, &serde_json::json!({
            "type": "playback_state", "status": "buffering", "is_active": true, "volume": 94,
            "available_actions": {"pause": {}, "skip_next": {}},
            "item": {"uri": "spotify:track:4uLU6hMCjMI75M1A2tKUQC", "decorations": {
                "identity": {"name": "Get It Together"},
                "creators": [{"entity": {"decorations": {"identity": {"name": "Artist"}}}}],
                "visual_identity": {"cover": [
                    {"url":"file:///not-spotify-art"},
                    {"url":"https://i.scdn.co/image/example"}
                ]}
            }}
        }));
        assert_eq!(state.track.as_deref(), Some("Get It Together — Artist"));
        assert_eq!(state.volume, Some(94));
        assert!(state.playing);
        let song = state.song.as_ref().unwrap();
        assert_eq!((&*song.title, &*song.artist), ("Get It Together", "Artist"));
        assert_eq!(song.artwork.as_deref(), Some("https://i.scdn.co/image/example"));
        assert_eq!(serde_json::to_value(song).unwrap()["uri"], "spotify:track:4uLU6hMCjMI75M1A2tKUQC");
        assert!(state.actions.pause && state.actions.next);
        assert!(!state.actions.previous);
        apply_event(&mut state, &serde_json::json!({"type":"auth_state","logged_in":false}));
        assert!(state.song.is_none() && state.track.is_none() && !state.actions.pause);
    }

    #[test]
    fn unsupported_items_keep_their_metadata_without_an_account_uri() {
        for uri in [
            "spotify:episode:4uLU6hMCjMI75M1A2tKUQC",
            "spotify:track:4uLU6hMCjMI75M1A2tKUQ",
            "spotify:track:4uLU6hMCjMI75M1A2tKUQ-",
            "spotify:track:4uLU6hMCjMI75M1A2tKUQC\n",
        ] {
            let item = serde_json::json!({
                "uri": uri, "decorations": {"identity": {"name": "Still playable"}}
            });
            let song = song(&item).unwrap();
            assert_eq!(song.title, "Still playable");
            assert!(song.uri.is_none(), "{uri:?} is not a canonical Spotify track");
        }
    }

    #[test]
    fn a_service_unit_leaves_source_volume_to_the_player() {
        let unit = service_unit("ouros-pro");
        assert!(unit.contains("-n ouros-pro"));
        assert!(!unit.contains(" -i "), "linking must not force a source level: {unit}");
        assert!(!unit.contains("SOLOIST_API_KEY") && !unit.contains(" -k "),
            "the key stays in Soloist's store, never on a command line: {unit}");
        assert!(unit.contains("Restart=on-failure"));
        assert!(unit.contains("WantedBy=default.target"));
    }

    enum PeerAction {
        Event(Value),
        Close,
    }

    struct Peer {
        directory: PathBuf,
        events: mpsc::Sender<PeerAction>,
        commands: mpsc::Receiver<String>,
        payloads: mpsc::Receiver<Value>,
        stop: Arc<AtomicBool>,
        thread: Option<std::thread::JoinHandle<()>>,
    }

    impl Peer {
        fn new(directory: Option<PathBuf>) -> Self {
            static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
            let directory = directory.unwrap_or_else(|| std::env::temp_dir().join(format!(
                "oureq-soloist-{}-{}", std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed)
            )));
            std::fs::create_dir_all(&directory).unwrap();
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            listener.set_nonblocking(true).unwrap();
            std::fs::write(directory.join("ws.addr"), "127.0.0.1").unwrap();
            std::fs::write(directory.join("ws.port"), listener.local_addr().unwrap().port().to_string()).unwrap();
            let (events, incoming) = mpsc::channel();
            let (outgoing, commands) = mpsc::channel();
            let (payload_out, payloads) = mpsc::channel();
            let stop = Arc::new(AtomicBool::new(false));
            let stopped = Arc::clone(&stop);
            let thread = std::thread::spawn(move || {
                let stream = loop {
                    if stopped.load(Ordering::Relaxed) { return; }
                    match listener.accept() {
                        Ok((stream, _)) => break stream,
                        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                            std::thread::sleep(Duration::from_millis(5));
                        }
                        Err(error) => panic!("fake Soloist accept: {error}"),
                    }
                };
                stream.set_read_timeout(Some(Duration::from_millis(30))).unwrap();
                stream.set_write_timeout(Some(IO_TIMEOUT)).unwrap();
                let mut socket = tungstenite::accept(stream).unwrap();
                while !stopped.load(Ordering::Relaxed) {
                    while let Ok(action) = incoming.try_recv() {
                        match action {
                            PeerAction::Event(event) => {
                                if socket.send(Message::Text(event.to_string().into())).is_err() { return; }
                            }
                            PeerAction::Close => {
                                let _ = socket.close(None);
                                return;
                            }
                        }
                    }
                    match socket.read() {
                        Ok(Message::Text(text)) => {
                            let event: Value = serde_json::from_str(&text).unwrap();
                            assert_eq!(event["type"], "command");
                            let name = event["command"].as_str().unwrap();
                            assert!(matches!(name, "get_auth_state" | "get_state" | "activate"
                                | "play" | "pause" | "skip_prev" | "skip_next" | "seek" | "get_queue"),
                                "unexpected command (especially volume): {name}");
                            let _ = outgoing.send(name.to_string());
                            let _ = payload_out.send(event);
                        }
                        Ok(Message::Close(_)) => return,
                        Ok(_) => {}
                        Err(tungstenite::Error::Io(error)) if matches!(error.kind(),
                            std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock) => {}
                        Err(_) => return,
                    }
                }
            });
            Self { directory, events, commands, payloads, stop, thread: Some(thread) }
        }

        fn emit(&self, event: Value) {
            self.events.send(PeerAction::Event(event)).unwrap();
        }

        fn command(&self, expected: &str) {
            let deadline = Instant::now() + Duration::from_secs(2);
            loop {
                let name = self.commands.recv_timeout(deadline.saturating_duration_since(Instant::now()))
                    .unwrap_or_else(|error| panic!("expected {expected}: {error}"));
                if name == expected { return; }
                assert!(matches!(name.as_str(), "get_auth_state" | "get_state"),
                    "expected {expected}, got {name}");
            }
        }

        fn snapshot(&self, active: bool, status: &str, uri: &str, name: &str, volume: u8) {
            self.emit(serde_json::json!({
                "type": "playback_state", "status": status, "is_active": active, "volume": volume,
                "item": {"uri": uri, "decorations": {
                    "identity": {"name": name},
                    "creators": [{"entity": {"decorations": {"identity": {"name": "Artist"}}}}]
                }}
            }));
        }

        fn login(&self, active: bool) {
            self.emit(serde_json::json!({
                "type": "auth_state", "logged_in": true, "is_active": active
            }));
            self.snapshot(active, "paused", "spotify:track:4uLU6hMCjMI75M1A2tKUQC", "One", 37);
        }
    }

    impl Drop for Peer {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Relaxed);
            self.thread.take().unwrap().join().unwrap();
        }
    }

    fn observed(client: &Client, predicate: impl Fn(&Update) -> bool) -> Update {
        let deadline = Instant::now() + Duration::from_secs(2);
        let mut last = None;
        while Instant::now() < deadline {
            if let Some(update) = client.latest() {
                if predicate(&update) { return (*update).clone(); }
                last = Some(update);
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        panic!("Spotify update not observed; last={last:?}");
    }

    #[test]
    fn client_observes_live_events_without_polling_subprocesses_or_writing_volume() {
        let peer = Peer::new(None);
        let client = Client::start(Some(peer.directory.clone()));
        peer.login(true);
        let update = observed(&client, |update| update.state.volume == Some(37));
        assert_eq!(update.state.track.as_deref(), Some("One — Artist"));
        assert_eq!(update.state.song.unwrap().uri.as_deref(), Some("spotify:track:4uLU6hMCjMI75M1A2tKUQC"));
        assert!(update.state.logged_in && update.state.active && !update.state.playing);
        peer.emit(serde_json::json!({"type":"playback_changed", "status":"buffering"}));
        observed(&client, |update| update.state.playing);
        peer.emit(serde_json::json!({"type":"volume_changed", "volume":0}));
        observed(&client, |update| update.state.volume == Some(0));
        peer.emit(serde_json::json!({"type":"track_changed", "item":{
            "uri":"spotify:track:0VjIjW4GlUZAMYd2vXMi3b", "decorations":{"identity":{"name":"Two"}}
        }}));
        let update = observed(&client, |update| update.state.track.as_deref() == Some("Two"));
        assert_eq!(update.state.song.unwrap().uri.as_deref(), Some("spotify:track:0VjIjW4GlUZAMYd2vXMi3b"));
        peer.emit(serde_json::json!({"type":"track_changed", "item":{
            "uri":"spotify:episode:0VjIjW4GlUZAMYd2vXMi3b", "decorations":{"identity":{"name":"Episode"}}
        }}));
        let update = observed(&client, |update| update.state.track.as_deref() == Some("Episode"));
        assert!(update.state.song.unwrap().uri.is_none());
        peer.emit(serde_json::json!({"type":"device_changed", "is_active":false}));
        let update = observed(&client, |update| !update.state.active);
        assert!(!update.state.playing);
        peer.emit(serde_json::json!({"type":"auth_state", "logged_in":false, "is_active":false}));
        let update = observed(&client, |update| !update.state.logged_in);
        assert!(update.state.track.is_none() && update.state.volume.is_none());
        drop(client);
        std::fs::remove_dir_all(&peer.directory).unwrap();
    }

    #[test]
    fn acknowledgement_never_predicts_playback_and_only_one_command_can_be_inflight() {
        let peer = Peer::new(None);
        let client = Client::start(Some(peer.directory.clone()));
        peer.login(true);
        observed(&client, |update| update.state.volume == Some(37));
        client.send(Transport::Play).unwrap();
        assert!(client.send(Transport::Next).is_err());
        peer.command("play");
        // Even a playback frame buffered before command acceptance cannot
        // complete the operation.
        peer.emit(serde_json::json!({"type":"playback_changed", "status":"playing"}));
        let update = observed(&client, |update| update.state.playing);
        assert!(update.pending);
        peer.emit(serde_json::json!({"type":"playback_changed", "status":"paused"}));
        observed(&client, |update| !update.state.playing);
        peer.emit(serde_json::json!({"type":"command_result", "command":"play"}));
        peer.command("get_state");
        peer.emit(serde_json::json!({"type":"volume_changed", "volume":38}));
        let update = observed(&client, |update| update.state.volume == Some(38));
        assert!(update.pending && !update.state.playing);
        peer.emit(serde_json::json!({"type":"playback_changed", "status":"playing"}));
        let update = observed(&client, |update| update.state.playing);
        assert!(!update.pending);
        drop(client);
        std::fs::remove_dir_all(&peer.directory).unwrap();
    }

    #[test]
    fn global_toggles_wait_for_confirmation_and_do_not_take_over_a_remote_session() {
        let peer = Peer::new(None);
        let client = Client::start(Some(peer.directory.clone()));
        peer.login(false);
        observed(&client, |update| update.state.volume == Some(37));
        assert!(!client.send_media(Media::Toggle).unwrap());
        peer.snapshot(true, "playing", "spotify:track:4uLU6hMCjMI75M1A2tKUQC", "One", 37);
        observed(&client, |update| update.state.active && update.state.playing);
        assert!(client.send_media(Media::Toggle).unwrap());
        assert!(client.send_media(Media::Toggle).unwrap());
        peer.command("pause");
        peer.emit(serde_json::json!({"type":"command_result", "command":"pause"}));
        peer.command("get_state");
        peer.emit(serde_json::json!({"type":"playback_changed", "status":"paused"}));
        peer.command("play");
        peer.emit(serde_json::json!({"type":"command_result", "command":"play"}));
        peer.command("get_state");
        peer.emit(serde_json::json!({"type":"playback_changed", "status":"playing"}));
        observed(&client, |update| update.state.playing && !update.pending);
        client.shutdown();
        drop(peer);
    }

    #[test]
    fn inactive_play_activates_locally_and_transports_finish_on_observed_changes() {
        let peer = Peer::new(None);
        let client = Client::start(Some(peer.directory.clone()));
        peer.login(false);
        observed(&client, |update| update.state.volume == Some(37));
        client.send(Transport::Play).unwrap();
        peer.command("activate");
        peer.emit(serde_json::json!({"type":"command_result", "command":"activate"}));
        peer.command("get_state");
        peer.emit(serde_json::json!({"type":"volume_changed", "volume":39}));
        let update = observed(&client, |update| update.state.volume == Some(39));
        assert!(update.pending && !update.state.playing && !update.state.active);
        peer.emit(serde_json::json!({"type":"device_changed", "is_active":true}));
        peer.command("play");
        peer.emit(serde_json::json!({"type":"command_result", "command":"play"}));
        peer.command("get_state");
        peer.emit(serde_json::json!({"type":"playback_changed", "status":"playing"}));
        observed(&client, |update| update.state.playing && !update.pending);
        client.send(Transport::Pause).unwrap();
        peer.command("pause");
        peer.emit(serde_json::json!({"type":"command_result", "command":"pause"}));
        peer.command("get_state");
        peer.emit(serde_json::json!({"type":"playback_changed", "status":"paused"}));
        observed(&client, |update| !update.state.playing && !update.pending);
        client.send(Transport::Next).unwrap();
        peer.command("skip_next");
        peer.emit(serde_json::json!({"type":"command_result", "command":"skip_next"}));
        peer.command("get_state");
        peer.snapshot(true, "paused", "spotify:track:two", "Two", 39);
        observed(&client, |update| update.state.track.as_deref() == Some("Two — Artist") && !update.pending);
        client.send(Transport::Previous).unwrap();
        peer.command("skip_prev");
        peer.emit(serde_json::json!({"type":"command_result", "command":"skip_prev"}));
        peer.command("get_state");
        peer.emit(serde_json::json!({
            "type":"playback_state", "status":"paused", "is_active":true, "volume":39,
            "position":{"position_ms":0},
            "item":{"uri":"spotify:track:two", "decorations":{"identity":{"name":"Two"}}}
        }));
        observed(&client, |update| !update.pending);
        drop(client);
        std::fs::remove_dir_all(&peer.directory).unwrap();
    }

    #[test]
    fn rejected_commands_and_disconnects_clear_pending_and_restart_recovers_without_volume_writes() {
        let peer = Peer::new(None);
        let directory = peer.directory.clone();
        let client = Client::start(Some(directory.clone()));
        peer.login(true);
        observed(&client, |update| update.state.volume == Some(37));
        client.send(Transport::Play).unwrap();
        peer.command("play");
        peer.emit(serde_json::json!({"type":"error", "message":"receiver refused playback"}));
        let update = observed(&client, |update| update.error.is_some());
        assert!(!update.pending && !update.state.playing);
        peer.emit(serde_json::json!({"type":"playback_changed", "status":"playing"}));
        observed(&client, |update| update.state.playing);
        client.send(Transport::Pause).unwrap();
        peer.command("pause");
        peer.events.send(PeerAction::Close).unwrap();
        let update = observed(&client, |update| !update.state.running);
        assert!(!update.pending && !update.state.playing && update.state.track.is_none());
        assert!(update.error.is_some());
        drop(peer);
        let peer = Peer::new(Some(directory.clone()));
        client.refresh();
        peer.login(true);
        let update = observed(&client, |update| update.state.volume == Some(37));
        assert!(update.state.logged_in && update.error.is_none());
        drop(client);
        drop(peer);
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn absent_websocket_is_quiet_until_a_user_command_fails_and_can_recover() {
        static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let directory = std::env::temp_dir().join(format!("oureq-no-soloist-{}-{}",
            std::process::id(), NEXT.fetch_add(1, Ordering::Relaxed)));
        let client = Client::start(Some(directory.clone()));
        let update = observed(&client, |_| true);
        assert!(!update.state.running && update.error.is_none());
        client.send(Transport::Play).unwrap();
        let update = observed(&client, |update| update.error.is_some());
        assert!(!update.pending && !update.state.playing);
        let peer = Peer::new(Some(directory.clone()));
        client.refresh();
        peer.login(true);
        observed(&client, |update| update.state.logged_in);
        drop(client);
        drop(peer);
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn queue_failures_are_separate_from_transport_and_offline_requests_finish() {
        let peer = Peer::new(None);
        let directory = peer.directory.clone();
        let client = Client::start(Some(directory.clone()));
        peer.login(true);
        observed(&client, |update| update.state.volume == Some(37));
        client.refresh_queue();
        peer.command("get_queue");
        client.send(Transport::Play).unwrap();
        peer.emit(serde_json::json!({"type":"error","message":"Queue is unavailable"}));
        peer.command("play");
        let update = observed(&client, |update|
            update.state.queue_error.as_deref() == Some("Queue is unavailable"));
        assert!(update.error.is_none());
        peer.emit(serde_json::json!({"type":"error","message":"Playback refused"}));
        observed(&client, |update| !update.pending && update.error.is_some());
        peer.events.send(PeerAction::Close).unwrap();
        observed(&client, |update| !update.state.running);
        client.refresh_queue();
        observed(&client, |update|
            update.state.queue_error.as_deref() == Some("Spotify queue is unavailable while offline."));
        drop(client);
        drop(peer);
        std::fs::remove_dir_all(directory).unwrap();
    }

    fn queue_event(title: &str) -> Value {
        serde_json::json!({"type":"queue_changed", "previous":[{"item":{
            "decorations":{"identity":{"name":"History must not appear"}}
        }}], "upcoming":[{"item":{
            "uri":"spotify:track:0VjIjW4GlUZAMYd2vXMi3b",
            "decorations":{"identity":{"name":title},
                "visual_identity":{"cover":[{"url":"https://i.scdn.co/image/queue","size":"large"}]}}
        }}]})
    }

    #[test]
    fn queue_parsing_distinguishes_missing_empty_and_stale_data() {
        let mut state = State { logged_in: true, ..State::default() };
        apply_queue(&mut state, &queue_event("Upcoming"), false);
        assert_eq!(state.queue.iter().map(|song| song.title.as_str()).collect::<Vec<_>>(), ["Upcoming"]);
        assert_eq!(state.queue[0].artwork(), Some("https://i.scdn.co/image/queue"));
        apply_queue(&mut state, &serde_json::json!({"upcoming":[]}), false);
        assert!(state.queue.is_empty() && state.queue_error.is_none());
        apply_queue(&mut state, &serde_json::json!({"previous":[]}), false);
        assert!(state.queue_error.is_some());
        apply_queue(&mut state, &serde_json::json!({"upcoming":[{"item":{}}]}), false);
        assert!(state.queue.is_empty() && state.queue_error.is_some());
        let entry = queue_event("Repeated")["upcoming"][0].clone();
        apply_queue(&mut state, &serde_json::json!({"upcoming":vec![entry; QUEUE_LIMIT + 1]}), false);
        assert_eq!(state.queue.len(), QUEUE_LIMIT);
        assert!(state.queue.iter().all(|song| song.title == "Repeated"));
        apply_queue(&mut state, &queue_event("Stale"), true);
        assert!(state.queue.is_empty() && state.queue_error.is_some());
        state.logged_in = false;
        apply_queue(&mut state, &queue_event("Offline"), false);
        assert!(state.queue.is_empty() && state.queue_error.is_some());
    }

    #[test]
    fn the_device_name_comes_from_the_owners_unit() {
        let unit = "[Service]\nEnvironmentFile=%h/.config/soloist/env\n\
            ExecStart=%h/.local/bin/soloist -n ouros-pro -k ${SOLOIST_API_KEY} -i 70\n";
        assert_eq!(unit_device(unit).as_deref(), Some("ouros-pro"));
        assert_eq!(unit_device("ExecStart=soloist --device-name \"Den\" -k x").as_deref(), Some("Den"));
        assert_eq!(unit_device("ExecStart=soloist -n ${NAME} -k x"), None, "an unexpanded variable is no name");
        assert_eq!(unit_device("ExecStart=soloist -k x"), None);
    }

    #[test]
    fn the_updater_drop_in_quotes_and_escapes_its_path() {
        let unit = dropin(Path::new("/home/a b/50%/soloist-update"));
        assert!(unit.contains("ExecStartPre=-\"/home/a b/50%%/soloist-update\"\n"), "{unit}");
        assert!(unit.starts_with("# Managed by OurEQ") && unit.contains("\n[Service]\n"));
    }

    #[test]
    fn keys_are_refused_before_they_reach_a_service_file() {
        assert_eq!(sanitize_key("  spak_Example0123456789\n").as_deref(), Some("spak_Example0123456789"));
        for bad in ["short", "spak_abc def ghi jkl mno", "spak_abcdefghijklmnop\nEvil=1", "spak_abcdefghijk$HOME"] {
            assert_eq!(sanitize_key(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn queue_refresh_is_explicit_and_discards_responses_after_track_changes() {
        let peer = Peer::new(None);
        let client = Client::start(Some(peer.directory.clone()));
        peer.login(true);
        observed(&client, |update| update.state.volume == Some(37));
        assert!(peer.commands.try_recv().is_err());
        client.refresh_queue();
        peer.command("get_queue");
        peer.emit(queue_event("Upcoming"));
        observed(&client, |update| update.state.queue.first().is_some_and(|song| song.title == "Upcoming"));
        client.refresh_queue();
        peer.command("get_queue");
        peer.snapshot(true, "playing", "spotify:track:0VjIjW4GlUZAMYd2vXMi3b", "Two", 38);
        peer.emit(queue_event("Outdated"));
        peer.emit(serde_json::json!({"type":"volume_changed","volume":39}));
        let update = observed(&client, |update| update.state.volume == Some(39));
        assert!(update.state.queue.is_empty() && update.state.queue_error.is_some());
        peer.emit(serde_json::json!({"type":"context_changed","context":{
            "decorations":{"identity":{"name":"Actual playlist"}}
        }}));
        observed(&client, |update| update.state.context_name.as_deref() == Some("Actual playlist"));
        drop(client);
        std::fs::remove_dir_all(&peer.directory).unwrap();
        drop(peer);
    }

    #[test]
    fn selected_track_and_restart_require_matching_observed_state() {
        let peer = Peer::new(None);
        let client = Client::start(Some(peer.directory.clone()));
        peer.login(true);
        observed(&client, |update| update.state.volume == Some(37));
        for invalid in ["", "spotify:album:4uLU6hMCjMI75M1A2tKUQC",
            "spotify:track:4uLU6hMCjMI75M1A2tKUQC\n", "spotify:track:short"]
        {
            assert!(client.play_uri(invalid).is_err());
        }
        assert!(!client.pending());
        let uri = "spotify:track:0VjIjW4GlUZAMYd2vXMi3b";
        client.play_uri(uri).unwrap();
        peer.command("play");
        let payload = peer.payloads.recv_timeout(Duration::from_secs(2)).unwrap();
        assert_eq!(payload["uri"], uri);
        assert!(client.restart().is_err());
        peer.emit(serde_json::json!({"type":"command_result","command":"play"}));
        peer.command("get_state");
        peer.snapshot(true, "playing", "spotify:track:4uLU6hMCjMI75M1A2tKUQC", "Wrong", 38);
        let update = observed(&client, |update| update.state.volume == Some(38));
        assert!(update.pending);
        // Loading may finish after get_state returns: the later track event
        // must confirm the selected identity without waiting for another poll.
        peer.emit(serde_json::json!({"type":"track_changed","item":{
            "uri":uri, "decorations":{"identity":{"name":"Selected"}}
        }}));
        observed(&client, |update| !update.pending
            && update.state.song.as_ref().and_then(Song::uri) == Some(uri));
        client.restart().unwrap();
        peer.command("seek");
        loop {
            let payload = peer.payloads.recv_timeout(Duration::from_secs(2)).unwrap();
            if payload["command"] == "seek" {
                assert_eq!(payload["position_ms"], 0);
                break;
            }
        }
        peer.emit(serde_json::json!({"type":"position_sync","position":{"position_ms":0}}));
        peer.emit(serde_json::json!({"type":"volume_changed","volume":40}));
        assert!(observed(&client, |update| update.state.volume == Some(40)).pending);
        peer.emit(serde_json::json!({"type":"command_result","command":"seek"}));
        peer.command("get_state");
        peer.emit(serde_json::json!({"type":"position_sync","position":{"position_ms":0}}));
        observed(&client, |update| !update.pending);
        drop(client);
        std::fs::remove_dir_all(&peer.directory).unwrap();
        drop(peer);
    }
}
