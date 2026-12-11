//! HTTP for the vault (and the collector's panel).
//!
//! Two surfaces, which can share one listener or have one each:
//!
//! - **packages**: `GET /<repo>/<path>` returns the file at `<path>` in the
//!   snapshot that is currently live for `<repo>`. Nothing else in the store
//!   is reachable: unpublished, quarantined, rejected and retired content has
//!   no URL. Private repos need a client token.
//! - **admin**: the web panel under `/ui/` and its JSON API under `/api/`,
//!   for signed-in users only.
mod api;
mod catalog;
mod formats;
mod health;
pub mod jobs;
mod packages;
pub mod schedule;
mod server;
#[cfg(test)]
mod tests;
#[cfg(test)]
mod tests_admin;
#[cfg(test)]
mod tests_formats;
mod ui;

use mer_auth::Auth;
use mer_storage::{now_ms, Storage};
pub use health::probe;
pub use server::{wait_for_stop_signal, HttpServer};
use std::collections::{BTreeMap, HashMap};
use std::io::Read;
use std::net::{IpAddr, SocketAddr};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

#[derive(Debug, thiserror::Error)]
pub enum HttpError {
    #[error("cannot listen on {addr}: {reason}")]
    Bind { addr: String, reason: String },
    #[error("TLS: {0}")]
    Tls(String),
}

#[derive(Clone, Debug)]
pub struct ServerConfig {
    /// Address to listen on, for example `0.0.0.0:8080`.
    pub listen: String,
    /// Request handlers that may run at once. Sending files does not take
    /// one, so this bounds work in progress, not clients.
    pub threads: usize,
    /// Open connections at most (lowered to fit the open-file limit).
    /// More wait until one closes; idle ones are closed early when close.
    pub max_connections: usize,
    /// Print one line per request to standard output.
    pub access_log: bool,
    /// Serve repositories to package clients on this listener.
    pub packages: bool,
    /// Serve the web panel and its API on this listener.
    pub admin: bool,
    /// PEM certificate chain and private key. `None` = plain HTTP.
    pub tls: Option<(Vec<u8>, Vec<u8>)>,
    /// Open connections at most from one client address (an IPv6 /64).
    /// `None`: a quarter of `max_connections`. Trusted proxies are exempt.
    pub max_connections_per_client: Option<usize>,
    /// Proxies whose `X-Forwarded-For` header names the client. Requests
    /// from anywhere else are taken to come from their TCP peer.
    pub trusted_proxies: Vec<IpNet>,
}

impl Default for ServerConfig {
    fn default() -> Self {
        ServerConfig {
            listen: "0.0.0.0:8080".into(),
            threads: 16,
            max_connections: 1024,
            access_log: true,
            packages: true,
            admin: true,
            tls: None,
            max_connections_per_client: None,
            trusted_proxies: Vec::new(),
        }
    }
}

/// An address with a prefix length, as `10.0.0.0/8` or `fd00::1`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct IpNet {
    addr: IpAddr,
    prefix: u8,
}

impl IpNet {
    pub fn parse(s: &str) -> Result<IpNet, String> {
        let s = s.trim();
        let bad = || format!("{s:?} is not an address or a network (as 10.0.0.5, 172.16.0.0/12 or fd00::/8)");
        let (addr, prefix) = match s.split_once('/') {
            Some((a, p)) => (a, Some(p.parse::<u8>().map_err(|_| bad())?)),
            None => (s, None),
        };
        let addr: IpAddr = addr.parse().map_err(|_| bad())?;
        let max = if addr.is_ipv4() { 32 } else { 128 };
        let prefix = prefix.unwrap_or(max);
        if prefix > max {
            return Err(bad());
        }
        Ok(IpNet { addr, prefix })
    }

    pub fn contains(&self, ip: IpAddr) -> bool {
        let ip = canonical(ip);
        match (self.addr, ip) {
            (IpAddr::V4(n), IpAddr::V4(a)) => {
                let mask = u32::MAX.checked_shl(32 - u32::from(self.prefix)).unwrap_or(0);
                u32::from(n) & mask == u32::from(a) & mask
            }
            (IpAddr::V6(n), IpAddr::V6(a)) => {
                let mask = u128::MAX.checked_shl(128 - u32::from(self.prefix)).unwrap_or(0);
                u128::from(n) & mask == u128::from(a) & mask
            }
            _ => false,
        }
    }
}

