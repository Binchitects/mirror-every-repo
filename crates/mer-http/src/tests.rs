use crate::*;
use mer_core::{Digest, EntryRole};
use mer_storage::Storage;
use std::io::Write;
use std::net::TcpStream;

struct Rig {
    dir: tempfile::TempDir,
    st: Arc<Storage>,
    base: String,
    server: Option<HttpServer>,
}

impl Drop for Rig {
    fn drop(&mut self) {
        if let Some(s) = self.server.take() {
            s.shutdown();
        }
    }
}

fn big() -> Vec<u8> {
    (0..100_000u32).map(|i| (i.wrapping_mul(2654435761) >> 24) as u8).collect()
}

/// Larger than one read chunk of the server, and not a multiple of it.
fn huge() -> Vec<u8> {
    (0..(3 << 20) + 17u32).map(|i| (i.wrapping_mul(2246822519) >> 24) as u8).collect()
}

/// Seal a snapshot of `repo` from (path, role, body) and return its seq.
fn snapshot(st: &Storage, repo: &str, files: &[(&str, EntryRole, &[u8])]) -> u64 {
    let mut w = st.begin(repo).unwrap();
    for (path, role, body) in files {
        let (d, _) = st.ingest_bytes(body).unwrap();
        w.put(path, *role, &d).unwrap();
    }
    w.seal(None).unwrap().unwrap().seq
}

fn publish(st: &Storage, repo: &str, seq: u64) {
    st.decide(repo, seq, true, "test").unwrap();
    st.publish(repo, seq, "test").unwrap();
}

fn rig() -> Rig {
    use EntryRole::*;
    let dir = tempfile::tempdir().unwrap();
    let st = Arc::new(Storage::open(dir.path()).unwrap());
    st.create_repo("files", "raw").unwrap();
    let s = snapshot(
        &st,
        "files",
        &[
            ("a.txt", Artifact, b"hello\n"),
            ("pool/big.bin", Artifact, &big()),
            ("pool/huge.bin", Artifact, &huge()),
            ("page.html", Artifact, b"<script>alert(document.cookie)</script>"),
            ("dir/with space.txt", Artifact, b"spaced"),
            ("literal%20name", Artifact, b"literal"),
        ],
    );
    publish(&st, "files", s);

    st.create_repo("debian", "apt").unwrap();
    let s = snapshot(
        &st,
        "debian",
        &[
            ("dists/bookworm/InRelease", Artifact, b"signed release"),
            ("pool/main/h/hello/hello_1.0_amd64.deb", Artifact, b"deb bytes"),
            ("evidence/bookworm/InRelease", Evidence, b"upstream evidence"),
        ],
    );
    publish(&st, "debian", s);

    st.create_repo("pending", "raw").unwrap();
    snapshot(&st, "pending", &[("secret.txt", Artifact, b"not approved yet")]);

    let cfg = ServerConfig { listen: "127.0.0.1:0".into(), threads: 4, access_log: false, admin: false, ..Default::default() };
    let server = HttpServer::start(App::new(st.clone()), cfg).unwrap();
    let base = format!("http://{}", server.addr());
    Rig { dir, st, base, server: Some(server) }
}

struct Resp {
    status: u16,
    body: Vec<u8>,
    headers: Vec<(String, String)>,
}

impl Resp {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers.iter().find(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v.as_str())
    }
}

fn request(method: &str, url: &str, headers: &[(&str, &str)]) -> Resp {
    let mut req = ureq::request(method, url);
    for (k, v) in headers {
        req = req.set(k, v);
    }
    let resp = match req.call() {
        Ok(r) => r,
        Err(ureq::Error::Status(_, r)) => r,
        Err(e) => panic!("{method} {url}: {e}"),
    };
    let status = resp.status();
    let headers = resp
        .headers_names()
        .into_iter()
        .map(|n| {
            let v = resp.header(&n).unwrap_or("").to_string();
            (n, v)
        })
        .collect();
    let mut body = Vec::new();
    resp.into_reader().read_to_end(&mut body).unwrap();
    Resp { status, body, headers }
}

fn get(r: &Rig, path: &str) -> Resp {
    request("GET", &format!("{}{path}", r.base), &[])
}

/// Send a request line exactly as written (HTTP clients normalise paths).
fn raw_status(r: &Rig, target: &str) -> u16 {
    let addr = r.base.trim_start_matches("http://");
    let mut s = TcpStream::connect(addr).unwrap();
    write!(s, "GET {target} HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n").unwrap();
    let mut out = String::new();
    let _ = s.read_to_string(&mut out);
    out.split_whitespace().nth(1).and_then(|c| c.parse().ok()).unwrap_or(0)
}

