//! Native WebSocket-backed HTTP sources. No media is stored by the broker.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::{
    body::Body,
    extract::{
        Path, State, WebSocketUpgrade,
        ws::{Message, WebSocket},
    },
    http::{HeaderMap, HeaderValue, StatusCode, Uri, header},
    response::{IntoResponse, Response},
};
use base64::Engine;
use bytes::Bytes;
use futures::{SinkExt, stream};
use parking_lot::Mutex;
use tokio::sync::{mpsc, oneshot, watch};

use crate::cook::Runtime;
use crate::http_buf::UPLOAD_HEADER;
use crate::upload_protocol::{self, ClientMessage, ServerMessage, Start, aligned_range, etag, filename, format_modified, modified_epoch, parse_range, token_from_path, valid_mime};

const CLAIM_WINDOW: Duration = Duration::from_secs(upload_protocol::CLAIM_TTL);
const JOB_WINDOW: Duration = Duration::from_secs(upload_protocol::JOB_TTL);
const IDLE_WINDOW: Duration = Duration::from_secs(upload_protocol::IDLE_TTL);
const RANGE_WINDOW: Duration = Duration::from_secs(upload_protocol::RANGE_TTL);
const TOMBSTONE_WINDOW: Duration = Duration::from_secs(300);
const MAX_SESSIONS: usize = 256;
const MAX_TOMBSTONES: usize = 1024;
const MAX_RANGE: usize = upload_protocol::MAX_RANGE;
const FORWARD_CHUNK: usize = upload_protocol::FORWARD_CHUNK;
const MAX_FILE_SIZE: u64 = upload_protocol::MAX_FILE_SIZE;
const SEND_WINDOW: Duration = Duration::from_secs(10);
const PROTOCOL_PREFIX: &str = "thumbrella.handshake.";

#[derive(Clone, Default)]
pub struct UploadRegistry {
    entries: Arc<Mutex<HashMap<String, Arc<Session>>>>,
}

struct Session {
    token: String,
    origin: String,
    metadata: Metadata,
    commands: mpsc::Sender<Read>,
    receiver: Mutex<Option<(mpsc::Receiver<Read>, watch::Receiver<bool>)>>,
    state: Mutex<StateData>,
    finish: watch::Sender<bool>,
}

struct StateData {
    claimed: bool,
    finished_at: Option<Instant>,
    deadline: Instant,
    job_deadline: Option<Instant>,
}

struct Metadata {
    size: u64,
    filename: String,
    mime: Option<HeaderValue>,
    etag: Option<HeaderValue>,
    modified: Option<u64>,
}

struct Read {
    offset: u64,
    length: usize,
    response: oneshot::Sender<Result<Vec<u8>, &'static str>>,
}

struct ActiveRead {
    read: Read,
    bytes: Vec<u8>,
    deadline: Instant,
}

pub struct UploadClaim(Arc<Session>);

impl Drop for UploadClaim {
    fn drop(&mut self) {
        self.0.finish();
    }
}

impl UploadRegistry {
    fn insert(&self, token: String, origin: String, metadata: Metadata) -> Option<Arc<Session>> {
        let (commands, receiver) = mpsc::channel(8);
        let (finish, stopped) = watch::channel(false);
        let now = Instant::now();
        let session = Arc::new(Session {
            token: token.clone(),
            origin,
            metadata,
            commands,
            receiver: Mutex::new(Some((receiver, stopped))),
            state: Mutex::new(StateData {
                claimed: false,
                finished_at: None,
                deadline: now + CLAIM_WINDOW,
                job_deadline: None,
            }),
            finish,
        });
        let mut entries = self.entries.lock();
        entries.retain(|_, session| {
            session
                .state
                .lock()
                .finished_at
                .is_none_or(|at| now.duration_since(at) < TOMBSTONE_WINDOW)
        });
        let active = entries.values().filter(|session| session.active(now)).count();
        if active >= MAX_SESSIONS {
            return None;
        }
        if entries.len() >= MAX_TOMBSTONES {
            let oldest = entries
                .iter()
                .filter_map(|(token, session)| {
                    session.state.lock().finished_at.map(|at| (at, token.clone()))
                })
                .min_by_key(|(at, _)| *at);
            if let Some((_, token)) = oldest {
                entries.remove(&token);
            } else {
                return None;
            }
        }
        entries.insert(token, session.clone());
        drop(entries);
        Some(session)
    }

    fn find(&self, token: &str) -> Option<Arc<Session>> {
        self.entries.lock().get(token).cloned()
    }