/// The address a client is counted under, for connection and wish limits:
/// IPv4, or the /64 of IPv6, which one client usually has whole.
pub(crate) fn client_key(ip: IpAddr) -> IpAddr {
    match canonical(ip) {
        IpAddr::V6(v6) => IpAddr::V6((u128::from(v6) & !((1u128 << 64) - 1)).into()),
        v4 => v4,
    }
}

/// An IPv4 address that came in as `::ffff:a.b.c.d` (a dual-stack socket)
/// as plain IPv4.
pub(crate) fn canonical(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V6(v6) => v6.to_ipv4_mapped().map_or(ip, IpAddr::V4),
        v4 => v4,
    }
}

#[derive(Default)]
pub(crate) struct Metrics {
    by_status: Mutex<BTreeMap<u16, u64>>,
    bytes_sent: AtomicU64,
    misses: AtomicU64,
    /// Requests refused while they were read (bad syntax, headers too
    /// large or too slow), before any handler or the access log saw them.
    pub(crate) refused: AtomicU64,
}

#[derive(Clone, Copy, Default)]
pub(crate) struct ClientStat {
    pub hits: u64,
    pub bytes: u64,
    pub last_at: i64,
}

/// Download statistics and wishes. Counters are kept in memory and written
/// to the database in batches, so answering a request never waits for a
/// disk sync.
pub(crate) struct Traffic {
    pending: Mutex<HashMap<(String, String), (u64, u64)>>,
    /// Requests for missing items, by (repo, path), not yet written.
    wishes: Mutex<HashMap<(String, String), u64>>,
    /// New wishes each client address (an IPv6 /64) added since the last write.
    wishers: Mutex<HashMap<IpAddr, usize>>,
    clients: Mutex<HashMap<IpAddr, ClientStat>>,
    last_flush: Mutex<Instant>,
}

/// Clients choose the paths of wishes, so everything about them is capped.
/// Distinct wishes buffered between two writes at most: new ones beyond
/// this are not counted until the next write (repeats of buffered ones
/// still are).
const MAX_PENDING_WISHES: usize = 2_000;
/// New wishes one client address may add between two writes.
const WISHES_PER_CLIENT: usize = 100;
/// Wishes kept in the database at most; see `miss_add_capped`.
pub(crate) const MAX_WISHES: u64 = 20_000;
/// Longer paths are not wishes. Real package paths are far shorter.
const MAX_WISH_PATH: usize = 512;
/// Write the download counters before the 5 seconds are up when this many
/// distinct files wait. Downloads are of files that exist, so they are
/// not capped otherwise.
const FLUSH_AT: usize = 5_000;

/// State shared by every listener of one process.
pub struct App {
    pub(crate) st: Arc<Storage>,
    pub(crate) auth: Auth,
    pub(crate) metrics: Metrics,
    pub(crate) traffic: Traffic,
    /// Present when this server runs jobs (`mer serve --jobs`).
    pub(crate) jobs: Option<Arc<jobs::Jobs>>,
    /// Where package clients reach this server, for the panel's client setup.
    pub(crate) client_address: Mutex<ClientAddress>,
    /// What this server is, when `mer serve --site-role` said so.
    pub(crate) site_role: Mutex<Option<SiteRole>>,
    /// The last full check of the audit chain. The overview reuses it
    /// while no row is added.
    pub(crate) audit_check: Mutex<Option<AuditCheck>>,
    /// When the sizes for the storage charts were last recorded.
    last_sample: Mutex<Option<Instant>>,
}

/// A check of the audit chain: the newest row then (seq and hash), whether
/// the chain was intact, and when it was checked.
pub(crate) type AuditCheck = (Option<(u64, mer_core::Digest)>, bool, Instant);

/// How long a check of the audit chain is reused when nothing was added.
const AUDIT_CHECK_REUSE: Duration = Duration::from_secs(600);
/// The charts record sizes at most this often when they are looked at.
const SAMPLE_REUSE: Duration = Duration::from_secs(60);

/// The two kinds of server, as the panel names them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SiteRole {
    /// On the internet side: syncs from upstream and seals bundles.
    Collector,
    /// Inside the air gap: imports bundles and serves package clients.
    Vault,
}

