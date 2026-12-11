//! The transport: HTTP/1.1, plain or over TLS, on tokio with hyper. This is
//! the only asynchronous code in the program.
//!
//! A request is read here in full (headers within limits, the body up to a
//! cap for its route); then the synchronous handler runs on a blocking
//! thread, at most `threads` of them at a time. A file body is then sent a
//! chunk at a time; each chunk is read on a blocking thread only for as long
//! as the read takes, so a client that reads slowly, or not at all, holds a
//! connection and nothing else.
//!
//! Limits, all for clients that never sign in:
//! - headers: 64 KiB and 100 lines, read within 20 s (hyper's timer, which
//!   also runs while a kept-alive connection waits for its next request);
//! - body: 64 KiB for the API, kept; elsewhere nothing takes one yet, so
//!   up to 1 MiB is read and dropped; all within 30 s. A larger declared
//!   length gets 413 without reading it;
//! - a connection with nothing to do is closed after 20 s, or after 2 s
//!   when the server is near its connection cap (a TLS handshake: 10 s,
//!   or 2 s); one whose client stops reading a response is closed after
//!   60 s without progress, and when the server is near its cap, one that
//!   took less than 16 KiB/s over 30 s;
//! - one client address (an IPv6 /64) holds a quarter of the connections
//!   at most: beyond that its own oldest idle connection is closed to make
//!   room, or the new one is refused. Trusted proxies are exempt;
//! - at the connection cap, new connections wait in the kernel's queue
//!   until a slot frees; the listener never stops.
use crate::{body_cap, canonical, client_key, lock, respond, App, HttpError, IpNet, Method, Reply, Request, ServerConfig, Surface, MAX_BODY};
use hyper::body::{Body, Bytes, Frame, Incoming, SizeHint};
use hyper::header::{HeaderName, HeaderValue, CONTENT_LENGTH};
use hyper_util::rt::{TokioIo, TokioTimer};
use std::convert::Infallible;
use std::future::Future;
use std::io::{self, Read};
use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr, ToSocketAddrs};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{ready, Context, Poll};
use std::time::{Duration, Instant};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::sync::{watch, Notify, Semaphore};

const HEADER_READ_TIMEOUT: Duration = Duration::from_secs(20);
const MAX_HEADER_BYTES: usize = 64 * 1024;
const MAX_HEADERS: usize = 100;
const BODY_READ_TIMEOUT: Duration = Duration::from_secs(30);
const TLS_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
/// The same, when fewer than a tenth of the connection slots are free.
const CROWDED_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(2);
/// A connection with nothing in progress. The header timer closes such a
/// connection at the same point; this is the backstop.
const IDLE_TIMEOUT: Duration = HEADER_READ_TIMEOUT;
/// The same, when fewer than a tenth of the connection slots are free.
const CROWDED_IDLE_TIMEOUT: Duration = Duration::from_secs(2);
/// A response the client has stopped reading.
const WRITE_STALL_TIMEOUT: Duration = Duration::from_secs(60);
/// When the server is crowded, a response sent slower than `MIN_RATE`
/// bytes a second over `RATE_WINDOW` is closed: a client that reads a
/// little now and then must not hold a slot for good.
const RATE_WINDOW: Duration = Duration::from_secs(30);
const MIN_RATE: u64 = 16 * 1024;
/// How long a stopping server lets requests in progress finish. Two
/// listeners stopping one after the other stay within the 10 s that
/// `docker stop` and systemd give before SIGKILL.
const SHUTDOWN_GRACE: Duration = Duration::from_secs(3);
/// A body over its cap but at most this long is read and dropped before the
/// 413, so the client is not cut off while still sending (it would then
/// miss the answer). A longer one is not read at all.
const DRAIN_LIMIT: u64 = MAX_BODY;
/// Bytes read from a file per blocking read.
const CHUNK: u64 = 256 * 1024;

pub struct HttpServer {
    addr: SocketAddr,
    app: Arc<App>,
    runtime: Option<tokio::runtime::Runtime>,
    stop: watch::Sender<bool>,
    shared: Arc<Shared>,
    sampler_stop: Arc<AtomicBool>,
    sampler: Option<std::thread::JoinHandle<()>>,
}

/// What every connection of one listener shares.
struct Shared {
    app: Arc<App>,
    surface: Surface,
    tls: Option<tokio_rustls::TlsAcceptor>,
    http: hyper::server::conn::http1::Builder,
    /// One permit per open connection.
    conns: Arc<Semaphore>,
    max_conns: usize,
    /// One permit per handler running.
    handlers: Arc<Semaphore>,
    /// Open connections by client address, and how many one may hold.
    clients: Mutex<HashMap<IpAddr, Vec<Arc<Activity>>>>,
    per_client: usize,
    trusted: Vec<IpNet>,
    last_refusal: Mutex<Option<Instant>>,
}

impl Shared {
    fn crowded(&self) -> bool {
        self.conns.available_permits() < self.max_conns / 10
    }

    fn trusted(&self, ip: IpAddr) -> bool {
        self.trusted.iter().any(|n| n.contains(ip))
    }

