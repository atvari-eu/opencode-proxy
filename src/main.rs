mod auth;
mod automations;
mod backend;
mod config;
mod events;
mod http;
mod registration;
mod routing;
mod session_move;
mod upgrade;

#[cfg(test)]
mod test_support;

use automations::{claim_leadership, scheduler};
use backend::{backend_port, State};
use config::random_id;
use http::{empty_body, json_response, stream_body, Outcome};
use http_body_util::BodyExt;
use hyper::body::Incoming;
use hyper::header::{HeaderName, HeaderValue};
use hyper::service::service_fn;
use hyper::{Request, Response, StatusCode};
use hyper_util::rt::TokioIo;
use registration::{evict_stray, init_sandbox, register, watch_registration};
use routing::process;
use serde_json::json;
use std::collections::{HashMap, HashSet};
use std::net::SocketAddr;
use std::sync::atomic::AtomicU16;
use std::sync::{Arc, Mutex};
use std::thread;
use upgrade::pipe_upgrade;

#[tokio::main]
async fn main() {
    let config = config::load();
    if std::env::var_os("OPENCODE_PROXY_NONO").is_some()
        && config.sandbox.is_empty()
        && config.sandbox_init.is_empty()
    {
        eprintln!("opencode-proxy: OPENCODE_PROXY_NONO is unused; set OPENCODE_PROXY_SANDBOX and OPENCODE_PROXY_SANDBOX_INIT (or settings.sandbox / settings.sandboxInit) instead");
    }
    evict_stray(&config);
    register(&config);
    watch_registration(config.clone());
    init_sandbox(&config);
    // Claim before any backend starts, otherwise the first one can tick other
    // workspaces' automations inside the default sandbox during boot.
    let owner = random_id();
    let leader = match claim_leadership(&config, &owner, true) {
        Ok(claimed) => claimed,
        Err(error) => {
            eprintln!("opencode-proxy: cannot claim automation lease: {error}");
            false
        }
    };
    let state = Arc::new(State {
        config: config.clone(),
        backends: Mutex::new(HashMap::new()),
        spawning: Mutex::new(HashSet::new()),
        next_port: AtomicU16::new(49400),
    });
    if let Err(error) = backend_port(&state, &config.default_dir) {
        panic!("default backend did not start: {error}");
    }
    let scheduler_state = state.clone();
    thread::spawn(move || scheduler(scheduler_state, owner, leader));
    let address: SocketAddr = format!("{}:{}", config.host, config.port)
        .parse()
        .expect("bad listen address");
    let mut addresses = vec![address];
    // Claim the default loopback port too, so a stray `serve --service` cannot
    // advertise a competing registration on it. Local clients use this socket.
    let loopback: SocketAddr = format!("127.0.0.1:{}", config.port)
        .parse()
        .expect("bad loopback address");
    if loopback != address {
        addresses.push(loopback);
    }

    let mut listeners = Vec::new();
    for address in addresses {
        match tokio::net::TcpListener::bind(address).await {
            Ok(listener) => listeners.push(listener),
            Err(error) if address == loopback => {
                eprintln!("opencode-proxy: cannot bind loopback: {error}")
            }
            Err(error) => panic!("cannot bind proxy: {error}"),
        }
    }
    let mut workers = Vec::new();
    for listener in listeners {
        let state = state.clone();
        workers.push(tokio::spawn(async move {
            loop {
                let (stream, _) = match listener.accept().await {
                    Ok(accepted) => accepted,
                    Err(error) => {
                        eprintln!("opencode-proxy: accept failed: {error}");
                        continue;
                    }
                };
                let state = state.clone();
                tokio::spawn(async move {
                    let service = service_fn(move |request| serve(request, state.clone()));
                    if let Err(error) = hyper::server::conn::http1::Builder::new()
                        .serve_connection(TokioIo::new(stream), service)
                        .with_upgrades()
                        .await
                    {
                        eprintln!("opencode-proxy: connection error: {error}");
                    }
                });
            }
        }));
    }
    for worker in workers {
        let _ = worker.await;
    }
}

/// The hyper service: collect the body, run the synchronous proxy logic off
/// the runtime, and turn its outcome into a response (including upgrades).
async fn serve(
    mut request: Request<Incoming>,
    state: Arc<State>,
) -> Result<Response<http::Body>, std::convert::Infallible> {
    let upgrade = hyper::upgrade::on(&mut request);
    let (parts, incoming) = request.into_parts();
    let method = parts.method.as_str().to_owned();
    let path = parts.uri.to_string();
    let body = incoming
        .collect()
        .await
        .map(|data| data.to_bytes().to_vec())
        .unwrap_or_default();
    let outcome =
        tokio::task::spawn_blocking(move || process(method, path, parts.headers, body, state))
            .await
            .unwrap_or_else(|_| {
                Outcome::Response(json_response(
                    500,
                    json!({ "error": "proxy worker failed" }),
                ))
            });
    Ok(match outcome {
        Outcome::Response(response) => response,
        Outcome::Stream(stream) => {
            let mut response = Response::new(stream_body(stream.receiver));
            *response.status_mut() =
                StatusCode::from_u16(stream.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
            for (name, value) in stream.headers {
                if let (Ok(name), Ok(value)) = (
                    HeaderName::from_bytes(name.as_bytes()),
                    HeaderValue::from_str(&value),
                ) {
                    response.headers_mut().insert(name, value);
                }
            }
            response
        }
        Outcome::Upgrade { headers, upstream } => {
            tokio::spawn(async move {
                match upgrade.await {
                    Ok(client) => pipe_upgrade(client, upstream).await,
                    Err(error) => eprintln!("opencode-proxy: upgrade failed: {error}"),
                }
            });
            let mut response = Response::new(empty_body());
            *response.status_mut() = StatusCode::SWITCHING_PROTOCOLS;
            response
                .headers_mut()
                .insert("connection", HeaderValue::from_static("Upgrade"));
            response
                .headers_mut()
                .insert("upgrade", HeaderValue::from_static("websocket"));
            for (name, value) in headers {
                response.headers_mut().insert(name, value);
            }
            response
        }
    })
}
