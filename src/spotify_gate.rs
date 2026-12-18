//! Stop queued Soloist input without cutting native effect tails.

use crate::soloist::Transport;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;
use std::fs;
use std::io::BufReader;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

const DRAIN: Duration = Duration::from_millis(120);
const SETTLE: Duration = Duration::from_millis(400);
const MAX_HOLD: Duration = Duration::from_millis(750);
const RESTORE_RETRY: Duration = Duration::from_millis(40);

static RESUME_EPOCH: AtomicU64 = AtomicU64::new(0);

pub(crate) fn resumed() { RESUME_EPOCH.fetch_add(1, Ordering::Relaxed); }
pub(crate) fn resume_epoch() -> u64 { RESUME_EPOCH.load(Ordering::Relaxed) }

// A serial-scoped cut cannot mute a replacement filter after an output change.
static NATIVE_CUT: AtomicU64 = AtomicU64::new(0);

pub(crate) fn native_muted(serial: u64) -> bool {
    serial != 0 && NATIVE_CUT.load(Ordering::Relaxed) == serial
}

pub(crate) fn is_gated() -> bool {
    NATIVE_CUT.load(Ordering::Relaxed) != 0
}

#[derive(Clone, Copy, Deserialize, Serialize)]
struct Node {
    id: u32,
    serial: u64,
    cookie: u32,
    pid: u32,
    volume: f32,
    #[serde(default)]
    output: bool,
    #[serde(default)]
    native: bool,
}

fn journal() -> PathBuf {
    crate::audio::runtime_directory().join("oureq.spotify-gate")
}

fn pipewire(binary: &str) -> Command {
    let mut command = Command::new("timeout");
    command.args(["0.15s", binary]).stdin(Stdio::null());
    command
}

fn graph() -> Option<Vec<Value>> {
    let output = pipewire("pw-dump").output().ok()?;
    if !output.status.success() { return None; }
    serde_json::from_slice(&output.stdout).ok()
}

/// Keep discovery off the press. A cold or disconnected monitor falls back
/// to the same synchronous graph check.
pub(crate) struct Monitor {
    child: Child,
    reader: JoinHandle<()>,
    output: Arc<Mutex<Option<Node>>>,
}

impl Monitor {
    pub(crate) fn start(pid: u32) -> Option<Self> {
        let parent = std::process::id() as libc::pid_t;
        let mut command = Command::new("stdbuf");
        command.args(["-oL", "pw-dump", "--monitor", "--no-colors"])
            .stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null());
        // SAFETY: async-signal-safe calls, on the forked child before exec.
        unsafe { command.pre_exec(move || {
            if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            if libc::getppid() != parent {
                return Err(std::io::Error::from_raw_os_error(libc::ESRCH));
            }
            Ok(())
        }); }
        let mut child = command.spawn().ok()?;
        let stdout = child.stdout.take().expect("piped PipeWire monitor");
        let output = Arc::new(Mutex::new(None));
        let shared = Arc::clone(&output);
        let reader = thread::spawn(move || {
            let mut graph = BTreeMap::new();
            for batch in serde_json::Deserializer::from_reader(BufReader::new(stdout)).into_iter::<Vec<Value>>() {
                let Ok(batch) = batch else { break };
                for object in batch {
                    let Some(id) = object["id"].as_u64() else { continue };
                    if object["info"].is_null() {
                        graph.remove(&id);
                    } else if matches!(object["type"].as_str(), Some(
                        "PipeWire:Interface:Core" | "PipeWire:Interface:Client" | "PipeWire:Interface:Node"
                        | "PipeWire:Interface:Link"
                    )) {
                        graph.insert(id, object);
                    }
                }
                let objects: Vec<_> = graph.values().collect();
                let selected = find_node(&objects, Some(pid), None, false)
                    .and_then(|source| output_node(&objects, source));
                *shared.lock().unwrap() = selected;
            }
            *shared.lock().unwrap() = None;
        });
        Some(Self { child, reader, output })
    }

    pub(crate) fn closed(&self) -> bool { self.reader.is_finished() }

    fn output(&self) -> Option<Node> {
        self.output.try_lock().ok().and_then(|node| *node)
    }
}

