use crate::config::Config;
use notify::{recommended_watcher, RecursiveMode, Watcher};
use serde_json::{json, Value};
use std::fs;
use std::fs::OpenOptions;
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::process::Command;
use std::sync::Arc;
use std::thread;
use std::time::Duration;

/// Run the optional sandbox setup once at startup. The command is used as-is;
/// nothing is appended to it.
pub(crate) fn init_sandbox(config: &Config) {
    let Some((program, args)) = config.sandbox_init.split_first() else {
        return;
    };
    let status = Command::new(program)
        .args(args)
        .status()
        .unwrap_or_else(|error| panic!("cannot run sandbox init: {error}"));
    if !status.success() {
        panic!("sandbox init failed: {program}");
    }
}

/// A registered `opencode serve --service` from an earlier session would keep
/// capturing clients after this proxy restarts. Stop it before taking over the
/// registration, but only while its command line still identifies it.
fn is_stray_service(pid: i32) -> bool {
    let path = format!("/proc/{pid}/cmdline");
    let Ok(bytes) = fs::read(path) else {
        return false;
    };
    let command = String::from_utf8_lossy(&bytes).replace('\0', " ");
    command.contains("opencode") && command.contains("serve") && command.contains("--service")
}

pub(crate) fn evict_stray(config: &Config) {
    let Ok(text) = fs::read_to_string(&config.registration) else {
        return;
    };
    let Ok(value) = serde_json::from_str::<Value>(&text) else {
        return;
    };
    let Some(pid) = value["pid"].as_i64() else {
        return;
    };
    let pid = pid as i32;
    if pid <= 0 || pid == std::process::id() as i32 || !is_stray_service(pid) {
        return;
    }
    eprintln!("opencode-proxy: stopping stray service {pid}");
    unsafe {
        libc::kill(pid, libc::SIGTERM);
    }
    for _ in 0..20 {
        if !is_stray_service(pid) {
            return;
        }
        thread::sleep(Duration::from_millis(100));
    }
    if is_stray_service(pid) {
        unsafe {
            libc::kill(pid, libc::SIGKILL);
        }
    }
}

pub(crate) fn write_json_file(path: &Path, info: &Value) {
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    let temporary = path.with_file_name(format!("{name}.tmp-{}", std::process::id()));
    let mut file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(&temporary)
        .expect("cannot write service registration");
    let _ = file.write_all(info.to_string().as_bytes());
    let _ = file.sync_all();
    drop(file);
    fs::rename(temporary, path).expect("cannot install service registration");
}

fn registration_info(config: &Config) -> Value {
    json!({
        "id": config.service_id,
        "version": config.version,
        "url": config.url,
        "pid": std::process::id(),
        "password": config.password,
    })
}

/// Keep the CLI registration pointing at this proxy. A stray `serve --service`
/// can otherwise overwrite it and capture subsequent launches.
pub(crate) fn register(config: &Config) {
    write_json_file(&config.registration, &registration_info(config));
}

fn registration_current(config: &Config) -> bool {
    let expected = registration_info(config);
    fs::read_to_string(&config.registration)
        .ok()
        .and_then(|text| serde_json::from_str::<Value>(&text).ok())
        .as_ref()
        == Some(&expected)
}

/// Watch the registration's directory, not the file: registration writes use
/// rename, which replaces the inode a file watch would be bound to.
pub(crate) fn watch_registration(config: Arc<Config>) {
    let Some(directory) = config.registration.parent() else {
        return;
    };
    let watcher_config = config.clone();
    let mut watcher = match recommended_watcher(move |event: notify::Result<notify::Event>| {
        if event.is_ok() && !registration_current(&watcher_config) {
            register(&watcher_config);
        }
    }) {
        Ok(watcher) => watcher,
        Err(error) => {
            eprintln!("opencode-proxy: cannot watch service registration: {error}");
            return;
        }
    };
    if let Err(error) = watcher.watch(directory, RecursiveMode::NonRecursive) {
        eprintln!(
            "opencode-proxy: cannot watch {}: {error}",
            directory.display()
        );
        return;
    }
    if !registration_current(&config) {
        register(&config);
    }
    thread::spawn(move || {
        let _watcher = watcher;
        loop {
            thread::park();
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support;
    use std::os::unix::fs::MetadataExt;
    use std::path::PathBuf;

    #[test]
    fn registration_round_trips_and_is_private() {
        let config = Config {
            registration: PathBuf::from("/tmp/opencode/registration-test/service.json"),
            ..test_support::config()
        };
        let _ = fs::remove_file(&config.registration);
        assert!(!registration_current(&config));
        register(&config);
        assert!(registration_current(&config));
        let mode = fs::metadata(&config.registration).unwrap().mode() & 0o777;
        assert_eq!(mode, 0o600);
        fs::write(&config.registration, r#"{"id":"other"}"#).unwrap();
        assert!(!registration_current(&config));
        register(&config);
        assert!(registration_current(&config));
    }
}
