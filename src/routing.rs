use crate::auth::authorized;
use crate::backend::{backend_port, State};
use crate::config::{home, Config};
use crate::events::{fan_space, respond_events};
use crate::http::{buffered_response, forward, json_response, Outcome};
use crate::upgrade::relay_upgrade;
use hyper::header::HeaderMap;
use rusqlite::{Connection, OpenFlags};
use serde_json::{json, Value};
use std::fs;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

/// Runs the synchronous routing/forwarding work in `spawn_blocking`. The
/// request body and headers are already collected by the hyper service.
pub(crate) fn process(
    method: String,
    path: String,
    headers: HeaderMap,
    body: Vec<u8>,
    state: Arc<State>,
) -> Outcome {
    let config = &state.config;
    if !path.starts_with("/auth/connect/") && !authorized(&headers, &config.password) {
        return Outcome::Response(json_response(401, json!({ "error": "unauthorized" })));
    }

    let clean_path = path.split('?').next().unwrap_or(&path);
    if clean_path == "/api/event" && method == "GET" {
        return respond_events(state, &path);
    }
    if clean_path == "/api/experimental/space/subscribe"
        || clean_path == "/api/experimental/space/unsubscribe"
    {
        return fan_space(config, clean_path, &body);
    }
    if clean_path == "/api/info" {
        return Outcome::Response(json_response(
            200,
            json!({
                "version": config.version,
                "pid": std::process::id(),
                "urls": [config.url],
                "hostname": config.host,
                "paths": { "tmp": "/tmp/opencode" },
                "capabilities": {},
            }),
        ));
    }

    let upgrade = headers
        .get("upgrade")
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.to_ascii_lowercase().contains("websocket"));
    let port = match route(&state, &method, &path, &body, &headers) {
        Ok(port) => port,
        Err(error) => match error.strip_prefix("__404__") {
            Some(message) => {
                return Outcome::Response(json_response(404, json!({ "error": message })));
            }
            None => {
                return Outcome::Response(json_response(400, json!({ "error": error })));
            }
        },
    };
    if upgrade {
        return relay_upgrade(port, &method, &path, &headers);
    }
    match forward(&method, port, &path, &headers, &body) {
        Ok(response) => buffered_response(response, &method),
        // Keep the backend's own status and error body: clients can then show
        // the real failure instead of a generic proxy error.
        Err(ureq::Error::Status(_, response)) => buffered_response(response, &method),
        Err(error) => Outcome::Response(json_response(
            502,
            json!({ "error": format!("backend request failed: {error}") }),
        )),
    }
}