impl SiteRole {
    pub fn parse(s: &str) -> Result<SiteRole, String> {
        match s {
            "collector" => Ok(SiteRole::Collector),
            "vault" => Ok(SiteRole::Vault),
            other => Err(format!("{other:?} is not a site role (collector or vault)")),
        }
    }
    pub fn as_str(self) -> &'static str {
        match self {
            SiteRole::Collector => "collector",
            SiteRole::Vault => "vault",
        }
    }
}

/// Where package clients reach the server. The panel writes it into the
/// client setup it shows, so the lines work as they are.
#[derive(Clone, Debug, Default)]
pub struct ClientAddress {
    /// The address clients use, as `mer serve --public-url` gave it, for
    /// example `https://vault.example:8443`. `None`: not configured.
    pub public_url: Option<String>,
    /// Port of the listener that serves packages, for a guess when the
    /// panel is on a listener of its own and no public URL is configured.
    pub packages_port: Option<u16>,
    /// The self-signed certificate this server made for itself (`mer
    /// run`), which clients must be given to trust.
    pub own_certificate: Option<String>,
}

/// Check a public URL: `http` or `https`, a host, an optional port, and
/// nothing else (no path, user, query or fragment), because clients add the
/// repository name and some (docker, npm) need the bare host. Returns it
/// without a trailing slash.
pub fn parse_public_url(s: &str) -> Result<String, String> {
    let s = s.trim().trim_end_matches('/');
    let rest = s
        .strip_prefix("https://")
        .or_else(|| s.strip_prefix("http://"))
        .ok_or("the public URL must start with http:// or https://")?;
    if rest.is_empty() {
        return Err("the public URL needs a host name".into());
    }
    if rest.contains(['/', '?', '#', '@']) || rest.contains(char::is_whitespace) {
        return Err("the public URL is scheme, host and port only, for example https://vault.example:8443".into());
    }
    let bad_host = || "the public URL needs a host name (an IPv6 address in brackets)".to_string();
    let (host, port) = match rest.strip_prefix('[') {
        Some(v6) => {
            let (addr, after) = v6.split_once(']').ok_or_else(bad_host)?;
            addr.parse::<std::net::Ipv6Addr>().map_err(|_| bad_host())?;
            let port = match after {
                "" => None,
                p => Some(p.strip_prefix(':').ok_or_else(bad_host)?),
            };
            (addr, port)
        }
        None => match rest.split_once(':') {
            Some((h, p)) => (h, Some(p)),
            None => (rest, None),
        },
    };
    // Anything else breaks the panel's own URL parsing or a service file.
    if host.is_empty() || (!rest.starts_with('[') && !host.bytes().all(|c| c.is_ascii_alphanumeric() || b".-_".contains(&c))) {
        return Err(bad_host());
    }
    if let Some(p) = port {
        if !matches!(p.parse::<u16>(), Ok(n) if n > 0) {
            return Err(format!("{p:?} is not a port"));
        }
    }
    Ok(s.to_string())
}

impl App {
    pub fn new(st: Arc<Storage>) -> Arc<App> {
        Self::build(st, None)
    }

    /// An app that also runs jobs (syncs, seals, exports, imports) from the
    /// panel. Starts the job runner.
    pub fn with_jobs(st: Arc<Storage>, cfg: jobs::JobsConfig) -> Arc<App> {
        jobs::Jobs::recover(&st);
        let runner = Arc::new(jobs::Jobs::new(cfg));
        let app = Self::build(st.clone(), Some(runner.clone()));
        std::thread::spawn(move || runner.run(st));
        let clock = app.clone();
        std::thread::spawn(move || schedule::run_forever(clock));
        app
    }

    fn build(st: Arc<Storage>, jobs: Option<Arc<jobs::Jobs>>) -> Arc<App> {
        Arc::new(App {
            auth: Auth::new(st.clone()),
            st,
            metrics: Metrics::default(),
            traffic: Traffic {
                pending: Mutex::default(),
                wishes: Mutex::default(),
                wishers: Mutex::default(),
                clients: Mutex::default(),
                last_flush: Mutex::new(Instant::now()),
            },
            jobs,
            client_address: Mutex::default(),
            site_role: Mutex::default(),
            audit_check: Mutex::default(),
            last_sample: Mutex::default(),
        })
    }

