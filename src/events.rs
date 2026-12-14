use crate::auth::basic;
use crate::backend::State;
use crate::config::{random_id, Config};
use crate::http::{
    body_channel, empty_response, json_response, request_agent, stream_agent, write_chunk,
    ChannelWriter, Outcome, StreamOutcome,
};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet, VecDeque};
use std::io::Read;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

const EVENT_QUEUE: usize = 1024;
const FIRST_FRAME_TIMEOUT: Duration = Duration::from_secs(10);
const SEEN_LIMIT: usize = 4096;

enum Up {
    /// A backend's `server.connected` frame, held back so the client sees one.
    Connected(u16, String),
    Bytes(Vec<u8>),
    /// An upstream stream ended; the client must reconnect to get a fresh view.
    Eof(u16),
}

/// Bounded history of already-forwarded space events, so catch-up replayed by
/// two backends sharing the DB is delivered to the client only once.
struct Seen {
    keys: HashSet<String>,
    order: VecDeque<String>,
}

impl Seen {
    fn new() -> Self {
        Self {
            keys: HashSet::new(),
            order: VecDeque::new(),
        }
    }

    fn insert(&mut self, key: String) -> bool {
        if !self.keys.insert(key.clone()) {
            return false;
        }
        self.order.push_back(key.clone());
        if self.order.len() > SEEN_LIMIT {
            if let Some(old) = self.order.pop_front() {
                self.keys.remove(&old);
            }
        }
        true
    }
}

/// One client's multiplexed `/api/event` connection: which backend carries
/// which stream ID, and the bounded channel feeding the downstream writer.
struct EventFan {
    id: String,
    path: String,
    config: Arc<Config>,
    streams: Mutex<HashMap<u16, String>>,
    ports: Mutex<HashSet<u16>>,
    sender: mpsc::SyncSender<Up>,
    seen: Mutex<Seen>,
    /// Last space subscription, replayed to backends that appear later.
    subscription: Mutex<Option<(String, Value)>>,
    alive: AtomicBool,
}

/// A client's visible stream ID points at its fan, so space subscriptions can
/// be fanned out to every backend with that backend's own stream ID.
fn event_clients() -> &'static Mutex<HashMap<String, Arc<EventFan>>> {
    static CLIENTS: OnceLock<Mutex<HashMap<String, Arc<EventFan>>>> = OnceLock::new();
    CLIENTS.get_or_init(|| Mutex::new(HashMap::new()))
}

fn live_fans() -> &'static Mutex<HashMap<String, Arc<EventFan>>> {
    static FANS: OnceLock<Mutex<HashMap<String, Arc<EventFan>>>> = OnceLock::new();
    FANS.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Drop the whole client when its queue is full or the downstream is gone.
fn send(fan: &EventFan, message: Up) -> bool {
    match fan.sender.try_send(message) {
        Ok(()) => true,
        Err(_) => {
            fan.alive.store(false, Ordering::Relaxed);
            false
        }
    }
}

impl EventFan {
    /// Start one reader per backend, including backends created after this
    /// client opened its event stream.
    fn track(self: &Arc<Self>, port: u16) {
        if !self.ports.lock().unwrap().insert(port) {
            return;
        }
        let fan = self.clone();
        let config = self.config.clone();
        let path = self.path.clone();
        thread::spawn(move || read_events(port, &config, &path, fan));
    }
}

/// Include a backend created after clients opened their streams.
pub(crate) fn notify_backend(port: u16) {
    let fans: Vec<Arc<EventFan>> = live_fans().lock().unwrap().values().cloned().collect();
    for fan in fans {
        fan.track(port);
    }
}

/// Split `pending` into complete SSE frames; a frame ends at a blank line and
/// is forwarded with its terminator intact.
fn take_frames(pending: &mut Vec<u8>) -> Vec<Vec<u8>> {
    let mut frames = Vec::new();
    loop {
        let end = pending.iter().enumerate().find_map(|(index, byte)| {
            if *byte != b'\n' || index == 0 {
                return None;
            }
            if pending[index - 1] == b'\n' {
                Some(index + 1)
            } else if index >= 3
                && pending[index - 1] == b'\r'
                && pending[index - 2] == b'\n'
                && pending[index - 3] == b'\r'
            {
                Some(index + 1)
            } else {
                None
            }
        });
        let Some(end) = end else {
            break;
        };
        frames.push(pending.drain(..end).collect());
    }
    frames
}