/// Resolves the backend port for a request, without forwarding it. Callers
/// forward themselves, so upgrade requests can bypass the HTTP client.
pub(crate) fn route(
    state: &Arc<State>,
    method: &str,
    path: &str,
    body: &[u8],
    headers: &HeaderMap,
) -> Result<u16, String> {
    let config = &*state.config;
    let clean_path = path.split('?').next().unwrap_or(path);
    let mut directory = config.default_dir.clone();
    if clean_path == "/api/session" && method == "POST" {
        if let Ok(value) = serde_json::from_slice::<Value>(&body) {
            if let Some(value) = value["location"]["directory"].as_str() {
                directory = location_directory(config, value)?;
            }
        }
    } else if clean_path == "/api/experimental/automation" && method == "POST" {
        if let Ok(value) = serde_json::from_slice::<Value>(&body) {
            // OpenCode resolves `session.location.directory` before the
            // body's `directory`; reject conflicts instead of routing to
            // a sandbox that cannot read the session's project.
            let session_dir = match value["sessionID"].as_str() {
                Some(id) => allowed_session_directory(config, id)?,
                None => None,
            };
            let body_dir = value["directory"]
                .as_str()
                .map(|value| {
                    allowed_directory(config, value)
                        .ok_or_else(|| format!("workspace is not allowed: {value}"))
                })
                .transpose()?;
            directory = match (session_dir, body_dir) {
                (Some(session), Some(body)) if session != body => {
                    return Err(format!(
                        "session directory {} conflicts with body directory {}",
                        session.display(),
                        body.display()
                    ));
                }
                (Some(session), _) => session,
                (None, Some(body)) => body,
                (None, None) => config.default_dir.clone(),
            };
            // The runner's sandbox is chosen from `automation.directory`,
            // so a prompt targeting a session elsewhere would execute
            // outside that sandbox.
            if let Some(target) = value["action"]["to"]["session"].as_str() {
                let target_dir = allowed_session_directory(config, target)?
                    .ok_or_else(|| format!("unknown target session: {target}"))?;
                if target_dir != directory {
                    return Err(format!(
                        "target session directory {} differs from automation directory {}",
                        target_dir.display(),
                        directory.display()
                    ));
                }
            }
        }
    } else if clean_path == "/api/experimental/automation" && method == "GET" {
        if let Some(query) = path.split_once('?').map(|(_, query)| query) {
            for pair in query.split('&') {
                if let Some(value) = pair.strip_prefix("directory=") {
                    let decoded = percent_decode(value);
                    directory = allowed_directory(config, &decoded)
                        .ok_or_else(|| format!("workspace is not allowed: {decoded}"))?;
                } else if let Some(value) = pair.strip_prefix("sessionID=") {
                    if let Some(value) = allowed_session_directory(config, &percent_decode(value))?
                    {
                        directory = value;
                    }
                }
            }
        }
    } else if let Some(id) = automation_id_from_path(clean_path) {
        let value = automation_directory(config, &id)?
            .ok_or_else(|| format!("__404__no such automation: {id}"))?;
        directory = allowed_directory(config, &value)
            .ok_or_else(|| format!("workspace is not allowed: {value}"))?;
    } else if let Some(rest) = clean_path.strip_prefix("/api/session/") {
        let session_id = percent_decode(rest.split('/').next().unwrap_or(""));
        if method == "POST" && rest.split('/').nth(1) == Some("move") {
            directory = crate::session_move::route_directory(config, &session_id, body)?;
        } else if let Some(value) = allowed_session_directory(config, &session_id)? {
            directory = value;
        } else {
            directory = allowed_directory(config, &config.default_dir.to_string_lossy())
                .unwrap_or_else(|| config.default_dir.clone());
        }
    } else {
        let query_header = headers.get("x-opencode-directory");
        if let Some(header) = query_header.and_then(|value| value.to_str().ok()) {
            let decoded = percent_decode(header);
            directory = location_directory(config, &decoded)?;
        } else if let Some(query) = path.split_once('?').map(|(_, query)| query) {
            for pair in query.split('&') {
                let value = pair
                    .strip_prefix("location%5Bdirectory%5D=")
                    .or_else(|| pair.strip_prefix("location[directory]="))
                    .or_else(|| pair.strip_prefix("directory="));
                if let Some(value) = value {
                    let decoded = percent_decode(value);
                    directory = location_directory(config, &decoded)?;
                }
            }
        }
    }
    let port = backend_port(state, &directory)?;
    Ok(port)
}

pub(crate) fn allowed_directory(config: &Config, value: &str) -> Option<PathBuf> {
    let path = fs::canonicalize(value).ok()?;
    config
        .allowed
        .iter()
        .any(|root| path == *root || path.starts_with(root))
        .then_some(path)
}

/// Mobile clients use the home directory as an unscoped location for global
/// endpoints such as /api/form. Serve those from the default backend instead
/// of rejecting a path that is intentionally outside the workspace list.
fn location_directory(config: &Config, value: &str) -> Result<PathBuf, String> {
    let home = fs::canonicalize(home()).unwrap_or_else(|_| home());
    if fs::canonicalize(value).ok().as_deref() == Some(home.as_path()) {
        return Ok(config.default_dir.clone());
    }
    allowed_directory(config, value).ok_or_else(|| format!("workspace is not allowed: {value}"))
}