impl Drop for Monitor {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn find_node(graph: &[impl std::borrow::Borrow<Value>], pid: Option<u32>, serial: Option<u64>, output: bool) -> Option<Node> {
    let graph = graph.iter().map(std::borrow::Borrow::borrow);
    let cookie = graph.clone().find(|item| item["type"] == "PipeWire:Interface:Core")?
        .pointer("/info/cookie")?.as_u64()?.try_into().ok()?;
    let name = if output { crate::audio::SPOTIFY_OUTPUT } else { "spotify" };
    let mut eligible = graph.clone().filter_map(|item| {
        let props = item.pointer("/info/props")?;
        let native = output && props["media.class"] == "Audio/Filter";
        if item["type"] != "PipeWire:Interface:Node" || props["node.name"] != name
            || (!native && props["media.class"] != "Stream/Output/Audio")
        { return None; }
        let object_serial = props["object.serial"].as_u64()?;
        if serial.is_some_and(|serial| serial != object_serial) { return None; }
        let client_pid = || graph.clone().find(|client| client["type"] == "PipeWire:Interface:Client"
            && client["id"] == props["client.id"])?
            .pointer("/info/props/pipewire.sec.pid")?.as_u64()?.try_into().ok();
        let pid_observed = if output && !native {
            if props["application.id"] != "md.ouros.oureq"
                || props["application.process.binary"] != "pacat" { return None; }
            props["application.process.id"].as_u64()?.try_into().ok()?
        } else {
            let owner = client_pid()?;
            if native && (props["application.id"] != "md.ouros.oureq" || owner != std::process::id()) {
                return None;
            }
            owner
        };
        if pid.is_some_and(|pid| pid != pid_observed) { return None; }
        let volume = if native { if native_muted(object_serial) { 0.0 } else { 1.0 } }
            else { item.pointer("/info/params/Props/0/volume")?.as_f64()? as f32 };
        if !volume.is_finite() || volume < 0.0 { return None; }
        Some(Node {
            id: item["id"].as_u64()?.try_into().ok()?,
            serial: object_serial,
            cookie, pid: pid_observed, volume, output, native,
        })
    });
    let node = eligible.next()?;
    eligible.next().is_none().then_some(node)
}

fn output_node(graph: &[impl std::borrow::Borrow<Value>], source: Node) -> Option<Node> {
    let objects = graph.iter().map(std::borrow::Borrow::borrow);
    let sink = objects.clone().find(|item| item["type"] == "PipeWire:Interface:Node"
        && item.pointer("/info/props/node.name").and_then(Value::as_str) == Some(crate::audio::SPOTIFY_SINK))?;
    let mut inputs = objects.filter(|item| item["type"] == "PipeWire:Interface:Link"
        && item.pointer("/info/input-node-id") == Some(&sink["id"]));
    let soloist = |link: &Value| link.pointer("/info/output-node-id").and_then(Value::as_u64) == Some(u64::from(source.id));
    // Never cut a mixed sink, even if an external client routed into this one.
    if !soloist(inputs.next()?) || !inputs.all(soloist) { return None; }
    find_node(graph, None, None, true)
}

pub(crate) fn source_serial() -> Option<u64> {
    let pid = crate::soloist::receiver_pid(&crate::soloist::data_directory())?;
    find_node(&graph()?, Some(pid), None, false).map(|node| node.serial)
}

fn ramp(node: Node, volume: f32) -> bool {
    if node.native {
        if volume == 0.0 {
            NATIVE_CUT.store(node.serial, Ordering::Relaxed);
        } else {
            let _ = NATIVE_CUT.compare_exchange(node.serial, 0, Ordering::Relaxed, Ordering::Relaxed);
        }
        return true;
    }
    // This is the adapter's scalar, independent of the user's channel gain
    // and mute. PipeWire applies the ramp within its audio processing.
    let fade_ms = if volume == 0.0 { 5 } else { 12 };
    let params = format!("{{ volume: {volume:.8}, volumeRampTime: {fade_ms} }}");
    pipewire("pw-cli").args(["set-param", &node.id.to_string(), "Props", &params])
        .stdout(Stdio::null()).stderr(Stdio::null()).status().is_ok_and(|status| status.success())
}

fn restore(path: &Path, node: Node, monitor: Option<&Monitor>) -> bool {
    if node.native {
        ramp(node, node.volume);
        let _ = fs::remove_file(path);
        return true;
    }
    let same_node = |current: Node| current.id == node.id && current.serial == node.serial
        && current.cookie == node.cookie && current.pid == node.pid;
    if monitor.and_then(Monitor::output).is_some_and(|current| {
        same_node(current) && current.volume == 0.0
    }) {
        if !ramp(node, node.volume) { return false; }
        let _ = fs::remove_file(path);
        return true;
    }
    let Some(graph) = graph() else { return false; };
    let Some(current) = find_node(&graph, Some(node.pid), Some(node.serial), node.output) else {
        let _ = fs::remove_file(path);
        return true;
    };
    // Never touch a reused ID, a restarted server, or a volume we no longer own.
    if same_node(current) && current.volume == 0.0 && !ramp(node, node.volume)
    { return false; }
    let _ = fs::remove_file(path);
    true
}

pub(crate) fn recover() {
    let path = journal();
    if let Ok(bytes) = fs::read(&path) && let Ok(node) = serde_json::from_slice::<Node>(&bytes) {
        restore(&path, node, None);
    }
}

pub(crate) struct Gate {
    node: Node,
    drain: Instant,
    settle: Instant,
    expires: Instant,
    retry: Option<Instant>,
    armed: bool,
}

impl Gate {
    pub(crate) fn pause(directory: &Path, monitor: Option<&Monitor>) -> Option<Self> {
        let path = journal();
        // If a previous restore could not reach PipeWire, do not overwrite it.
        if path.exists() { return None; }
        // Only gate our own post-sink output stage. Never mutate Soloist's input stream.
        let node = monitor
            .and_then(Monitor::output)
            .filter(|node| node.output && node.volume > 0.0)
            .or_else(|| {
                let pid = crate::soloist::receiver_pid(directory)?;
                let graph = graph()?;
                let source = find_node(&graph, Some(pid), None, false)?;
                output_node(&graph, source)
            })?;
        if !node.output || node.volume <= 0.0 { return None; }
        let temporary = path.with_file_name("oureq.spotify-gate.tmp");
        fs::write(&temporary, serde_json::to_vec(&node).ok()?).ok()?;
        fs::rename(&temporary, &path).ok()?;
        let now = Instant::now();
        if !ramp(node, 0.0) {
            restore(&path, node, None);
            return None;
        }
        Some(Self {
            node, drain: now + DRAIN, settle: now + SETTLE, expires: now + MAX_HOLD,
            retry: None, armed: true,
        })
    }