    /// Count a new connection against its client address. Past the limit,
    /// that client's own connection that has waited longest with nothing
    /// to do is closed to make room; if none is idle, `None`: refuse it.
    fn admit(self: &Arc<Self>, peer: IpAddr, activity: &Arc<Activity>) -> Option<Admitted> {
        if self.trusted(peer) {
            return Some(Admitted { shared: self.clone(), key: None, activity: activity.clone() });
        }
        let key = client_key(peer);
        let mut clients = lock(&self.clients);
        let mine = clients.entry(key).or_default();
        if mine.len() >= self.per_client {
            let idle = mine.iter().enumerate().filter(|(_, a)| a.idle()).max_by_key(|(_, a)| a.quiet()).map(|(i, _)| i);
            match idle {
                Some(i) => mine.swap_remove(i).evict.notify_one(),
                None => {
                    let mut last = lock(&self.last_refusal);
                    if last.is_none_or(|t| t.elapsed() > Duration::from_secs(60)) {
                        eprintln!("WARNING: refusing connections from {peer}: it has {} open (--max-connections-per-client; a proxy in front belongs in --trusted-proxies)", self.per_client);
                        *last = Some(Instant::now());
                    }
                    return None;
                }
            }
        }
        mine.push(activity.clone());
        Some(Admitted { shared: self.clone(), key: Some(key), activity: activity.clone() })
    }
}

/// A connection's place in the count of its client address, given back
/// when it closes.
struct Admitted {
    shared: Arc<Shared>,
    key: Option<IpAddr>,
    activity: Arc<Activity>,
}

impl Drop for Admitted {
    fn drop(&mut self) {
        let Some(key) = self.key else { return };
        let mut clients = lock(&self.shared.clients);
        if let Some(mine) = clients.get_mut(&key) {
            mine.retain(|a| !Arc::ptr_eq(a, &self.activity));
            if mine.is_empty() {
                clients.remove(&key);
            }
        }
    }
}

impl HttpServer {
    pub fn start(app: Arc<App>, cfg: ServerConfig) -> Result<Self, HttpError> {
        let bind = |reason: String| HttpError::Bind { addr: cfg.listen.clone(), reason };
        let surface = Surface { packages: cfg.packages, admin: cfg.admin, tls: cfg.tls.is_some(), log: cfg.access_log };
        let tls = match &cfg.tls {
            None => None,
            Some((cert, key)) => Some(tokio_rustls::TlsAcceptor::from(tls_config(cert, key)?)),
        };
        let threads = cfg.threads.max(1);
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(std::thread::available_parallelism().map_or(2, |n| n.get().clamp(2, 4)))
            // Handlers (at most `threads`) and chunk reads share this pool.
            .max_blocking_threads(threads + 32)
            .thread_name("mer-http")
            .enable_all()
            .build()
            .map_err(|e| bind(e.to_string()))?;
        // A name such as `localhost` may stand for several addresses: take
        // the first that works.
        let listener = {
            let _in_runtime = runtime.enter();
            let listen = |addr: SocketAddr| -> io::Result<tokio::net::TcpListener> {
                let socket = if addr.is_ipv4() { tokio::net::TcpSocket::new_v4() } else { tokio::net::TcpSocket::new_v6() }?;
                socket.set_reuseaddr(true)?;
                socket.bind(addr)?;
                socket.listen(1024)
            };
            let mut last = bind("no address".into());
            let mut found = None;
            for addr in cfg.listen.to_socket_addrs().map_err(|e| bind(e.to_string()))? {
                match listen(addr) {
                    Ok(l) => {
                        found = Some(l);
                        break;
                    }
                    Err(e) => last = bind(e.to_string()),
                }
            }
            found.ok_or(last)?
        };
        let addr = listener.local_addr().map_err(|e| bind(e.to_string()))?;

        let max_conns = connection_cap(cfg.max_connections);
        let per_client = cfg.max_connections_per_client.unwrap_or(max_conns / 4).clamp(1, max_conns);
        let mut http = hyper::server::conn::http1::Builder::new();
        http.timer(TokioTimer::new())
            .header_read_timeout(HEADER_READ_TIMEOUT)
            .max_headers(MAX_HEADERS)
            .max_header_size(MAX_HEADER_BYTES)
            .max_buf_size(MAX_HEADER_BYTES.max(8192) * 2);
        let shared = Arc::new(Shared {
            app: app.clone(),
            surface,
            tls,
            http,
            conns: Arc::new(Semaphore::new(max_conns)),
            max_conns,
            handlers: Arc::new(Semaphore::new(threads)),
            clients: Mutex::default(),
            per_client,
            trusted: cfg.trusted_proxies.clone(),
            last_refusal: Mutex::default(),
        });
        let (stop, stopped) = watch::channel(false);
        runtime.spawn(accept_loop(listener, shared.clone(), stopped));

        // Sizes are sampled while the server runs, so the storage charts
        // have points even when nobody is looking.
        app.sample_sizes();
        let sampler_stop = Arc::new(AtomicBool::new(false));
        let sampler = {
            let (app, stop) = (app.clone(), sampler_stop.clone());
            std::thread::spawn(move || {
                let mut last = Instant::now();
                while !stop.load(Ordering::Relaxed) {
                    std::thread::sleep(Duration::from_millis(200));
                    // Download counters are written here, never on a request.
                    app.flush_traffic_if_due();
                    if last.elapsed() >= Duration::from_secs(600) {
                        app.sample_sizes();
                        last = Instant::now();
                    }
                }
            })
        };
        Ok(HttpServer { addr, app, runtime: Some(runtime), stop, shared, sampler_stop, sampler: Some(sampler) })
    }

    pub fn addr(&self) -> SocketAddr {
        self.addr
    }

    #[cfg(test)]
    pub(crate) fn app(&self) -> &Arc<App> {
        &self.app
    }