fn misses(r: &Rig) -> Vec<(String, String, u64)> {
    // Wishes are buffered with the download counters.
    r.server.as_ref().unwrap().app().flush_traffic();
    r.st.meta().read(|t| t.miss_list(100)).unwrap().into_iter().map(|m| (m.repo, m.path, m.count)).collect()
}

#[test]
fn serves_published_files_with_useful_headers() {
    let r = rig();
    let resp = get(&r, "/files/a.txt");
    assert_eq!((resp.status, resp.body.as_slice()), (200, &b"hello\n"[..]));
    assert_eq!(resp.header("Content-Length"), Some("6"));
    assert_eq!(resp.header("Content-Type"), Some("text/plain; charset=utf-8"));
    assert_eq!(resp.header("ETag").unwrap(), format!("\"sha256:{}\"", Digest::of(b"hello\n")));
    assert_eq!(resp.header("Accept-Ranges"), Some("bytes"));
    assert_eq!(resp.header("X-Content-Type-Options"), Some("nosniff"));

    let resp = get(&r, "/files/pool/big.bin");
    assert_eq!(resp.status, 200);
    assert_eq!(resp.body, big());
    assert_eq!(resp.header("Content-Length"), Some("100000"), "large files carry their size too");
    assert_eq!(resp.header("Transfer-Encoding"), None);
    assert_eq!(get(&r, "/debian/pool/main/h/hello/hello_1.0_amd64.deb").header("Content-Type"), Some("application/vnd.debian.binary-package"));
    assert_eq!(get(&r, "/files/a.txt?ignored=1").status, 200, "query strings are ignored");
}

#[test]
fn head_gives_headers_without_a_body() {
    let r = rig();
    let resp = request("HEAD", &format!("{}/files/pool/big.bin", r.base), &[]);
    assert_eq!(resp.status, 200);
    assert_eq!(resp.header("Content-Length"), Some("100000"));
    assert!(resp.body.is_empty());
}

#[test]
fn range_requests_allow_resuming_a_download() {
    let r = rig();
    let url = format!("{}/files/pool/big.bin", r.base);
    let data = big();
    let range = |spec: &str| request("GET", &url, &[("Range", spec)]);

    let resp = range("bytes=10-19");
    assert_eq!((resp.status, resp.body.as_slice()), (206, &data[10..20]));
    assert_eq!(resp.header("Content-Range"), Some("bytes 10-19/100000"));
    assert_eq!(resp.header("Content-Length"), Some("10"));

    let resp = range("bytes=99990-");
    assert_eq!((resp.status, resp.body.as_slice()), (206, &data[99_990..]));
    let resp = range("bytes=-5");
    assert_eq!((resp.status, resp.body.as_slice()), (206, &data[99_995..]));
    assert_eq!(resp.header("Content-Range"), Some("bytes 99995-99999/100000"));
    let resp = range("bytes=50000-999999999");
    assert_eq!((resp.status, resp.body.len()), (206, 50_000), "end is clamped to the file");

    for bad in ["bytes=100000-", "bytes=5-2", "bytes=abc-", "bytes=-0"] {
        let resp = range(bad);
        assert_eq!(resp.status, 416, "{bad}");
        assert_eq!(resp.header("Content-Range"), Some("bytes */100000"));
    }
    // Forms this server does not implement fall back to the whole file.
    assert_eq!(range("bytes=0-1,5-6").status, 200);
    assert_eq!(range("lines=1-2").status, 200);
}

#[test]
fn conditional_request_avoids_resending() {
    let r = rig();
    let url = format!("{}/files/a.txt", r.base);
    let etag = get(&r, "/files/a.txt").header("ETag").unwrap().to_string();
    let resp = request("GET", &url, &[("If-None-Match", &etag)]);
    assert_eq!((resp.status, resp.body.len()), (304, 0));
    assert_eq!(request("GET", &url, &[("If-None-Match", "\"sha256:other\"")]).status, 200);
}

