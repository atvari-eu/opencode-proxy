use crate::http::{json_response, Outcome};
use hyper::header::{HeaderMap, HeaderName, HeaderValue};
use hyper::upgrade::Upgraded;
use hyper_util::rt::TokioIo;
use serde_json::json;
use std::io::{Read, Write};
use std::net::TcpStream;
use std::time::Duration;

/// Negotiates a WebSocket upgrade against the backend over a fresh TCP
/// connection. The backend's 101 headers are returned with the outcome; the
/// hyper service sends them and then pipes the upgraded client socket to this
/// backend socket in both directions. ureq cannot carry `Upgrade`, so this
/// bypasses `forward`.
pub(crate) fn relay_upgrade(port: u16, method: &str, path: &str, headers: &HeaderMap) -> Outcome {
    let mut upstream = match TcpStream::connect(("127.0.0.1", port)) {
        Ok(stream) => stream,
        Err(error) => {
            return Outcome::Response(json_response(
                502,
                json!({ "error": format!("backend connect failed: {error}") }),
            ));
        }
    };
    upstream.set_nodelay(true).ok();
    let mut raw = Vec::new();
    let _ = write!(raw, "{method} {path} HTTP/1.1\r\n");
    let mut host = false;
    for (name, value) in headers.iter() {
        if name.as_str().eq_ignore_ascii_case("host") {
            host = true;
            continue;
        }
        let Ok(value) = value.to_str() else {
            continue;
        };
        let _ = write!(raw, "{}: {}\r\n", name.as_str(), value);
    }
    if !host {
        let _ = write!(raw, "Host: 127.0.0.1:{port}\r\n");
    }
    let _ = write!(raw, "\r\n");
    if upstream
        .write_all(&raw)
        .and_then(|_| upstream.flush())
        .is_err()
    {
        return Outcome::Response(json_response(
            502,
            json!({ "error": "backend request failed" }),
        ));
    }

    // Read the backend's response head before either socket is handed over.
    upstream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .ok();
    let mut head = Vec::new();
    let mut byte = [0u8; 1];
    loop {
        match upstream.read(&mut byte) {
            Ok(0) | Err(_) => {
                return Outcome::Response(json_response(
                    502,
                    json!({ "error": "backend upgrade failed" }),
                ));
            }
            Ok(_) => {
                head.push(byte[0]);
                if head.ends_with(b"\r\n\r\n") {
                    break;
                }
                if head.len() > 16384 {
                    return Outcome::Response(json_response(
                        502,
                        json!({ "error": "backend upgrade response too large" }),
                    ));
                }
            }
        }
    }
    upstream.set_read_timeout(None).ok();
    upstream.set_nonblocking(true).ok();
    let text = String::from_utf8_lossy(&head);
    let status = text
        .split_whitespace()
        .nth(1)
        .and_then(|value| value.parse::<u16>().ok())
        .unwrap_or(0);
    if status != 101 {
        return Outcome::Response(json_response(
            502,
            json!({ "error": format!("backend upgrade refused: {status}") }),
        ));
    }

    let mut response_headers = Vec::new();
    for line in text.lines().skip(1) {
        let Some((name, value)) = line.split_once(':') else {
            continue;
        };
        let name = name.trim();
        let lower = name.to_ascii_lowercase();
        if matches!(
            lower.as_str(),
            "connection" | "upgrade" | "transfer-encoding" | "content-length"
        ) {
            continue;
        }
        if let (Ok(name), Ok(value)) = (
            HeaderName::from_bytes(name.as_bytes()),
            HeaderValue::from_str(value.trim()),
        ) {
            response_headers.push((name, value));
        }
    }
    Outcome::Upgrade {
        headers: response_headers,
        upstream,
    }
}