    /// Stop accepting connections and ask open ones to close after the
    /// request in progress. `shutdown` does this too; calling it first on
    /// every listener lets them all wind down at once.
    pub fn stop_accepting(&self) {
        let _ = self.stop.send(true);
    }

    /// Stop accepting, let requests in progress finish for a few seconds,
    /// then close everything and write the download counters.
    pub fn shutdown(mut self) {
        self.stop_accepting();
        if let Some(rt) = self.runtime.take() {
            let shared = self.shared.clone();
            rt.block_on(async move {
                let deadline = Instant::now() + SHUTDOWN_GRACE;
                while shared.conns.available_permits() < shared.max_conns && Instant::now() < deadline {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            });
            rt.shutdown_timeout(Duration::from_secs(1));
        }
        self.sampler_stop.store(true, Ordering::Relaxed);
        if let Some(s) = self.sampler.take() {
            let _ = s.join();
        }
        self.app.flush_traffic();
    }
}

/// The connection cap, kept within the open-file limit: each connection
/// needs a socket and, while it downloads, an open file. The soft limit is
/// raised to the hard one first (often 1024 against 524288).
fn connection_cap(wanted: usize) -> usize {
    #[cfg(unix)]
    {
        // SAFETY: getrlimit/setrlimit only read and write the struct given.
        unsafe {
            let mut lim = libc::rlimit { rlim_cur: 0, rlim_max: 0 };
            if libc::getrlimit(libc::RLIMIT_NOFILE, &mut lim) == 0 {
                if lim.rlim_cur < lim.rlim_max {
                    let raised = libc::rlimit { rlim_cur: lim.rlim_max.min(1 << 20), rlim_max: lim.rlim_max };
                    if libc::setrlimit(libc::RLIMIT_NOFILE, &raised) == 0 {
                        lim.rlim_cur = raised.rlim_cur;
                    }
                }
                // Two fds per connection, room for two listeners, and some
                // for the database, the blob store and jobs.
                let room = (lim.rlim_cur as usize).saturating_sub(128) / 4;
                return wanted.min(room).max(16);
            }
        }
    }
    wanted.max(16)
}

async fn accept_loop(listener: tokio::net::TcpListener, shared: Arc<Shared>, mut stopped: watch::Receiver<bool>) {
    let mut last_warning: Option<Instant> = None;
    loop {
        // At the cap, wait for a slot; the kernel queues new connections.
        let permit = tokio::select! {
            p = shared.conns.clone().acquire_owned() => match p { Ok(p) => p, Err(_) => return },
            _ = stopped.changed() => return,
        };
        let accepted = tokio::select! {
            a = listener.accept() => a,
            _ = stopped.changed() => return,
        };
        match accepted {
            Ok((tcp, peer)) => {
                // Counted here, in the order connections arrive, so a
                // client's newest connection is never taken for its oldest.
                let activity = Arc::new(Activity::new());
                let Some(admitted) = shared.admit(peer.ip(), &activity) else { continue };
                // Without this, each response on a kept-alive connection
                // waits 40 ms for the client's delayed ACK.
                let _ = tcp.set_nodelay(true);
                tokio::spawn(connection(tcp, peer, (permit, admitted), activity, shared.clone(), stopped.clone()));
            }
            Err(e) => {
                // Out of file descriptors and the like: wait and try again,
                // never give up the listener.
                if last_warning.is_none_or(|t| t.elapsed() > Duration::from_secs(10)) {
                    eprintln!("WARNING: accepting a connection: {e}");
                    last_warning = Some(Instant::now());
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        }
    }
}

/// One connection, from its TLS handshake to its close. `_slot` gives back
/// its connection slot and its place in its client's count when it ends.
async fn connection(
    tcp: tokio::net::TcpStream,
    peer: SocketAddr,
    _slot: (tokio::sync::OwnedSemaphorePermit, Admitted),
    activity: Arc<Activity>,
    shared: Arc<Shared>,
    stopped: watch::Receiver<bool>,
) {
    match &shared.tls {
        None => serve_connection(Watched { io: tcp, activity: activity.clone() }, peer, activity, shared, stopped).await,
        Some(acceptor) => {
            let handshake = acceptor.clone().accept(tcp);
            tokio::pin!(handshake);
            let mut tick = tokio::time::interval(Duration::from_millis(250));
            let tls = loop {
                tokio::select! {
                    r = &mut handshake => match r {
                        Ok(tls) => break tls,
                        Err(_) => return,
                    },
                    _ = activity.evict.notified() => return,
                    _ = tick.tick() => {
                        let waited = activity.since.elapsed();
                        if waited > TLS_HANDSHAKE_TIMEOUT || (waited > CROWDED_HANDSHAKE_TIMEOUT && shared.crowded()) {
                            return;
                        }
                    }
                }
            };
            serve_connection(Watched { io: tls, activity: activity.clone() }, peer, activity, shared, stopped).await;
        }
    }
}

async fn serve_connection<T>(io: Watched<T>, peer: SocketAddr, activity: Arc<Activity>, shared: Arc<Shared>, mut stopped: watch::Receiver<bool>)
where
    T: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let service = {
        let (shared, activity) = (shared.clone(), activity.clone());
        hyper::service::service_fn(move |req| {
            let (shared, activity) = (shared.clone(), activity.clone());
            async move { Ok::<_, Infallible>(handle(shared, activity, peer, req).await) }
        })
    };
    let conn = shared.http.serve_connection(TokioIo::new(io), service);
    tokio::pin!(conn);
    let mut tick = tokio::time::interval(Duration::from_secs(1));
    let mut closing = *stopped.borrow();
    if closing {
        conn.as_mut().graceful_shutdown();
    }
    let mut window = RateWindow::new(Instant::now());
    loop {
        tokio::select! {
            done = conn.as_mut() => {
                // hyper answered a request it could not read (400, 431)
                // itself: no handler, so no log line. Count it at least.
                if done.is_err_and(|e| e.is_parse()) {
                    shared.app.metrics.refused.fetch_add(1, Ordering::Relaxed);
                }
                return;
            }
            _ = stopped.changed(), if !closing => {
                // Finish the request in progress, then close.
                conn.as_mut().graceful_shutdown();
                closing = true;
            }
            _ = activity.evict.notified() => return,
            _ = tick.tick() => {
                let crowded = shared.crowded();
                if activity.stalled(crowded) {
                    return; // dropping the connection closes it
                }
                if window.too_slow(Instant::now(), activity.written.load(Ordering::Relaxed), activity.sending(), crowded) {
                    return;
                }
            }
        }
    }
}

/// How fast a response goes, measured over `RATE_WINDOW` at a time while
/// one is being sent.
struct RateWindow {
    start: Instant,
    /// Bytes the connection had written at `start`.
    written: u64,
}

impl RateWindow {
    fn new(now: Instant) -> RateWindow {
        RateWindow { start: now, written: 0 }
    }
    /// Called once a second with the bytes written so far. True when a
    /// window has passed in which a response went slower than `MIN_RATE`
    /// and the server is crowded: then the connection is closed.
    fn too_slow(&mut self, now: Instant, written: u64, sending: bool, crowded: bool) -> bool {
        if !sending {
            *self = RateWindow { start: now, written };
            return false;
        }
        if now.duration_since(self.start) < RATE_WINDOW {
            return false;
        }
        let slow = written - self.written < MIN_RATE * RATE_WINDOW.as_secs();
        *self = RateWindow { start: now, written };
        slow && crowded
    }
}

/// When a connection last made progress, and what it is doing.
struct Activity {
    since: Instant,
    /// Milliseconds after `since` of the last byte read or written.
    last: AtomicU64,
    /// Handlers running for this connection: it is waiting on us, not on the client.
    handling: AtomicUsize,
    /// Response bodies being sent.
    sending: AtomicUsize,
    /// The last write could not go out: the client is not reading. This
    /// covers what hyper holds after it has taken a whole body (a small
    /// file, or the last chunk of a large one).
    writing: AtomicBool,
    /// Bytes written in all.
    written: AtomicU64,
    /// Close now: this client opened more connections than it may.
    evict: Notify,
}

impl Activity {
    fn new() -> Activity {
        Activity {
            since: Instant::now(),
            last: AtomicU64::new(0),
            handling: AtomicUsize::new(0),
            sending: AtomicUsize::new(0),
            writing: AtomicBool::new(false),
            written: AtomicU64::new(0),
            evict: Notify::new(),
        }
    }
    fn touch(&self) {
        self.last.store(self.since.elapsed().as_millis() as u64, Ordering::Relaxed);
    }
    /// A response is on its way, and the client is the one to take it.
    fn sending(&self) -> bool {
        self.sending.load(Ordering::Relaxed) > 0 || self.writing.load(Ordering::Relaxed)
    }
    /// Nothing in progress: waiting for a request, or for a handshake.
    fn idle(&self) -> bool {
        self.handling.load(Ordering::Relaxed) == 0 && !self.sending()
    }
    /// Time since the last progress.
    fn quiet(&self) -> Duration {
        Duration::from_millis((self.since.elapsed().as_millis() as u64).saturating_sub(self.last.load(Ordering::Relaxed)))
    }
    fn stalled(&self, crowded: bool) -> bool {
        let quiet = self.quiet();
        if self.handling.load(Ordering::Relaxed) > 0 {
            false
        } else if self.sending() {
            quiet > WRITE_STALL_TIMEOUT
        } else {
            quiet > if crowded { CROWDED_IDLE_TIMEOUT } else { IDLE_TIMEOUT }
        }
    }
    /// Note the outcome of a write.
    fn wrote(&self, r: &Poll<io::Result<usize>>) {
        match r {
            Poll::Ready(Ok(n)) => {
                self.writing.store(false, Ordering::Relaxed);
                if *n > 0 {
                    self.written.fetch_add(*n as u64, Ordering::Relaxed);
                    self.touch();
                }
            }
            Poll::Pending => self.writing.store(true, Ordering::Relaxed),
            Poll::Ready(Err(_)) => {}
        }
    }
}

/// Counts one unit of `handling` or `sending` while it lives.
struct Busy(Arc<Activity>, fn(&Activity) -> &AtomicUsize);

impl Busy {
    fn new(activity: &Arc<Activity>, which: fn(&Activity) -> &AtomicUsize) -> Busy {
        which(activity).fetch_add(1, Ordering::Relaxed);
        Busy(activity.clone(), which)
    }
}

impl Drop for Busy {
    fn drop(&mut self) {
        (self.1)(&self.0).fetch_sub(1, Ordering::Relaxed);
        self.0.touch();
    }
}

/// A connection's socket (or TLS stream) that records each bit of progress.
struct Watched<T> {
    io: T,
    activity: Arc<Activity>,
}

impl<T: AsyncRead + Unpin> AsyncRead for Watched<T> {
    fn poll_read(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &mut ReadBuf<'_>) -> Poll<io::Result<()>> {
        let before = buf.filled().len();
        let r = Pin::new(&mut self.io).poll_read(cx, buf);
        if matches!(r, Poll::Ready(Ok(()))) && buf.filled().len() > before {
            self.activity.touch();
        }
        r
    }
}

impl<T: AsyncWrite + Unpin> AsyncWrite for Watched<T> {
    fn poll_write(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &[u8]) -> Poll<io::Result<usize>> {
        let r = Pin::new(&mut self.io).poll_write(cx, buf);
        self.activity.wrote(&r);
        r
    }
    fn poll_write_vectored(mut self: Pin<&mut Self>, cx: &mut Context<'_>, bufs: &[io::IoSlice<'_>]) -> Poll<io::Result<usize>> {
        let r = Pin::new(&mut self.io).poll_write_vectored(cx, bufs);
        self.activity.wrote(&r);
        r
    }
    fn is_write_vectored(&self) -> bool {
        self.io.is_write_vectored()
    }
    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        // A TLS stream may still hold bytes the socket would not take.
        let r = Pin::new(&mut self.io).poll_flush(cx);
        self.activity.writing.store(r.is_pending(), Ordering::Relaxed);
        r
    }
    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.io).poll_shutdown(cx)
    }
}