pub(crate) fn read_connection(config: &Config) -> Result<Connection, String> {
    let connection = Connection::open_with_flags(
        &config.database,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(|error| format!("cannot open database: {error}"))?;
    connection
        .busy_timeout(Duration::from_secs(5))
        .map_err(|error| format!("cannot set busy timeout: {error}"))?;
    Ok(connection)
}

pub(crate) fn write_connection(config: &Config) -> Result<Connection, String> {
    let connection = Connection::open_with_flags(
        &config.database,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(|error| format!("cannot open database: {error}"))?;
    connection
        .busy_timeout(Duration::from_secs(5))
        .map_err(|error| format!("cannot set busy timeout: {error}"))?;
    Ok(connection)
}

pub(crate) fn session_directory(
    config: &Config,
    session_id: &str,
) -> Result<Option<String>, String> {
    let connection = read_connection(config)?;
    match connection.query_row(
        // Archived sessions still need their own workspace: the mobile app
        // and TUI load diff/log before they can restore one.
        "select directory from session_v2 where id = ?1",
        [session_id],
        |row| row.get(0),
    ) {
        Ok(directory) => Ok(Some(directory)),
        Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
        Err(error) => Err(format!("cannot read session directory: {error}")),
    }
}

pub(crate) fn allowed_session_directory(
    config: &Config,
    id: &str,
) -> Result<Option<PathBuf>, String> {
    match session_directory(config, id)? {
        Some(value) => allowed_directory(config, &value)
            .map(Some)
            .ok_or_else(|| format!("workspace is not allowed: {value}")),
        None => Ok(None),
    }
}

pub(crate) fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_millis() as i64)
        .unwrap_or(0)
}

pub(crate) fn automation_directory(config: &Config, id: &str) -> Result<Option<String>, String> {
    let connection = read_connection(config)?;
    match connection.query_row(
        "select directory from automation where id = ?1",
        [id],
        |row| row.get(0),
    ) {
        Ok(directory) => Ok(Some(directory)),
        Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
        Err(error) => Err(format!("cannot read automation directory: {error}")),
    }
}

/// Path segments are percent-encoded by the API client, and the backend
/// decodes them before matching. Decode here too or the DB lookup misses and
/// the request silently falls through to the default backend.
pub(crate) fn automation_id_from_path(path: &str) -> Option<String> {
    let rest = path.strip_prefix("/api/experimental/automation/")?;
    let id = rest.split('/').next().unwrap_or("");
    (!id.is_empty()).then(|| percent_decode(id))
}

pub(crate) fn percent_decode(value: &str) -> String {
    let bytes = value.as_bytes();
    let mut output = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' && index + 2 < bytes.len() {
            if let (Some(high), Some(low)) = (
                (bytes[index + 1] as char).to_digit(16),
                (bytes[index + 2] as char).to_digit(16),
            ) {
                output.push((high * 16 + low) as u8);
                index += 3;
                continue;
            }
        }
        output.push(bytes[index]);
        index += 1;
    }
    String::from_utf8_lossy(&output).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support;

    #[test]
    fn automation_paths_are_routed_by_id() {
        assert_eq!(
            automation_id_from_path("/api/experimental/automation/aut_123/run").as_deref(),
            Some("aut_123")
        );
        assert_eq!(
            automation_id_from_path("/api/experimental/automation/aut_123").as_deref(),
            Some("aut_123")
        );
        assert_eq!(
            automation_id_from_path("/api/experimental/automation/%61ut_123").as_deref(),
            Some("aut_123")
        );
        assert_eq!(
            automation_id_from_path("/api/experimental/automation"),
            None
        );
    }

    #[test]
    fn percent_decode_handles_escapes_and_incomplete_sequences() {
        assert_eq!(percent_decode("plain"), "plain");
        assert_eq!(percent_decode("a%20b"), "a b");
        assert_eq!(percent_decode("%E2%9C%93"), "✓");
        assert_eq!(percent_decode("a%2"), "a%2");
        assert_eq!(percent_decode("a+ b"), "a+ b");
    }

    #[test]
    fn allowed_directory_accepts_subdirectories_and_rejects_others() {
        let root = PathBuf::from("/tmp/opencode/allowed-root");
        let child = root.join("child");
        fs::create_dir_all(&child).unwrap();
        let config = Config {
            allowed: vec![fs::canonicalize(&root).unwrap()],
            ..test_support::config()
        };
        assert_eq!(
            allowed_directory(&config, child.to_str().unwrap()),
            Some(fs::canonicalize(&child).unwrap())
        );
        assert_eq!(
            allowed_directory(&config, root.to_str().unwrap()),
            Some(fs::canonicalize(&root).unwrap())
        );
        assert!(allowed_directory(&config, "/tmp/opencode/not-allowed").is_none());
    }
}