/// Decode a frame's `data:` lines as JSON. SSE comments have no data line and
/// are therefore not treated as events.
fn frame_json(frame: &[u8]) -> Option<Value> {
    let mut data = Vec::new();
    for line in frame.split(|byte| *byte == b'\n') {
        let line = line.strip_suffix(b"\r").unwrap_or(line);
        if let Some(rest) = line.strip_prefix(b"data:") {
            let rest = rest.strip_prefix(b" ").unwrap_or(rest);
            if !data.is_empty() {
                data.push(b'\n');
            }
            data.extend_from_slice(rest);
        }
    }
    if data.is_empty() {
        return None;
    }
    serde_json::from_slice(&data).ok()
}

/// Space events replayed by several backends share the same DB, so identify
/// them by space and revision before forwarding.
fn space_key(value: &Value) -> Option<String> {
    let event = value["type"].as_str()?;
    if !event.starts_with("experimental.space.") {
        return None;
    }
    let space = value["data"]["space"].as_str()?;
    Some(match event {
        "experimental.space.updated" | "experimental.space.deleted" => {
            format!("{event}:{space}:{}", value["data"]["revision"])
        }
        _ => format!("{event}:{space}"),
    })
}

/// Deliver one subscription to every stream currently known to a fan. Callers
/// hold `streams` so registration and subscription cannot race.
fn deliver_locked(
    streams: &HashMap<u16, String>,
    path: &str,
    spaces: &Value,
    password: &str,
) -> bool {
    let mut delivered = 0;
    for (port, upstream) in streams {
        let payload = json!({ "stream": upstream, "spaces": spaces });
        let url = format!("http://127.0.0.1:{port}{path}");
        if let Ok(response) = request_agent()
            .post(&url)
            .set("Authorization", &basic(password))
            .set("Content-Type", "application/json")
            .send_string(&payload.to_string())
        {
            if response.status() < 300 {
                delivered += 1;
            }
        }
    }
    delivered == streams.len()
}

/// Streams every backend's `/api/event` into one downstream connection and
/// synthesizes a single `server.connected` from the first backend to answer.
pub(crate) fn respond_events(state: Arc<State>, path: &str) -> Outcome {
    let config = state.config.clone();
    let ports: Vec<u16> = {
        let backends = state.backends.lock().unwrap();
        backends.values().map(|backend| backend.port).collect()
    };
    if ports.is_empty() {
        return Outcome::Response(json_response(
            503,
            json!({ "error": "no backends running" }),
        ));
    }
    let (out, receiver) = body_channel();
    let (sender, fan_receiver) = mpsc::sync_channel(EVENT_QUEUE);
    let fan = Arc::new(EventFan {
        id: random_id(),
        path: path.to_owned(),
        config: config.clone(),
        streams: Mutex::new(HashMap::new()),
        ports: Mutex::new(HashSet::new()),
        sender,
        seen: Mutex::new(Seen::new()),
        subscription: Mutex::new(None),
        alive: AtomicBool::new(true),
    });
    live_fans()
        .lock()
        .unwrap()
        .insert(fan.id.clone(), fan.clone());
    for port in ports {
        fan.track(port);
    }

    // The pump must run in a separate blocking task: sending into a full body
    // channel would otherwise deadlock the `spawn_blocking` task that is
    // waiting to hand this response to hyper.
    tokio::task::spawn_blocking(move || pump_events(fan, fan_receiver, out, state));
    Outcome::Stream(StreamOutcome {
        status: 200,
        headers: vec![
            ("content-type".into(), "text/event-stream".into()),
            ("cache-control".into(), "no-cache".into()),
        ],
        receiver,
    })
}

