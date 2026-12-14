use crate::auth::basic;
use crate::backend::{backend_port, drop_backend, State};
use crate::config::Config;
use crate::http::request_agent;
use crate::routing::{allowed_directory, now_ms, read_connection, write_connection};
use rusqlite::params;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::io::Read;
use std::sync::{Arc, Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

/// Hold OpenCode's own leader lease so its servers stay followers. Without
/// this, whichever server claims the lease would run every workspace's
/// automations inside its own sandbox.
pub(crate) fn claim_leadership(config: &Config, owner: &str, force: bool) -> Result<bool, String> {
    let connection = write_connection(config)?;
    let now = now_ms();
    let value = json!({ "owner": owner, "until": now + 60_000 }).to_string();
    let changed = if force {
        connection.execute(
            "insert into kv (key, value, time_created, time_updated)
             values ('automation:leader', ?1, ?2, ?2)
             on conflict(key) do update set value = excluded.value,
             time_updated = excluded.time_updated",
            params![value, now],
        )
    } else {
        connection.execute(
            "insert into kv (key, value, time_created, time_updated)
             values ('automation:leader', ?1, ?2, ?2)
             on conflict(key) do update set value = excluded.value,
             time_updated = excluded.time_updated
             where json_extract(kv.value, '$.owner') = ?3
                or json_extract(kv.value, '$.until') <= ?2",
            params![value, now, owner],
        )
    }
    .map_err(|error| format!("cannot claim automation lease: {error}"))?;
    Ok(changed > 0)
}

/// Event automations are excluded: OpenCode only watches them from its leader
/// loop, which the proxy displaces. They have no `next_due_at`, so polling
/// cannot fire them and pause/resume would only cancel their watch.
fn due_automations(config: &Config) -> Result<Vec<(String, String, String)>, String> {
    let connection = read_connection(config)?;
    let mut statement = connection
        .prepare(
            "select id, directory, json_extract(trigger, '$.type') from automation
             where status = 'active'
               and json_extract(trigger, '$.type') != 'event'
               and ((next_due_at is not null and next_due_at <= ?1)
                    or (retry_at is not null and retry_at <= ?1))
             order by next_due_at",
        )
        .map_err(|error| format!("cannot query automations: {error}"))?;
    let rows = statement
        .query_map([now_ms()], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?))
        })
        .map_err(|error| format!("cannot read automations: {error}"))?;
    let mut due = Vec::new();
    for row in rows {
        match row {
            Ok(row) => due.push(row),
            Err(error) => eprintln!("opencode-proxy: automation row: {error}"),
        }
    }
    Ok(due)
}

/// Mirror OpenCode's non-forced completion for `at`: the forced run leaves the
/// row active with a past due time, so without this it would refire forever.
fn complete_one_off(config: &Config, id: &str) -> Result<(), String> {
    let connection = write_connection(config)?;
    connection
        .execute(
            "update automation set status = 'done', next_due_at = NULL, time_updated = ?2
             where id = ?1 and status = 'active' and json_extract(trigger, '$.type') = 'at'",
            params![id, now_ms()],
        )
        .map_err(|error| format!("cannot complete automation {id}: {error}"))?;
    Ok(())
}

/// OpenCode's own tick skips disabled projects, but the proxy is the leader,
/// so it has to apply the same `automations: false` kill switch. Documents are
/// ordered from built-in to project config, so the last explicit value wins.
fn automations_enabled(config: &Config, port: u16) -> bool {
    let url = format!("http://127.0.0.1:{port}/api/config");
    let response = match request_agent()
        .get(&url)
        .set("Authorization", &basic(&config.password))
        .call()
    {
        Ok(response) => response,
        Err(error) => {
            eprintln!("opencode-proxy: cannot read config for automation check: {error}");
            return true;
        }
    };
    let documents: Value = match serde_json::from_reader(response.into_reader()) {
        Ok(value) => value,
        Err(error) => {
            eprintln!("opencode-proxy: cannot parse config for automation check: {error}");
            return true;
        }
    };
    config_automations_enabled(&documents)
}

