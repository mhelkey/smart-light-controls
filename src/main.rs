mod place;
mod scheduler;
mod store;
mod wiz;

use chrono::Utc;
use place::{local_minute, When};
use serde_json::{json, Value};
use std::io::Read;
use std::path::PathBuf;
use std::sync::Arc;
use std::thread;
use store::{Schedule, Store};
use tiny_http::{Header, Method, Request, Response, Server};
use wiz::Wiz;

const INDEX: &str = include_str!("index.html");
const MAX_BODY: u64 = 4096;

type Reply = (u16, &'static str, String);

fn main() {
    let listen = env_or("LISTEN", "0.0.0.0:8090");
    let state_file = PathBuf::from(env_or("STATE_FILE", "state.json"));
    let broadcast = env_or("WIZ_BROADCAST", "255.255.255.255");
    let wiz = Arc::new(Wiz::new(broadcast, state_file.with_file_name("bulbs.json")));
    let store = Store::open(state_file).expect("could not read STATE_FILE");
    let store = Arc::new(store);
    let server = Arc::new(Server::http(&listen).expect("could not bind LISTEN address"));
    println!("listening on http://{listen}");

    {
        let (store, wiz) = (store.clone(), wiz.clone());
        thread::spawn(move || {
            scheduler::run(&store, &wiz);
        });
    }
    let workers: Vec<_> = (0..4)
        .map(|_| {
            let (server, wiz, store) = (server.clone(), wiz.clone(), store.clone());
            thread::spawn(move || loop {
                match server.recv() {
                    Ok(request) => serve(request, &wiz, &store),
                    Err(e) => eprintln!("accept failed: {e}"),
                }
            })
        })
        .collect();
    for worker in workers {
        let _ = worker.join();
    }
}

fn env_or(key: &str, default: &str) -> String {
    std::env::var(key).unwrap_or_else(|_| default.to_string())
}

fn serve(mut request: Request, wiz: &Arc<Wiz>, store: &Store) {
    let (status, content_type, body) = route(&mut request, wiz, store);
    let header = |k: &str, v: &str| Header::from_bytes(k, v).expect("static header");
    let response = Response::from_string(body)
        .with_status_code(status)
        .with_header(header("Content-Type", content_type))
        .with_header(header("Cache-Control", "no-store"))
        .with_header(header("X-Frame-Options", "DENY"));
    let _ = request.respond(response); // The client may already be gone.
}

fn route(request: &mut Request, wiz: &Arc<Wiz>, store: &Store) -> Reply {
    // Together with the JSON check in `read_json`, this stops a website you happen to visit
    // from driving the lights through your browser (DNS rebinding / cross-site requests).
    if !header(request, "Host").is_some_and(|h| is_local_host(&h)) {
        return error(403, "unrecognised Host header");
    }
    let (method, url) = (request.method().clone(), request.url().to_string());
    let result = match (method, url.as_str()) {
        (Method::Get, "/") => return (200, "text/html; charset=utf-8", INDEX.to_string()),
        (Method::Get, "/api/lights") => match wiz.lights() {
            Ok(lights) => Ok(with_names(lights, store)),
            Err(e) => return error(500, &format!("discovery failed: {e}")),
        },
        (Method::Post, "/api/lights") => read_json(request).and_then(|b| set_lights(b, wiz)),
        (Method::Put, "/api/names") => read_json(request).and_then(|b| rename(b, store)),
        (Method::Get, "/api/schedules") => Ok(schedules(store)),
        (Method::Put, "/api/location") => read_json(request)
            .and_then(|b| serde_json::from_value(b).map_err(|e| e.to_string()))
            .and_then(|location| store.set_location(location))
            .map(|()| json!({})),
        (Method::Put, "/api/schedules") => read_json(request)
            .and_then(|b| serde_json::from_value(b).map_err(|e| e.to_string()))
            .and_then(|schedule| store.save_schedule(schedule))
            .map(|schedule| json!(schedule)),
        (Method::Post, "/api/schedules/test") => read_json(request)
            .and_then(|b| serde_json::from_value::<Schedule>(b).map_err(|e| e.to_string()))
            .and_then(Schedule::validated)
            .and_then(|schedule| scheduler::preview(wiz.clone(), schedule))
            .map(|seconds| json!({ "seconds": seconds })),
        (Method::Delete, path) => {
            let id = path
                .strip_prefix("/api/schedules/")
                .and_then(|id| id.parse().ok());
            match id {
                Some(id) => store.delete_schedule(id).map(|()| json!({})),
                None => return error(404, "not found"),
            }
        }
        _ => return error(404, "not found"),
    };
    match result {
        Ok(value) => (200, "application/json", value.to_string()),
        Err(message) => error(400, &message),
    }
}

fn read_json(request: &mut Request) -> Result<Value, String> {
    let is_json = header(request, "Content-Type")
        .is_some_and(|t| t.split(';').next().unwrap_or("").trim() == "application/json");
    if !is_json {
        return Err("expected application/json".into());
    }
    let mut body = String::new();
    let read = request.as_reader().take(MAX_BODY).read_to_string(&mut body);
    read.map_err(|_| "unreadable body")?;
    serde_json::from_str(&body).map_err(|_| "invalid JSON".into())
}

fn with_names(mut lights: Vec<Value>, store: &Store) -> Value {
    let names = store.names();
    for light in &mut lights {
        let name = light["mac"]
            .as_str()
            .and_then(|mac| names.get(mac))
            .cloned();
        light["name"] = json!(name);
    }
    json!(lights)
}

/// The schedules, with what the page needs to explain them: the city (null until one is
/// set), the time there, and today's sunrise and sunset (null if there is none).
fn schedules(store: &Store) -> Value {
    let location = store.location();
    let now = local_minute(location.as_ref(), Utc::now());
    let sun = |event: &str| {
        let time = When::parse(event)?.on(now.date(), location.as_ref())?;
        Some(time.format("%H:%M").to_string())
    };
    json!({
        "now": now.format("%H:%M").to_string(),
        "sunrise": sun("sunrise"),
        "sunset": sun("sunset"),
        "location": location,
        "schedules": store.schedules(),
    })
}

/// Body: `{"macs": ["..."], "set": {...}}`. Leave out `macs` to change every light.
fn set_lights(body: Value, wiz: &Wiz) -> Result<Value, String> {
    let macs: Option<Vec<String>> = match body.get("macs") {
        None => None,
        Some(macs) => {
            let macs = serde_json::from_value(macs.clone());
            Some(macs.map_err(|_| "macs must be a list of strings")?)
        }
    };
    let params = wiz::validate(&body["set"])?;
    Ok(json!(wiz.set(macs.as_deref(), &params)))
}

/// Body: `{"mac": "...", "name": "..."}`
fn rename(body: Value, store: &Store) -> Result<Value, String> {
    let text = |key: &str| body[key].as_str().ok_or(format!("{key} must be a string"));
    store.rename(text("mac")?, text("name")?)?;
    Ok(json!({}))
}

fn error(status: u16, message: &str) -> Reply {
    (
        status,
        "application/json",
        json!({ "error": message }).to_string(),
    )
}

fn header(request: &Request, name: &'static str) -> Option<String> {
    let found = request.headers().iter().find(|h| h.field.equiv(name))?;
    Some(found.value.as_str().to_string())
}

/// True for IPv4 addresses, `localhost`, bare hostnames and `*.local`: names that public
/// DNS cannot point at us.
fn is_local_host(host: &str) -> bool {
    let name = host.split(':').next().unwrap_or("").to_ascii_lowercase();
    !name.is_empty()
        && (name.parse::<std::net::Ipv4Addr>().is_ok()
            || !name.contains('.')
            || name.ends_with(".local"))
}

#[cfg(test)]
mod tests {
    use super::is_local_host;

    #[test]
    fn only_local_hosts_are_accepted() {
        for good in [
            "192.168.4.27:8090",
            "100.101.102.103:8090", // Tailscale
            "raspberrypi.local:8090",
            "raspberrypi",
            "localhost:1",
        ] {
            assert!(is_local_host(good), "{good}");
        }
        for bad in [
            "",
            "evil.com",
            "evil.com:8090",
            "192.168.4.27.evil.com",
            "x.local.evil.com",
        ] {
            assert!(!is_local_host(bad), "{bad}");
        }
    }
}