/// Pipes an upgraded client connection to the backend until either side ends.
pub(crate) async fn pipe_upgrade(client: Upgraded, upstream: TcpStream) {
    let Ok(upstream) = tokio::net::TcpStream::from_std(upstream) else {
        return;
    };
    let (mut client_read, mut client_write) = tokio::io::split(TokioIo::new(client));
    let (mut backend_read, mut backend_write) = tokio::io::split(upstream);
    let _ = tokio::join!(
        tokio::io::copy(&mut client_read, &mut backend_write),
        tokio::io::copy(&mut backend_read, &mut client_write),
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::http::{empty_body, Body};
    use hyper::body::Incoming;
    use hyper::service::service_fn;
    use hyper::{Request, Response, StatusCode};
    use std::convert::Infallible;
    use std::io::BufRead;
    use std::thread;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[tokio::test]
    async fn relay_upgrade_negotiates_and_pipes_both_ways() {
        // A fake backend: answers the upgrade with 101 and echoes bytes back.
        let backend_listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let backend_port = backend_listener.local_addr().unwrap().port();
        thread::spawn(move || {
            let (socket, _) = backend_listener.accept().unwrap();
            let mut reader = std::io::BufReader::new(socket.try_clone().expect("clone"));
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            assert_eq!(line.trim(), "GET /api/experimental/client-mcp HTTP/1.1");
            loop {
                line.clear();
                reader.read_line(&mut line).unwrap();
                if line == "\r\n" || line.is_empty() {
                    break;
                }
            }
            let mut writer = socket;
            writer
                .write_all(
                    b"HTTP/1.1 101 Switching Protocols\r\n\
                      Upgrade: websocket\r\n\
                      Sec-WebSocket-Accept: fakeaccept\r\n\r\n",
                )
                .unwrap();
            let mut buffer = [0u8; 64];
            while let Ok(count) = writer.read(&mut buffer) {
                if count == 0 {
                    break;
                }
                let mut reply = b"echo:".to_vec();
                reply.extend_from_slice(&buffer[..count]);
                if writer.write_all(&reply).is_err() {
                    break;
                }
            }
        });

        // A hyper server that relays upgrades to the fake backend.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let server_port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let service = service_fn(move |mut request: Request<Incoming>| {
                    let upgrade = hyper::upgrade::on(&mut request);
                    let (parts, _) = request.into_parts();
                    let path = parts.uri.to_string();
                    let outcome = relay_upgrade(backend_port, "GET", &path, &parts.headers);
                    async move {
                        let Outcome::Upgrade { headers, upstream } = outcome else {
                            return Ok::<Response<Body>, Infallible>(json_response(
                                502,
                                json!({ "error": "upgrade failed" }),
                            ));
                        };
                        tokio::spawn(async move {
                            if let Ok(client) = upgrade.await {
                                pipe_upgrade(client, upstream).await;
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
                        Ok(response)
                    }
                });
                tokio::spawn(async move {
                    let _ = hyper::server::conn::http1::Builder::new()
                        .serve_connection(TokioIo::new(stream), service)
                        .with_upgrades()
                        .await;
                });
            }
        });

        // The client: raw upgrade request, then the handshake and payload.
        let mut client = tokio::net::TcpStream::connect(("127.0.0.1", server_port))
            .await
            .unwrap();
        client
            .write_all(
                b"GET /api/experimental/client-mcp HTTP/1.1\r\n\
                  Host: localhost\r\n\
                  Upgrade: websocket\r\n\
                  Connection: Upgrade\r\n\
                  Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\
                  Sec-WebSocket-Version: 13\r\n\r\n",
            )
            .await
            .unwrap();

        let mut head = Vec::new();
        let mut byte = [0u8; 1];
        loop {
            client.read_exact(&mut byte).await.unwrap();
            head.push(byte[0]);
            if head.ends_with(b"\r\n\r\n") {
                break;
            }
        }
        let head = String::from_utf8_lossy(&head);
        assert!(head.starts_with("HTTP/1.1 101 "), "head: {head}");
        assert!(head.to_ascii_lowercase().contains("sec-websocket-accept"));

        client.write_all(b"ping").await.unwrap();
        let mut reply = [0u8; 8];
        client.read_exact(&mut reply).await.unwrap();
        assert_eq!(&reply, b"echo:pin");
    }
}