    pub(crate) fn deadline(&self, now: Instant, active: bool, playing: bool,
                           pending: Option<Transport>) -> Option<Instant> {
        if let Some(retry) = self.retry { return Some(retry); }
        if !active {
            Some(now)
        } else if playing && pending.is_none() {
            Some(if self.node.output { now.max(self.drain) } else { now })
        } else if pending.is_none() {
            // Keep queued source PCM blocked after Spotify confirms pause.
            // The native gate precedes effects so their existing tails decay.
            (!self.node.output).then_some(self.settle)
        } else {
            Some(self.expires)
        }
    }

    pub(crate) fn release(&mut self, now: Instant, monitor: Option<&Monitor>) -> bool {
        if restore(&journal(), self.node, monitor) {
            self.armed = false;
            true
        } else {
            self.retry = Some(now + RESTORE_RETRY);
            false
        }
    }
}

impl Drop for Gate {
    fn drop(&mut self) {
        if self.armed { restore(&journal(), self.node, None); }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_spotify_label_or_reused_client_id_cannot_gate_another_players_audio() {
        let mut nodes = vec![
            json!({"type":"PipeWire:Interface:Core","info":{"cookie":42}}),
            json!({"type":"PipeWire:Interface:Client","id":7,"info":{"props":{"pipewire.sec.pid":100}}}),
            json!({"type":"PipeWire:Interface:Node","id":10,"info":{"props":{
                "media.class":"Stream/Output/Audio","node.name":"spotify","client.id":7,"object.serial":111
            },"params":{"Props":[{"volume":0.8}]}}}),
        ];
        assert!(find_node(&nodes, Some(101), None, false).is_none());
        let actual = find_node(&nodes, Some(100), None, false).unwrap();
        assert_eq!((actual.id, actual.serial, actual.cookie, actual.volume), (10, 111, 42, 0.8));
        nodes.push(nodes[2].clone());
        assert!(find_node(&nodes, Some(100), None, false).is_none(), "ambiguity must not mute either stream");
    }

    #[test]
    fn output_cut_never_falls_back_to_soloist_input_stream() {
        let source = Node { id: 10, serial: 100, cookie: 42, pid: 7, volume: 1.0, output: false, native: false };
        let graph = vec![
            json!({"type":"PipeWire:Interface:Core","info":{"cookie":42}}),
            json!({"type":"PipeWire:Interface:Node","id":20,"info":{"props":{"node.name":"ouros_eq.spotify"}}}),
            json!({"type":"PipeWire:Interface:Link","info":{"input-node-id":20,"output-node-id":10}}),
        ];
        assert!(output_node(&graph, source).is_none(), "missing output filter must not gate Soloist input");
    }

    #[test]
    fn output_cut_requires_the_dedicated_sink_to_carry_only_soloist() {
        let source = Node { id: 10, serial: 100, cookie: 42, pid: 7, volume: 1.0, output: false, native: false };
        let mut graph = vec![
            json!({"type":"PipeWire:Interface:Core","info":{"cookie":42}}),
            json!({"type":"PipeWire:Interface:Node","id":20,"info":{"props":{"node.name":"ouros_eq.spotify"}}}),
            json!({"type":"PipeWire:Interface:Node","id":30,"info":{"props":{
                "media.class":"Stream/Output/Audio","node.name":"ouros_eq.spotify.output",
                "application.id":"md.ouros.oureq","application.process.binary":"pacat",
                "application.process.id":1,"object.serial":123
            },"params":{"Props":[{"volume":1.0}]}}}),
            json!({"type":"PipeWire:Interface:Link","info":{"input-node-id":20,"output-node-id":10}}),
        ];
        assert_eq!(output_node(&graph, source).map(|node| node.id), Some(30));
        graph.push(json!({"type":"PipeWire:Interface:Link","info":{"input-node-id":20,"output-node-id":40}}));
        assert!(output_node(&graph, source).is_none());
    }

    #[test]
    fn queued_output_stays_cut_until_playback_resumes_or_disconnects() {
        let now = Instant::now();
        let gate = Gate {
            node: Node { id: 0, serial: 0, cookie: 42, pid: 7, volume: 1.0, output: true, native: false },
            drain: now + DRAIN, settle: now + SETTLE, expires: now + MAX_HOLD,
            retry: None, armed: false,
        };
        assert_eq!(gate.deadline(now, true, true, Some(Transport::Pause)), Some(now + MAX_HOLD));
        assert_eq!(gate.deadline(now, true, false, None), None);
        assert_eq!(gate.deadline(now, true, false, Some(Transport::Play)), Some(now + MAX_HOLD));
        assert_eq!(gate.deadline(now, true, true, None), Some(now + DRAIN));
        assert_eq!(gate.deadline(now, false, false, None), Some(now));
    }
}
