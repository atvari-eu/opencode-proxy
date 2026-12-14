use bytes::Bytes;
use http_body::Frame;
use http_body_util::combinators::BoxBody;
use http_body_util::{BodyExt, Full, StreamBody};
use hyper::header::{HeaderMap, HeaderName, HeaderValue};
use hyper::{Response, StatusCode};
use serde_json::{json, Value};
use std::io::{self, ErrorKind, Read, Write};
use std::net::TcpStream;
use std::sync::OnceLock;
use std::time::Duration;
use tokio::sync::mpsc as async_mpsc;
use tokio_stream::wrappers::ReceiverStream;
use tokio_stream::StreamExt;

pub(crate) type Body = BoxBody<Bytes, io::Error>;

pub(crate) fn full_body(bytes: Vec<u8>) -> Body {
    Full::new(Bytes::from(bytes))
        .map_err(|never| match never {})
        .boxed()
}

pub(crate) fn empty_body() -> Body {
    full_body(Vec::new())
}

pub(crate) fn stream_body(receiver: async_mpsc::Receiver<Result<Bytes, io::Error>>) -> Body {
    StreamBody::new(ReceiverStream::new(receiver).map(|item| item.map(Frame::data))).boxed()
}

/// Bridges the sync response writers to hyper's streaming bodies. Used from
/// `spawn_blocking`, hence `blocking_send`.
pub(crate) struct ChannelWriter(async_mpsc::Sender<Result<Bytes, io::Error>>);

impl Write for ChannelWriter {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        self.0
            .blocking_send(Ok(Bytes::copy_from_slice(data)))
            .map_err(|_| io::Error::new(ErrorKind::BrokenPipe, "stream closed"))?;
        Ok(data.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

pub(crate) fn body_channel() -> (
    ChannelWriter,
    async_mpsc::Receiver<Result<Bytes, io::Error>>,
) {
    let (sender, receiver) = async_mpsc::channel(16);
    (ChannelWriter(sender), receiver)
}

pub(crate) struct StreamOutcome {
    pub(crate) status: u16,
    pub(crate) headers: Vec<(String, String)>,
    pub(crate) receiver: async_mpsc::Receiver<Result<Bytes, io::Error>>,
}

pub(crate) enum Outcome {
    Response(Response<Body>),
    Stream(StreamOutcome),
    Upgrade {
        headers: Vec<(HeaderName, HeaderValue)>,
        upstream: TcpStream,
    },
}

pub(crate) fn stream_agent() -> &'static ureq::Agent {
    static AGENT: OnceLock<ureq::Agent> = OnceLock::new();
    AGENT.get_or_init(|| {
        ureq::builder()
            .timeout_connect(Duration::from_secs(5))
            .timeout_read(Duration::from_secs(60))
            .build()
    })
}

pub(crate) fn request_agent() -> &'static ureq::Agent {
    static AGENT: OnceLock<ureq::Agent> = OnceLock::new();
    AGENT.get_or_init(|| {
        ureq::builder()
            .timeout_connect(Duration::from_secs(5))
            .timeout(Duration::from_secs(30))
            .build()
    })
}

pub(crate) fn forward(
    method: &str,
    port: u16,
    path: &str,
    headers: &HeaderMap,
    body: &[u8],
) -> Result<ureq::Response, ureq::Error> {
    let url = format!("http://127.0.0.1:{port}{path}");
    let mut request = ureq::request(method, &url);
    for (name, value) in headers.iter() {
        let lower = name.as_str().to_ascii_lowercase();
        if matches!(
            lower.as_str(),
            "host" | "content-length" | "connection" | "accept-encoding" | "transfer-encoding"
        ) {
            continue;
        }
        let Ok(value) = value.to_str() else {
            continue;
        };
        request = request.set(name.as_str(), value);
    }
    // An uncompressed reply keeps its Content-Length; Hex 3.4.0's raw HTTP
    // client cannot decode chunked bodies.
    request = request.set("Accept-Encoding", "identity");
    if body.is_empty() {
        request.call()
    } else {
        request.send_bytes(body)
    }
}

pub(crate) fn json_response(status: u16, value: Value) -> Response<Body> {
    let mut response = Response::new(full_body(value.to_string().into_bytes()));
    *response.status_mut() =
        StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    response
        .headers_mut()
        .insert("content-type", HeaderValue::from_static("application/json"));
    response
}

pub(crate) fn empty_response(status: u16) -> Response<Body> {
    let mut response = Response::new(empty_body());
    *response.status_mut() =
        StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    response
}