    pub fn auth(&self) -> &Auth {
        &self.auth
    }

    /// Tell the panel what this server is, instead of letting it guess.
    pub fn set_site_role(&self, role: SiteRole) {
        *lock(&self.site_role) = Some(role);
    }

    /// Tell the panel where package clients reach this server.
    pub fn set_client_address(&self, address: ClientAddress) {
        *lock(&self.client_address) = address;
    }

    pub(crate) fn record_download(&self, repo: &str, path: &str, bytes: u64, peer: Option<IpAddr>) {
        {
            let mut pending = lock(&self.traffic.pending);
            let e = pending.entry((repo.to_string(), path.to_string())).or_insert((0, 0));
            e.0 += 1;
            e.1 += bytes;
        }
        if let Some(ip) = peer {
            let mut clients = lock(&self.traffic.clients);
            if clients.len() >= 10_000 && !clients.contains_key(&ip) {
                clients.clear(); // bounded; this view is "recent clients", not an archive
            }
            let c = clients.entry(ip).or_default();
            c.hits += 1;
            c.bytes += bytes;
            c.last_at = now_ms();
        }
    }

    /// Put a client's request for something missing on the wishlist, if
    /// `path` itself is missing from the published snapshot. Written with
    /// the download counters.
    pub(crate) fn wish(&self, repo: &str, path: &str, client: Option<IpAddr>) {
        if path.len() > MAX_WISH_PATH
            || mer_core::validate_path(path).is_err()
            || !matches!(self.st.lookup_published(repo, path, false), Ok(mer_storage::Lookup::Miss))
        {
            return;
        }
        let mut wishes = lock(&self.traffic.wishes);
        let key = (repo.to_string(), path.to_string());
        if let Some(n) = wishes.get_mut(&key) {
            *n += 1;
            return;
        }
        if wishes.len() >= MAX_PENDING_WISHES {
            return;
        }
        if let Some(ip) = client {
            let mut wishers = lock(&self.traffic.wishers);
            let added = wishers.entry(client_key(ip)).or_insert(0);
            if *added >= WISHES_PER_CLIENT {
                return;
            }
            *added += 1;
        }
        wishes.insert(key, 1);
    }

    /// Write the counters and wishes when 5 seconds have passed, or sooner
    /// when `FLUSH_AT` files wait. Called by a background thread, never on
    /// a request.
    pub(crate) fn flush_traffic_if_due(&self) {
        let due = {
            let last = lock(&self.traffic.last_flush);
            last.elapsed() >= Duration::from_secs(5) || lock(&self.traffic.pending).len() >= FLUSH_AT
        };
        if due {
            self.flush_traffic();
        }
    }

    /// Write buffered download counters and wishes to the database.
    pub fn flush_traffic(&self) {
        let batch: Vec<((String, String), (u64, u64))> = lock(&self.traffic.pending).drain().collect();
        let wishes: Vec<((String, String), u64)> = lock(&self.traffic.wishes).drain().collect();
        lock(&self.traffic.wishers).clear();
        *lock(&self.traffic.last_flush) = Instant::now();
        if batch.is_empty() && wishes.is_empty() {
            return;
        }
        let now = now_ms();
        let hour = mer_meta::hour_of(now);
        // The charts count per repository and hour: add those up first.
        let mut per_repo: HashMap<&str, (u64, u64)> = HashMap::new();
        for ((repo, _), (hits, bytes)) in &batch {
            let e = per_repo.entry(repo).or_default();
            e.0 += hits;
            e.1 += bytes;
        }
        let _ = self.st.meta().write(|t| {
            for ((repo, path), (hits, bytes)) in &batch {
                t.traffic_add(repo, path, *hits, *bytes, now)?;
            }
            for (repo, (hits, bytes)) in &per_repo {
                t.history_add("requests", repo, hour, *hits)?;
                t.history_add("bytes", repo, hour, *bytes)?;
            }
            let wishes: Vec<(&str, &str, u64)> = wishes.iter().map(|((r, p), n)| (r.as_str(), p.as_str(), *n)).collect();
            t.miss_add_capped(&wishes, MAX_WISHES, now)?;
            Ok(())
        });
    }