enum BodyError {
    TooLarge,
    Broken,
}

/// Read a request body up to `cap` bytes. Past the cap it is read on and
/// dropped up to `DRAIN_LIMIT`, then given up. With a cap of 0 nothing is
/// kept: the body is read and dropped, and the handler sees none.
async fn read_body(mut body: Incoming, cap: u64, declared: Option<u64>) -> Result<Vec<u8>, BodyError> {
    let mut out = Vec::with_capacity(declared.unwrap_or(0).min(cap) as usize);
    let mut seen: u64 = 0;
    while let Some(frame) = std::future::poll_fn(|cx| Pin::new(&mut body).poll_frame(cx)).await {
        let Ok(data) = frame.map_err(|_| BodyError::Broken)?.into_data() else { continue };
        seen += data.len() as u64;
        if seen > DRAIN_LIMIT {
            return Err(BodyError::TooLarge);
        }
        if seen <= cap {
            out.extend_from_slice(&data);
        }
    }
    if seen > cap && cap > 0 {
        return Err(BodyError::TooLarge);
    }
    Ok(out)
}

async fn handle(shared: Arc<Shared>, activity: Arc<Activity>, peer: SocketAddr, req: hyper::Request<Incoming>) -> hyper::Response<ReplyBody> {
    let (parts, body) = req.into_parts();
    let url = parts.uri.path_and_query().map_or("/", |p| p.as_str()).to_string();
    let method = Method::parse(parts.method.as_str());
    let headers = parts
        .headers
        .iter()
        .filter_map(|(k, v)| Some((k.as_str().to_string(), v.to_str().ok()?.to_string())))
        .collect();
    // Behind a trusted proxy, the client is the one it names.
    let client = if shared.trusted(peer.ip()) { forwarded_for(&parts.headers, &shared.trusted).unwrap_or(peer) } else { peer };
    let mut req = Request { method, url, headers, peer: Some(client), body: Vec::new() };

    let cap = body_cap(shared.surface, req.url());
    let declared = parts.headers.get(CONTENT_LENGTH).and_then(|v| v.to_str().ok()?.trim().parse::<u64>().ok());
    // The panel's API answers in JSON, everything else in text.
    let api = req.url().starts_with("/api/");
    let refuse = |status: u16, msg: &str| {
        if api {
            Reply::json(status, serde_json::json!({ "error": msg }))
        } else {
            Reply::text(status, format!("{msg}\n"))
        }
    };
    let early = if declared.is_some_and(|n| n > DRAIN_LIMIT) {
        // Not even read: answered and closed.
        Some(refuse(413, "request body too large"))
    } else {
        match tokio::time::timeout(BODY_READ_TIMEOUT, read_body(body, cap, declared)).await {
            Ok(Ok(b)) => {
                req.body = b;
                None
            }
            Ok(Err(BodyError::TooLarge)) => Some(refuse(413, "request body too large")),
            Ok(Err(BodyError::Broken)) => Some(refuse(400, "bad request body")),
            Err(_) => Some(refuse(408, "request body too slow")),
        }
    };
    if let Some(reply) = early {
        let reply = crate::account(&shared.app, shared.surface, &req, reply).with("Connection", "close");
        return response(reply, Bytes::new(), false, &activity);
    }

    // Wait (without a thread) for a free handler, then run it on one. The
    // client is waiting on us meanwhile, not idle.
    let busy = Busy::new(&activity, |a| &a.handling);
    let Ok(permit) = shared.handlers.clone().acquire_owned().await else {
        return response(Reply::text(503, "stopping\n"), Bytes::new(), false, &activity);
    };
    let head = *req.method() == Method::Head;
    let app = shared.app.clone();
    let surface = shared.surface;
    let ran = tokio::task::spawn_blocking(move || {
        let _permit = permit;
        let mut reply = respond(&app, surface, &req);
        // Most answers are small: read them here, on this thread already.
        let first = if head { Ok(Bytes::new()) } else { read_chunk(&mut reply.body, reply.len.min(CHUNK)) };
        (reply, first)
    })
    .await;
    drop(busy);
    match ran {
        Ok((reply, Ok(first))) => response(reply, first, head, &activity),
        Ok((_, Err(e))) => {
            eprintln!("ERROR: reading a response body: {e}");
            response(Reply::text(500, "internal error\n"), Bytes::new(), false, &activity)
        }
        Err(e) => {
            eprintln!("ERROR: request handler failed: {e}");
            response(Reply::text(500, "internal error\n"), Bytes::new(), false, &activity)
        }
    }
}