#[test]
fn only_the_published_snapshot_is_reachable() {
    use EntryRole::Artifact;
    let r = rig();
    assert_eq!(get(&r, "/pending/secret.txt").status, 404, "sealed but never published");
    assert_eq!(get(&r, "/nosuchrepo/a.txt").status, 404);

    // A newer snapshot waits in quarantine: clients keep seeing the old one.
    let s2 = snapshot(&r.st, "files", &[("a.txt", Artifact, b"version two\n"), ("new.txt", Artifact, b"new")]);
    assert_eq!(get(&r, "/files/a.txt").body, b"hello\n");
    assert_eq!(get(&r, "/files/new.txt").status, 404);

    publish(&r.st, "files", s2);
    assert_eq!(get(&r, "/files/a.txt").body, b"version two\n");
    assert_eq!(get(&r, "/files/new.txt").status, 200);

    r.st.rollback("files", 1, "test").unwrap();
    assert_eq!(get(&r, "/files/a.txt").body, b"hello\n");
    assert_eq!(get(&r, "/files/new.txt").status, 404, "rolled-back content is withdrawn");
}

#[test]
fn path_tricks_never_escape_the_snapshot() {
    let r = rig();
    // The data directory holds meta.db and the blob store next to nothing else;
    // none of these may ever return content.
    for target in [
        "/files/../meta.db",
        "/files/../../etc/passwd",
        "/files/%2e%2e/meta.db",
        "/files/%2e%2e%2f%2e%2e%2fetc%2fpasswd",
        "/files/..%2fmeta.db",
        "/files//a.txt",
        "/files/./a.txt",
        "/files/a.txt/",
        "/files/dir\\a.txt",
        "/files/%00",
        "/files/%zz",
        "//files/a.txt",
        "/../files/a.txt",
        "/files",
        "files/a.txt",
    ] {
        let status = raw_status(&r, target);
        assert!(matches!(status, 400 | 404), "{target} gave {status}");
    }
    assert!(r.dir.path().join("meta.db").exists());
    assert_eq!(raw_status(&r, "/files/a.txt"), 200, "the server is still healthy");
}

#[test]
fn encoded_and_literal_names_both_resolve() {
    let r = rig();
    assert_eq!(get(&r, "/files/dir/with%20space.txt").body, b"spaced");
    // A stored name that itself contains "%20" is found as sent.
    assert_eq!(raw_status(&r, "/files/literal%20name"), 200);
}

#[test]
fn internal_metadata_is_not_served() {
    let r = rig();
    assert_eq!(get(&r, "/debian/evidence/bookworm/InRelease").status, 404);
    assert_eq!(get(&r, "/debian/dists/bookworm/InRelease").status, 200);
}

#[test]
fn misses_become_wishes_only_for_real_content() {
    let r = rig();
    assert_eq!(get(&r, "/files/wanted-2.0.tar.gz").status, 404);
    assert_eq!(get(&r, "/files/wanted-2.0.tar.gz").status, 404);
    // apt probes for optional indices all the time; those are not wishes.
    assert_eq!(get(&r, "/debian/dists/bookworm/main/i18n/Translation-en.xz").status, 404);
    assert_eq!(get(&r, "/debian/dists/bookworm/main/binary-amd64/Packages.xz").status, 404);
    assert_eq!(get(&r, "/debian/pool/main/c/curl/curl_8.0_amd64.deb").status, 404);
    // Not published, unknown repo, or unsafe path: nothing recorded.
    assert_eq!(get(&r, "/pending/x").status, 404);
    assert_eq!(get(&r, "/nosuchrepo/x").status, 404);
    raw_status(&r, "/files/../x");
    assert_eq!(
        misses(&r),
        vec![
            ("files".to_string(), "wanted-2.0.tar.gz".to_string(), 2),
            ("debian".to_string(), "pool/main/c/curl/curl_8.0_amd64.deb".to_string(), 1),
        ]
    );
}

#[test]
fn other_methods_and_service_pages() {
    let r = rig();
    let resp = request("POST", &format!("{}/files/a.txt", r.base), &[]);
    assert_eq!((resp.status, resp.header("Allow")), (405, Some("GET, HEAD")));
    assert_eq!(request("DELETE", &format!("{}/files/a.txt", r.base), &[]).status, 405);

    assert_eq!(get(&r, "/healthz").body, b"ok\n");
    let index = String::from_utf8(get(&r, "/").body).unwrap();
    assert!(index.contains("/files/  raw  snapshot 1") && index.contains("/pending/  raw  nothing published"), "{index}");

    get(&r, "/files/a.txt");
    get(&r, "/files/missing");
    let m = String::from_utf8(get(&r, "/metrics").body).unwrap();
    for needle in [
        "mer_http_requests_total{code=\"200\"}",
        "mer_http_requests_total{code=\"404\"} 1",
        "mer_http_requests_total{code=\"405\"} 2",
        "mer_http_misses_total 1",
        "mer_repo_live_snapshot{repo=\"files\"} 1",
        "mer_repo_live_snapshot{repo=\"pending\"} 0",
        "mer_store_blobs ",
    ] {
        assert!(m.contains(needle), "metrics lack {needle}:\n{m}");
    }
}