    /// Record the current sizes for the storage charts.
    pub fn sample_sizes(&self) {
        *lock(&self.last_sample) = Some(Instant::now());
        let _ = self.st.meta().write(|t| t.history_sample_sizes(now_ms()));
    }

    /// The same, unless it was done within the last minute: sizing every
    /// repository is a scan, and the charts are polled.
    pub(crate) fn sample_sizes_if_old(&self) {
        if lock(&self.last_sample).is_none_or(|t| t.elapsed() >= SAMPLE_REUSE) {
            self.sample_sizes();
        }
    }

    /// Whether the audit log's hash chain is intact. The whole chain is
    /// checked again when a row was added since the last check, or after
    /// ten minutes; the Audit log page always checks it.
    pub(crate) fn audit_intact(&self) -> Result<bool, mer_meta::MetaError> {
        let head = self.st.meta().read(|t| t.audit_head())?;
        if let Some((seen, intact, at)) = &*lock(&self.audit_check) {
            if *seen == head && at.elapsed() < AUDIT_CHECK_REUSE {
                return Ok(*intact);
            }
        }
        let intact = self.st.meta().read(|t| t.audit_verify())?.is_ok();
        *lock(&self.audit_check) = Some((head, intact, Instant::now()));
        Ok(intact)
    }
}

pub(crate) fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// What one listener offers.
#[derive(Clone, Copy)]
pub(crate) struct Surface {
    pub(crate) packages: bool,
    admin: bool,
    pub(crate) tls: bool,
    log: bool,
}

/// What to send back, before it is turned into bytes on the wire.
pub(crate) struct Reply {
    pub status: u16,
    pub headers: Vec<(&'static str, String)>,
    pub body: Box<dyn Read + Send>,
    pub len: u64,
}

impl Reply {
    pub fn bytes(status: u16, content_type: &str, body: Vec<u8>) -> Reply {
        Reply {
            status,
            headers: vec![("Content-Type", content_type.to_string())],
            len: body.len() as u64,
            body: Box::new(std::io::Cursor::new(body)),
        }
    }
    pub fn text(status: u16, body: impl Into<String>) -> Reply {
        Reply::bytes(status, "text/plain; charset=utf-8", body.into().into_bytes())
    }
    pub fn json(status: u16, value: serde_json::Value) -> Reply {
        let mut r = Reply::bytes(status, "application/json", value.to_string().into_bytes());
        r.headers.push(("Cache-Control", "no-store".into()));
        r
    }
    pub fn empty(status: u16, headers: Vec<(&'static str, String)>) -> Reply {
        Reply { status, headers, body: Box::new(std::io::empty()), len: 0 }
    }
    pub fn with(mut self, name: &'static str, value: impl Into<String>) -> Reply {
        self.headers.push((name, value.into()));
        self
    }
}

/// The HTTP method of a request.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Method {
    Get,
    Head,
    Post,
    Put,
    Delete,
    Other(String),
}

impl Method {
    pub(crate) fn parse(s: &str) -> Method {
        match s {
            "GET" => Method::Get,
            "HEAD" => Method::Head,
            "POST" => Method::Post,
            "PUT" => Method::Put,
            "DELETE" => Method::Delete,
            other => Method::Other(other.to_string()),
        }
    }
    pub(crate) fn as_str(&self) -> &str {
        match self {
            Method::Get => "GET",
            Method::Head => "HEAD",
            Method::Post => "POST",
            Method::Put => "PUT",
            Method::Delete => "DELETE",
            Method::Other(m) => m,
        }
    }
}

impl std::fmt::Display for Method {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// A request as the handlers see it. It is read in full before a handler
/// runs (the body only up to a size cap), so handlers never wait on the
/// network and stay plain synchronous code.
pub(crate) struct Request {
    pub(crate) method: Method,
    /// Path and query string as sent, for example `/pypi/simple/?x=1`.
    pub(crate) url: String,
    /// Names in lower case.
    pub(crate) headers: Vec<(String, String)>,
    pub(crate) peer: Option<SocketAddr>,
    /// The request body; never longer than the cap for its route.
    pub(crate) body: Vec<u8>,
}

impl Request {
    pub(crate) fn method(&self) -> &Method {
        &self.method
    }
    pub(crate) fn url(&self) -> &str {
        &self.url
    }
    /// The query string, without `?` (empty when there is none).
    pub(crate) fn query(&self) -> &str {
        self.url.split_once('?').map_or("", |(_, q)| q.split('#').next().unwrap_or(""))
    }
    pub(crate) fn remote_addr(&self) -> Option<SocketAddr> {
        self.peer
    }
    pub(crate) fn header(&self, name: &str) -> Option<&str> {
        self.headers.iter().find(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v.as_str())
    }
}

/// The most a request body may hold: API calls are small JSON documents.
/// Nothing else takes a body yet (no format handler takes a POST), so
/// elsewhere it is read and dropped, never kept.
pub(crate) const MAX_API_BODY: u64 = 64 * 1024;
/// A body that is read and dropped is still given up beyond this.
pub(crate) const MAX_BODY: u64 = 1024 * 1024;

/// How much of a request body to keep for its handler (0: none).
pub(crate) fn body_cap(surface: Surface, url: &str) -> u64 {
    if surface.admin && url.starts_with("/api/") {
        MAX_API_BODY
    } else {
        0
    }
}

/// Answer one request: route it, then count and log it. Runs on a
/// blocking thread; may take as long as it needs.
pub(crate) fn respond(app: &App, surface: Surface, req: &Request) -> Reply {
    let reply = route(app, surface, req);
    account(app, surface, req, reply)
}

/// Count a reply in the metrics and write the access log line.
pub(crate) fn account(app: &App, surface: Surface, req: &Request, reply: Reply) -> Reply {
    let (status, len) = (reply.status, reply.len);
    *lock(&app.metrics.by_status).entry(status).or_insert(0) += 1;
    if *req.method() != Method::Head {
        app.metrics.bytes_sent.fetch_add(len, Ordering::Relaxed);
    }
    // The health check probes every 30 s from inside: not worth a line.
    let probe = req.url() == "/healthz" && req.remote_addr().is_some_and(|a| canonical(a.ip()).is_loopback());
    if surface.log && !probe {
        let peer = req.remote_addr().map(|a| a.ip().to_string()).unwrap_or_else(|| "-".into());
        // The query string is not logged: it may carry things that should not be in logs.
        let path = req.url().split(['?', '#']).next().unwrap_or("");
        println!("{peer} {} {path} {status} {len}", req.method());
    }
    reply
}

pub(crate) fn header<'a>(req: &'a Request, name: &str) -> Option<&'a str> {
    req.header(name)
}