    pub fn claim_url(&self, raw: &str) -> Result<Option<UploadClaim>, (StatusCode, &'static str)> {
        let Some((origin, token)) = url_parts(raw) else {
            return Ok(None);
        };
        let Some(session) = self.find(token) else {
            return Ok(None);
        };
        if session.origin != origin {
            return Ok(None);
        }
        if let Some(filename) = url::Url::parse(raw)
            .ok()
            .and_then(|url| url.path_segments().and_then(|mut parts| parts.nth(2).map(str::to_owned)))
            && filename != session.metadata.filename
        {
            return Ok(None);
        }
        let mut state = session.state.lock();
        if state.finished_at.is_some() {
            return Err((StatusCode::GONE, "upload session has finished"));
        }
        if Instant::now() >= state.deadline.min(state.job_deadline.unwrap_or(state.deadline)) {
            return Err((StatusCode::GONE, "upload session expired"));
        }
        if state.claimed {
            return Err((StatusCode::CONFLICT, "upload session already claimed"));
        }
        state.claimed = true;
        state.deadline = Instant::now() + IDLE_WINDOW;
        state.job_deadline = Some(Instant::now() + JOB_WINDOW);
        Ok(Some(UploadClaim(session.clone())))
    }

    pub fn owns_url(&self, raw: &str) -> bool {
        url_parts(raw).is_some_and(|(origin, token)| {
            self.find(token).is_some_and(|session| session.origin == origin)
        })
    }
}

impl Session {
    fn active(&self, now: Instant) -> bool {
        let state = self.state.lock();
        state.finished_at.is_none()
            && now < state.deadline.min(state.job_deadline.unwrap_or(state.deadline))
    }

    fn activate(&self, claim: bool) -> Result<(), StatusCode> {
        let mut state = self.state.lock();
        let now = Instant::now();
        if state.finished_at.is_some() {
            return Err(StatusCode::GONE);
        }
        if now >= state.deadline.min(state.job_deadline.unwrap_or(state.deadline)) {
            return Err(StatusCode::GONE);
        }
        if claim && !state.claimed {
            state.claimed = true;
            state.job_deadline = Some(now + JOB_WINDOW);
        }
        if state.claimed {
            state.deadline = now + IDLE_WINDOW;
        }
        Ok(())
    }

    fn finish(&self) {
        let mut state = self.state.lock();
        if state.finished_at.is_none() {
            state.finished_at = Some(Instant::now());
            self.finish.send_replace(true);
        }
    }

    fn url(&self) -> String {
        format!("{}/upload/{}/{}", self.origin, self.token, self.metadata.filename)
    }

    async fn read(&self, offset: u64, length: usize) -> Result<Vec<u8>, &'static str> {
        if length == 0 {
            return Ok(Vec::new());
        }
        if offset >= self.metadata.size {
            return Err("upload range past end of file");
        }
        let (start, aligned_len, wanted) = aligned_range(offset, length, self.metadata.size);
        let skip = (offset - start) as usize;
        // Never ask the provider for bytes outside the declared file or beyond
        // the frame ceiling, and never trust a short or long reply.
        if aligned_len == 0
            || aligned_len > MAX_RANGE
            || start + aligned_len as u64 > self.metadata.size
            || skip + wanted > aligned_len
        {
            return Err("invalid upload range");
        }
        let (response, result) = oneshot::channel();
        // Every read is bounded. The socket loop has its own RANGE_WINDOW, but
        // this also covers time spent queued behind other reads.
        let bytes = tokio::time::timeout(RANGE_WINDOW, async {
            if self
                .commands
                .send(Read {
                    offset: start,
                    length: aligned_len,
                    response,
                })
                .await
                .is_err()
            {
                return Err("upload session closed");
            }
            match result.await {
                Ok(response) => response,
                Err(_) => Err("upload session closed"),
            }
        })
        .await
        .map_err(|_| "upload range timed out")??;
        if bytes.len() != aligned_len {
            return Err("upload range length mismatch");
        }
        let mut bytes = bytes;
        bytes.drain(..skip);
        bytes.truncate(wanted);
        Ok(bytes)
    }

    async fn run_socket(self: Arc<Self>, mut socket: WebSocket) {
        let Some((mut reads, mut stopped)) = self.receiver.lock().take() else {
            return;
        };
        let mut active: Option<ActiveRead> = None;
        let mut next_id = 0u64;
        loop {
            let deadline = {
                let state = self.state.lock();
                state.deadline.min(state.job_deadline.unwrap_or(state.deadline))
            };
            let range_deadline = active.as_ref().map(|read| read.deadline);
            let wait = deadline.min(range_deadline.unwrap_or(deadline));
            tokio::select! {
                _ = stopped.changed() => {
                    if *stopped.borrow() { break; }
                }
                _ = tokio::time::sleep_until(tokio::time::Instant::from_std(wait)) => {
                    if Instant::now() >= deadline { break; }
                    if let Some(read) = active.take() {
                        let _ = send_error(&mut socket, "upload range timed out").await;
                        let _ = read.read.response.send(Err("upload range timed out"));
                    }
                    break;
                }
                read = reads.recv(), if active.is_none() => {
                    let Some(read) = read else { break; };
                    if read.response.is_closed() { continue; }
                    next_id = next_id.wrapping_add(1);
                    let message = ServerMessage::Range { id: next_id, offset: read.offset, length: read.length };
                    if send_json(&mut socket, &message).await.is_err() { break; }
                    active = Some(ActiveRead {
                        read, bytes: Vec::new(), deadline: Instant::now() + RANGE_WINDOW,
                    });
                }
                message = socket.recv() => {
                    let Some(message) = message else { break; };
                    match message {
                        Ok(Message::Binary(bytes)) => {
                            // Data with no outstanding request, an empty frame, or a
                            // chunk that overruns the requested length is not something
                            // a well-behaved provider sends. Drop the socket rather than
                            // hand anything odd to the caller.
                            let Some(read) = active.as_mut() else { break; };
                            if bytes.is_empty() {
                                break;
                            }
                            let Some(remaining) = read.read.length.checked_sub(read.bytes.len())
                            else {
                                break;
                            };
                            if bytes.len() > remaining {
                                let _ = send_error(&mut socket, "upload range exceeded requested length").await;
                                break;
                            }
                            read.bytes.extend_from_slice(&bytes);
                            if read.bytes.len() == read.read.length {
                                let read = active.take().unwrap();
                                let _ = read.read.response.send(Ok(read.bytes));
                                let mut state = self.state.lock();
                                state.deadline = Instant::now() + IDLE_WINDOW;
                            }
                        }
                        Ok(Message::Text(text)) => {
                            if let Ok(ClientMessage::Error { message }) = serde_json::from_str(&text) {
                                if let Some(read) = active.take() {
                                    let _ = read.read.response.send(Err("upload client read failed"));
                                    let message = message.as_deref().filter(|m| m.len() <= 256)
                                        .unwrap_or("upload client read failed");
                                    let _ = send_error(&mut socket, message).await;
                                }
                                break;
                            }
                            let _ = send_error(&mut socket, "expected upload data").await;
                            break;
                        }
                        Ok(Message::Ping(data)) => {
                            if send_pong(&mut socket, data).await.is_err() { break; }
                        }
                        Ok(Message::Pong(_)) => {}
                        Ok(Message::Close(_)) | Err(_) => break,
                    }
                }
            }
        }
        let _ = socket.close().await;
        self.finish();
    }
}