/// The client a trusted proxy names: the last address in `X-Forwarded-For`
/// that is not itself a trusted proxy (the ones before it could be made
/// up by the client). `None` when there is no such address.
fn forwarded_for(headers: &hyper::HeaderMap, trusted: &[IpNet]) -> Option<SocketAddr> {
    // Split the bytes: what the client wrote itself (on the left) may be
    // any bytes, and must not hide the address the proxy appended.
    let mut hops: Vec<&[u8]> = Vec::new();
    for v in headers.get_all("x-forwarded-for") {
        hops.extend(v.as_bytes().split(|&b| b == b','));
    }
    for hop in hops.iter().rev() {
        let hop = std::str::from_utf8(hop).ok()?.trim();
        // Plain addresses; also tolerate a port or brackets.
        let ip = hop.parse::<IpAddr>().ok().or_else(|| hop.parse::<SocketAddr>().ok().map(|a| a.ip()))?;
        if !trusted.iter().any(|n| n.contains(ip)) {
            return Some(SocketAddr::new(canonical(ip), 0));
        }
    }
    None
}

/// Full-size chunk buffers given back once hyper has sent them. A new
/// buffer per chunk is fresh memory from the kernel with some allocators:
/// musl maps every 256 KiB allocation and unmaps it on free, so each page
/// sent cost a page fault.
static CHUNKS: Mutex<Vec<Vec<u8>>> = Mutex::new(Vec::new());
/// Buffers kept for reuse at most (`CHUNK` bytes each).
const CHUNKS_KEPT: usize = 32;