#[test]
fn many_clients_at_once() {
    let r = rig();
    let want = big();
    std::thread::scope(|scope| {
        for t in 0..16 {
            let (base, want) = (&r.base, &want);
            scope.spawn(move || {
                for i in 0..10 {
                    if (t + i) % 3 == 0 {
                        let resp = request("GET", &format!("{base}/files/pool/big.bin"), &[("Range", "bytes=1000-1999")]);
                        assert_eq!((resp.status, resp.body.as_slice()), (206, &want[1000..2000]));
                    } else {
                        let resp = request("GET", &format!("{base}/files/pool/big.bin"), &[]);
                        assert_eq!(resp.status, 200);
                        assert!(resp.body == *want, "body differs under concurrency");
                    }
                }
            });
        }
    });
}

#[test]
fn a_lost_blob_is_an_error_response_not_a_crash() {
    let r = rig();
    let hex = Digest::of(b"hello\n").to_hex();
    let path = r.dir.path().join("store/blobs/sha256").join(&hex[0..2]).join(&hex[2..4]).join(&hex);
    std::fs::remove_file(path).unwrap();
    assert_eq!(get(&r, "/files/a.txt").status, 500);
    assert_eq!(get(&r, "/files/pool/big.bin").status, 200, "other content is unaffected");
}

#[test]
fn large_files_stream_whole_with_their_length() {
    let r = rig();
    let want = huge();
    let resp = get(&r, "/files/pool/huge.bin");
    assert_eq!(resp.header("Content-Length"), Some(want.len().to_string().as_str()));
    assert!(resp.status == 200 && resp.body == want, "body differs");
    let resp = request("HEAD", &format!("{}/files/pool/huge.bin", r.base), &[]);
    assert_eq!((resp.status, resp.header("Content-Length"), resp.body.len()), (200, Some(want.len().to_string().as_str()), 0));
    // A range across the server's read chunks.
    let resp = request("GET", &format!("{}/files/pool/huge.bin", r.base), &[("Range", "bytes=262000-1048600")]);
    assert_eq!((resp.status, resp.body.as_slice()), (206, &want[262_000..=1_048_600]));
}

#[test]
fn files_from_repositories_cannot_script_the_server_origin() {
    let r = rig();
    let page = get(&r, "/files/page.html");
    assert_eq!((page.status, page.header("Content-Security-Policy")), (200, Some("sandbox allow-downloads")));
    for path in ["/files/a.txt", "/files/missing.html", "/"] {
        assert_eq!(get(&r, path).header("Content-Security-Policy"), Some("sandbox allow-downloads"), "{path}");
    }
}

#[test]
fn private_repositories_are_not_listed_to_strangers() {
    let r = rig();
    let id = r.st.repo("pending").unwrap().id;
    r.st.meta().write(|t| t.repo_set_private(id, true)).unwrap();
    let index = String::from_utf8(get(&r, "/").body).unwrap();
    assert!(index.contains("/files/") && !index.contains("pending"), "{index}");
    let m = String::from_utf8(get(&r, "/metrics").body).unwrap();
    assert!(m.contains("repo=\"files\"") && !m.contains("pending"), "{m}");
}

/// Send raw bytes and return the status of the answer (0: none).
fn raw_send(r: &Rig, bytes: &[u8]) -> u16 {
    let addr = r.base.trim_start_matches("http://");
    let mut s = TcpStream::connect(addr).unwrap();
    s.set_read_timeout(Some(std::time::Duration::from_secs(10))).unwrap();
    let _ = s.write_all(bytes);
    let mut out = Vec::new();
    let _ = s.read_to_end(&mut out);
    String::from_utf8_lossy(&out).split_whitespace().nth(1).and_then(|c| c.parse().ok()).unwrap_or(0)
}