fn url_parts(raw: &str) -> Option<(String, &str)> {
    let url = url::Url::parse(raw).ok()?;
    if !matches!(url.scheme(), "http" | "https") || url.query().is_some() || url.fragment().is_some() {
        return None;
    }
    let token = token_from_path(url.path())?;
    let authority = raw.find("://")? + 3;
    let path = authority + raw[authority..].find('/')?;
    let offset = path + "/upload/".len();
    if !raw[offset..].starts_with(token) {
        return None;
    }
    let token = &raw[offset..offset + token.len()];
    Some((url.origin().ascii_serialization(), token))
}

pub fn is_upload_url(raw: &str) -> bool {
    url_parts(raw).is_some()
}

pub fn redact_url(raw: &str) -> String {
    upload_protocol::redact_url(raw)
}

fn header(value: &str) -> Option<HeaderValue> {
    if value.len() > 512 || value.is_empty() || value.bytes().any(|b| b < 32 || b == 127) {
        return None;
    }
    HeaderValue::from_str(value).ok()
}

fn metadata(start: &Start) -> Result<Metadata, &'static str> {
    if start.size > MAX_FILE_SIZE {
        return Err("invalid file size");
    }
    let filename = filename(start.filename.as_deref(), start.extension.as_deref()).ok_or("invalid filename or extension")?;
    let mime = start
        .mime
        .as_deref()
        .map(|value| {
            if !valid_mime(value) { return Err("invalid MIME type"); }
            header(value).ok_or("invalid MIME type")
        })
        .transpose()?;
    let etag = start
        .etag
        .as_deref()
        .map(|value| {
            header(&etag(value).ok_or("invalid ETag")?).ok_or("invalid ETag")
        })
        .transpose()?;
    let modified = match start.modified.as_ref() {
        Some(value) => Some(modified_epoch(value).ok_or("invalid modified value")?),
        None => None,
    };
    Ok(Metadata {
        size: start.size,
        filename,
        mime,
        etag,
        modified,
    })
}

async fn send_json(socket: &mut WebSocket, message: &ServerMessage<'_>) -> Result<(), ()> {
    let text = serde_json::to_string(message).expect("upload protocol message is serializable");
    match tokio::time::timeout(SEND_WINDOW, socket.send(Message::Text(text.into()))).await {
        Ok(Ok(())) => Ok(()),
        _ => Err(()),
    }
}

async fn send_error(socket: &mut WebSocket, message: &str) -> Result<(), ()> {
    send_json(socket, &ServerMessage::Error { message }).await
}

async fn send_pong(socket: &mut WebSocket, data: Bytes) -> Result<(), ()> {
    match tokio::time::timeout(SEND_WINDOW, socket.send(Message::Pong(data))).await {
        Ok(Ok(())) => Ok(()),
        _ => Err(()),
    }
}

fn origin(headers: &HeaderMap, uri: &Uri) -> Option<String> {
    let host = headers.get(header::HOST)?.to_str().ok()?;
    let scheme = headers
        .get("x-forwarded-proto")
        .and_then(|h| h.to_str().ok())
        .and_then(|h| h.split(',').next())
        .map(str::trim)
        .unwrap_or(uri.scheme_str().unwrap_or("http"));
    let scheme = match scheme {
        "ws" => "http",
        "wss" => "https",
        scheme => scheme,
    };
    if !matches!(scheme, "http" | "https") {
        return None;
    }
    let url = url::Url::parse(&format!("{scheme}://{host}")).ok()?;
    if url.host_str().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
        || !url.path().is_empty() && url.path() != "/"
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return None;
    }
    Some(url.origin().ascii_serialization())
}