fn pump_events(
    fan: Arc<EventFan>,
    fan_receiver: mpsc::Receiver<Up>,
    mut out: ChannelWriter,
    state: Arc<State>,
) {
    let mut visible: Option<String> = None;
    let started = Instant::now();
    loop {
        let message = match fan_receiver.recv_timeout(Duration::from_secs(1)) {
            Ok(message) => message,
            Err(RecvTimeoutError::Timeout) => {
                if !fan.alive.load(Ordering::Relaxed)
                    || (visible.is_none() && started.elapsed() >= FIRST_FRAME_TIMEOUT)
                {
                    break;
                }
                continue;
            }
            Err(RecvTimeoutError::Disconnected) => break,
        };
        match message {
            Up::Connected(port, stream) => {
                {
                    let mut streams = fan.streams.lock().unwrap();
                    streams.insert(port, stream.clone());
                    let subscription = fan.subscription.lock().unwrap().clone();
                    if let Some((path, spaces)) = subscription {
                        deliver_locked(&streams, &path, &spaces, &fan.config.password);
                    }
                }
                if visible.is_none() {
                    visible = Some(stream.clone());
                    event_clients()
                        .lock()
                        .unwrap()
                        .insert(stream.clone(), fan.clone());
                    let created = std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map(|duration| duration.as_millis())
                        .unwrap_or(0);
                    let frame = format!(
                        "data: {{\"id\":\"evt_{}\",\"created\":{},\"type\":\"server.connected\",\"data\":{{\"stream\":\"{}\"}}}}\n\n",
                        random_id(),
                        created,
                        stream
                    );
                    if !write_chunk(&mut out, frame.as_bytes()) {
                        break;
                    }
                }
            }
            Up::Bytes(data) => {
                if !write_chunk(&mut out, &data) {
                    break;
                }
            }
            Up::Eof(port) => {
                fan.streams.lock().unwrap().remove(&port);
                // Drop the dead backend so the next request spawns a fresh one
                // instead of handing every reconnecting client a broken stream.
                let mut backends = state.backends.lock().unwrap();
                let directories: Vec<PathBuf> = backends
                    .iter()
                    .filter(|(_, backend)| backend.port == port)
                    .map(|(directory, _)| directory.clone())
                    .collect();
                for directory in directories {
                    if let Some(mut backend) = backends.remove(&directory) {
                        let _ = backend.child.kill();
                    }
                }
                break;
            }
        }
    }
    live_fans().lock().unwrap().remove(&fan.id);
    if let Some(stream) = visible {
        event_clients().lock().unwrap().remove(&stream);
    }
}

/// One upstream `/api/event` reader. The backend's own `server.connected`
/// frame is reported through the channel instead of forwarded.
fn read_events(port: u16, config: &Config, path: &str, fan: Arc<EventFan>) {
    let url = format!("http://127.0.0.1:{port}{path}");
    let Ok(response) = stream_agent()
        .get(&url)
        .set("Authorization", &basic(&config.password))
        .set("Accept", "text/event-stream")
        .call()
    else {
        send(&fan, Up::Eof(port));
        return;
    };
    if response.status() != 200 {
        send(&fan, Up::Eof(port));
        return;
    }
    let mut reader = response.into_reader();
    let mut buffer = [0u8; 4096];
    let mut pending: Vec<u8> = Vec::new();
    let mut sniffing = true;
    loop {
        let count = match reader.read(&mut buffer) {
            Ok(0) | Err(_) => break,
            Ok(count) => count,
        };
        pending.extend_from_slice(&buffer[..count]);
        for frame in take_frames(&mut pending) {
            if sniffing {
                let stream = frame_json(&frame)
                    .and_then(|value| value["data"]["stream"].as_str().map(str::to_owned));
                match stream {
                    Some(stream) => {
                        sniffing = false;
                        if !send(&fan, Up::Connected(port, stream)) {
                            return;
                        }
                    }
                    // SSE keepalive comments carry no JSON; wait for the real
                    // first frame. Anything else has no usable stream ID.
                    None if frame.first() == Some(&b':') => {}
                    None => {
                        send(&fan, Up::Eof(port));
                        return;
                    }
                }
                continue;
            }
            if let Some(value) = frame_json(&frame) {
                if let Some(key) = space_key(&value) {
                    if !fan.seen.lock().unwrap().insert(key) {
                        continue;
                    }
                }
            }
            if !send(&fan, Up::Bytes(frame)) {
                return;
            }
        }
        if pending.len() > 1024 * 1024 {
            break;
        }
    }
    send(&fan, Up::Eof(port));
}

