//! Native graph ownership and exact channel-by-channel link validation.

use serde_json::Value;
use std::ffi::{CStr, CString, c_char, c_void};
use std::ptr::NonNull;
use std::process::Command;
use std::thread;
use std::time::{Duration, Instant};

pub(crate) const MAX_CHANNELS: usize = 8;
pub(crate) type Process = unsafe extern "C" fn(*mut c_void, u32, u32, *const *const f32, *const *mut f32);

unsafe extern "C" {
    fn oureq_pw_filter_open(name: *const c_char, channels: *const *const c_char, count: u32,
        rate: u32, process: Process, data: *mut c_void, error: *mut c_char, error_size: usize) -> *mut c_void;
    fn oureq_pw_filter_alive(handle: *mut c_void) -> bool;
    fn oureq_pw_filter_activate(handle: *mut c_void) -> std::ffi::c_int;
    fn oureq_pw_filter_close(handle: *mut c_void);
}

pub(crate) struct Graph(Vec<Value>);

#[derive(Clone, Copy, Eq, PartialEq)]
struct Endpoints { out: u32, input: u32 }

impl Graph {
    pub(crate) fn read() -> Result<Self, String> {
        let output = Command::new("timeout").args(["0.8s", "pw-dump", "--no-colors"])
            .output().map_err(|error| format!("Could not inspect the PipeWire graph: {error}"))?;
        if !output.status.success() { return Err("The PipeWire graph did not respond.".into()); }
        serde_json::from_slice(&output.stdout).map(Self).map_err(|error| error.to_string())
    }

    fn node(&self, name: &str) -> Option<&Value> {
        let mut matches = self.0.iter().filter(|object| object["type"] == "PipeWire:Interface:Node"
            && object.pointer("/info/props/node.name").and_then(Value::as_str) == Some(name));
        let node = matches.next()?;
        matches.next().is_none().then_some(node)
    }

    fn ports(&self, node: u32, direction: &str) -> impl Iterator<Item = &Value> {
        self.0.iter().filter(move |port| port["type"] == "PipeWire:Interface:Port"
            && port["info"]["direction"] == direction
            && port.pointer("/info/props/node.id").and_then(number) == Some(u64::from(node)))
    }

    fn matching_port(&self, node: u32, direction: &str, channel: &str, monitor: bool) -> Option<u32> {
        let mut matching = self.ports(node, direction).filter(|port| {
            let props = &port["info"]["props"];
            props["audio.channel"] == channel && (!monitor || props["port.monitor"] == true)
        });
        let id = id(matching.next()?)?;
        matching.next().is_none().then_some(id)
    }

    pub(crate) fn channels(&self, target: &str, count: usize) -> Result<Vec<String>, String> {
        let target = self.node(target).and_then(id).ok_or("The PipeWire output did not appear.")?;
        let mut ports: Vec<_> = self.ports(target, "input").collect();
        ports.sort_unstable_by_key(|port| port.pointer("/info/props/port.id").and_then(number));
        let channels = ports.into_iter().map(|port| port.pointer("/info/props/audio.channel")
            .and_then(Value::as_str).map(str::to_owned)).collect::<Option<Vec<_>>>()
            .ok_or("The output did not publish a channel map.")?;
        if channels.len() != count || channels.is_empty() || channels.len() > MAX_CHANNELS
            || channels.iter().enumerate().any(|(i, channel)| channels[..i].contains(channel))
        {
            return Err("The PipeWire output has an unsupported channel map.".into());
        }
        Ok(channels)
    }

    fn links(&self, a: u32, b: u32, own: u32, channels: &[String]) -> Option<Vec<Endpoints>> {
        let mut desired = Vec::with_capacity(channels.len() * 2);
        for ch in channels {
            desired.push(Endpoints { out: self.matching_port(a, "output", ch, true)?,
                input: self.matching_port(own, "input", ch, false)? });
            desired.push(Endpoints { out: self.matching_port(own, "output", ch, false)?,
                input: self.matching_port(b, "input", ch, false)? });
        }
        Some(desired)
    }

    fn verified(&self, own: u32, desired: &[Endpoints], require_ready: bool) -> bool {
        let mut count = 0;
        let mut seen = [false; MAX_CHANNELS * 2];
        for object in &self.0 {
            let info = &object["info"];
            if object["type"] != "PipeWire:Interface:Link"
                || ![&info["input-node-id"], &info["output-node-id"]].into_iter()
                    .any(|node| number(node) == Some(u64::from(own)))
            { continue; }
            let Some(link) = number(&info["output-port-id"]).and_then(|out| Some(Endpoints {
                out: out.try_into().ok()?, input: number(&info["input-port-id"])?.try_into().ok()?,
            })) else { return false; };
            if !info["error"].is_null() || !match info["state"].as_str() {
                Some("paused" | "active") => true,
                Some("unlinked" | "init" | "negotiating" | "allocating") => !require_ready,
                _ => false,
            } { return false; }
            let Some(index) = desired.iter().position(|expected| *expected == link) else { return false; };
            if std::mem::replace(&mut seen[index], true) { return false; }
            count += 1;
        }
        count == desired.len()
    }
}

fn number(value: &Value) -> Option<u64> { value.as_u64().or_else(|| value.as_str()?.parse().ok()) }
fn id(object: &Value) -> Option<u32> { number(&object["id"])?.try_into().ok() }

struct Native(NonNull<c_void>);

impl Drop for Native {
    fn drop(&mut self) {
        // The native loop is quiescent when close returns, before callback data drops.
        unsafe { oureq_pw_filter_close(self.0.as_ptr()) };
    }
}