fn token() -> Option<String> {
    let mut bytes = [0u8; 32];
    getrandom::fill(&mut bytes).ok()?;
    Some(base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes))
}

fn protocol(headers: &HeaderMap, expected: &str) -> Option<String> {
    headers
        .get_all(header::SEC_WEBSOCKET_PROTOCOL)
        .iter()
        .filter_map(|h| h.to_str().ok())
        .flat_map(|h| h.split(','))
        .map(str::trim)
        .find_map(|value| {
            let encoded = value.strip_prefix(PROTOCOL_PREFIX)?;
            let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(encoded).ok()?;
            (bytes == expected.as_bytes()).then(|| value.to_string())
        })
}

pub async fn websocket(
    State(runtime): State<Arc<Runtime>>,
    headers: HeaderMap,
    uri: Uri,
    ws: WebSocketUpgrade,
) -> Response {
    let selected = if let Some(expected) = runtime.handshake.as_deref() {
        if headers.get(crate::handoff::HANDSHAKE_HEADER).and_then(|v| v.to_str().ok()) == Some(expected)
        {
            None
        } else if let Some(selected) = protocol(&headers, expected) {
            Some(selected)
        } else {
            return StatusCode::UNAUTHORIZED.into_response();
        }
    } else {
        None
    };
    let Some(origin) = origin(&headers, &uri) else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    let ws = ws.max_frame_size(MAX_RANGE).max_message_size(MAX_RANGE);
    let ws = match selected {
        Some(protocol) => ws.protocols([protocol]),
        None => ws,
    };
    ws.on_upgrade(move |socket| connection(socket, runtime, origin))
}

async fn connection(mut socket: WebSocket, runtime: Arc<Runtime>, origin: String) {
    let start = tokio::time::timeout(CLAIM_WINDOW, async {
        loop {
            match socket.recv().await {
                Some(Ok(Message::Text(text))) => return Some(text),
                Some(Ok(Message::Ping(data))) => {
                    if send_pong(&mut socket, data).await.is_err() {
                        return None;
                    }
                }
                Some(Ok(Message::Pong(_))) => {}
                _ => return None,
            }
        }
    })
    .await;
    let Ok(Some(text)) = start else {
        let _ = socket.close().await;
        return;
    };
    let start = match serde_json::from_str(&text) {
        Ok(ClientMessage::Start(start)) => start,
        _ => match serde_json::from_str::<Start>(&text) {
            Ok(start) => start,
            Err(_) => {
                let _ = send_error(&mut socket, "expected upload start").await;
                let _ = socket.close().await;
                return;
            }
        },
    };
    let metadata = match metadata(&start) {
        Ok(metadata) => metadata,
        Err(message) => {
            let _ = send_error(&mut socket, message).await;
            let _ = socket.close().await;
            return;
        }
    };
    let Some(token) = token() else {
        let _ = send_error(&mut socket, "upload session unavailable").await;
        let _ = socket.close().await;
        return;
    };
    let Some(session) = runtime.uploads.insert(token, origin, metadata) else {
        let _ = send_error(&mut socket, "upload session limit reached").await;
        let _ = socket.close().await;
        return;
    };
    let url = session.url();
    if send_json(
        &mut socket,
        &ServerMessage::Ready {
            url: &url,
            ttl: CLAIM_WINDOW.as_secs(),
        },
    )
    .await
    .is_err()
    {
        session.finish();
        return;
    }
    session.run_socket(socket).await;
}