/// Fans a space subscription out to every backend the client's stream covers,
/// and remembers it so backends created later receive it too.
pub(crate) fn fan_space(config: &Config, path: &str, body: &[u8]) -> Outcome {
    let value = serde_json::from_slice::<Value>(body).unwrap_or(json!({}));
    let Some(stream) = value["stream"].as_str().map(|value| value.to_owned()) else {
        return Outcome::Response(json_response(400, json!({ "error": "missing stream" })));
    };
    let Some(fan) = event_clients().lock().unwrap().get(&stream).cloned() else {
        return Outcome::Response(json_response(400, json!({ "error": "unknown stream" })));
    };
    let spaces = value["spaces"].clone();
    let delivered = {
        let streams = fan.streams.lock().unwrap();
        *fan.subscription.lock().unwrap() = Some((path.to_owned(), spaces.clone()));
        deliver_locked(&streams, path, &spaces, &config.password)
    };
    if delivered {
        Outcome::Response(empty_response(204))
    } else {
        Outcome::Response(json_response(
            400,
            json!({ "error": "not all backends accepted the subscription" }),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::Backend;
    use crate::test_support;
    use hyper::StatusCode;
    use std::io::Write;
    use std::process::Command;
    use std::sync::atomic::AtomicU16;

    #[tokio::test]
    async fn events_stream_returns_before_the_body_is_drained() {
        // A backend that emits far more frames than the body channel holds:
        // the pump must not block the task that hands the response to hyper.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        thread::spawn(move || {
            let (mut socket, _) = listener.accept().unwrap();
            let mut buffer = [0u8; 4096];
            let _ = socket.read(&mut buffer);
            socket
                .write_all(
                    b"HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\n\r\n\
                      data: {\"type\":\"server.connected\",\"data\":{\"stream\":\"s\"}}\r\n\r\n",
                )
                .unwrap();
            for _ in 0..40 {
                let _ = socket.write_all(
                    b"data: {\"type\":\"session.updated\",\"data\":{\"stream\":\"s\"}}\r\n\r\n",
                );
            }
            thread::sleep(Duration::from_millis(200));
        });

        let config = Arc::new(test_support::config());
        let child = Command::new("sleep").arg("30").spawn().unwrap();
        let state = Arc::new(State {
            config,
            backends: Mutex::new(HashMap::from([(
                PathBuf::from("/etc/nixos"),
                Backend { port, child },
            )])),
            spawning: Mutex::new(HashSet::new()),
            next_port: AtomicU16::new(49400),
        });
        let outcome = tokio::time::timeout(
            Duration::from_secs(3),
            tokio::task::spawn_blocking(move || respond_events(state, "/api/event")),
        )
        .await
        .expect("event stream setup blocked")
        .unwrap();
        assert!(matches!(outcome, Outcome::Stream(_)));
    }

    #[test]
    fn splits_frames_and_keeps_terminators() {
        let mut pending = b"data: first\n\ndata: second\r\n\r\n: keepalive\n\n".to_vec();
        let frames = take_frames(&mut pending);
        assert_eq!(frames.len(), 3);
        assert_eq!(frames[0].as_slice(), b"data: first\n\n");
        assert_eq!(frames[1].as_slice(), b"data: second\r\n\r\n");
        assert!(pending.is_empty());
    }

    #[test]
    fn decodes_data_and_ignores_comments() {
        let frame = b"data: {\"type\":\"server.connected\",\"data\":{\"stream\":\"s\"}}\n\n";
        assert_eq!(frame_json(frame).unwrap()["data"]["stream"], "s");
        assert!(frame_json(b": keepalive\n\n").is_none());
    }

    #[test]
    fn space_events_are_keyed_by_revision() {
        let value: Value = serde_json::from_str(
            r#"{"type":"experimental.space.updated","data":{"space":"notes","revision":3}}"#,
        )
        .unwrap();
        assert_eq!(
            space_key(&value).unwrap(),
            "experimental.space.updated:notes:3"
        );
        let other: Value =
            serde_json::from_str(r#"{"type":"session.updated","data":{"space":"notes"}}"#).unwrap();
        assert!(space_key(&other).is_none());
    }

    #[test]
    fn seen_is_bounded_and_deduplicates() {
        let mut seen = Seen::new();
        assert!(seen.insert("a".into()));
        assert!(!seen.insert("a".into()));
        for index in 0..SEEN_LIMIT + 10 {
            seen.insert(index.to_string());
        }
        assert!(seen.keys.len() <= SEEN_LIMIT);
    }

    #[test]
    fn space_subscription_requires_a_known_stream() {
        let config = test_support::config();
        let missing = fan_space(&config, "/api/experimental/space/subscribe", b"{}");
        assert!(
            matches!(missing, Outcome::Response(response) if response.status() == StatusCode::BAD_REQUEST)
        );
        let unknown = fan_space(
            &config,
            "/api/experimental/space/subscribe",
            br#"{"stream":"missing"}"#,
        );
        assert!(
            matches!(unknown, Outcome::Response(response) if response.status() == StatusCode::BAD_REQUEST)
        );
    }
}