#[test]
fn oversized_requests_are_refused_and_the_server_lives_on() {
    let r = rig();
    // A body far beyond memory, declared on a path that never reads one.
    assert_eq!(raw_send(&r, b"GET /healthz HTTP/1.1\r\nHost: x\r\nContent-Length: 1099511627776\r\n\r\n"), 413);
    assert_eq!(raw_send(&r, b"POST /files/a.txt HTTP/1.1\r\nHost: x\r\nContent-Length: 2000000\r\n\r\n"), 413);
    // One header line of 1 MiB, and too many header lines.
    let mut long = b"GET /healthz HTTP/1.1\r\nHost: x\r\nX-A: ".to_vec();
    long.extend(std::iter::repeat_n(b'a', 1 << 20));
    long.extend(b"\r\n\r\n");
    assert_eq!(raw_send(&r, &long), 431);
    let mut many = b"GET /healthz HTTP/1.1\r\nHost: x\r\n".to_vec();
    for i in 0..200 {
        many.extend(format!("X-{i}: y\r\n").as_bytes());
    }
    many.extend(b"\r\n");
    assert_eq!(raw_send(&r, &many), 431);
    assert_eq!(get(&r, "/healthz").status, 200, "still serving");
}

#[test]
fn clients_that_stop_reading_do_not_hold_up_others() {
    let r = rig(); // 4 handler threads
    let addr = r.base.trim_start_matches("http://").to_string();
    // Twelve downloads whose clients never read.
    let stalled: Vec<TcpStream> = (0..12)
        .map(|_| {
            let mut s = TcpStream::connect(&addr).unwrap();
            write!(s, "GET /files/pool/huge.bin HTTP/1.1\r\nHost: x\r\n\r\n").unwrap();
            s
        })
        .collect();
    std::thread::sleep(std::time::Duration::from_millis(500));
    let t = std::time::Instant::now();
    for _ in 0..20 {
        assert_eq!(get(&r, "/files/a.txt").status, 200);
    }
    assert!(t.elapsed() < std::time::Duration::from_secs(3), "took {:?}", t.elapsed());
    drop(stalled);
}

#[test]
fn at_the_connection_cap_idle_connections_make_room() {
    let r = rig();
    // All from one address, which may hold them all here.
    let cfg = ServerConfig {
        listen: "127.0.0.1:0".into(),
        threads: 2,
        max_connections: 16,
        max_connections_per_client: Some(16),
        access_log: false,
        admin: false,
        ..Default::default()
    };
    let server = HttpServer::start(App::new(r.st.clone()), cfg).unwrap();
    let idle: Vec<TcpStream> = (0..16).map(|_| TcpStream::connect(server.addr()).unwrap()).collect();
    let t = std::time::Instant::now();
    let resp = request("GET", &format!("http://{}/healthz", server.addr()), &[]);
    assert_eq!(resp.status, 200);
    assert!(t.elapsed() < std::time::Duration::from_secs(8), "took {:?}", t.elapsed());
    drop(idle);
    server.shutdown();
}

#[test]
fn other_methods_reach_format_handlers_only_where_they_are_taken() {
    let r = rig();
    // A body is read (and capped) before routing; nothing takes a POST yet.
    let resp = ureq::post(&format!("{}/files/x", r.base)).send_string("{\"q\":1}");
    assert!(matches!(resp, Err(ureq::Error::Status(405, _))));
    assert_eq!(raw_send(&r, b"POST /v2/ HTTP/1.1\r\nHost: x\r\nContent-Length: 0\r\n\r\n"), 405);
    assert_eq!(raw_send(&r, b"POST /healthz HTTP/1.1\r\nHost: x\r\nContent-Length: 0\r\n\r\n"), 405);
    assert!(misses(&r).is_empty(), "a POST is never a wish");
}

#[test]
fn one_client_adds_only_so_many_new_wishes_and_none_of_absurd_length() {
    let r = rig();
    let agent = ureq::AgentBuilder::new().build();
    let ask = |path: &str| match agent.get(&format!("{}{path}", r.base)).call() {
        Err(ureq::Error::Status(code, _)) => code,
        other => panic!("{path}: {other:?}"),
    };
    for i in 0..150 {
        assert_eq!(ask(&format!("/files/flood-{i}")), 404);
    }
    // Known ones are still counted after this client's budget is spent.
    assert_eq!(ask("/files/flood-0"), 404);
    assert_eq!(ask(&format!("/files/{}", "x".repeat(600))), 404);
    let app = r.server.as_ref().unwrap().app();
    app.flush_traffic();
    let list = r.st.meta().read(|t| t.miss_list(1000)).unwrap();
    assert_eq!(list.len(), super::WISHES_PER_CLIENT, "new wishes of one client between two writes");
    assert_eq!((list[0].path.as_str(), list[0].count), ("flood-0", 2));
    assert!(list.iter().all(|w| w.path.len() < 100));
    // The next window has room again.
    assert_eq!(ask("/files/after"), 404);
    app.flush_traffic();
    assert_eq!(r.st.meta().read(|t| t.miss_count()).unwrap(), super::WISHES_PER_CLIENT as u64 + 1);
}