/// A full-size chunk on its way out; its buffer goes back to `CHUNKS`.
struct Chunk(Vec<u8>);

impl AsRef<[u8]> for Chunk {
    fn as_ref(&self) -> &[u8] {
        &self.0
    }
}

impl Drop for Chunk {
    fn drop(&mut self) {
        let mut buf = std::mem::take(&mut self.0);
        if buf.capacity() == CHUNK as usize {
            buf.clear();
            let mut kept = lock(&CHUNKS);
            if kept.len() < CHUNKS_KEPT {
                kept.push(buf);
            }
        }
    }
}

/// Read up to `n` bytes (fewer only at the end of the reader).
fn read_chunk(r: &mut (dyn Read + Send), n: u64) -> io::Result<Bytes> {
    let mut buf = if n == CHUNK { lock(&CHUNKS).pop() } else { None }.unwrap_or_else(|| Vec::with_capacity(n as usize));
    r.take(n).read_to_end(&mut buf)?;
    Ok(if buf.capacity() == CHUNK as usize { Bytes::from_owner(Chunk(buf)) } else { Bytes::from(buf) })
}

/// Turn a reply into a response. `first` holds the start of the body
/// (already read); the rest comes from the reply's reader as it is sent.
fn response(reply: Reply, first: Bytes, head: bool, activity: &Arc<Activity>) -> hyper::Response<ReplyBody> {
    let Reply { status, headers, body, len } = reply;
    let bodiless = head || matches!(status, 100..=199 | 204 | 304);
    let rest = if bodiless { 0 } else { len.saturating_sub(first.len() as u64) };
    let body = ReplyBody {
        first: (!bodiless && !first.is_empty()).then_some(first),
        reader: (rest > 0).then_some(body),
        left: rest,
        pending: None,
        _sending: (rest > 0).then(|| Busy::new(activity, |a| &a.sending)),
    };
    let mut resp = hyper::Response::new(body);
    *resp.status_mut() = hyper::StatusCode::from_u16(status).unwrap_or(hyper::StatusCode::INTERNAL_SERVER_ERROR);
    let map = resp.headers_mut();
    for (name, value) in headers {
        if let (Ok(n), Ok(v)) = (HeaderName::from_bytes(name.as_bytes()), HeaderValue::from_str(&value)) {
            map.append(n, v);
        }
    }
    map.insert("x-content-type-options", HeaderValue::from_static("nosniff"));
    // Always state the length, also for HEAD: clients use it for progress,
    // resume and sanity checks.
    if !matches!(status, 100..=199 | 204 | 304) {
        map.insert(CONTENT_LENGTH, HeaderValue::from(len));
    }
    resp
}

type Reader = Box<dyn Read + Send>;

/// A response body: the part read already, then the rest of the reader,
/// one chunk per blocking read.
pub(crate) struct ReplyBody {
    first: Option<Bytes>,
    reader: Option<Reader>,
    left: u64,
    pending: Option<tokio::task::JoinHandle<(Reader, io::Result<Bytes>)>>,
    _sending: Option<Busy>,
}

impl Body for ReplyBody {
    type Data = Bytes;
    type Error = io::Error;

