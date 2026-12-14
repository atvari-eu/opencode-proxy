use crate::registration;
use serde_json::{json, Value};
use std::env;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;

pub(crate) struct Config {
    pub(crate) host: String,
    pub(crate) port: u16,
    pub(crate) opencode: String,
    /// Command prefix that wraps the backend, e.g. a sandbox runner. The CLI
    /// and `serve` arguments are appended. Empty runs the CLI directly.
    pub(crate) sandbox: Vec<String>,
    /// Optional one-shot command run before the first backend starts, e.g. to
    /// pull a sandbox profile that is not present on a fresh host.
    pub(crate) sandbox_init: Vec<String>,
    pub(crate) default_dir: PathBuf,
    pub(crate) allowed: Vec<PathBuf>,
    pub(crate) password: String,
    pub(crate) version: String,
    pub(crate) url: String,
    pub(crate) database: PathBuf,
    pub(crate) registration: PathBuf,
    pub(crate) service_id: String,
}

/// Assemble the configuration from the environment and the optional settings
/// file. Environment values win; an existing password file is reused.
pub(crate) fn load() -> Arc<Config> {
    let settings = read_settings();
    let host = env::var("OPENCODE_PROXY_HOST")
        .ok()
        .or_else(|| setting_string(&settings, "host"))
        .unwrap_or_else(|| panic!("missing OPENCODE_PROXY_HOST or settings.host"));
    let port: u16 = match env::var("OPENCODE_PROXY_PORT") {
        Ok(value) => value.parse().expect("bad OPENCODE_PROXY_PORT"),
        Err(_) => match settings.as_ref().and_then(|value| value.get("port")) {
            Some(Value::Number(value)) => u16::try_from(value.as_u64().unwrap_or(u64::MAX))
                .expect("settings.port must be a port number"),
            Some(_) => panic!("settings.port must be a number"),
            None => 49374,
        },
    };
    let config_file = env::var_os("OPENCODE_PROXY_CONFIG")
        .map(PathBuf::from)
        .or_else(|| setting_path(&settings, "configFile"))
        .unwrap_or_else(|| home().join(".config/opencode/service.json"));
    let state_home = env_path("XDG_STATE_HOME", home().join(".local/state"));
    let data_home = env_path("XDG_DATA_HOME", home().join(".local/share"));
    let allow_value = env::var("OPENCODE_PROXY_ALLOW")
        .ok()
        .or_else(|| setting_array(&settings, "workspaces").map(|paths| paths.join("\n")))
        .unwrap_or_default();
    let allowed = allow_value
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .filter_map(|line| fs::canonicalize(line).ok())
        .collect::<Vec<_>>();
    if allowed.is_empty() {
        panic!("no usable workspace: OPENCODE_PROXY_ALLOW or settings.workspaces must contain an existing directory");
    }
    let default_dir = env::var_os("OPENCODE_PROXY_DEFAULT_DIR")
        .map(PathBuf::from)
        .or_else(|| setting_path(&settings, "defaultWorkspace"))
        .and_then(|path| fs::canonicalize(path).ok())
        .or_else(|| allowed.first().cloned());
    let default_dir = default_dir.unwrap_or_else(|| allowed[0].clone());
    let opencode = env::var("OPENCODE_PROXY_OPENCODE")
        .ok()
        .or_else(|| setting_string(&settings, "opencode"))
        .unwrap_or_else(|| panic!("missing OPENCODE_PROXY_OPENCODE or settings.opencode"));
    let password = read_password(&config_file);
    let version = read_version(&opencode);
    Arc::new(Config {
        url: format!("http://{host}:{port}"),
        host,
        port,
        opencode,
        sandbox: command_prefix(
            "OPENCODE_PROXY_SANDBOX",
            setting_prefix(&settings, "sandbox"),
        ),
        sandbox_init: command_prefix(
            "OPENCODE_PROXY_SANDBOX_INIT",
            setting_prefix(&settings, "sandboxInit"),
        ),
        default_dir,
        allowed,
        password,
        version,
        database: data_home.join("opencode/opencode.db"),
        registration: state_home.join("opencode/service.json"),
        service_id: random_id(),
    })
}

fn required(name: &str) -> String {
    env::var(name).unwrap_or_else(|_| panic!("missing {name}"))
}

pub(crate) fn home() -> PathBuf {
    PathBuf::from(required("HOME"))
}

fn env_path(name: &str, fallback: PathBuf) -> PathBuf {
    env::var_os(name).map(PathBuf::from).unwrap_or(fallback)
}

/// A whitespace-separated command prefix, or a JSON array of strings when an
/// argument contains spaces. Both forms are operator-controlled config.
fn parse_command_prefix(value: &str) -> Vec<String> {
    let trimmed = value.trim();
    if trimmed.starts_with('[') {
        serde_json::from_str(trimmed).unwrap_or_else(|error| panic!("bad command prefix: {error}"))
    } else {
        trimmed.split_whitespace().map(str::to_owned).collect()
    }
}