pub async fn source(
    State(runtime): State<Arc<Runtime>>,
    Path(path): Path<HashMap<String, String>>,
    headers: HeaderMap,
    method: axum::http::Method,
) -> Response {
    let Some(token) = path.get("token") else {
        return StatusCode::NOT_FOUND.into_response();
    };
    let Some(session) = runtime.uploads.find(token) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    if let Some(filename) = path.get("filename") {
        if filename != &session.metadata.filename {
            return StatusCode::NOT_FOUND.into_response();
        }
    }
    if let Err(status) = session.activate(method != axum::http::Method::HEAD) {
        return status.into_response();
    }
    let mut response = axum::http::Response::builder();
    let meta = &session.metadata;
    if let Some(mime) = &meta.mime {
        response = response.header(header::CONTENT_TYPE, mime);
    } else {
        response = response.header(header::CONTENT_TYPE, "application/octet-stream");
    }
    if let Some(etag) = &meta.etag {
        response = response.header(header::ETAG, etag);
    }
    if let Some(modified) = meta.modified {
        response = response.header(header::LAST_MODIFIED, format_modified(modified).expect("validated modified date"));
    }
    response = response
        .header(header::CACHE_CONTROL, "no-store")
        .header(header::ACCEPT_RANGES, "bytes")
        .header(UPLOAD_HEADER, "1")
        .header(header::X_CONTENT_TYPE_OPTIONS, "nosniff");
    if not_modified(&headers, meta) {
        return response.status(StatusCode::NOT_MODIFIED).body(Body::empty()).unwrap();
    }
    let range = headers.get(header::RANGE);
    let selected = match range {
        Some(value) => match value.to_str().ok().and_then(|value| parse_range(value, meta.size)) {
            Some(range) if if_range(&headers, meta) => Some(range),
            Some(_) => None,
            None => {
                return response
                    .status(StatusCode::RANGE_NOT_SATISFIABLE)
                    .header(header::CONTENT_RANGE, format!("bytes */{}", meta.size))
                    .body(Body::empty())
                    .unwrap();
            }
        },
        None => None,
    };
    let (start, end) = selected.unwrap_or((0, meta.size));
    if let Some(_) = selected {
        response = response
            .status(StatusCode::PARTIAL_CONTENT)
            .header(header::CONTENT_RANGE, format!("bytes {start}-{}/{}", end - 1, meta.size));
    }
    response = response.header(header::CONTENT_LENGTH, (end - start).to_string());
    if method == axum::http::Method::HEAD {
        return response.body(Body::empty()).unwrap();
    }
    let chunk = if selected.is_some() { MAX_RANGE } else { FORWARD_CHUNK };
    let body = stream::try_unfold((session, start, end), move |(session, offset, end)| async move {
        if offset >= end {
            return Ok::<_, &'static str>(None);
        }
        let want = (end - offset).min(chunk as u64) as usize;
        let bytes = session.read(offset, want).await?;
        if bytes.is_empty() {
            return Err("upload range incomplete");
        }
        let next = offset + bytes.len() as u64;
        Ok(Some((Bytes::from(bytes), (session, next, end))))
    });
    response.body(Body::from_stream(body)).unwrap()
}

fn not_modified(headers: &HeaderMap, meta: &Metadata) -> bool {
    upload_protocol::not_modified(
        headers.get(header::IF_NONE_MATCH).and_then(|h| h.to_str().ok()),
        headers.get(header::IF_MODIFIED_SINCE).and_then(|h| h.to_str().ok()),
        meta.etag.as_ref().and_then(|h| h.to_str().ok()),
        meta.modified,
    )
}