    fn poll_frame(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Result<Frame<Bytes>, io::Error>>> {
        let this = &mut *self;
        if let Some(first) = this.first.take() {
            return Poll::Ready(Some(Ok(Frame::data(first))));
        }
        if this.left == 0 {
            return Poll::Ready(None);
        }
        if this.pending.is_none() {
            let Some(mut reader) = this.reader.take() else { return Poll::Ready(None) };
            let n = this.left.min(CHUNK);
            this.pending = Some(tokio::task::spawn_blocking(move || {
                let r = read_chunk(&mut *reader, n);
                (reader, r)
            }));
        }
        let done = ready!(Pin::new(this.pending.as_mut().expect("set above")).poll(cx));
        this.pending = None;
        Poll::Ready(Some(match done {
            Ok((reader, Ok(buf))) if !buf.is_empty() => {
                this.reader = Some(reader);
                this.left -= buf.len() as u64;
                Ok(Frame::data(buf))
            }
            // Never pad: a short body breaks the connection, which the
            // client notices, rather than handing it wrong bytes.
            Ok((_, Ok(_))) => Err(io::Error::new(io::ErrorKind::UnexpectedEof, "the file is shorter than its stated size")),
            Ok((_, Err(e))) => Err(e),
            Err(e) => Err(io::Error::other(e)),
        }))
    }

    fn is_end_stream(&self) -> bool {
        self.first.is_none() && self.left == 0
    }

    fn size_hint(&self) -> SizeHint {
        SizeHint::with_exact(self.first.as_ref().map_or(0, |b| b.len() as u64) + self.left)
    }
}

/// A TLS configuration from a PEM certificate chain and a PEM private key:
/// RSA (PKCS#1), PKCS#8 (RSA, EC or Ed25519) or an EC key in SEC1 form.
fn tls_config(cert_pem: &[u8], key_pem: &[u8]) -> Result<Arc<rustls::ServerConfig>, HttpError> {
    use rustls::pki_types::pem::PemObject;
    use rustls::pki_types::{CertificateDer, PrivateKeyDer};
    let certs = CertificateDer::pem_slice_iter(cert_pem)
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| HttpError::Tls(format!("reading the certificate: {e}")))?;
    if certs.is_empty() {
        return Err(HttpError::Tls("the certificate file holds no PEM certificate".into()));
    }
    let key = PrivateKeyDer::from_pem_slice(key_pem).map_err(|e| {
        HttpError::Tls(format!("reading the private key: {e} (expected an unencrypted PEM key: RSA PRIVATE KEY, PRIVATE KEY or EC PRIVATE KEY)"))
    })?;
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let cfg = rustls::ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|e| HttpError::Tls(e.to_string()))?
        .with_no_client_auth()
        .with_single_cert(certs, key)
        .map_err(|e| HttpError::Tls(format!("certificate and key: {e}")))?;
    Ok(Arc::new(cfg))
}

