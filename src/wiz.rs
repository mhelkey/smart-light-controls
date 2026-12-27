//! Minimal client for the WiZ local protocol: JSON over UDP port 38899.

use serde_json::{json, Map, Value};
use std::collections::BTreeMap;
use std::net::{IpAddr, UdpSocket};
use std::path::PathBuf;
use std::sync::Mutex;
use std::thread;
use std::time::{Duration, Instant};
use std::{fs, io};

const PORT: u16 = 38899;
/// The dimmest a bulb can go, in percent.
pub const MIN_DIMMING: u64 = 10;
const DISCOVERY_ROUNDS: usize = 3;
const DISCOVERY_ROUND: Duration = Duration::from_millis(250);
const ATTEMPTS: usize = 4;
const REPLY_TIMEOUT: Duration = Duration::from_millis(400);

pub struct Wiz {
    broadcast: String,
    /// MAC -> last known IP. Bulbs are identified by MAC, so they can change IP freely.
    known: Mutex<BTreeMap<String, IpAddr>>,
    /// Where `known` is saved, so that after a restart bulbs can be asked directly even if
    /// they miss the broadcast.
    cache: PathBuf,
}

impl Wiz {
    pub fn new(broadcast: String, cache: PathBuf) -> Self {
        let saved = fs::read(&cache).ok();
        let known = saved.and_then(|bytes| serde_json::from_slice(&bytes).ok());
        Wiz {
            broadcast,
            known: Mutex::new(known.unwrap_or_default()),
            cache,
        }
    }

    fn known(&self) -> BTreeMap<String, IpAddr> {
        self.known.lock().unwrap().clone()
    }

    /// Finds every bulb on the network and returns its current state. Bulbs seen before
    /// that no longer answer are returned with `"online": false`.
    pub fn lights(&self) -> io::Result<Vec<Value>> {
        let socket = UdpSocket::bind("0.0.0.0:0")?;
        socket.set_broadcast(true)?;
        let query = json!({"method": "getPilot", "params": {}}).to_string();
        let mut found = BTreeMap::new();
        let mut buf = [0; 2048];

        // UDP is lossy, so ask a few times, and ask known bulbs directly as well.
        for _ in 0..DISCOVERY_ROUNDS {
            socket.send_to(query.as_bytes(), (self.broadcast.as_str(), PORT))?;
            for ip in self.known().into_values() {
                let _ = socket.send_to(query.as_bytes(), (ip, PORT));
            }
            let deadline = Instant::now() + DISCOVERY_ROUND;
            while let Some((len, ip)) = recv_until(&socket, &mut buf, deadline)? {
                if let Some((mac, state)) = parse_pilot(&buf[..len]) {
                    found.insert(mac, (ip, state));
                }
            }
        }

        let mut known = self.known.lock().unwrap();
        let mut moved = false;
        for (mac, (ip, _)) in &found {
            moved |= known.insert(mac.clone(), *ip) != Some(*ip);
        }
        if moved {
            if let Err(e) = fs::write(&self.cache, json!(*known).to_string()) {
                eprintln!("could not save bulb addresses: {e}");
            }
        }
        Ok(known
            .iter()
            .map(|(mac, ip)| {
                let state = found.get(mac).map(|(_, state)| state);
                json!({"mac": mac, "ip": ip, "online": state.is_some(), "state": state})
            })
            .collect())
    }

    /// The current state of one known bulb, or `None` if it doesn't answer.
    pub fn state(&self, mac: &str) -> Option<Value> {
        let ip = *self.known().get(mac)?;
        let reply = request(ip, &json!({"method": "getPilot", "params": {}})).ok()??;
        let state = &reply["result"];
        (state["mac"] == mac).then(|| state.clone()) // Another bulb may have taken the IP.
    }

    /// Applies validated params to the given bulbs (all when `None`), in parallel.
    /// Returns `{mac: succeeded}`.
    pub fn set(&self, macs: Option<&[String]>, params: &Value) -> BTreeMap<String, bool> {
        let wanted = |known: &BTreeMap<String, IpAddr>| match macs {
            None => !known.is_empty(),
            Some(macs) => macs.iter().all(|m| known.contains_key(m)),
        };
        let mut known = self.known();
        if !wanted(&known) {
            let _ = self.lights(); // e.g. the server has just restarted
            known = self.known();
        }

        let targets: Vec<(String, Option<IpAddr>)> = match macs {
            None => known.into_iter().map(|(mac, ip)| (mac, Some(ip))).collect(),
            Some(macs) => macs
                .iter()
                .map(|m| (m.clone(), known.get(m).copied()))
                .collect(),
        };
        thread::scope(|scope| {
            let jobs: Vec<_> = targets
                .into_iter()
                .map(|(mac, ip)| {
                    scope.spawn(move || {
                        let ok = ip.is_some_and(|ip| set_pilot(ip, params).unwrap_or(false));
                        (mac, ok)
                    })
                })
                .collect();
            jobs.into_iter().filter_map(|job| job.join().ok()).collect()
        })
    }
}