/// Environment wins over the settings file; an explicitly empty value clears
/// a configured prefix.
fn command_prefix(name: &str, fallback: Option<Vec<String>>) -> Vec<String> {
    match env::var(name) {
        Ok(value) => parse_command_prefix(&value),
        Err(_) => fallback.unwrap_or_default(),
    }
}

/// Optional non-secret settings. Secrets stay in the environment or in the
/// service password file, never in this JSON.
fn read_settings() -> Option<Value> {
    let path = env::var_os("OPENCODE_PROXY_SETTINGS")?;
    let display = Path::new(&path).display();
    let text = fs::read_to_string(&path)
        .unwrap_or_else(|error| panic!("cannot read settings {display}: {error}"));
    Some(
        serde_json::from_str(&text)
            .unwrap_or_else(|error| panic!("bad settings {display}: {error}")),
    )
}

fn setting_string(settings: &Option<Value>, key: &str) -> Option<String> {
    settings.as_ref()?.get(key)?.as_str().map(str::to_owned)
}

fn setting_array(settings: &Option<Value>, key: &str) -> Option<Vec<String>> {
    settings.as_ref()?.get(key)?.as_array().map(|values| {
        values
            .iter()
            .map(|value| {
                value
                    .as_str()
                    .unwrap_or_else(|| panic!("settings.{key} must hold strings"))
                    .to_owned()
            })
            .collect()
    })
}

fn setting_path(settings: &Option<Value>, key: &str) -> Option<PathBuf> {
    setting_string(settings, key).map(PathBuf::from)
}

/// Sandbox prefixes accept either the array form or the env var's string form.
fn setting_prefix(settings: &Option<Value>, key: &str) -> Option<Vec<String>> {
    match settings.as_ref()?.get(key)? {
        Value::Array(_) => setting_array(settings, key),
        Value::String(value) => Some(parse_command_prefix(value)),
        _ => panic!("settings.{key} must be a string or an array of strings"),
    }
}

fn read_password(config_file: &Path) -> String {
    let text = fs::read_to_string(config_file).unwrap_or_default();
    let mut value: Value = serde_json::from_str(&text).unwrap_or_else(|_| json!({}));
    if let Some(password) = value["password"].as_str() {
        return password.to_owned();
    }
    // Hosts without an older OpenCode install have no service config yet.
    // Sandboxed agents read this file, so keep it JSON with a 0600 mode.
    let password = format!("{}{}", random_id(), random_id());
    value["password"] = json!(password);
    registration::write_json_file(config_file, &value);
    password
}

fn read_version(opencode: &str) -> String {
    let output = Command::new(opencode)
        .arg("--version")
        .output()
        .expect("cannot read opencode version");
    let text = String::from_utf8_lossy(&output.stdout);
    text.split_whitespace()
        .last()
        .expect("empty opencode version")
        .trim_start_matches('v')
        .to_owned()
}

pub(crate) fn random_id() -> String {
    let mut bytes = [0u8; 16];
    if let Ok(mut file) = fs::File::open("/dev/urandom") {
        let _ = file.read_exact(&mut bytes);
    }
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn command_prefix_accepts_words_and_json_arrays() {
        assert_eq!(
            parse_command_prefix("nono run --profile p --"),
            vec!["nono", "run", "--profile", "p", "--"]
        );
        assert_eq!(parse_command_prefix(r#"["a b", "--"]"#), vec!["a b", "--"]);
    }

    #[test]
    fn settings_helpers_read_typed_values() {
        let settings = Some(json!({
            "host": "100.64.0.1",
            "sandbox": ["nono", "run"]
        }));
        assert_eq!(
            setting_string(&settings, "host").as_deref(),
            Some("100.64.0.1")
        );
        assert_eq!(setting_string(&settings, "port"), None);
        assert_eq!(
            setting_array(&settings, "sandbox"),
            Some(vec!["nono".to_owned(), "run".to_owned()])
        );
        assert_eq!(
            setting_path(&settings, "host"),
            Some(PathBuf::from("100.64.0.1"))
        );
    }

    #[test]
    fn settings_prefix_accepts_string_and_array_forms() {
        let settings = Some(json!({
            "sandbox": "nono run --profile p --",
            "sandboxInit": ["nono", "pull", "p"]
        }));
        assert_eq!(
            setting_prefix(&settings, "sandbox"),
            Some(vec![
                "nono".to_owned(),
                "run".to_owned(),
                "--profile".to_owned(),
                "p".to_owned(),
                "--".to_owned()
            ])
        );
        assert_eq!(
            setting_prefix(&settings, "sandboxInit"),
            Some(vec!["nono".to_owned(), "pull".to_owned(), "p".to_owned()])
        );
    }
}