/// Block until the process is asked to stop (SIGTERM, SIGINT or SIGHUP;
/// Ctrl-C elsewhere). Returns the signal's name. SIGHUP stops cleanly too:
/// left alone it would end the process without writing the counters. When
/// it is ignored already (`nohup`), it stays ignored.
pub fn wait_for_stop_signal() -> io::Result<&'static str> {
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build()?;
    rt.block_on(async {
        #[cfg(unix)]
        {
            use tokio::signal::unix::{signal, SignalKind};
            let mut term = signal(SignalKind::terminate())?;
            let mut int = signal(SignalKind::interrupt())?;
            // SAFETY: with a null new action, sigaction only reads the
            // current one into `old`.
            let hup_ignored = unsafe {
                let mut old: libc::sigaction = std::mem::zeroed();
                libc::sigaction(libc::SIGHUP, std::ptr::null(), &mut old) == 0 && old.sa_sigaction == libc::SIG_IGN
            };
            let mut hup = if hup_ignored { None } else { Some(signal(SignalKind::hangup())?) };
            let hangup = async {
                match &mut hup {
                    Some(h) => h.recv().await,
                    None => std::future::pending().await,
                }
            };
            tokio::select! {
                _ = term.recv() => Ok("SIGTERM"),
                _ = int.recv() => Ok("SIGINT"),
                _ = hangup => Ok("SIGHUP"),
            }
        }
        #[cfg(not(unix))]
        {
            tokio::signal::ctrl_c().await?;
            Ok("Ctrl-C")
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The LDAP client's blocking API runs a small runtime of its own; that
    /// must work from a handler thread.
    #[test]
    fn a_handler_may_run_its_own_runtime() {
        let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(1).enable_all().build().unwrap();
        let got = rt.block_on(async {
            tokio::task::spawn_blocking(|| {
                let inner = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
                inner.block_on(async { 42 })
            })
            .await
        });
        assert_eq!(got.unwrap(), 42);
    }

    #[test]
    fn a_connection_is_stalled_by_what_it_waits_for() {
        // Pretend the last progress was long ago.
        let ago = |a: &Activity, d: Duration| {
            let now = a.since.elapsed().as_millis() as u64;
            a.last.store(now.saturating_sub(d.as_millis() as u64), Ordering::Relaxed);
        };
        let a = Arc::new(Activity { since: Instant::now() - Duration::from_secs(600), ..Activity::new() });
        ago(&a, Duration::from_secs(10));
        assert!(!a.stalled(false), "idle 10 s is fine");
        assert!(a.stalled(true), "but not when the server is crowded");
        ago(&a, Duration::from_secs(21));
        assert!(a.stalled(false));
        {
            let _handler = Busy::new(&a, |a| &a.handling);
            ago(&a, Duration::from_secs(300));
            assert!(!a.stalled(true), "a handler at work is not the client's fault");
        }
        // hyper has taken the whole body (a small file, or the last chunk)
        // but the socket will not take it: still the stall timer.
        a.wrote(&Poll::Pending);
        ago(&a, Duration::from_secs(30));
        assert!(!a.stalled(true) && !a.idle(), "a response waiting for the client is not idle");
        a.wrote(&Poll::Ready(Ok(10)));
        assert_eq!(a.written.load(Ordering::Relaxed), 10);
        ago(&a, Duration::from_secs(30));
        assert!(a.stalled(false) && a.idle(), "once written, waiting is idling");
        let _sending = Busy::new(&a, |a| &a.sending);
        ago(&a, Duration::from_secs(30));
        assert!(!a.stalled(true), "a client reading slowly is not idle");
        ago(&a, Duration::from_secs(61));
        assert!(a.stalled(false), "one that stopped reading is");
    }

    #[test]
    fn a_slow_response_is_cut_only_when_the_server_is_crowded() {
        let t0 = Instant::now();
        let at = |s: u64| t0 + Duration::from_secs(s);
        let mut w = RateWindow::new(t0);
        // 64 KiB every 45 s, as a client that reads a little now and then.
        assert!(!w.too_slow(at(29), 64 << 10, true, true), "a window is 30 s");
        assert!(w.too_slow(at(30), 64 << 10, true, true));
        let mut w = RateWindow::new(t0);
        assert!(!w.too_slow(at(30), 64 << 10, true, false), "not crowded: kept");
        // At 1 MiB/s it is never cut.
        let mut w = RateWindow::new(t0);
        assert!(!w.too_slow(at(30), 30 << 20, true, true));
        assert!(!w.too_slow(at(60), 60 << 20, true, true));
        // The window starts over while nothing is sent: waiting for the
        // next request is the idle timer's business.
        let mut w = RateWindow::new(t0);
        assert!(!w.too_slow(at(100), 0, false, true));
        assert!(!w.too_slow(at(110), 0, true, true));
        assert!(w.too_slow(at(130), 100 << 10, true, true), "under 480 KiB in 30 s");
    }

    /// Reused chunk buffers carry nothing over from the chunk before.
    #[test]
    fn chunk_buffers_are_reused_clean() {
        let full = vec![7u8; CHUNK as usize + 5];
        for _ in 0..3 {
            let mut r: Box<dyn Read + Send> = Box::new(io::Cursor::new(full.clone()));
            let a = read_chunk(&mut *r, CHUNK).unwrap();
            assert_eq!((a.len(), a[0]), (CHUNK as usize, 7));
            drop(a);
            let mut short: Box<dyn Read + Send> = Box::new(io::Cursor::new(vec![1u8; 10]));
            let b = read_chunk(&mut *short, CHUNK).unwrap();
            assert_eq!(&b[..], &[1u8; 10][..], "only what was read");
        }
        assert!(lock(&CHUNKS).len() <= CHUNKS_KEPT);
    }

    #[test]
    fn the_client_behind_a_trusted_proxy_is_the_one_it_names() {
        let trusted = vec![IpNet::parse("10.0.0.0/8").unwrap(), IpNet::parse("fd00::1").unwrap()];
        let headers = |v: &[&str]| {
            let mut h = hyper::HeaderMap::new();
            for x in v {
                h.append("x-forwarded-for", HeaderValue::from_str(x).unwrap());
            }
            forwarded_for(&h, &trusted)
        };
        let ip = |s: &str| Some(SocketAddr::new(s.parse().unwrap(), 0));
        assert_eq!(headers(&["192.0.2.7"]), ip("192.0.2.7"));
        // Whatever the client wrote itself comes first; the proxy appends.
        assert_eq!(headers(&["1.2.3.4, 192.0.2.7"]), ip("192.0.2.7"));
        // Proxies in a chain are skipped, over several header lines too.
        assert_eq!(headers(&["192.0.2.7, 10.1.1.1", "fd00::1"]), ip("192.0.2.7"));
        assert_eq!(headers(&["[2001:db8::5]:4711"]), ip("2001:db8::5"));
        assert_eq!(headers(&["10.1.1.1"]), None, "only proxies: the peer it is");
        assert_eq!(headers(&["garbage"]), None);
        // Bytes that are not text, written by the client before the
        // address its proxy appended, do not hide that address.
        let raw = |v: &[u8]| {
            let mut h = hyper::HeaderMap::new();
            h.append("x-forwarded-for", HeaderValue::from_bytes(v).unwrap());
            forwarded_for(&h, &trusted)
        };
        assert_eq!(raw(b"\xff, 192.0.2.66"), ip("192.0.2.66"));
        assert_eq!(raw(b"\xff\xfe, 192.0.2.66, 10.1.1.1"), ip("192.0.2.66"));
        assert_eq!(raw(b"192.0.2.66, \xff"), None, "garbage where the proxy writes: the peer it is");
        assert_eq!(headers(&[]), None);
        assert!(IpNet::parse("::ffff:10.0.0.1/129").is_err() && IpNet::parse("nope").is_err());
        assert!(IpNet::parse("10.0.0.0/8").unwrap().contains("::ffff:10.2.3.4".parse().unwrap()));
        assert!(IpNet::parse("0.0.0.0/0").unwrap().contains("192.0.2.1".parse().unwrap()));
        assert!(!IpNet::parse("172.16.0.0/12").unwrap().contains("172.32.0.1".parse().unwrap()));
    }
}
