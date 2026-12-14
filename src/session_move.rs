use crate::config::{home, Config};
use crate::routing::{allowed_directory, read_connection, session_directory};
use serde_json::Value;
use std::fs;
use std::path::{Component, Path, PathBuf};

/// Collapse `.` and `..` lexically so a relative move works even when the
/// source worktree has already been deleted.
fn normalize_path(path: &Path) -> PathBuf {
    let mut normalized = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                normalized.pop();
            }
            other => normalized.push(other.as_os_str()),
        }
    }
    normalized
}

/// The project root plus its registered worktrees. A session whose project
/// cannot be resolved must not fall through to a looser check.
fn session_project(config: &Config, id: &str) -> Result<(PathBuf, Vec<PathBuf>), String> {
    let connection = read_connection(config)?;
    let root: String = connection
        .query_row(
            "select p.worktree from session_v2 s join project p on s.project_id = p.id where s.id = ?1",
            [id],
            |row| row.get(0),
        )
        .map_err(|error| match error {
            rusqlite::Error::QueryReturnedNoRows => format!("cannot resolve project for session {id}"),
            error => format!("cannot read session project: {error}"),
        })?;
    let has_worktrees = connection
        .query_row(
            "select 1 from sqlite_master where type = 'table' and name = 'worktree'",
            [],
            |_| Ok(true),
        )
        .unwrap_or(false);
    let mut worktrees = Vec::new();
    if has_worktrees {
        let mut statement = connection
            .prepare(
                "select w.directory from worktree w join session_v2 s on s.project_id = w.project_id where s.id = ?1",
            )
            .map_err(|error| format!("cannot read worktrees: {error}"))?;
        let rows = statement
            .query_map([id], |row| row.get::<_, String>(0))
            .map_err(|error| format!("cannot read worktrees: {error}"))?;
        for row in rows {
            match row {
                Ok(directory) => worktrees.push(PathBuf::from(directory)),
                Err(error) => eprintln!("opencode-proxy: worktree row: {error}"),
            }
        }
    }
    Ok((PathBuf::from(root), worktrees))
}

/// Resolve a `session.move` destination. The move is routed by the destination
/// because the current directory's backend cannot see a parent workspace outside
/// its sandbox. OpenCode resolves relative destinations against the session's
/// current directory and `~` against home, so mirror that before checking the
/// allowlist. Every session stays inside its project; one in a worktree may only
/// move to that project's main directory.
fn destination(config: &Config, id: &str, value: &str) -> Result<PathBuf, String> {
    let Some(current) = session_directory(config, id)? else {
        // OpenCode answers unknown sessions; keep the default-backend fallback.
        return Ok(config.default_dir.clone());
    };
    let value = value.trim();
    let destination = if value == "~" || value.starts_with("~/") {
        home().join(value.trim_start_matches('~').trim_start_matches('/'))
    } else if Path::new(value).is_absolute() {
        PathBuf::from(value)
    } else {
        PathBuf::from(&current).join(value)
    };
    let destination = normalize_path(&destination);
    let allowed = allowed_directory(config, &destination.to_string_lossy())
        .ok_or_else(|| format!("workspace is not allowed: {}", destination.display()))?;
    let (root, worktrees) = session_project(config, id)?;
    let in_worktree = if worktrees.is_empty() {
        PathBuf::from(&current) != root
    } else {
        worktrees
            .iter()
            .any(|worktree| worktree != &root && Path::new(&current).starts_with(worktree))
    };
    let canonical_root = fs::canonicalize(&root).unwrap_or_else(|_| root.clone());
    if in_worktree {
        if allowed != canonical_root {
            return Err(format!(
                "worktree session can only move to {}",
                canonical_root.display()
            ));
        }
    } else if !allowed.starts_with(&canonical_root) {
        return Err(format!(
            "session can only move within {}",
            canonical_root.display()
        ));
    }
    Ok(allowed)
}