/// Decode %XX escapes. `None` for malformed escapes, NUL bytes or invalid UTF-8.
pub(crate) fn percent_decode(s: &str) -> Option<String> {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' {
            let hex = std::str::from_utf8(b.get(i + 1..i + 3)?).ok()?;
            let v = u8::from_str_radix(hex, 16).ok()?;
            if v == 0 {
                return None;
            }
            out.push(v);
            i += 3;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

fn route(app: &App, surface: Surface, req: &Request) -> Reply {
    let (raw, query) = (req.url().split(['?', '#']).next().unwrap_or(""), req.query());
    let Some(raw) = raw.strip_prefix('/') else { return Reply::text(400, "bad request\n") };
    let read_only = matches!(req.method(), Method::Get | Method::Head);

    if let Some(path) = raw.strip_prefix("api/") {
        if !surface.admin {
            return Reply::text(404, "not found\n");
        }
        return api::handle(app, req, path, query, surface);
    }
    // Other methods than GET and HEAD can only be for a package format
    // (search, audit); its handler says whether it takes them.
    let server_path = matches!(raw, "" | "healthz" | "metrics" | "ui") || raw.starts_with("ui/");
    if !read_only && !(surface.packages && !server_path) {
        return Reply::text(405, "method not allowed\n").with("Allow", "GET, HEAD");
    }
    // Container registry API: /v2/<repo>/<image name>/...
    if raw == "v2" || raw.starts_with("v2/") {
        return if surface.packages {
            sandboxed(formats::oci_entry(app, req, raw.strip_prefix("v2").unwrap_or("").trim_start_matches('/'), surface.tls))
        } else {
            Reply::text(404, "not found\n")
        };
    }
    match raw {
        "healthz" => return Reply::text(200, "ok\n"),
        "metrics" => return metrics_page(app, req),
        "" if surface.admin => return Reply::empty(302, vec![("Location", "/ui/".into())]),
        "" => return sandboxed(packages::index(app, req)),
        "ui" if surface.admin => return Reply::empty(302, vec![("Location", "/ui/".into())]),
        _ => {}
    }
    if let Some(path) = raw.strip_prefix("ui/") {
        return if surface.admin { ui::serve(path) } else { Reply::text(404, "not found\n") };
    }
    if surface.packages {
        sandboxed(packages::serve(app, req, raw, surface.tls, false))
    } else {
        Reply::text(404, "not found\n")
    }
}

/// Whatever comes from a repository is someone else's content. A mirrored
/// HTML page must not run script with this server's origin, where the
/// panel and its session live: browsers treat it as from nowhere.
/// Downloads stay allowed, so the file links of a mirrored index page
/// (pip's simple pages, for one) work when clicked.
const SANDBOX: &str = "sandbox allow-downloads";

fn sandboxed(reply: Reply) -> Reply {
    reply.with("Content-Security-Policy", SANDBOX)
}

/// May whoever sent this request know that the private repository `repo`
/// exists? Yes for a signed-in panel user, or a token that reads it.
pub(crate) fn may_see_private(app: &App, req: &Request, repo: &str) -> bool {
    api::signed_in(app, req) || packages::presented_token(req).is_some_and(|t| app.auth.check_token(&t, repo).is_some())
}

/// Private repositories are listed only to those who may read them.
fn metrics_page(app: &App, req: &Request) -> Reply {
    let m = &app.metrics;
    let mut out = String::new();
    out.push_str("# TYPE mer_http_requests_total counter\n");
    for (code, n) in lock(&m.by_status).iter() {
        out.push_str(&format!("mer_http_requests_total{{code=\"{code}\"}} {n}\n"));
    }
    out.push_str(&format!(
        "# TYPE mer_http_response_bytes_total counter\nmer_http_response_bytes_total {}\n",
        m.bytes_sent.load(Ordering::Relaxed)
    ));
    out.push_str(&format!(
        "# TYPE mer_http_misses_total counter\nmer_http_misses_total {}\n",
        m.misses.load(Ordering::Relaxed)
    ));
    out.push_str(&format!(
        "# TYPE mer_http_refused_requests_total counter\nmer_http_refused_requests_total {}\n",
        m.refused.load(Ordering::Relaxed)
    ));
    // Asked before the read below: it reads the database too.
    let hidden: Vec<String> = match app.st.meta().read(|t| t.repo_list()) {
        Ok(repos) => repos.into_iter().filter(|r| r.private && !may_see_private(app, req, &r.name)).map(|r| r.name).collect(),
        Err(_) => return Reply::text(500, "internal error\n"),
    };
    let gauges = app.st.meta().read(|t| {
        let mut g = String::new();
        let (blobs, bytes) = t.blob_count()?;
        g.push_str(&format!("# TYPE mer_store_blobs gauge\nmer_store_blobs {blobs}\n"));
        g.push_str(&format!("# TYPE mer_store_bytes gauge\nmer_store_bytes {bytes}\n"));
        g.push_str("# TYPE mer_repo_live_snapshot gauge\n# TYPE mer_repo_bytes gauge\n");
        for r in t.repo_list()? {
            if hidden.contains(&r.name) {
                continue;
            }
            let live = t.live(r.id)?.map_or(0, |l| l.seq);
            g.push_str(&format!("mer_repo_live_snapshot{{repo=\"{}\"}} {live}\n", r.name));
            g.push_str(&format!("mer_repo_bytes{{repo=\"{}\"}} {}\n", r.name, t.repo_usage(r.id)?));
        }
        g.push_str("# TYPE mer_channel_imported_seq gauge\n");
        for c in t.channel_list()? {
            g.push_str(&format!("mer_channel_imported_seq{{channel=\"{}\"}} {}\n", c.id, c.imported_seq));
        }
        Ok(g)
    });
    match gauges {
        Ok(g) => {
            out.push_str(&g);
            Reply::bytes(200, "text/plain; version=0.0.4", out.into_bytes())
        }
        Err(_) => Reply::text(500, "internal error\n"),
    }
}