#[test]
fn refused_requests_are_counted() {
    let r = rig();
    let mut long = b"GET /healthz HTTP/1.1\r\nHost: x\r\nX-A: ".to_vec();
    long.extend(std::iter::repeat_n(b'a', 100_000));
    long.extend(b"\r\n\r\n");
    assert_eq!(raw_send(&r, &long), 431);
    assert_eq!(raw_send(&r, b"GET /a`b HTTP/1.1\r\nHost: x\r\n\r\n"), 400);
    let m = String::from_utf8(get(&r, "/metrics").body).unwrap();
    assert!(m.contains("mer_http_refused_requests_total 2\n"), "{m}");
}

#[test]
fn bodies_are_kept_only_for_the_panel_api() {
    let packages = Surface { packages: true, admin: false, tls: false, log: false };
    let both = Surface { admin: true, ..packages };
    assert_eq!(body_cap(both, "/api/login"), MAX_API_BODY);
    assert_eq!(body_cap(packages, "/api/login"), 0, "no panel on this listener");
    assert_eq!(body_cap(both, "/files/x"), 0);
    // A body nobody takes is read and dropped: the answer is the route's
    // own, not 413.
    let r = rig();
    let resp = ureq::post(&format!("{}/files/x", r.base)).send_bytes(&vec![b'a'; 1_000_000]);
    assert!(matches!(resp, Err(ureq::Error::Status(405, _))), "{resp:?}");
    assert_eq!(get(&r, "/healthz").status, 200);
}

/// Connect from another loopback address than 127.0.0.1.
fn connect_from(local: &str, to: std::net::SocketAddr) -> TcpStream {
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
    let s = rt
        .block_on(async {
            let s = tokio::net::TcpSocket::new_v4()?;
            s.bind(format!("{local}:0").parse().unwrap())?;
            s.connect(to).await
        })
        .unwrap()
        .into_std()
        .unwrap();
    s.set_nonblocking(false).unwrap();
    s
}

/// What comes back for a request on `s`: the status, 0 for nothing.
fn status_on(mut s: TcpStream, target: &str) -> u16 {
    s.set_read_timeout(Some(std::time::Duration::from_secs(5))).unwrap();
    let _ = write!(s, "GET {target} HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n");
    let mut out = Vec::new();
    let _ = s.read_to_end(&mut out);
    String::from_utf8_lossy(&out).split_whitespace().nth(1).and_then(|c| c.parse().ok()).unwrap_or(0)
}

#[test]
fn one_client_address_cannot_take_every_connection() {
    let r = rig();
    let cfg = ServerConfig {
        listen: "127.0.0.1:0".into(),
        threads: 2,
        max_connections: 64,
        max_connections_per_client: Some(4),
        access_log: false,
        admin: false,
        ..Default::default()
    };
    let server = HttpServer::start(App::new(r.st.clone()), cfg).unwrap();
    let addr = server.addr();
    // A client at its limit with idle connections: a new one closes its
    // oldest idle one and is served at once.
    let idle: Vec<TcpStream> = (0..4).map(|_| TcpStream::connect(addr).unwrap()).collect();
    std::thread::sleep(std::time::Duration::from_millis(300));
    let t = std::time::Instant::now();
    assert_eq!(status_on(TcpStream::connect(addr).unwrap(), "/healthz"), 200);
    assert!(t.elapsed() < std::time::Duration::from_secs(2), "took {:?}", t.elapsed());
    // Downloads it does not read are not idle: then a new one is refused...
    let stalled: Vec<TcpStream> = (0..4)
        .map(|_| {
            let mut s = TcpStream::connect(addr).unwrap();
            write!(s, "GET /files/pool/huge.bin HTTP/1.1\r\nHost: x\r\n\r\n").unwrap();
            s
        })
        .collect();
    std::thread::sleep(std::time::Duration::from_millis(500));
    assert_eq!(status_on(TcpStream::connect(addr).unwrap(), "/healthz"), 0);
    // ...while another client is served as usual.
    assert_eq!(status_on(connect_from("127.0.0.2", addr), "/healthz"), 200);
    drop((idle, stalled));
    server.shutdown();
}