fn config_automations_enabled(documents: &Value) -> bool {
    let Some(documents) = documents.as_array() else {
        return true;
    };
    let mut enabled = true;
    for document in documents {
        if let Some(value) = document["info"]["automations"].as_bool() {
            enabled = value;
        }
    }
    enabled
}

/// Mirror OpenCode's tick: a disabled row keeps its schedule but backs off for
/// an hour instead of being reconsidered every polling cycle.
fn mark_disabled(config: &Config, id: &str) -> Result<(), String> {
    let connection = write_connection(config)?;
    let now = now_ms();
    connection
        .execute(
            "update automation set last_outcome = 'disabled', retry_at = ?2,
             time_updated = ?3 where id = ?1 and status = 'active'",
            params![id, now + 3_600_000, now],
        )
        .map_err(|error| format!("cannot disable automation {id}: {error}"))?;
    Ok(())
}

/// `resume` advances the slot and clears `retry_at` before `run`, and `run`
/// does not set it on failure. Restore a near-term retry so a failed daily
/// cron is not lost until tomorrow.
fn record_run_failure(config: &Config, id: &str) -> Result<(), String> {
    let connection = write_connection(config)?;
    connection
        .execute(
            "update automation set retry_at = ?2, time_updated = ?2
             where id = ?1 and status = 'active' and json_extract(trigger, '$.type') != 'at'",
            params![id, now_ms() + 300_000],
        )
        .map_err(|error| format!("cannot retry automation {id}: {error}"))?;
    Ok(())
}

/// Shell and code actions block for the whole run; prompt actions return
/// after admitting the prompt, while the model turn continues in the session.
fn automation_agent() -> &'static ureq::Agent {
    static AGENT: OnceLock<ureq::Agent> = OnceLock::new();
    AGENT.get_or_init(|| {
        ureq::builder()
            .timeout_connect(Duration::from_secs(5))
            .timeout(Duration::from_secs(600))
            .build()
    })
}

/// Post one automation action and return its response body. ureq turns 4xx/5xx
/// into `Err`, so a successful `Ok` already means the action was accepted.
fn post_automation_action(
    config: &Config,
    port: u16,
    id: &str,
    action: &str,
) -> Result<String, String> {
    let url = format!("http://127.0.0.1:{port}/api/experimental/automation/{id}/{action}");
    let response = automation_agent()
        .post(&url)
        .set("Authorization", &basic(&config.password))
        .send(std::io::empty())
        .map_err(|error| format!("HTTP {action}: {error}"))?;
    let status = response.status();
    let mut body = String::new();
    let _ = response.into_reader().read_to_string(&mut body);
    if status >= 300 {
        return Err(format!("HTTP {action}: {status}"));
    }
    Ok(body)
}

/// `run` returns the updated automation row, wrapped in `data`.
fn automation_info(body: &str) -> Option<Value> {
    let value: Value = serde_json::from_str(body).ok()?;
    Some(value.get("data").cloned().unwrap_or(value))
}

/// Fire one due automation in the backend whose sandbox covers its directory.
/// `resume` recomputes the next slot with OpenCode's own cron/TZ logic, and
/// `run` fires once without changing the schedule.
fn fire_automation(state: Arc<State>, id: String, directory: String, trigger: String) {
    let config = &state.config;
    let Some(root) = allowed_directory(config, &directory) else {
        eprintln!("opencode-proxy: automation {id}: workspace {directory} is not allowed");
        return;
    };
    let port = match backend_port(&state, &root) {
        Ok(port) => port,
        Err(error) => {
            eprintln!("opencode-proxy: automation {id}: {error}");
            return;
        }
    };
    if !automations_enabled(config, port) {
        if let Err(error) = mark_disabled(config, &id) {
            eprintln!("opencode-proxy: {error}");
        }
        return;
    }
    let mut paused = false;
    let mut failed = false;
    let mut run_body = String::new();
    for action in ["pause", "resume", "run"] {
        match post_automation_action(config, port, &id, action) {
            Ok(body) => {
                if action == "pause" {
                    paused = true;
                }
                if action == "run" {
                    run_body = body;
                }
            }
            Err(error) => {
                eprintln!("opencode-proxy: automation {id} {action}: {error}");
                if action == "pause" {
                    drop_backend(&state, &root);
                }
                failed = true;
                break;
            }
        }
    }
    if failed {
        if paused {
            for attempt in 0..3 {
                if post_automation_action(config, port, &id, "resume").is_ok() {
                    paused = false;
                    break;
                }
                if attempt < 2 {
                    thread::sleep(Duration::from_millis(500));
                }
            }
            if paused {
                eprintln!("opencode-proxy: automation {id} left paused; resume it manually");
            }
        }
        return;
    }
    let info = automation_info(&run_body);
    let status = info.as_ref().and_then(|value| value["status"].as_str());
    let outcome = info
        .as_ref()
        .and_then(|value| value["lastOutcome"].as_str());
    if status == Some("paused") {
        eprintln!("opencode-proxy: automation {id} was paused during its run; left as-is");
    } else if outcome == Some("failed") {
        if let Err(error) = record_run_failure(config, &id) {
            eprintln!("opencode-proxy: {error}");
        }
    } else if trigger == "at" {
        if let Err(error) = complete_one_off(config, &id) {
            eprintln!("opencode-proxy: {error}");
        }
    }
}