pub(crate) struct Filter<T> {
    native: Native,
    _data: Box<T>,
    node: u32,
    links: Vec<Endpoints>,
}

impl<T> Filter<T> {
    /// Safety: `process` must interpret callback `data` as `T`, must not unwind
    /// and must only access the pointer inside the callback.
    pub(crate) unsafe fn connect(name: &str, source: &str, target: &str, rate: u32,
        channels: &[String], mut data: Box<T>, process: Process,
        identify: impl FnOnce(u64),
    ) -> Result<Self, String> {
        let name_c = CString::new(name).map_err(|error| error.to_string())?;
        let labels = channels.iter().map(|channel| CString::new(channel.as_str()))
            .collect::<Result<Vec<_>, _>>().map_err(|error| error.to_string())?;
        let pointers: Vec<_> = labels.iter().map(|label| label.as_ptr()).collect();
        let mut error = [0 as c_char; 256];
        let native = unsafe { oureq_pw_filter_open(name_c.as_ptr(), pointers.as_ptr(),
            pointers.len() as u32, rate, process, (&mut *data as *mut T).cast(), error.as_mut_ptr(), error.len()) };
        let Some(native) = NonNull::new(native).map(Native) else {
            return Err(unsafe { CStr::from_ptr(error.as_ptr()) }.to_string_lossy().into_owned());
        };
        let graph = Graph::read()?;
        let object = graph.node(name).ok_or("The native equalizer node did not appear.")?;
        let node = id(object).ok_or("Missing equalizer node ID.")?;
        let serial = object.pointer("/info/props/object.serial").and_then(number).ok_or("Missing equalizer node serial.")?;
        let source = graph.node(source).and_then(id).ok_or("The private equalizer monitor did not appear.")?;
        let target = graph.node(target).and_then(id).ok_or("The selected PipeWire output disappeared.")?;
        let links = graph.links(source, target, node, channels).ok_or("Could not match the native equalizer's channels.")?;
        identify(serial);
        let filter = Self { native, _data: data, node, links };
        for link in &filter.links {
            let result = Command::new("timeout").args(["0.5s", "pw-link", "-P", "-w", &link.out.to_string(),
                &link.input.to_string()]).output().map_err(|error| error.to_string())?;
            if !result.status.success() {
                return Err(format!("Could not link the native equalizer: {}", String::from_utf8_lossy(&result.stderr).trim()));
            }
        }
        let mut deadline = Instant::now() + Duration::from_millis(500);
        let mut activated = false;
        loop {
            let graph = Graph::read()?;
            if activated && filter.healthy(&graph) { return Ok(filter); }
            if !activated && filter.alive() && graph.verified(filter.node, &filter.links, false) {
                // All endpoints must exist before callbacks consume audio. Inactive
                // nodes may not negotiate their links until activation.
                let result = unsafe { oureq_pw_filter_activate(filter.native.0.as_ptr()) };
                if result < 0 {
                    return Err(format!("Could not activate the native equalizer: {}",
                        std::io::Error::from_raw_os_error(-result)));
                }
                activated = true;
                deadline = Instant::now() + Duration::from_millis(500);
            }
            if Instant::now() >= deadline { return Err("The native equalizer did not establish both ends of its route.".into()); }
            thread::sleep(Duration::from_millis(15));
        }
    }

    pub(crate) fn alive(&self) -> bool { unsafe { oureq_pw_filter_alive(self.native.0.as_ptr()) } }
    pub(crate) fn healthy(&self, graph: &Graph) -> bool { self.alive() && graph.verified(self.node, &self.links, true) }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn link(out: u32, input: u32, own: u32, state: &str) -> Value {
        json!({"type": "PipeWire:Interface:Link", "info": {
            "output-node-id": own, "input-node-id": 20,
            "output-port-id": out, "input-port-id": input, "state": state,
        }})
    }

    #[test]
    fn duplicate_link_cannot_replace_a_missing_channel() {
        let desired = [Endpoints { out: 1, input: 2 }, Endpoints { out: 3, input: 4 }];
        let graph = Graph(vec![link(1, 2, 10, "active"), link(1, 2, 10, "active")]);
        assert!(!graph.verified(10, &desired, false));
        assert!(!graph.verified(10, &desired, true));
    }

    #[test]
    fn activation_requires_complete_topology_but_not_negotiated_links() {
        let desired = [Endpoints { out: 1, input: 2 }, Endpoints { out: 3, input: 4 }];
        let mut graph = Graph(vec![link(1, 2, 10, "init")]);
        assert!(!graph.verified(10, &desired, false));
        graph.0.push(link(3, 4, 10, "allocating"));
        for state in ["unlinked", "init", "negotiating", "allocating"] {
            graph.0[1]["info"]["state"] = json!(state);
            assert!(graph.verified(10, &desired, false));
            assert!(!graph.verified(10, &desired, true));
        }
        graph.0[1]["info"]["state"] = json!("error");
        assert!(!graph.verified(10, &desired, false));
        graph.0[0]["info"]["state"] = json!("paused");
        graph.0[1]["info"]["state"] = json!("active");
        assert!(graph.verified(10, &desired, true));
        graph.0[1]["info"]["error"] = json!("link failed");
        assert!(!graph.verified(10, &desired, false));
        graph.0[1]["info"]["error"] = Value::Null;
        graph.0.push(link(3, 5, 10, "active"));
        assert!(!graph.verified(10, &desired, false));
        assert!(!graph.verified(10, &desired, true));
    }
}
