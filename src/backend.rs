use crate::auth::basic;
use crate::config::Config;
use crate::events::notify_backend;
use crate::http::request_agent;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU16, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

pub(crate) struct Backend {
    pub(crate) port: u16,
    // Held so the backend process lives as long as the proxy.
    pub(crate) child: Child,
}

pub(crate) struct State {
    pub(crate) config: Arc<Config>,
    pub(crate) backends: Mutex<HashMap<PathBuf, Backend>>,
    pub(crate) spawning: Mutex<HashSet<PathBuf>>,
    pub(crate) next_port: AtomicU16,
}

pub(crate) fn drop_backend(state: &Arc<State>, directory: &Path) {
    let mut backends = state.backends.lock().unwrap();
    if let Some(mut backend) = backends.remove(directory) {
        let _ = backend.child.kill();
        let _ = backend.child.wait();
    }
}

/// Return the backend for `directory`, spawning at most one per directory.
/// The scheduler fires several automations in parallel, so check-then-spawn
/// must be atomic to avoid leaking a second server process.
pub(crate) fn backend_port(state: &Arc<State>, directory: &Path) -> Result<u16, String> {
    loop {
        if let Some(port) = state
            .backends
            .lock()
            .unwrap()
            .get(directory)
            .map(|b| b.port)
        {
            return Ok(port);
        }
        {
            let mut spawning = state.spawning.lock().unwrap();
            if spawning.contains(directory) {
                drop(spawning);
                thread::sleep(Duration::from_millis(100));
                continue;
            }
            spawning.insert(directory.to_path_buf());
        }
        break;
    }
    let result = spawn_backend(state, directory);
    state.spawning.lock().unwrap().remove(directory);
    result
}

fn spawn_backend(state: &Arc<State>, directory: &Path) -> Result<u16, String> {
    let config = state.config.clone();
    let port = state.next_port.fetch_add(1, Ordering::SeqCst);
    let mut argv = config.sandbox.clone();
    argv.push(config.opencode.clone());
    argv.extend([
        "serve".to_owned(),
        "--hostname".to_owned(),
        "127.0.0.1".to_owned(),
        "--port".to_owned(),
        port.to_string(),
    ]);
    let mut command = Command::new(&argv[0]);
    let child = command
        .args(&argv[1..])
        .current_dir(directory)
        .env("OPENCODE_PASSWORD", &config.password)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|error| format!("cannot start backend: {error}"))?;
    state
        .backends
        .lock()
        .unwrap()
        .insert(directory.to_path_buf(), Backend { port, child });
    for _ in 0..200 {
        let url = format!("http://127.0.0.1:{port}/api/info");
        if let Ok(response) = request_agent()
            .get(&url)
            .set("Authorization", &basic(&config.password))
            .call()
        {
            if response.status() == 200 {
                notify_backend(port);
                return Ok(port);
            }
        }
        thread::sleep(Duration::from_millis(100));
    }
    Err(format!("backend for {} did not start", directory.display()))
}