/// Forwards a backend response as a buffered hyper body. Hyper sets
/// Content-Length from a full body, so raw clients never see chunk framing.
/// Event streams and WebSocket upgrades are handled before this path.
pub(crate) fn buffered_response(response: ureq::Response, method: &str) -> Outcome {
    let status = response.status();
    let no_body =
        method == "HEAD" || (100..200).contains(&status) || status == 204 || status == 304;
    let mut headers = Vec::new();
    for name in response.headers_names() {
        let lower = name.to_ascii_lowercase();
        if matches!(
            lower.as_str(),
            "connection" | "transfer-encoding" | "content-length" | "content-encoding"
        ) {
            continue;
        }
        if let Some(value) = response.header(&name) {
            headers.push((name, value.to_owned()));
        }
    }
    let mut bytes = Vec::new();
    if !no_body {
        if let Err(error) = response.into_reader().read_to_end(&mut bytes) {
            return Outcome::Response(json_response(
                502,
                json!({ "error": format!("backend read failed: {error}") }),
            ));
        }
    }
    let length = bytes.len();
    let mut out = Response::new(full_body(bytes));
    *out.status_mut() = StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    if !no_body {
        out.headers_mut()
            .insert("content-length", HeaderValue::from(length as u64));
    }
    for (name, value) in headers {
        if let (Ok(name), Ok(value)) = (
            HeaderName::from_bytes(name.as_bytes()),
            HeaderValue::from_str(&value),
        ) {
            out.headers_mut().insert(name, value);
        }
    }
    Outcome::Response(out)
}

pub(crate) fn write_chunk(out: &mut dyn Write, data: &[u8]) -> bool {
    if data.is_empty() {
        return true;
    }
    out.write_all(data).is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::thread;

    #[test]
    fn forwarded_responses_are_buffered_with_content_length() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let backend = thread::spawn(move || {
            let (mut socket, _) = listener.accept().unwrap();
            let mut request = Vec::new();
            let mut buffer = [0u8; 4096];
            while !request.windows(4).any(|window| window == b"\r\n\r\n") {
                let count = socket.read(&mut buffer).unwrap();
                if count == 0 {
                    break;
                }
                request.extend_from_slice(&buffer[..count]);
            }
            let request = String::from_utf8_lossy(&request).to_ascii_lowercase();
            assert!(request.contains("accept-encoding: identity"), "{request}");
            let body = b"{\"data\":[]}";
            write!(
                socket,
                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ntransfer-encoding: chunked\r\n\r\n{:x}\r\n",
                body.len()
            )
            .unwrap();
            socket.write_all(body).unwrap();
            socket.write_all(b"\r\n0\r\n\r\n").unwrap();
        });
        let response = forward("GET", port, "/api/session", &HeaderMap::new(), &[]).unwrap();
        backend.join().unwrap();
        let Outcome::Response(response) = buffered_response(response, "GET") else {
            panic!("forwarded response should be buffered");
        };
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()["content-length"], "11");
        assert!(response.headers().get("transfer-encoding").is_none());
    }

    #[tokio::test]
    async fn backend_errors_keep_their_status_and_body() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let backend = thread::spawn(move || {
            let (mut socket, _) = listener.accept().unwrap();
            let mut buffer = [0u8; 4096];
            let _ = socket.read(&mut buffer);
            socket
                .write_all(
                    b"HTTP/1.1 500 Internal Server Error\r\ncontent-type: application/json\r\ncontent-length: 18\r\n\r\n{\"message\":\"boom\"}",
                )
                .unwrap();
        });
        let error = forward("GET", port, "/api/session", &HeaderMap::new(), &[]).unwrap_err();
        let ureq::Error::Status(_, response) = error else {
            panic!("expected a backend status error");
        };
        backend.join().unwrap();
        let Outcome::Response(response) = buffered_response(response, "GET") else {
            panic!("backend error should be buffered");
        };
        assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
        let body = response.into_body().collect().await.unwrap().to_bytes();
        assert_eq!(&body[..], b"{\"message\":\"boom\"}");
    }

    #[test]
    fn buffered_response_skips_body_for_head() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let backend = thread::spawn(move || {
            let (mut socket, _) = listener.accept().unwrap();
            let mut buffer = [0u8; 4096];
            let _ = socket.read(&mut buffer);
            socket
                .write_all(b"HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: 11\r\n\r\n")
                .unwrap();
        });
        let response = forward("HEAD", port, "/api/session", &HeaderMap::new(), &[]).unwrap();
        backend.join().unwrap();
        let Outcome::Response(response) = buffered_response(response, "HEAD") else {
            panic!("HEAD response should be buffered");
        };
        assert_eq!(response.status(), StatusCode::OK);
        assert!(response.headers().get("content-length").is_none());
    }
}