/// Dispatch only while holding OpenCode's leader lease. Without the lease a
/// backend ticks every workspace's automations inside its own sandbox.
pub(crate) fn scheduler(state: Arc<State>, owner: String, mut leader: bool) {
    // A failed startup claim must still be able to displace a live leader;
    // once claimed, renewals are conditional so two proxies cannot both lead.
    let mut claimed_once = leader;
    let mut last_claim = Instant::now();
    let mut last_success = if leader {
        Instant::now()
    } else {
        Instant::now() - Duration::from_secs(60)
    };
    let mut attempts: HashMap<String, Instant> = HashMap::new();
    let inflight = Arc::new(Mutex::new(HashSet::new()));
    loop {
        if last_claim.elapsed() >= Duration::from_secs(20) {
            last_claim = Instant::now();
            match claim_leadership(&state.config, &owner, !claimed_once) {
                Ok(true) => {
                    claimed_once = true;
                    leader = true;
                    last_success = Instant::now();
                }
                Ok(false) => leader = false,
                Err(error) => eprintln!("opencode-proxy: {error}"),
            }
        }
        if leader && last_success.elapsed() < Duration::from_secs(60) {
            attempts.retain(|_, time| time.elapsed() < Duration::from_secs(60));
            match due_automations(&state.config) {
                Ok(due) => {
                    for (id, directory, trigger) in due {
                        let busy = inflight.lock().unwrap().contains(&id);
                        if attempts.contains_key(&id) || busy {
                            continue;
                        }
                        attempts.insert(id.clone(), Instant::now());
                        inflight.lock().unwrap().insert(id.clone());
                        let state = state.clone();
                        let inflight = inflight.clone();
                        thread::spawn(move || {
                            fire_automation(state, id.clone(), directory, trigger);
                            inflight.lock().unwrap().remove(&id);
                        });
                    }
                }
                Err(error) => eprintln!("opencode-proxy: {error}"),
            }
        }
        thread::sleep(Duration::from_secs(1));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_automations_honors_last_explicit_value() {
        assert!(config_automations_enabled(&json!([])));
        assert!(config_automations_enabled(
            &json!([{"info":{"automations":false}},{"info":{"automations":true}}])
        ));
        assert!(!config_automations_enabled(
            &json!([{"info":{"automations":true}},{"info":{"automations":false}}])
        ));
        assert!(config_automations_enabled(
            &json!({"info":{"automations":false}})
        ));
    }

    #[test]
    fn automation_info_reads_wrapped_and_plain_responses() {
        let info =
            automation_info(r#"{"data":{"status":"active","lastOutcome":"failed"}}"#).unwrap();
        assert_eq!(info["status"].as_str(), Some("active"));
        assert_eq!(info["lastOutcome"].as_str(), Some("failed"));
        let info = automation_info(r#"{"status":"paused"}"#).unwrap();
        assert_eq!(info["status"].as_str(), Some("paused"));
        assert!(automation_info("not json").is_none());
    }
}