fn if_range(headers: &HeaderMap, meta: &Metadata) -> bool {
    upload_protocol::if_range(
        headers.get(header::IF_RANGE).and_then(|h| h.to_str().ok()),
        meta.etag.as_ref().and_then(|h| h.to_str().ok()),
        meta.modified,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cache::CacheBackend;
    use axum::{
        Router,
        routing::{get, post},
    };
    use futures::StreamExt;
    use serde_json::{Value, json};
    use tokio::net::TcpStream;
    use tokio_tungstenite::{
        MaybeTlsStream, WebSocketStream, connect_async,
        tungstenite::{Message as Ws, client::IntoClientRequest},
    };

    type Socket = WebSocketStream<MaybeTlsStream<TcpStream>>;

    async fn server(handshake: Option<&str>) -> (String, Arc<Runtime>, tokio::task::JoinHandle<()>) {
        server_with_cache(handshake, crate::cache::CacheStore::none()).await
    }

    async fn server_with_cache(
        handshake: Option<&str>,
        cache: crate::cache::CacheStore,
    ) -> (String, Arc<Runtime>, tokio::task::JoinHandle<()>) {
        crate::ux::init();
        let runtime = Runtime::new(
            cache,
            Default::default(),
            None,
            None,
            Default::default(),
            Default::default(),
            handshake.map(str::to_owned),
            false,
            5,
            60,
            60,
            1000,
            60,
        );
        let app = Router::new()
            .merge(crate::routes::upload_routes())
            .route("/batch", post(crate::routes::batch))
            .route("/thumb.jpeg", get(crate::routes::thumb))
            .route(
                "/marker",
                get(|| async { ([(UPLOAD_HEADER, "1"), ("content-length", "1200")], vec![7u8; 1200]) }),
            )
            .with_state(runtime.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let task = tokio::spawn(async move {
            axum::serve(listener, app.into_make_service_with_connect_info::<std::net::SocketAddr>())
                .await
                .unwrap();
        });
        (base, runtime, task)
    }

    async fn connect(
        base: &str,
        headers: &[(&str, &str)],
    ) -> Result<Socket, tokio_tungstenite::tungstenite::Error> {
        let url = format!("{}/upload", base.replace("http://", "ws://"));
        let mut request = url.into_client_request().unwrap();
        for (key, value) in headers {
            request.headers_mut().insert(
                axum::http::HeaderName::from_bytes(key.as_bytes()).unwrap(),
                value.parse().unwrap(),
            );
        }
        connect_async(request).await.map(|(socket, _)| socket)
    }

    async fn open(base: &str, start: Value) -> (Socket, String) {
        let mut socket = connect(base, &[]).await.unwrap();
        socket.send(Ws::Text(start.to_string().into())).await.unwrap();
        let reply = socket.next().await.unwrap().unwrap();
        let Ws::Text(text) = reply else {
            panic!("unexpected start response: {reply:?}")
        };
        let reply: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(reply["type"], "ready");
        assert_eq!(reply["ttl"], 10);
        (socket, reply["url"].as_str().unwrap().to_string())
    }

    async fn requested(socket: &mut Socket) -> (u64, u64, usize) {
        let reply = socket.next().await.unwrap().unwrap();
        let Ws::Text(text) = reply else {
            panic!("unexpected range: {reply:?}")
        };
        let reply: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(reply["type"], "range");
        (
            reply["id"].as_u64().unwrap(),
            reply["offset"].as_u64().unwrap(),
            reply["length"].as_u64().unwrap() as usize,
        )
    }

    fn png() -> Vec<u8> {
        let mut data = Vec::new();
        image::DynamicImage::new_rgba8(2, 2)
            .write_to(&mut std::io::Cursor::new(&mut data), image::ImageFormat::Png)
            .unwrap();
        data
    }

    #[tokio::test]
    async fn upload_ranges_metadata_and_conditional_reads() {
        let (base, _, task) = server(None).await;
        let data: Vec<u8> = (0..10_000).map(|n| (n % 251) as u8).collect();
        let (mut socket, url) = open(
            &base,
            json!({
                "type": "start", "size": data.len(), "filename": "../clip.mp4",
                "mime": "video/mp4", "etag": "v1", "modified": 1_700_000_000
            }),
        )
        .await;
        assert!(url.ends_with("/media.mp4"));
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let head = client.head(&url).send().await.unwrap();
        assert_eq!(head.status(), 200);
        assert_eq!(head.headers()["content-length"], "10000");
        assert_eq!(head.headers()["accept-ranges"], "bytes");
        assert_eq!(head.headers()["content-type"], "video/mp4");
        assert_eq!(head.headers()["etag"], "\"v1\"");
        assert_eq!(head.headers()["x-thumbrella-upload"], "1");
        assert!(head.headers().contains_key("last-modified"));
        assert!(tokio::time::timeout(Duration::from_millis(50), socket.next()).await.is_err());

        let range_client = client.clone();
        let range_url = url.clone();
        let get = tokio::spawn(async move {
            range_client.get(range_url).header("range", "bytes=4097-4100").send().await.unwrap()
        });
        let request = requested(&mut socket).await;
        assert_eq!(request, (1, 4096, 4096));
        socket.send(Ws::Binary(data[4096..6144].to_vec().into())).await.unwrap();
        socket.send(Ws::Binary(data[6144..8192].to_vec().into())).await.unwrap();
        let response = get.await.unwrap();
        assert_eq!(response.status(), 206);
        assert_eq!(response.headers()["content-range"], "bytes 4097-4100/10000");
        assert_eq!(response.bytes().await.unwrap().as_ref(), &data[4097..4101]);

        let range_client = client.clone();
        let range_url = url.clone();
        let get = tokio::spawn(async move {
            range_client.get(range_url).header("range", "bytes=-3").send().await.unwrap()
        });
        let request = requested(&mut socket).await;
        assert_eq!(request, (2, 8192, 1808));
        socket.send(Ws::Binary(data[8192..].to_vec().into())).await.unwrap();
        let response = get.await.unwrap();
        assert_eq!(response.headers()["content-range"], "bytes 9997-9999/10000");
        assert_eq!(response.bytes().await.unwrap().as_ref(), &data[9997..]);

        let conditional = client.get(&url).header("if-none-match", "W/\"v1\"").send().await.unwrap();
        assert_eq!(conditional.status(), 304);
        let conditional = client
            .get(&url)
            .header("if-modified-since", "Tue, 14 Nov 2023 22:13:20 GMT")
            .send()
            .await
            .unwrap();
        assert_eq!(conditional.status(), 304);
        let invalid = client.get(&url).header("range", "bytes=10000-").send().await.unwrap();
        assert_eq!(invalid.status(), 416);
        socket.close(None).await.unwrap();
        task.abort();
    }

    #[tokio::test]
    async fn upload_batch_claims_once_and_closes_after_terminal_result() {
        let (base, runtime, task) = server(None).await;
        let data = png();
        let (mut socket, url) = open(
            &base,
            json!({"type":"start","size":data.len(),"filename":"thumb.png","etag":"png-v1"}),
        )
        .await;
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let batch_client = client.clone();
        let batch_url = url.clone();
        let batch_base = base.clone();
        let batch = tokio::spawn(async move {
            batch_client
                .post(format!("{batch_base}/batch"))
                .json(&json!({"items":[{"url":batch_url,"key":"stable-file"}]}))
                .send()
                .await
                .unwrap()
        });
        let request = requested(&mut socket).await;
        assert_eq!(request, (1, 0, data.len()));
        assert!(runtime.uploads.owns_url(&url));
        assert_eq!(runtime.uploads.claim_url(&url).err().unwrap().0, StatusCode::CONFLICT);
        socket.send(Ws::Binary(data.into())).await.unwrap();
        let response = batch.await.unwrap();
        let body: Value = response.json().await.unwrap();
        let item = &body["items"][0];
        assert_eq!(item["status"], "success", "{item}");
        assert_eq!(item["key"], "stable-file");
        assert!(!item["media"]["thumbnail"].as_str().unwrap().is_empty());
        assert!(matches!(socket.next().await, Some(Ok(Ws::Close(_))) | Some(Err(_)) | None));
        let second = client
            .post(format!("{base}/batch"))
            .json(&json!({"items":[{"url":url,"key":"stable-file"}]}))
            .send()
            .await
            .unwrap()
            .json::<Value>()
            .await
            .unwrap();
        assert_eq!(second["items"][0]["status"], "failed");
        assert_eq!(second["items"][0]["http_status"], 410);
        assert_eq!(client.get(&url).send().await.unwrap().status(), 410);
        task.abort();
    }

    #[tokio::test]
    async fn upload_validator_allows_thumbnail_cache_under_a_stable_key() {
        let backend =
            Arc::new(crate::cache::memory::MemoryCacheBackend::with_max_entries(100).unwrap());
        let cache = crate::cache::CacheStore::backend_only(backend.clone());
        let (base, _, task) = server_with_cache(None, cache).await;
        let data = png();
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        let (mut socket, url) =
            open(&base, json!({"type":"start","size":data.len(),"extension":"png","etag":"v1"})).await;
        let batch_client = client.clone();
        let batch_base = base.clone();
        let batch_url = url.clone();
        let batch = tokio::spawn(async move {
            batch_client
                .post(format!("{batch_base}/batch"))
                .json(&json!({"items":[{"url":batch_url,"key":"stable-file"}]}))
                .send()
                .await
                .unwrap()
        });
        let (_, _, length) = requested(&mut socket).await;
        assert_eq!(length, data.len());
        socket.send(Ws::Binary(data.into())).await.unwrap();
        let result = batch.await.unwrap().json::<Value>().await.unwrap();
        assert_eq!(result["items"][0]["status"], "success");
        assert!(!result["items"][0]["media"]["cache"].as_str().unwrap().is_empty());
        assert!(matches!(socket.next().await, Some(Ok(Ws::Close(_))) | Some(Err(_)) | None));
        tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                if backend.get("stable-file", 0).await.is_some() {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();

        let (mut socket, url) =
            open(&base, json!({"type":"start","size":1,"extension":"png","etag":"v1"})).await;
        let result = client
            .post(format!("{base}/batch"))
            .json(&json!({"items":[{"url":url,"key":"stable-file"}]}))
            .send()
            .await
            .unwrap()
            .json::<Value>()
            .await
            .unwrap();
        assert_eq!(result["items"][0]["source"], "cache");
        assert!(matches!(socket.next().await, Some(Ok(Ws::Close(_))) | Some(Err(_)) | None));
        task.abort();
    }

    #[tokio::test]
    async fn upload_handshake_supports_browser_subprotocol_and_rejects_other_clients() {
        let (base, _, task) = server(Some("secret")).await;
        assert!(connect(&base, &[]).await.is_err());
        let encoded = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode("secret");
        let protocol = format!("{PROTOCOL_PREFIX}{encoded}");
        let mut socket = connect(&base, &[("sec-websocket-protocol", &protocol)]).await.unwrap();
        socket.send(Ws::Text(json!({"type":"start","size":0}).to_string().into())).await.unwrap();
        let Ws::Text(reply) = socket.next().await.unwrap().unwrap() else {
            panic!("missing ready")
        };
        assert_eq!(serde_json::from_str::<Value>(&reply).unwrap()["type"], "ready");
        socket.close(None).await.unwrap();
        task.abort();
    }

    #[tokio::test]
    async fn upload_invalid_start_and_unknown_tokens_are_rejected() {
        let (base, _, task) = server(None).await;
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        assert_eq!(
            client
                .get(format!("{base}/upload/{}/media", "a".repeat(43)))
                .send()
                .await
                .unwrap()
                .status(),
            404
        );
        let mut socket = connect(&base, &[]).await.unwrap();
        socket
            .send(Ws::Text(json!({"type":"start","filename":"x.png"}).to_string().into()))
            .await
            .unwrap();
        let Ws::Text(reply) = socket.next().await.unwrap().unwrap() else {
            panic!("missing error")
        };
        assert_eq!(serde_json::from_str::<Value>(&reply).unwrap()["type"], "error");
        task.abort();
    }

    #[tokio::test]
    async fn upload_drops_socket_on_provider_shenanigans() {
        let (base, _, task) = server(None).await;
        let client = reqwest::Client::builder().no_proxy().build().unwrap();

        // An absurd declared size is rejected before any session is created.
        let mut socket = connect(&base, &[]).await.unwrap();
        socket
            .send(Ws::Text(json!({"type":"start","size": u64::MAX}).to_string().into()))
            .await
            .unwrap();
        let Ws::Text(reply) = socket.next().await.unwrap().unwrap() else {
            panic!("missing error")
        };
        assert_eq!(serde_json::from_str::<Value>(&reply).unwrap()["type"], "error");

        // Data before any range is requested drops the socket and ends the session.
        let (mut socket, url) = open(&base, json!({"type":"start","size": 4096})).await;
        socket.send(Ws::Binary(vec![0u8; 64].into())).await.unwrap();
        while let Some(message) = socket.next().await {
            if matches!(message, Ok(Ws::Close(_)) | Err(_)) {
                break;
            }
        }
        tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                if let Ok(response) = client.get(&url).send().await {
                    if response.status() == StatusCode::GONE {
                        break;
                    }
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();

        // A chunk larger than the requested range drops the socket and fails the body.
        let data = vec![1u8; 4096];
        let (mut socket, url) = open(&base, json!({"type":"start","size": data.len()})).await;
        let get = tokio::spawn({
            let client = client.clone();
            let url = url.clone();
            async move { client.get(url).send().await }
        });
        let (_id, _offset, length) = requested(&mut socket).await;
        socket.send(Ws::Binary(vec![0u8; length + 1].into())).await.unwrap();
        if let Ok(response) = get.await.unwrap() {
            assert!(response.bytes().await.is_err());
        }
        task.abort();
    }

    #[tokio::test]
    async fn upload_rejects_invalid_metadata_immediately() {
        let (base, _, task) = server(None).await;
        for start in [
            json!({"type":"start","size": 10, "mime": "image/png/extra"}),
            json!({"type":"start","size": 10, "mime": "not-a-mime"}),
            json!({"type":"start","size": 10, "mime": "image / png"}),
            json!({"type":"start","size": 10, "extension": "to ol"}),
            json!({"type":"start","size": 10, "modified": "not a date"}),
            json!({"type":"start","size": 10, "etag": "bad\"quote"}),
            json!({"type":"start","size": u64::MAX}),
        ] {
            let mut socket = connect(&base, &[]).await.unwrap();
            socket.send(Ws::Text(start.to_string().into())).await.unwrap();
            let Ws::Text(reply) = socket.next().await.unwrap().unwrap() else {
                panic!("missing error for {start}")
            };
            assert_eq!(
                serde_json::from_str::<Value>(&reply).unwrap()["type"],
                "error",
                "expected rejection for {start}"
            );
        }

        // A well-formed start (including a valid parameterised MIME) still succeeds.
        let mut socket = connect(&base, &[]).await.unwrap();
        socket
            .send(Ws::Text(
                json!({"type":"start","size": 10, "mime": "image/svg+xml; charset=utf-8"})
                    .to_string()
                    .into(),
            ))
            .await
            .unwrap();
        let Ws::Text(reply) = socket.next().await.unwrap().unwrap() else {
            panic!("missing ready")
        };
        assert_eq!(serde_json::from_str::<Value>(&reply).unwrap()["type"], "ready");
        socket.close(None).await.unwrap();
        task.abort();
    }

    #[tokio::test]
    async fn upload_handoff_does_not_drain_a_small_body() {
        let (base, runtime, task) = server(None).await;
        let mut cook = crate::cook::ThumbCook::<crate::http_buf::ReqwestStream>::new(
            format!("{base}/marker"),
            runtime,
        );
        crate::pipeline::connect(&mut cook).await;
        assert!(cook.http_is_open());
        let (_, drain) = cook.take_handoff().await;
        assert!(drain.is_none());
        task.abort();
    }

    #[tokio::test]
    async fn upload_head_does_not_claim_the_job() {
        let (base, runtime, task) = server(None).await;
        let (mut socket, url) = open(&base, serde_json::json!({"type":"start","size":10})).await;
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        assert_eq!(client.head(&url).send().await.unwrap().status(), 200);
        assert!(runtime.uploads.claim_url(&url).unwrap().is_some());
        assert!(matches!(socket.next().await, Some(Ok(Ws::Close(_))) | Some(Err(_)) | None));
        task.abort();
    }

    #[test]
    fn upload_redaction_and_range_parsing() {
        let token = "a".repeat(43);
        assert_eq!(
            redact_url(&format!("https://example.com/upload/{token}/media.png")),
            "https://example.com/upload/redacted/media.png"
        );
        assert_eq!(redact_url("https://example.com/media.png"), "https://example.com/media.png");
        assert_eq!(parse_range("bytes=0-", 10), Some((0, 10)));
        assert_eq!(parse_range("bytes=5-99", 10), Some((5, 10)));
        assert_eq!(parse_range("bytes=-3", 10), Some((7, 10)));
        assert_eq!(parse_range("bytes=0-1,3-4", 10), None);
        assert_eq!(parse_range("bytes=10-", 10), None);
    }

    #[test]
    fn upload_modified_is_the_only_metadata_name() {
        let start: Start = serde_json::from_value(serde_json::json!({
            "size": 1, "modified": 1_700_000_000
        })).unwrap();
        assert!(start.modified.is_some());
        let old: Start = serde_json::from_value(serde_json::json!({
            "size": 1, "lastModified": 1_700_000_000, "last_modified": 1_700_000_000
        })).unwrap();
        assert!(old.modified.is_none());
    }
}