fn set_pilot(ip: IpAddr, params: &Value) -> io::Result<bool> {
    let reply = request(ip, &json!({"method": "setPilot", "params": params}))?;
    Ok(reply.is_some_and(|r| r["result"]["success"] == true))
}

/// Sends a message until the bulb answers, or returns `None` if it never does.
fn request(ip: IpAddr, message: &Value) -> io::Result<Option<Value>> {
    let socket = UdpSocket::bind("0.0.0.0:0")?;
    socket.connect((ip, PORT))?;
    let mut buf = [0; 2048];
    for _ in 0..ATTEMPTS {
        socket.send(message.to_string().as_bytes())?;
        if let Some((len, _)) = recv_until(&socket, &mut buf, Instant::now() + REPLY_TIMEOUT)? {
            return Ok(serde_json::from_slice(&buf[..len]).ok());
        }
    }
    Ok(None)
}

/// Receives one datagram, or returns `None` once the deadline passes.
fn recv_until(
    socket: &UdpSocket,
    buf: &mut [u8],
    deadline: Instant,
) -> io::Result<Option<(usize, IpAddr)>> {
    let left = deadline.saturating_duration_since(Instant::now());
    if left.is_zero() {
        return Ok(None);
    }
    socket.set_read_timeout(Some(left))?;
    match socket.recv_from(buf) {
        Ok((len, from)) => Ok(Some((len, from.ip()))),
        Err(e)
            if matches!(
                e.kind(),
                io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
            ) =>
        {
            Ok(None)
        }
        Err(e) => Err(e),
    }
}

fn parse_pilot(datagram: &[u8]) -> Option<(String, Value)> {
    let mut reply: Value = serde_json::from_slice(datagram).ok()?;
    let state = reply.get_mut("result")?.take();
    let mac = state.get("mac")?.as_str()?.to_string();
    Some((mac, state))
}

/// Accepts only settings a bulb understands, within range, so the web API cannot be used
/// to send arbitrary commands (such as reconfiguring the bulb's Wi-Fi).
pub fn validate(set: &Value) -> Result<Value, String> {
    let set = set.as_object().ok_or("set must be an object")?;
    if set.is_empty() {
        return Err("set is empty".into());
    }
    let mut params = Map::new();
    for (key, value) in set {
        let range = match key.as_str() {
            "state" if value.is_boolean() => {
                params.insert(key.clone(), value.clone());
                continue;
            }
            "state" => return Err("state must be true or false".into()),
            "dimming" => MIN_DIMMING..=100,
            "temp" => 2200..=6500,
            "r" | "g" | "b" => 0..=255,
            "sceneId" => 1..=32,
            _ => return Err(format!("unknown setting: {key}")),
        };
        match value.as_u64() {
            Some(n) if range.contains(&n) => params.insert(key.clone(), json!(n)),
            _ => {
                let (low, high) = (range.start(), range.end());
                return Err(format!("{key} must be a whole number from {low} to {high}"));
            }
        };
    }
    Ok(Value::Object(params))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validate_accepts_known_settings() {
        for good in [
            json!({"state": false}),
            json!({"r": 255, "g": 0, "b": 10, "dimming": 10}),
            json!({"temp": 2700}),
            json!({"sceneId": 32}),
        ] {
            assert_eq!(validate(&good), Ok(good));
        }
    }

    #[test]
    fn validate_rejects_everything_else() {
        for bad in [
            json!(null),
            json!({}),
            json!({"state": 1}),
            json!({"dimming": 9}),
            json!({"r": 256}),
            json!({"g": -1}),
            json!({"temp": 2700.5}),
            json!({"ssid": "x"}),
        ] {
            assert!(validate(&bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn parses_a_real_reply() {
        let raw = br#"{"method":"getPilot","env":"pro","result":{"mac":"aabbccddeeff","state":true,"temp":2700,"dimming":74}}"#;
        let (mac, state) = parse_pilot(raw).unwrap();
        assert_eq!(mac, "aabbccddeeff");
        assert_eq!(state["dimming"], 74);
        assert!(parse_pilot(b"junk").is_none());
        assert!(parse_pilot(br#"{"method":"getPilot","error":{"code":-1}}"#).is_none());
    }
}