/// Parse the body of `POST /api/session/<id>/move` and resolve its routing
/// directory. An unusable body is an error, not a fallthrough to the default
/// backend, so the project restriction cannot be bypassed.
pub fn route_directory(config: &Config, id: &str, body: &[u8]) -> Result<PathBuf, String> {
    let value = serde_json::from_slice::<Value>(body)
        .map_err(|error| format!("invalid move body: {error}"))?;
    let value = value["directory"]
        .as_str()
        .ok_or_else(|| "missing move directory".to_owned())?;
    destination(config, id, value)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::{Backend, State};
    use crate::routing::route;
    use hyper::HeaderMap;
    use rusqlite::{params, Connection};
    use serde_json::json;
    use std::collections::{HashMap, HashSet};
    use std::process::Command;
    use std::sync::atomic::AtomicU16;
    use std::sync::{Arc, Mutex};

    fn test_setup(name: &str) -> (PathBuf, PathBuf, PathBuf, PathBuf) {
        let root = PathBuf::from("/tmp/opencode/move-routing").join(name);
        let project = root.join("project");
        let worktree = project.join(".worktrees/wt");
        let subdir = project.join("src");
        let other = root.join("other");
        fs::create_dir_all(&worktree).unwrap();
        fs::create_dir_all(&subdir).unwrap();
        fs::create_dir_all(&other).unwrap();
        let database = root.join("test.db");
        let connection = Connection::open(&database).unwrap();
        connection
            .execute(
                "create table if not exists session_v2 (id text primary key, project_id text not null, directory text not null)",
                [],
            )
            .unwrap();
        connection
            .execute(
                "create table if not exists project (id text primary key, worktree text not null)",
                [],
            )
            .unwrap();
        connection
            .execute(
                "create table if not exists worktree (project_id text not null, directory text not null)",
                [],
            )
            .unwrap();
        connection
            .execute(
                "insert or replace into project (id, worktree) values ('prj', ?1)",
                params![project.to_str().unwrap()],
            )
            .unwrap();
        for directory in [project.as_path(), worktree.as_path()] {
            connection
                .execute(
                    "insert or replace into worktree (project_id, directory) values ('prj', ?1)",
                    params![directory.to_str().unwrap()],
                )
                .unwrap();
        }
        for (id, project_id, directory) in [
            ("ses_wt", "prj", worktree.as_path()),
            ("ses_main", "prj", project.as_path()),
            ("ses_sub", "prj", subdir.as_path()),
            ("ses_noproj", "missing", subdir.as_path()),
        ] {
            connection
                .execute(
                    "insert or replace into session_v2 (id, project_id, directory) values (?1, ?2, ?3)",
                    params![id, project_id, directory.to_str().unwrap()],
                )
                .unwrap();
        }
        (project, worktree, other, database)
    }

    fn test_config(project: &Path, default_dir: &Path, database: &Path) -> Config {
        Config {
            host: "127.0.0.1".into(),
            port: 49374,
            opencode: "opencode".into(),
            sandbox: vec![],
            sandbox_init: vec![],
            default_dir: default_dir.to_path_buf(),
            allowed: vec![
                fs::canonicalize(project).unwrap(),
                fs::canonicalize(default_dir).unwrap(),
            ],
            password: "pw".into(),
            version: "2.5.1".into(),
            url: "http://127.0.0.1:49374".into(),
            database: database.to_path_buf(),
            registration: PathBuf::from("/tmp/opencode/service.json"),
            service_id: "test".into(),
        }
    }

    #[test]
    fn destination_is_resolved_and_checked() {
        let (project, _worktree, other, database) = test_setup("destination");
        let config = test_config(&project, &other, &database);
        let canonical = fs::canonicalize(&project).unwrap();
        assert_eq!(
            destination(&config, "ses_wt", project.to_str().unwrap()).unwrap(),
            canonical
        );
        assert_eq!(destination(&config, "ses_wt", "../..").unwrap(), canonical);
        assert_eq!(destination(&config, "ses_missing", ".").unwrap(), other);
        assert_eq!(
            destination(&config, "ses_missing", project.to_str().unwrap()).unwrap(),
            other
        );
        let error = destination(&config, "ses_wt", other.to_str().unwrap()).unwrap_err();
        assert!(
            error.contains("worktree session can only move to"),
            "{error}"
        );
        assert!(destination(&config, "ses_wt", "/tmp/opencode/does-not-exist").is_err());
    }

    #[test]
    fn move_from_main_directory_stays_in_project() {
        let (project, _worktree, other, database) = test_setup("main");
        let config = test_config(&project, &other, &database);
        assert_eq!(
            destination(&config, "ses_main", project.join("src").to_str().unwrap()).unwrap(),
            fs::canonicalize(project.join("src")).unwrap()
        );
        let error = destination(&config, "ses_main", other.to_str().unwrap()).unwrap_err();
        assert!(error.contains("session can only move within"), "{error}");
    }

    #[test]
    fn move_from_subdirectory_stays_in_project() {
        let (project, _worktree, other, database) = test_setup("subdir");
        let config = test_config(&project, &other, &database);
        assert_eq!(
            destination(&config, "ses_sub", project.to_str().unwrap()).unwrap(),
            fs::canonicalize(&project).unwrap()
        );
        let error = destination(&config, "ses_sub", other.to_str().unwrap()).unwrap_err();
        assert!(error.contains("session can only move within"), "{error}");
    }

    #[test]
    fn fails_closed_without_project() {
        let (project, _worktree, other, database) = test_setup("noproj");
        let config = test_config(&project, &other, &database);
        assert!(destination(&config, "ses_noproj", other.to_str().unwrap()).is_err());
    }

    #[test]
    fn route_rejects_unusable_bodies() {
        let (project, worktree, other, database) = test_setup("bodies");
        let config = test_config(&project, &other, &database);
        for body in ["not json", "{}", r#"{"directory":7}"#] {
            assert!(
                route_directory(&config, "ses_wt", body.as_bytes()).is_err(),
                "{body}"
            );
        }
        let _ = worktree;
    }

    #[test]
    fn routes_to_destination_backend() {
        let (project, worktree, other, database) = test_setup("route");
        let config = Arc::new(test_config(&project, &other, &database));
        let canonical_project = fs::canonicalize(&project).unwrap();
        let canonical_worktree = fs::canonicalize(&worktree).unwrap();
        let state = Arc::new(State {
            config,
            backends: Mutex::new(HashMap::from([
                (
                    canonical_project,
                    Backend {
                        port: 49410,
                        child: Command::new("sleep").arg("30").spawn().unwrap(),
                    },
                ),
                (
                    canonical_worktree,
                    Backend {
                        port: 49411,
                        child: Command::new("sleep").arg("30").spawn().unwrap(),
                    },
                ),
            ])),
            spawning: Mutex::new(HashSet::new()),
            next_port: AtomicU16::new(49412),
        });
        let body = json!({ "directory": project.to_str().unwrap() }).to_string();
        let port = route(
            &state,
            "POST",
            "/api/session/ses_wt/move",
            body.as_bytes(),
            &HeaderMap::new(),
        )
        .unwrap();
        assert_eq!(port, 49410);
        let worktree_path = format!("/api/experimental/worktree?directory={}", project.display());
        let port = route(&state, "GET", &worktree_path, &[], &HeaderMap::new()).unwrap();
        assert_eq!(port, 49410);
        for body in ["not json", "{}", r#"{"directory":7}"#] {
            assert!(
                route(
                    &state,
                    "POST",
                    "/api/session/ses_wt/move",
                    body.as_bytes(),
                    &HeaderMap::new(),
                )
                .is_err(),
                "{body}"
            );
        }
        let mut backends = state.backends.lock().unwrap();
        for backend in backends.values_mut() {
            let _ = backend.child.kill();
        }
    }
}
