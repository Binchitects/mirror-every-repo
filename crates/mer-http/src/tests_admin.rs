//! The web panel's API, private repositories and download statistics.
use crate::*;
use mer_auth::Role;
use mer_core::EntryRole::Artifact;
use serde_json::{json, Value};

const PW: &str = "a long enough password";

struct Rig {
    _dir: tempfile::TempDir,
    st: Arc<Storage>,
    app: Arc<App>,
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

fn snapshot(st: &Storage, repo: &str, files: &[(&str, &[u8])]) -> u64 {
    let mut w = st.begin(repo).unwrap();
    for (path, body) in files {
        let (d, _) = st.ingest_bytes(body).unwrap();
        w.put(path, Artifact, &d).unwrap();
    }
    w.seal(None).unwrap().unwrap().seq
}

/// A vault with users of each role, one published repo and one snapshot in quarantine.
fn rig() -> Rig {
    let dir = tempfile::tempdir().unwrap();
    let st = Arc::new(Storage::open(dir.path()).unwrap());
    let app = App::new(st.clone());
    app.auth().create_user("admin", PW, Role::Admin, "test").unwrap();
    app.auth().create_user("olga", PW, Role::Operator, "test").unwrap();
    app.auth().create_user("vic", PW, Role::Viewer, "test").unwrap();

    st.create_repo("tools", "raw").unwrap();
    let s1 = snapshot(&st, "tools", &[("a.txt", b"one"), ("gone.txt", b"bye")]);
    st.decide("tools", s1, true, "test").unwrap();
    st.publish("tools", s1, "test").unwrap();
    // Snapshot 2 changes a.txt, adds new.bin, removes gone.txt, and waits for review.
    let mut w = st.begin("tools").unwrap();
    for (path, body) in [("a.txt", &b"two!"[..]), ("new.bin", &[7u8; 1000][..])] {
        let (d, _) = st.ingest_bytes(body).unwrap();
        w.put(path, Artifact, &d).unwrap();
    }
    w.remove("gone.txt").unwrap();
    w.seal(None).unwrap();

    let cfg = ServerConfig { listen: "127.0.0.1:0".into(), threads: 4, access_log: false, ..Default::default() };
    let server = HttpServer::start(app.clone(), cfg).unwrap();
    let base = format!("http://{}", server.addr());
    Rig { _dir: dir, st, app, base, server: Some(server) }
}

/// A signed-in browser: keeps the session cookie and the CSRF token.
struct Client {
    base: String,
    cookie: Option<String>,
    csrf: Option<String>,
}

struct Resp {
    status: u16,
    json: Value,
    text: String,
    set_cookie: Option<String>,
    set_cookies: Vec<String>,
    headers: Vec<(String, String)>,
}

impl Resp {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers.iter().find(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v.as_str())
    }
}

impl Client {
    fn new(r: &Rig) -> Client {
        Client { base: r.base.clone(), cookie: None, csrf: None }
    }

    fn login(r: &Rig, user: &str) -> Client {
        let mut c = Client::new(r);
        let resp = c.post("/api/login", json!({ "user": user, "password": PW }));
        assert_eq!(resp.status, 200, "{}", resp.text);
        let set = resp.set_cookie.expect("session cookie");
        c.cookie = Some(set.split(';').next().unwrap().to_string());
        c.csrf = Some(resp.json["csrf"].as_str().unwrap().to_string());
        c
    }

    fn send(&self, method: &str, path: &str, body: Option<Value>, extra: &[(&str, &str)]) -> Resp {
        let agent = ureq::AgentBuilder::new().redirects(0).build();
        let mut req = agent.request(method, &format!("{}{path}", self.base));
        if let Some(c) = &self.cookie {
            req = req.set("Cookie", c);
        }
        if let (Some(csrf), "POST") = (&self.csrf, method) {
            req = req.set("X-CSRF-Token", csrf);
        }
        for (k, v) in extra {
            req = req.set(k, v);
        }
        let result = match body {
            Some(b) => req.set("Content-Type", "application/json").send_string(&b.to_string()),
            None => req.call(),
        };
        let resp = match result {
            Ok(r) => r,
            Err(ureq::Error::Status(_, r)) => r,
            Err(e) => panic!("{method} {path}: {e}"),
        };
        let status = resp.status();
        let set_cookie = resp.header("Set-Cookie").map(str::to_string);
        let set_cookies = resp.all("Set-Cookie").into_iter().map(str::to_string).collect();
        let headers = resp.headers_names().into_iter().map(|n| (n.clone(), resp.header(&n).unwrap_or("").to_string())).collect();
        let text = resp.into_string().unwrap_or_default();
        let json = serde_json::from_str(&text).unwrap_or(Value::Null);
        Resp { status, json, text, set_cookie, set_cookies, headers }
    }

    fn get(&self, path: &str) -> Resp {
        self.send("GET", path, None, &[])
    }
    fn post(&self, path: &str, body: Value) -> Resp {
        self.send("POST", path, Some(body), &[])
    }
}

#[test]
fn nothing_in_the_api_works_without_signing_in() {
    let r = rig();
    let anon = Client::new(&r);
    for path in ["/api/me", "/api/overview", "/api/audit", "/api/users", "/api/tokens", "/api/wishlist", "/api/traffic", "/api/repos/tools/snapshots"] {
        assert_eq!(anon.get(path).status, 401, "{path}");
    }
    assert_eq!(anon.post("/api/repos/tools/snapshots/2/approve", json!({})).status, 401);
    assert_eq!(anon.post("/api/users", json!({ "name": "evil", "password": PW, "role": "admin" })).status, 401);
    // A made-up cookie is not a session.
    let fake = Client { base: r.base.clone(), cookie: Some(format!("mer_session={}", "0".repeat(64))), csrf: Some("x".into()) };
    assert_eq!(fake.get("/api/overview").status, 401);
    // The only open calls: is-this-a-fresh-install, and sign-in itself.
    // A fresh vault has nothing to guess its role from.
    assert_eq!(anon.get("/api/setup").json, json!({ "needs_setup": false, "setup_token": false, "role": null }));
    // What `mer serve --site-role` says is shown before sign-in, and wins over a guess.
    r.app.set_site_role(SiteRole::Vault);
    assert_eq!(anon.get("/api/setup").json, json!({ "needs_setup": false, "setup_token": false, "role": "vault" }));
    r.app.set_site_role(SiteRole::Collector);
    assert_eq!(Client::login(&r, "vic").get("/api/jobs/forms").json["role"], "collector");
}

#[test]
fn sign_in_sets_a_locked_down_cookie_and_sign_out_ends_the_session() {
    let r = rig();
    let anon = Client::new(&r);
    let bad = anon.post("/api/login", json!({ "user": "admin", "password": "not the password" }));
    assert_eq!((bad.status, bad.set_cookie.is_none()), (401, true));
    assert_eq!(anon.post("/api/login", json!({ "user": "ghost", "password": PW })).json, bad.json, "same answer for unknown users");
    assert_eq!(anon.post("/api/login", json!({ "user": "admin" })).status, 400);
    assert_eq!(anon.send("POST", "/api/login", None, &[]).status, 400);

    let resp = anon.post("/api/login", json!({ "user": "admin", "password": PW }));
    let cookie = resp.set_cookie.clone().unwrap();
    assert!(cookie.contains("HttpOnly") && cookie.contains("SameSite=Strict") && cookie.contains("Path=/"), "{cookie}");
    assert_eq!(resp.json["role"], "admin");
    assert_eq!(resp.header("Cache-Control"), Some("no-store"));

    let c = Client::login(&r, "admin");
    assert_eq!(c.get("/api/me").json["user"], "admin");
    assert_eq!(c.post("/api/logout", json!({})).status, 200);
    assert_eq!(c.get("/api/me").status, 401, "the cookie is dead after sign-out");

    // Named after the port, so two panels on one host (cookies are per
    // host, not per port) do not sign each other out.
    let port = r.base.rsplit(':').next().unwrap().to_string();
    assert!(cookie.starts_with(&format!("mer_session_{port}=")), "{cookie}");
    let token = cookie.split(';').next().unwrap().split_once('=').unwrap().1.to_string();
    let other = Client { base: r.base.clone(), cookie: Some(format!("mer_session_1={}; mer_session_{port}={token}", "0".repeat(64))), csrf: None };
    assert_eq!(other.get("/api/me").json["user"], "admin", "the other panel's cookie is passed over");
    // Two valid sessions: the old name sent first still loses to this
    // port's, also behind more cookies than are tried.
    let vic = Client::login(&r, "vic").cookie.unwrap().split_once('=').unwrap().1.to_string();
    let junk: String = (2..12).map(|p| format!("mer_session_{p}={}; ", "0".repeat(64))).collect();
    let both = Client { base: r.base.clone(), cookie: Some(format!("mer_session={vic}; {junk}mer_session_{port}={token}")), csrf: None };
    assert_eq!(both.get("/api/me").json["user"], "admin", "this port's cookie wins");
    // A cookie from before the names had ports still works, and signing
    // out clears both names.
    let old = Client { base: r.base.clone(), cookie: Some(format!("mer_session={token}")), csrf: resp.json["csrf"].as_str().map(str::to_string) };
    assert_eq!(old.get("/api/me").json["user"], "admin");
    let out = old.post("/api/logout", json!({}));
    let cleared = &out.set_cookies;
    assert!(cleared.iter().any(|c| c.starts_with(&format!("mer_session_{port}=;"))) && cleared.iter().any(|c| c.starts_with("mer_session=;")), "{cleared:?}");
    assert_eq!(old.get("/api/me").status, 401);
}

#[test]
fn changes_need_the_csrf_token_so_other_sites_cannot_forge_them() {
    let r = rig();
    let mut c = Client::login(&r, "admin");
    let real = c.csrf.take();
    // Cookie present (as a browser would send it from any page), token missing or wrong.
    assert_eq!(c.post("/api/repos/tools/snapshots/2/approve", json!({})).status, 403);
    c.csrf = Some("guess".into());
    assert_eq!(c.post("/api/repos/tools/snapshots/2/approve", json!({})).status, 403);
    assert_eq!(c.post("/api/logout", json!({})).status, 403);
    assert_eq!(r.st.head("tools").unwrap().unwrap().state.as_str(), "sealed", "nothing changed");
    c.csrf = real;
    assert_eq!(c.post("/api/repos/tools/snapshots/2/approve", json!({})).status, 200);
}

#[test]
fn roles_limit_what_each_user_can_do() {
    let r = rig();
    let (admin, olga, vic) = (Client::login(&r, "admin"), Client::login(&r, "olga"), Client::login(&r, "vic"));

    // Everyone signed in can look.
    for c in [&admin, &olga, &vic] {
        assert_eq!(c.get("/api/overview").status, 200);
        assert_eq!(c.get("/api/audit").status, 200);
    }
    // A viewer cannot change anything.
    assert_eq!(vic.post("/api/repos/tools/snapshots/2/approve", json!({})).status, 403);
    assert_eq!(vic.post("/api/maintenance/gc", json!({})).status, 403);
    assert_eq!(vic.get("/api/users").status, 403);
    // An operator runs the gate but does not manage access or settings.
    assert_eq!(olga.get("/api/users").status, 403);
    assert_eq!(olga.get("/api/tokens").status, 403);
    assert_eq!(olga.post("/api/users", json!({ "name": "x", "password": PW, "role": "admin" })).status, 403);
    assert_eq!(olga.post("/api/users/olga", json!({ "role": "admin" })).status, 403, "no self-promotion");
    assert_eq!(olga.post("/api/tokens", json!({ "name": "t" })).status, 403);
    assert_eq!(olga.post("/api/repos/tools/settings", json!({ "private": true })).status, 403);
    assert_eq!(olga.post("/api/repos/tools/snapshots/2/approve", json!({})).status, 200);
    assert_eq!(olga.post("/api/maintenance/gc", json!({ "grace_hours": 24 })).status, 403, "deleting content for good is for admins");
    // An admin can do all of it.
    assert_eq!(admin.get("/api/users").json.as_array().unwrap().len(), 3);
    assert_eq!(admin.post("/api/repos/tools/settings", json!({ "quota_bytes": 5_000_000 })).status, 200);
    assert_eq!(r.st.repo("tools").unwrap().quota_bytes, Some(5_000_000));
    assert_eq!(admin.post("/api/maintenance/gc", json!({ "grace_hours": 24 })).status, 200);
}

#[test]
fn review_then_approve_publish_and_roll_back_from_the_panel() {
    let r = rig();
    let c = Client::login(&r, "olga");
    let pkg = Client::new(&r);

    let o = c.get("/api/overview").json;
    assert_eq!(o["repos"][0]["live"], 1);
    assert_eq!(o["repos"][0]["pending"], json!([2]));

    // What would change if snapshot 2 went live.
    let ch = c.get("/api/repos/tools/snapshots/2/changes").json;
    assert_eq!((ch["base"].clone(), ch["added"].clone(), ch["changed"].clone(), ch["removed"].clone()), (json!(1), json!(1), json!(1), json!(1)));
    assert_eq!(ch["bytes"], 1004);
    let items: Vec<(String, String)> = ch["items"].as_array().unwrap().iter()
        .map(|i| (i["op"].as_str().unwrap().into(), i["path"].as_str().unwrap().into())).collect();
    assert_eq!(items, [("change".into(), "a.txt".into()), ("remove".into(), "gone.txt".into()), ("add".into(), "new.bin".into())]);

    // Publishing before approval is refused; clients still get snapshot 1.
    assert_eq!(c.post("/api/repos/tools/snapshots/2/publish", json!({})).status, 409);
    assert_eq!(pkg.get("/tools/a.txt").text, "one");

    assert_eq!(c.post("/api/repos/tools/snapshots/2/approve", json!({})).status, 200);
    assert_eq!(c.post("/api/repos/tools/snapshots/2/publish", json!({})).status, 200);
    assert_eq!(pkg.get("/tools/a.txt").text, "two!");
    assert_eq!(pkg.get("/tools/gone.txt").status, 404);

    // Looking at snapshot 1 now shows what a rollback would do.
    let back = c.get("/api/repos/tools/snapshots/1/changes").json;
    assert_eq!((back["base"].clone(), back["added"].clone(), back["removed"].clone()), (json!(2), json!(1), json!(1)));
    assert_eq!(c.post("/api/repos/tools/snapshots/1/rollback", json!({})).status, 200);
    assert_eq!(pkg.get("/tools/a.txt").text, "one");

    let snaps = c.get("/api/repos/tools/snapshots").json;
    assert_eq!(snaps["live"], 1);
    assert_eq!(snaps["snapshots"][0]["seq"], 2);
    assert_eq!(snaps["snapshots"][1]["live"], true);

    // The audit log names the person, not "cli" or "system".
    let audit = c.get("/api/audit").json;
    assert_eq!(audit["intact"], true);
    let by_olga: Vec<&str> = audit["rows"].as_array().unwrap().iter()
        .filter(|row| row["actor"] == "olga").map(|row| row["action"].as_str().unwrap()).collect();
    assert_eq!(by_olga, ["repo.rollback", "repo.publish", "snapshot.approve", "login"]);

    assert_eq!(c.post("/api/repos/tools/snapshots/99/approve", json!({})).status, 404);
    assert_eq!(c.post("/api/repos/nope/snapshots/1/approve", json!({})).status, 404);
    assert_eq!(c.post("/api/repos/tools/snapshots/1/explode", json!({})).status, 404);
}

#[test]
fn rejected_snapshot_stays_unpublishable_from_the_panel() {
    let r = rig();
    let c = Client::login(&r, "olga");
    assert_eq!(c.post("/api/repos/tools/snapshots/2/reject", json!({})).status, 200);
    assert_eq!(c.post("/api/repos/tools/snapshots/2/approve", json!({})).status, 409);
    assert_eq!(c.post("/api/repos/tools/snapshots/2/publish", json!({})).status, 409);
    assert_eq!(Client::new(&r).get("/tools/a.txt").text, "one");
}

#[test]
fn private_repositories_need_a_valid_token() {
    let r = rig();
    let admin = Client::login(&r, "admin");
    let pkg = Client::new(&r);
    r.st.create_repo("other", "raw").unwrap();
    let s = snapshot(&r.st, "other", &[("x", b"other")]);
    r.st.decide("other", s, true, "t").unwrap();
    r.st.publish("other", s, "t").unwrap();

    assert_eq!(pkg.get("/tools/a.txt").status, 200, "open by default");
    assert_eq!(admin.post("/api/repos/tools/settings", json!({ "private": true })).status, 200);

    let denied = pkg.get("/tools/a.txt");
    assert_eq!(denied.status, 401);
    assert!(denied.header("WWW-Authenticate").unwrap().starts_with("Basic"));
    assert_eq!(pkg.get("/tools/does-not-exist").status, 401, "no hint about what exists");
    // Being signed in to the panel is not a download permission.
    assert_eq!(admin.get("/tools/a.txt").status, 401);

    let made = admin.post("/api/tokens", json!({ "name": "ci", "repo": "tools" }));
    let secret = made.json["secret"].as_str().unwrap().to_string();
    let bearer = format!("Bearer {secret}");
    // What apt sends: Basic auth, any user name, the token as password.
    use base64::Engine;
    let basic = format!("Basic {}", base64::engine::general_purpose::STANDARD.encode(format!("apt:{secret}")));
    // What Cargo sends: the token on its own.
    for auth in [&bearer, &basic, &secret] {
        let ok = pkg.send("GET", "/tools/a.txt", None, &[("Authorization", auth)]);
        assert_eq!((ok.status, ok.text.as_str()), (200, "one"));
    }
    for wrong in ["Bearer mer_wrong", "Basic bm90OnJpZ2h0", "Basic !!!", "Digest x", "nonsense"] {
        assert_eq!(pkg.send("GET", "/tools/a.txt", None, &[("Authorization", wrong)]).status, 401, "{wrong}");
    }
    // The secret is never listed again, and a token for another repo does not work here.
    let listed = admin.get("/api/tokens");
    assert!(!listed.text.contains(&secret));
    assert!(listed.json[0]["last_used_at"].is_number());
    let other = admin.post("/api/tokens", json!({ "name": "other-only", "repo": "other" })).json["secret"].as_str().unwrap().to_string();
    assert_eq!(pkg.send("GET", "/tools/a.txt", None, &[("Authorization", &format!("Bearer {other}"))]).status, 401);

    // The name of a private repository is not shown to just anyone.
    let gauge = "mer_repo_live_snapshot{repo=\"tools\"}";
    assert!(!pkg.get("/metrics").text.contains(gauge));
    assert!(pkg.get("/metrics").text.contains("mer_repo_live_snapshot{repo=\"other\"}"));
    assert!(admin.get("/metrics").text.contains(gauge), "signed in to the panel");
    assert!(pkg.send("GET", "/metrics", None, &[("Authorization", &bearer)]).text.contains(gauge), "with a token for it");
    assert!(!pkg.send("GET", "/metrics", None, &[("Authorization", &format!("Bearer {other}"))]).text.contains(gauge));

    assert_eq!(admin.post("/api/tokens/ci/revoke", json!({})).status, 200);
    assert_eq!(pkg.send("GET", "/tools/a.txt", None, &[("Authorization", &bearer)]).status, 401, "revoked");
    assert_eq!(pkg.get("/other/x").status, 200, "other repositories are unaffected");
}

#[test]
fn user_management_from_the_panel() {
    let r = rig();
    let admin = Client::login(&r, "admin");
    assert_eq!(admin.post("/api/users", json!({ "name": "nina", "password": PW, "role": "viewer" })).status, 200);
    assert_eq!(admin.post("/api/users", json!({ "name": "nina", "password": PW, "role": "viewer" })).status, 409);
    assert_eq!(admin.post("/api/users", json!({ "name": "Bad Name", "password": PW, "role": "viewer" })).status, 400);
    assert_eq!(admin.post("/api/users", json!({ "name": "weak", "password": "short", "role": "viewer" })).status, 400);
    assert_eq!(admin.post("/api/users", json!({ "name": "odd", "password": PW, "role": "root" })).status, 400);

    let nina = Client::login(&r, "nina");
    assert_eq!(admin.post("/api/users/nina", json!({ "disabled": true })).status, 200);
    assert_eq!(nina.get("/api/me").status, 401, "disabling a user ends their session at once");
    assert_eq!(Client::new(&r).post("/api/login", json!({ "user": "nina", "password": PW })).status, 401);

    // The only admin cannot remove their own admin rights.
    assert_eq!(admin.post("/api/users/admin", json!({ "role": "viewer" })).status, 409);
    assert_eq!(admin.post("/api/users/admin", json!({ "disabled": true })).status, 409);
    assert_eq!(admin.get("/api/me").json["role"], "admin");

    // Changing your own password needs the current one, and signs you out.
    let olga = Client::login(&r, "olga");
    assert_eq!(olga.post("/api/me/password", json!({ "current": "wrong wrong wrong", "new": "brand new password" })).status, 403);
    assert_eq!(olga.post("/api/me/password", json!({ "current": PW, "new": "brand new password" })).status, 200);
    assert_eq!(olga.get("/api/me").status, 401);
    assert_eq!(Client::new(&r).post("/api/login", json!({ "user": "olga", "password": "brand new password" })).status, 200);
    // Password hashes never leave the server.
    assert!(!admin.get("/api/users").text.contains("argon2"));
}

#[test]
fn downloads_are_counted_per_file_repository_and_client() {
    let r = rig();
    let pkg = Client::new(&r);
    for _ in 0..3 {
        assert_eq!(pkg.get("/tools/a.txt").status, 200);
    }
    assert_eq!(pkg.get("/tools/gone.txt").status, 200);
    assert_eq!(pkg.send("HEAD", "/tools/a.txt", None, &[]).status, 200); // not a download
    assert_eq!(pkg.get("/tools/missing-1.0.tgz").status, 404); // a wish, not a download

    let c = Client::login(&r, "vic");
    let t = c.get("/api/traffic").json;
    assert_eq!(t["top"][0], json!({ "repo": "tools", "path": "a.txt", "hits": 3, "bytes": 9, "last_at": t["top"][0]["last_at"] }));
    assert_eq!(t["repos"], json!([{ "repo": "tools", "hits": 4, "bytes": 12 }]));
    assert_eq!(t["clients"][0]["address"], "127.0.0.1");
    assert_eq!(t["clients"][0]["hits"], 4);
    let w = c.get("/api/wishlist").json;
    assert_eq!((w[0]["path"].clone(), w[0]["count"].clone()), (json!("missing-1.0.tgz"), json!(1)));
    // Counters survive a restart because they are flushed to the database.
    r.app.flush_traffic();
    assert_eq!(r.st.meta().read(|t| t.traffic_by_repo()).unwrap(), vec![("tools".to_string(), 4, 12)]);
}

#[test]
fn panel_files_are_served_with_a_strict_content_policy() {
    let r = rig();
    let c = Client::new(&r);
    let root = c.get("/");
    assert_eq!((root.status, root.header("Location")), (302, Some("/ui/")));
    let page = c.get("/ui/");
    assert_eq!(page.status, 200);
    assert!(page.text.contains("<script src=\"app.js\"></script>"));
    let csp = page.header("Content-Security-Policy").unwrap();
    assert!(csp.contains("default-src 'self'") && csp.contains("frame-ancestors 'none'") && !csp.contains("unsafe"), "{csp}");
    assert_eq!(page.header("X-Frame-Options"), Some("DENY"));
    assert!(c.get("/ui/app.js").header("Content-Type").unwrap().starts_with("text/javascript"));
    assert!(c.get("/ui/app.css").header("Content-Type").unwrap().starts_with("text/css"));
    assert_eq!(c.get("/ui/favicon.svg").header("Content-Type"), Some("image/svg+xml"));
    assert!(page.text.contains("href=\"favicon.svg\""));
    assert_eq!(c.get("/ui/../meta.db").status, 404);
    assert_eq!(c.get("/ui/nope.js").status, 404);
    // The panel never builds pages from HTML strings, and loads nothing from other hosts.
    let js = c.get("/ui/app.js").text;
    assert!(!js.contains("innerHTML") && !js.contains("document.write") && !js.contains("eval("));
    // (The SVG namespace is a name, not an address: nothing is fetched from it.)
    assert_eq!(js.matches("http://").count(), 1);
    let js = js.replace("\"http://www.w3.org/2000/svg\"", "");
    // (The gem setup snippet names rubygems.org as text, because Bundler's
    // mirror setting is keyed by that URL; the panel never fetches it.)
    assert_eq!(js.matches("https://").count(), js.matches("https://rubygems.org").count());
    let js = js.replace("https://rubygems.org", "");
    for file in [&js, &page.text, &c.get("/ui/app.css").text] {
        assert!(!file.contains("http://") && !file.contains("https://"), "external reference in a panel file");
    }
}

#[test]
fn the_panel_can_live_on_its_own_listener() {
    let r = rig();
    let pkg_only = HttpServer::start(
        r.app.clone(),
        ServerConfig { listen: "127.0.0.1:0".into(), threads: 2, access_log: false, admin: false, ..Default::default() },
    )
    .unwrap();
    let admin_only = HttpServer::start(
        r.app.clone(),
        ServerConfig { listen: "127.0.0.1:0".into(), threads: 2, access_log: false, packages: false, ..Default::default() },
    )
    .unwrap();
    let pkg = Client { base: format!("http://{}", pkg_only.addr()), cookie: None, csrf: None };
    let adm = Client { base: format!("http://{}", admin_only.addr()), cookie: None, csrf: None };

    assert_eq!(pkg.get("/tools/a.txt").status, 200);
    assert_eq!(pkg.get("/ui/").status, 404, "no panel on the package listener");
    assert_eq!(pkg.post("/api/login", json!({ "user": "admin", "password": PW })).status, 404);
    assert_eq!(pkg.get("/api/setup").status, 404);

    assert_eq!(adm.get("/ui/").status, 200);
    assert_eq!(adm.post("/api/login", json!({ "user": "admin", "password": PW })).status, 200);
    assert_eq!(adm.get("/tools/a.txt").status, 404, "no packages on the panel listener");
    pkg_only.shutdown();
    admin_only.shutdown();
}

#[test]
fn hostile_api_input_is_handled() {
    let r = rig();
    let c = Client::login(&r, "admin");
    let raw = |body: &str| {
        ureq::post(&format!("{}/api/users", r.base))
            .set("Cookie", c.cookie.as_ref().unwrap())
            .set("X-CSRF-Token", c.csrf.as_ref().unwrap())
            .send_string(body)
            .map(|r| r.status())
            .unwrap_or_else(|e| match e {
                ureq::Error::Status(code, _) => code,
                other => panic!("{other}"),
            })
    };
    assert_eq!(raw("{not json"), 400);
    assert_eq!(raw("[1,2,3]"), 400);
    assert_eq!(raw(&"x".repeat(100_000)), 413);
    assert_eq!(c.send("PUT", "/api/users", Some(json!({})), &[]).status, 405);
    assert_eq!(c.get("/api/nope").status, 404);
    assert_eq!(c.get("/api/repos/tools/snapshots/abc/changes").status, 400);
    assert_eq!(c.get("/api/repos/..%2f/snapshots").status, 404);
    // A repository cannot be named like one of the server's own paths.
    for name in ["ui", "api", "metrics", "healthz"] {
        assert!(r.st.create_repo(name, "raw").is_err(), "{name}");
    }
    assert_eq!(c.get("/api/overview").status, 200, "still healthy");
}

/// HTTPS with a real certificate, checked with curl as an independent client.
#[test]
fn tls_listener_serves_https_and_marks_the_cookie_secure() {
    use std::process::Command;
    let have = |tool: &str, arg: &str| Command::new(tool).arg(arg).output().map(|o| o.status.success()).unwrap_or(false);
    if !have("openssl", "version") || !have("curl", "--version") {
        eprintln!("skipped: needs openssl and curl");
        return;
    }
    let r = rig();
    let dir = tempfile::tempdir().unwrap();
    let (cert, key) = (dir.path().join("cert.pem"), dir.path().join("key.pem"));
    let made = Command::new("openssl")
        .args(["req", "-x509", "-newkey", "rsa:2048", "-nodes", "-days", "1", "-subj", "/CN=localhost"])
        .args(["-addext", "subjectAltName=DNS:localhost,IP:127.0.0.1"])
        .arg("-keyout").arg(&key).arg("-out").arg(&cert)
        .output()
        .unwrap();
    assert!(made.status.success(), "{}", String::from_utf8_lossy(&made.stderr));

    let server = HttpServer::start(
        r.app.clone(),
        ServerConfig {
            listen: "127.0.0.1:0".into(),
            threads: 2,
            access_log: false,
            tls: Some((std::fs::read(&cert).unwrap(), std::fs::read(&key).unwrap())),
            ..Default::default()
        },
    )
    .unwrap();
    let port = server.addr().port();
    let curl = |args: &[&str]| {
        let out = Command::new("curl").args(["--silent", "--show-error", "--max-time", "10"]).args(args).output().unwrap();
        (out.status.success(), String::from_utf8_lossy(&out.stdout).to_string() + &String::from_utf8_lossy(&out.stderr))
    };
    let ca = cert.to_str().unwrap();

    let (ok, body) = curl(&["--cacert", ca, &format!("https://localhost:{port}/tools/a.txt")]);
    assert!(ok && body == "one", "{body}");
    // Without trusting our certificate, the client refuses the connection.
    let (ok, _) = curl(&[&format!("https://localhost:{port}/healthz")]);
    assert!(!ok, "an untrusted certificate must be rejected by the client");
    // Plain HTTP on the TLS port gets nothing useful.
    let (ok, body) = curl(&[&format!("http://localhost:{port}/tools/a.txt")]);
    assert!(!ok || body != "one", "{body}");

    let login = format!("{{\"user\":\"admin\",\"password\":\"{PW}\"}}");
    let (ok, headers) = curl(&["--cacert", ca, "--include", "--data", &login, &format!("https://localhost:{port}/api/login")]);
    assert!(ok && headers.contains(" 200"), "{headers}");
    let cookie = headers.lines().find(|l| l.to_ascii_lowercase().starts_with("set-cookie:")).unwrap();
    assert!(cookie.contains("Secure") && cookie.contains("HttpOnly"), "{cookie}");
    server.shutdown();

    assert!(matches!(
        HttpServer::start(r.app.clone(), ServerConfig { listen: "127.0.0.1:0".into(), tls: Some((b"junk".to_vec(), b"junk".to_vec())), ..Default::default() }),
        Err(HttpError::Tls(_))
    ));

    // Keys as openssl writes them: RSA (PKCS#1), EC in PKCS#8, EC in SEC1.
    for (kind, genkey) in [
        ("rsa-pkcs1", vec!["genrsa", "-traditional", "-out", "KEY", "2048"]),
        ("ec-pkcs8", vec!["genpkey", "-algorithm", "EC", "-pkeyopt", "ec_paramgen_curve:P-256", "-out", "KEY"]),
        ("ec-sec1", vec!["ecparam", "-name", "prime256v1", "-genkey", "-noout", "-out", "KEY"]),
    ] {
        let key = dir.path().join(format!("{kind}.key"));
        let cert = dir.path().join(format!("{kind}.pem"));
        let args: Vec<&str> = genkey.iter().map(|a| if *a == "KEY" { key.to_str().unwrap() } else { a }).collect();
        let out = Command::new("openssl").args(&args).output().unwrap();
        assert!(out.status.success(), "{kind}: {}", String::from_utf8_lossy(&out.stderr));
        let out = Command::new("openssl")
            .args(["req", "-x509", "-days", "1", "-subj", "/CN=localhost", "-addext", "subjectAltName=DNS:localhost"])
            .arg("-key").arg(&key).arg("-out").arg(&cert)
            .output()
            .unwrap();
        assert!(out.status.success(), "{kind}: {}", String::from_utf8_lossy(&out.stderr));
        let server = HttpServer::start(
            r.app.clone(),
            ServerConfig { listen: "127.0.0.1:0".into(), threads: 2, access_log: false, tls: Some((std::fs::read(&cert).unwrap(), std::fs::read(&key).unwrap())), ..Default::default() },
        )
        .unwrap_or_else(|e| panic!("{kind}: {e}"));
        let (ok, body) = curl(&["--cacert", cert.to_str().unwrap(), &format!("https://localhost:{}/healthz", server.addr().port())]);
        assert!(ok && body == "ok\n", "{kind}: {body}");
        server.shutdown();
    }
}

/// A server that runs jobs with a stand-in for the `mer` program: it prints
/// its arguments, fails when asked to, and can be made to take a while.
#[cfg(unix)]
fn jobs_rig() -> (Rig, tempfile::TempDir) {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let st = Arc::new(Storage::open(dir.path().join("data")).unwrap());
    let files = tempfile::tempdir().unwrap();
    std::fs::write(files.path().join("Cargo.lock"), "x").unwrap();
    std::fs::create_dir(files.path().join("usb")).unwrap();
    let exe = dir.path().join("fake-mer");
    std::fs::write(&exe, "#!/bin/sh\necho \"ran: $*\"\ncase \"$*\" in *--crate=fail*) echo broken >&2; exit 3;; *--crate=slow*|*--channel=0000000000000002*) sleep 30;; esac\n").unwrap();
    std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o755)).unwrap();
    let cfg = crate::jobs::JobsConfig { exe, data: dir.path().join("data"), files: Some(files.path().into()), bundle_key: Some("/keys/bundle.key".into()), apt_gnupghome: None };
    let app = App::with_jobs(st.clone(), cfg);
    app.auth().create_user("admin", PW, Role::Admin, "test").unwrap();
    app.auth().create_user("olga", PW, Role::Operator, "test").unwrap();
    app.auth().create_user("vic", PW, Role::Viewer, "test").unwrap();
    let cfg = ServerConfig { listen: "127.0.0.1:0".into(), threads: 4, access_log: false, ..Default::default() };
    let server = HttpServer::start(app.clone(), cfg).unwrap();
    let base = format!("http://{}", server.addr());
    (Rig { _dir: dir, st, app, base, server: Some(server) }, files)
}

/// A job marked running that no runner runs (left by a crash, or whose end
/// could not be written) holds back no schedule: it is interrupted before
/// the schedules start, and a cancel ends it.
#[cfg(unix)]
#[test]
fn a_job_left_running_holds_back_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let st = Arc::new(Storage::open(dir.path().join("data")).unwrap());
    let left = st.meta().write(|t| t.job_create("sync", "pypi", "[]", "olga", 1).and_then(|id| t.job_take(2).map(|_| id))).unwrap();
    let cfg = crate::jobs::JobsConfig { exe: "/bin/true".into(), data: dir.path().join("data"), files: None, bundle_key: None, apt_gnupghome: None };
    let app = App::with_jobs(st.clone(), cfg);
    // No wait: the schedules may tick at once.
    assert!(!st.meta().read(|t| t.job_active("sync", "pypi")).unwrap());
    assert_eq!(st.meta().read(|t| t.job_get(left)).unwrap().unwrap().state, "interrupted");

    app.auth().create_user("admin", PW, Role::Admin, "test").unwrap();
    app.auth().create_user("olga", PW, Role::Operator, "test").unwrap();
    let server = HttpServer::start(app.clone(), ServerConfig { listen: "127.0.0.1:0".into(), access_log: false, ..Default::default() }).unwrap();
    let r = Rig { _dir: dir, st: st.clone(), app, base: format!("http://{}", server.addr()), server: Some(server) };
    let olga = Client::login(&r, "olga");
    // One transaction, so the runner cannot take it: running, but not run.
    let stale = st.meta().write(|t| t.job_create("sync", "npm", "[]", "olga", 3).and_then(|id| t.job_take(4).map(|_| id))).unwrap();
    assert!(st.meta().read(|t| t.job_active("sync", "npm")).unwrap());
    assert_eq!(olga.post(&format!("/api/jobs/{stale}/cancel"), json!({})).status, 200);
    assert_eq!(st.meta().read(|t| t.job_get(stale)).unwrap().unwrap().state, "interrupted");
    assert!(!st.meta().read(|t| t.job_active("sync", "npm")).unwrap());
    assert_eq!(olga.post(&format!("/api/jobs/{stale}/cancel"), json!({})).status, 409);
}

#[cfg(unix)]
fn wait_job(c: &Client, id: u64) -> Resp {
    for _ in 0..100 {
        let j = c.get(&format!("/api/jobs/{id}"));
        if !matches!(j.json["state"].as_str(), Some("queued" | "running")) {
            return j;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    panic!("job {id} did not finish");
}

#[cfg(unix)]
#[test]
fn syncs_run_from_the_panel_with_roles_audit_and_confined_paths() {
    let (r, _files) = jobs_rig();
    let (admin, olga, vic) = (Client::login(&r, "admin"), Client::login(&r, "olga"), Client::login(&r, "vic"));
    let forms = vic.get("/api/jobs/forms");
    assert_eq!((forms.json["enabled"].as_bool(), forms.json["files"].as_bool(), forms.json["seal"].as_bool()), (Some(true), Some(true), Some(true)));
    assert!(forms.json["forms"]["cargo"].as_array().unwrap().iter().any(|f| f["name"] == "lockfile"));

    // Creating repos and sources is for admins; running them for operators.
    assert_eq!(olga.post("/api/repos", json!({ "name": "rust", "format": "cargo" })).status, 403);
    assert_eq!(admin.post("/api/repos", json!({ "name": "rust", "format": "cargo" })).status, 200);
    assert_eq!(admin.post("/api/repos", json!({ "name": "x", "format": "nosuch" })).status, 400);
    let spec = json!({ "spec": { "crate": ["serde@1:derive"], "lockfile": ["Cargo.lock"] } });
    assert_eq!(olga.post("/api/repos/rust/source", spec.clone()).status, 403);
    assert_eq!(olga.post("/api/repos/rust/sync", json!({})).status, 400, "no source yet");
    for bad in [json!({ "spec": { "lockfile": ["../../etc/passwd"] } }), json!({ "spec": { "crate": ["a\nb"] } }), json!({ "spec": { "evil": true } })] {
        let resp = admin.post("/api/repos/rust/source", bad.clone());
        assert_eq!(resp.status, 400, "{bad}: {}", resp.text);
    }
    assert_eq!(admin.post("/api/repos/rust/source", spec).status, 200);
    let source = vic.get("/api/repos/rust/source");
    assert_eq!((source.json["spec"]["crate"][0].as_str(), source.json["updated_by"].as_str()), (Some("serde@1:derive"), Some("admin")));

    assert_eq!(vic.post("/api/repos/rust/sync", json!({})).status, 403);
    let queued = olga.post("/api/repos/rust/sync", json!({}));
    assert_eq!(queued.status, 200, "{}", queued.text);
    let done = wait_job(&vic, queued.json["job"].as_u64().unwrap());
    assert_eq!((done.json["state"].as_str(), done.json["kind"].as_str(), done.json["actor"].as_str()), (Some("succeeded"), Some("sync"), Some("olga")));
    let log = done.json["log"].as_str().unwrap();
    assert!(log.contains("ran: --data=") && log.contains("cargo sync rust --crate=serde@1:derive --lockfile=/"), "{log}");

    // A failing job keeps its output; seal, export and import build their commands.
    admin.post("/api/repos/rust/source", json!({ "spec": { "crate": ["fail"] } }));
    let failed = wait_job(&vic, olga.post("/api/repos/rust/sync", json!({})).json["job"].as_u64().unwrap());
    assert_eq!((failed.json["state"].as_str(), failed.json["exit_code"].as_i64()), (Some("failed"), Some(3)));
    assert!(failed.json["log"].as_str().unwrap().contains("broken"));
    let seal = wait_job(&vic, olga.post("/api/bundles/seal", json!({})).json["job"].as_u64().unwrap());
    assert!(seal.json["log"].as_str().unwrap().contains("export seal --key=/keys/bundle.key"));
    r.st.meta().write(|t| t.channel_ensure(&CHAN, 1).and_then(|_| t.bundle_insert(&CHAN, 1, &mer_core::BundleId([5; 32]), 1))).unwrap();
    assert_eq!(olga.post("/api/bundles/export", json!({ "seq": 1, "out": "../outside" })).status, 400);
    let export = wait_job(&vic, olga.post("/api/bundles/export", json!({ "seq": 1, "out": "usb/b1", "volume_size": "4G" })).json["job"].as_u64().unwrap());
    assert!(export.json["log"].as_str().unwrap().contains("export media --channel=0000000000000001 --seq=1 --out=/"), "{}", export.json["log"]);
    assert_eq!(olga.post("/api/bundles/export", json!({ "seq": 1, "out": "usb" })).status, 400, "an existing directory is not overwritten");
    let import = wait_job(&vic, olga.post("/api/bundles/import", json!({ "dir": "usb", "auto_publish": true })).json["job"].as_u64().unwrap());
    assert!(import.json["log"].as_str().unwrap().contains("import media /") && import.json["log"].as_str().unwrap().contains("--auto-publish"));

    // A running job can be cancelled.
    admin.post("/api/repos/rust/source", json!({ "spec": { "crate": ["slow"] } }));
    let slow = olga.post("/api/repos/rust/sync", json!({})).json["job"].as_u64().unwrap();
    for _ in 0..50 {
        if olga.get(&format!("/api/jobs/{slow}")).json["state"] == "running" {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    assert_eq!(vic.post(&format!("/api/jobs/{slow}/cancel"), json!({})).status, 403);
    assert_eq!(olga.post(&format!("/api/jobs/{slow}/cancel"), json!({})).status, 200);
    assert_eq!(wait_job(&vic, slow).json["state"], "cancelled");
    assert_eq!(olga.post(&format!("/api/jobs/{slow}/cancel"), json!({})).status, 409);

    let jobs = vic.get("/api/jobs");
    assert_eq!(jobs.json.as_array().unwrap().len(), 6);
    let audit = admin.get("/api/audit").text;
    for action in ["repo.create", "source.set", "job.sync", "job.seal", "job.export", "job.import", "job.cancel"] {
        assert!(audit.contains(action), "{action} is not in the audit log");
    }
    let _ = &r.st;
}

#[test]
fn a_server_without_jobs_says_so() {
    let r = rig();
    let admin = Client::login(&r, "admin");
    assert_eq!(admin.get("/api/jobs/forms").json["enabled"], false);
    for (path, body) in [("/api/repos", json!({ "name": "a", "format": "pypi" })), ("/api/repos/tools/sync", json!({})), ("/api/bundles/seal", json!({}))] {
        let resp = admin.post(path, body);
        assert_eq!(resp.status, 409, "{path}");
        assert!(resp.text.contains("--jobs"));
    }
}

#[test]
fn history_gives_the_charts_their_series() {
    let r = rig();
    let pkg = Client::new(&r);
    for _ in 0..3 {
        assert_eq!(pkg.get("/tools/a.txt").status, 200);
    }
    assert_eq!(pkg.get("/tools/missing-1.0.tgz").status, 404);
    // The charts show what the last flush of the counters wrote.
    r.app.flush_traffic();
    // Something that happened earlier, and a size from before the window.
    let now_hour = mer_meta::hour_of(mer_storage::now_ms());
    r.st.meta()
        .write(|t| {
            t.history_add("requests", "tools", now_hour - 30, 10)?;
            t.history_add("requests", "old-repo", now_hour - 3, 5)?;
            t.history_set("repo_bytes", "tools", now_hour - 24 * 300, 1)?;
            t.history_set("store_bytes", "", now_hour - 10, 500)
        })
        .unwrap();

    let c = Client::login(&r, "vic");
    for (range, step, points) in [("24h", 1, 24), ("7d", 6, 28), ("30d", 24, 30), ("1y", 168, 52)] {
        let h = c.get(&format!("/api/history?range={range}")).json;
        assert_eq!((h["step_hours"].as_i64(), h["points"].as_u64()), (Some(step), Some(points)), "{range}");
        let sum = |v: &Value| v.as_array().unwrap().iter().map(|x| x.as_u64().unwrap_or(0)).sum::<u64>();
        for series in [&h["requests"]["total"], &h["storage"]["total"], &h["storage"]["by_repo"]["tools"]] {
            assert_eq!(series.as_array().unwrap().len() as u64, points, "{range}");
        }
        // The window ends after now and covers the whole range.
        let start = h["start_ms"].as_i64().unwrap();
        let end = start + step * points as i64 * mer_meta::HOUR_MS;
        assert!(end > mer_storage::now_ms() && end - mer_storage::now_ms() <= step * mer_meta::HOUR_MS, "{range}");
        assert_eq!(sum(&h["requests"]["total"]), if range == "24h" { 8 } else { 18 }, "{range}");
        assert_eq!(sum(&h["requests"]["by_repo"]["tools"]), if range == "24h" { 3 } else { 13 }, "{range}");
        assert_eq!(sum(&h["bytes"]["total"]), 9, "{range}");
        assert_eq!(sum(&h["misses"]["by_repo"]["tools"]), 1, "{range}");
        // Sizes: the latest sample is the current size, and gaps keep the previous value.
        let storage = h["storage"]["total"].as_array().unwrap();
        let known: Vec<u64> = storage.iter().filter_map(Value::as_u64).collect();
        let (blobs_bytes, repo_bytes) = r.st.meta().read(|t| Ok((t.blob_count()?.1, t.repo_usage(t.repo_require("tools")?.id)?))).unwrap();
        assert_eq!(*known.last().unwrap(), blobs_bytes, "{range}");
        if range == "24h" {
            // An earlier sample shows until the next one; in coarser steps it shares a step with the current one.
            assert!(known.contains(&500), "{range}: {known:?}");
        }
        let tools: Vec<u64> = h["storage"]["by_repo"]["tools"].as_array().unwrap().iter().filter_map(Value::as_u64).collect();
        assert_eq!(*tools.last().unwrap(), repo_bytes);
        if range != "1y" {
            assert_eq!(tools[0], 1, "{range}: the size before the window carries into it");
        }
        assert!(h["storage"]["by_repo"].get("old-repo").is_none());
    }
    assert_eq!(c.get("/api/history?range=5m").status, 400);
    assert_eq!(Client::new(&r).get("/api/history").status, 401);
}

#[test]
fn repositories_report_how_old_they_are_and_when_that_is_too_old() {
    let r = rig();
    let admin = Client::login(&r, "admin");
    let repo = |c: &Client| c.get("/api/overview").json["repos"][0].clone();
    let before = repo(&admin);
    assert!(before["live_at"].as_i64().unwrap() > 0);
    assert_eq!((before["stale"].clone(), before["stale_after_days"].clone()), (json!(false), Value::Null));

    assert_eq!(admin.post("/api/repos/tools/settings", json!({ "stale_after_days": 7 })).status, 200);
    assert_eq!((repo(&admin)["stale"].clone(), repo(&admin)["stale_after_days"].clone()), (json!(false), json!(7)));
    // Make what is published eight days old.
    r.st.meta().write(|t| t.raw_execute("UPDATE snapshot SET sealed_at = sealed_at - 8 * 86400000")).unwrap();
    assert_eq!(repo(&admin)["stale"], json!(true));
    assert_eq!(admin.post("/api/repos/tools/settings", json!({ "stale_after_days": null })).status, 200);
    assert_eq!(repo(&admin)["stale"], json!(false));
    for bad in [json!(0), json!(-3), json!("soon"), json!(99999)] {
        assert_eq!(admin.post("/api/repos/tools/settings", json!({ "stale_after_days": bad })).status, 400);
    }
    assert_eq!(Client::login(&r, "olga").post("/api/repos/tools/settings", json!({ "stale_after_days": 7 })).status, 403);
}

#[test]
fn a_repository_can_be_browsed_by_package_and_searched_by_file() {
    let r = rig();
    r.st.create_repo("py", "pypi").unwrap();
    let s = snapshot(
        &r.st,
        "py",
        &[
            ("simple/requests/index.html", b"<html>"),
            ("packages/requests/requests-2.32.3-py3-none-any.whl", b"wheel"),
            ("packages/requests/requests-2.32.3.tar.gz", b"sdist!"),
            ("packages/requests/requests-2.31.0-py3-none-any.whl", b"older"),
            ("packages/idna/idna-3.10-py3-none-any.whl", b"idna"),
        ],
    );
    let c = Client::login(&r, "vic");
    // Nothing is published, so the newest snapshot is listed.
    let p = c.get("/api/repos/py/packages").json;
    assert_eq!((p["snapshot"].as_u64(), p["files"].as_u64(), p["total_packages"].as_u64(), p["other_files"].as_u64()), (Some(s), Some(5), Some(2), Some(1)));
    assert_eq!(p["packages"][1], json!({ "name": "requests", "versions": ["2.31.0", "2.32.3"], "files": 3, "bytes": 16 }));
    assert_eq!(p["packages"][0]["name"], "idna");
    let found = c.get("/api/repos/py/packages?q=REQ").json;
    assert_eq!((found["packages"].as_array().unwrap().len(), found["total_packages"].as_u64()), (1, Some(2)));
    assert_eq!(c.get("/api/repos/py/packages?q=nothing+like+this").json["packages"], json!([]));

    let f = c.get("/api/repos/py/files?q=.tar.gz").json;
    assert_eq!((f["files"].as_u64(), f["matching"].as_u64()), (Some(5), Some(1)));
    assert_eq!(f["items"][0]["path"], "packages/requests/requests-2.32.3.tar.gz");
    assert_eq!(f["items"][0]["sha256"].as_str().unwrap().len(), 64);
    assert_eq!(c.get("/api/repos/py/files?limit=2").json["items"].as_array().unwrap().len(), 2);
    assert_eq!(c.get("/api/repos/py/files?q=%2e%2e%2f").json["matching"], 0);

    // A named snapshot, and what is published once something is.
    let tools = c.get("/api/repos/tools/files").json;
    assert_eq!((tools["snapshot"].as_u64(), tools["files"].as_u64()), (Some(1), Some(2)), "the published snapshot, not the newer one in quarantine");
    assert_eq!(c.get("/api/repos/tools/files?snapshot=2").json["files"], 2);
    let older = c.get("/api/repos/tools/files?snapshot=1&q=gone").json;
    assert_eq!((older["snapshot"].as_u64(), older["matching"].as_u64()), (Some(1), Some(1)), "an older snapshot can be browsed too");
    assert_eq!(c.get("/api/repos/tools/files?snapshot=9").status, 404, "not an empty listing");
    assert_eq!(c.get("/api/repos/tools/packages?snapshot=x").status, 400);
    assert_eq!(c.get("/api/repos/tools/packages").json["total_packages"], 0, "a raw repository has files, not packages");
    assert_eq!(c.get("/api/repos/nope/packages").status, 404);
}

#[test]
fn a_review_summarises_the_changes_by_package() {
    let r = rig();
    r.st.create_repo("js", "npm").unwrap();
    let s1 = snapshot(&r.st, "js", &[("packuments/express.json", b"{}"), ("tarballs/express/express-4.18.0.tgz", b"a"), ("tarballs/qs/qs-6.11.0.tgz", b"b")]);
    r.st.decide("js", s1, true, "test").unwrap();
    r.st.publish("js", s1, "test").unwrap();
    let mut w = r.st.begin("js").unwrap();
    for (path, body) in [("packuments/express.json", &b"{ }"[..]), ("tarballs/express/express-4.19.2.tgz", b"c"), ("tarballs/@types/node/node-20.1.0.tgz", b"d")] {
        let (d, _) = r.st.ingest_bytes(body).unwrap();
        w.put(path, Artifact, &d).unwrap();
    }
    w.remove("tarballs/express/express-4.18.0.tgz").unwrap();
    w.remove("tarballs/qs/qs-6.11.0.tgz").unwrap();
    let s2 = w.seal(None).unwrap().unwrap().seq;

    let c = Client::login(&r, "vic");
    let changes = c.get(&format!("/api/repos/js/snapshots/{s2}/changes")).json;
    assert_eq!(changes["total"], 5);
    assert_eq!(
        changes["packages"],
        json!([
            { "name": "@types/node", "added": ["20.1.0"], "removed": [] },
            { "name": "express", "added": ["4.19.2"], "removed": ["4.18.0"] },
            { "name": "qs", "added": [], "removed": ["6.11.0"] },
        ])
    );
}

#[test]
fn wishes_say_what_to_add_and_can_be_dismissed_cleared_and_exported() {
    let r = rig();
    r.st.create_repo("py", "pypi").unwrap();
    let s = snapshot(&r.st, "py", &[("simple/requests/index.html", b"<html>")]);
    r.st.decide("py", s, true, "test").unwrap();
    r.st.publish("py", s, "test").unwrap();
    let pkg = Client::new(&r);
    for path in ["/py/simple/flask/", "/py/simple/flask/", "/py/simple/django/", "/tools/missing-1.0.tgz"] {
        assert_eq!(pkg.get(path).status, 404);
    }
    let viewer = Client::login(&r, "vic");
    let wishes = viewer.get("/api/wishlist").json;
    assert_eq!(wishes[0]["path"], "simple/flask");
    assert_eq!((wishes[0]["hint"].clone(), wishes[0]["format"].clone()), (json!("--requirement=flask"), json!("pypi")));
    assert_eq!(wishes.as_array().unwrap().iter().find(|w| w["repo"] == "tools").unwrap()["hint"], Value::Null);

    let export = viewer.get("/api/wishlist/export");
    assert_eq!(export.status, 200);
    assert!(export.header("Content-Disposition").unwrap().contains("wishlist.txt"));
    assert!(export.text.contains("py\t2\tsimple/flask\t--requirement=flask\n"), "{}", export.text);
    assert!(export.text.contains("tools\t1\tmissing-1.0.tgz\t\n"));
    assert_eq!(Client::new(&r).get("/api/wishlist/export").status, 401);

    // Viewers can look; operators tidy up.
    assert_eq!(viewer.post("/api/wishlist/dismiss", json!({ "repo": "py", "path": "simple/flask" })).status, 403);
    let op = Client::login(&r, "olga");
    assert_eq!(op.post("/api/wishlist/dismiss", json!({ "repo": "py", "path": "simple/flask" })).status, 200);
    assert_eq!(op.post("/api/wishlist/dismiss", json!({ "repo": "py", "path": "simple/flask" })).status, 404);
    assert_eq!(viewer.get("/api/wishlist").json.as_array().unwrap().len(), 2);
    assert_eq!(op.post("/api/wishlist/clear", json!({ "repo": "py" })).json["removed"], 1);
    assert_eq!(op.post("/api/wishlist/clear", json!({})).json["removed"], 1);
    assert_eq!(viewer.get("/api/wishlist").json, json!([]));
    let audit = Client::login(&r, "admin").get("/api/audit").json;
    let actions: Vec<&str> = audit["rows"].as_array().unwrap().iter().filter_map(|a| a["action"].as_str()).filter(|a| a.starts_with("wishlist.")).collect();
    assert_eq!(actions.len(), 3, "each change to the wishlist is in the audit log");
}

/// A miss through each format's real client route lands on the wishlist with
/// what to add on the collector, in the words of the Jobs tab's source form.
#[test]
fn every_format_turns_a_real_miss_into_what_to_add() {
    let r = rig();
    let cases = [
        ("py", "pypi", "/py/simple/django/", "--requirement=django"),
        ("js", "npm", "/js/left-pad", "--package=left-pad"),
        ("js", "npm", "/js/left-pad/-/left-pad-1.3.0.tgz", "--package=left-pad@1.3.0"),
        ("net", "nuget", "/net/flat/dapper/index.json", "--package=dapper"),
        ("net", "nuget", "/net/flat/dapper/2.1.35/dapper.2.1.35.nupkg", "--package=dapper@2.1.35"),
        ("rust", "cargo", "/rust/ra/nd/rand", "--crate=rand"),
        ("rust", "cargo", "/rust/crates/rand/rand-0.8.5.crate", "--crate=rand@=0.8.5"),
        ("gomods", "go", "/gomods/github.com/google/uuid/@v/list", "--module=github.com/google/uuid"),
        ("gomods", "go", "/gomods/github.com/!burnt!sushi/toml/@v/v1.4.0.zip", "--module=github.com/BurntSushi/toml@v1.4.0"),
        ("charts", "helm", "/charts/charts/cert-manager-v1.16.1.tgz", "--chart=cert-manager@v1.16.1"),
        ("el9", "rpm", "/el9/Packages/h/htop-3.3.0-1.el9.x86_64.rpm", "--package=htop"),
        ("alp", "apk", "/alp/main/x86_64/jq-1.8.2-r0.apk", "--package=jq"),
        ("rb", "gem", "/rb/info/sinatra", "--gem=sinatra"),
        ("php", "composer", "/php/p2/symfony/console.json", "--package=symfony/console"),
        ("rb", "gem", "/rb/gems/nokogiri-1.19.7-x86_64-linux-gnu.gem", "--gem=nokogiri@1.19.7"),
        ("m2", "maven", "/m2/org/slf4j/slf4j-api/2.0.16/slf4j-api-2.0.16.jar", "--artifact=org.slf4j:slf4j-api:2.0.16"),
        ("img", "oci", "/v2/img/library/busybox/manifests/1.37", "--image=library/busybox:1.37"),
        ("deb", "apt", "/deb/pool/main/h/htop/htop_3.2.2-2_amd64.deb", "--package=htop"),
    ];
    for (repo, format, _, _) in cases {
        if r.st.meta().read(|t| t.repo_get(repo)).unwrap().is_none() {
            r.st.create_repo(repo, format).unwrap();
            let s = snapshot(&r.st, repo, &[("placeholder", b"x")]);
            r.st.decide(repo, s, true, "test").unwrap();
            r.st.publish(repo, s, "test").unwrap();
        }
    }
    let pkg = Client::new(&r);
    for (_, format, url, _) in cases {
        let status = pkg.get(url).status;
        assert!(status == 404 || status == 401, "{format} {url}: {status}");
    }
    let wishes = Client::login(&r, "vic").get("/api/wishlist?limit=100").json;
    let hints: Vec<(String, String)> = wishes.as_array().unwrap().iter().map(|w| (w["repo"].as_str().unwrap().to_string(), w["hint"].as_str().unwrap_or("").to_string())).collect();
    for (repo, format, url, want) in cases {
        assert!(hints.contains(&(repo.to_string(), want.to_string())), "{format} {url}: no wish with {want} in {hints:?}");
    }
}

#[cfg(unix)]
#[test]
fn schedules_queue_syncs_then_a_seal_and_keep_to_their_rule() {
    let (r, _files) = jobs_rig();
    let (admin, olga, vic) = (Client::login(&r, "admin"), Client::login(&r, "olga"), Client::login(&r, "vic"));
    admin.post("/api/repos", json!({ "name": "rust", "format": "cargo" }));
    admin.post("/api/repos", json!({ "name": "nosrc", "format": "pypi" }));
    assert_eq!(admin.post("/api/repos/rust/source", json!({ "spec": { "crate": ["serde"] } })).status, 200);

    let daily = json!({ "repos": ["rust", "nosrc"], "rule": { "kind": "daily", "at": "02:30", "days": ["mon", "thu"] }, "seal": true });
    assert_eq!(vic.post("/api/schedules", daily.clone()).status, 403);
    for bad in [json!({ "rule": { "kind": "daily", "at": "25:00" } }), json!({ "repos": ["nope"], "rule": { "kind": "every", "hours": 6 } }), json!({ "rule": { "kind": "cron" } })] {
        assert_eq!(olga.post("/api/schedules", bad.clone()).status, 400, "{bad}");
    }
    let made = olga.post("/api/schedules", daily);
    assert_eq!(made.status, 200, "{}", made.text);
    let id = made.json["id"].as_i64().unwrap();
    let next = made.json["next_at"].as_i64().unwrap();
    assert!(next > mer_storage::now_ms());
    assert_eq!(made.json["rule"], json!({ "kind": "daily", "at": "02:30", "days": ["mon", "thu"] }));

    // Not yet due: nothing happens. Once due: a sync for each repo with a source, then the seal.
    crate::schedule::tick(&r.app, next - 1);
    assert_eq!(vic.get("/api/jobs").json.as_array().unwrap().len(), 0);
    crate::schedule::tick(&r.app, next);
    let s = &vic.get("/api/schedules").json[0];
    let jobs: Vec<u64> = s["last_jobs"].as_array().unwrap().iter().map(|j| j.as_u64().unwrap()).collect();
    assert_eq!(jobs.len(), 2, "{s}");
    assert!(s["last_note"].as_str().unwrap().contains("nosrc has no source"), "{s}");
    assert!(s["next_at"].as_i64().unwrap() > next, "the next time moves on");
    let (sync, seal) = (wait_job(&vic, jobs[0]), wait_job(&vic, jobs[1]));
    assert_eq!((sync.json["kind"].as_str(), sync.json["state"].as_str(), sync.json["actor"].as_str()), (Some("sync"), Some("succeeded"), Some(&*format!("schedule {id}"))));
    assert!(sync.json["log"].as_str().unwrap().contains("cargo sync rust --crate=serde"));
    assert_eq!(seal.json["kind"], "seal");
    assert!(seal.json["log"].as_str().unwrap().contains("export seal --key=/keys/bundle.key"));
    crate::schedule::tick(&r.app, next + 1);
    assert_eq!(vic.get("/api/jobs").json.as_array().unwrap().len(), 2, "one run per due time");

    // A sync still waiting is not queued twice.
    admin.post("/api/repos/rust/source", json!({ "spec": { "crate": ["slow"] } }));
    let first = olga.post(&format!("/api/schedules/{id}/run"), json!({}));
    assert_eq!(first.json["jobs"].as_array().unwrap().len(), 2, "{}", first.text);
    let again = olga.post(&format!("/api/schedules/{id}/run"), json!({}));
    assert!(again.json["note"].as_str().unwrap().contains("rust is already queued or syncing"), "{}", again.text);
    for j in first.json["jobs"].as_array().unwrap().iter().chain(again.json["jobs"].as_array().unwrap()) {
        olga.post(&format!("/api/jobs/{j}/cancel"), json!({}));
    }

    // Off: never due. Then gone.
    let off = olga.post(&format!("/api/schedules/{id}"), json!({ "rule": { "kind": "every", "hours": 6 }, "enabled": false }));
    assert_eq!((off.json["enabled"].as_bool(), off.json["next_at"].clone(), off.json["repos"].clone()), (Some(false), Value::Null, json!([])), "{}", off.text);
    assert_eq!(olga.post("/api/schedules/999", json!({ "rule": { "kind": "every", "hours": 6 } })).status, 404);
    assert_eq!(olga.post(&format!("/api/schedules/{id}/delete"), json!({})).status, 200);
    assert_eq!(vic.get("/api/schedules").json, json!([]));
    let audit = admin.get("/api/audit?limit=200").text;
    for action in ["schedule.set", "schedule.run", "schedule.delete"] {
        assert!(audit.contains(action), "{action} is not in the audit log");
    }
}

#[test]
fn client_setup_says_where_clients_go_and_what_the_published_snapshot_holds() {
    let r = rig();
    // apt: snapshot 1 is published (trixie main and contrib, trixie-updates
    // main); snapshot 2 adds a suite but is not published, so it is not shown.
    r.st.create_repo("deb", "apt").unwrap();
    let s1 = snapshot(&r.st, "deb", &[
        ("dists/trixie/InRelease", b"r"),
        ("dists/trixie/main/binary-amd64/Packages.gz", b"p1"),
        ("dists/trixie/contrib/binary-amd64/Packages.gz", b"p2"),
        ("dists/trixie-updates/InRelease", b"r2"),
        ("dists/trixie-updates/main/binary-amd64/Packages.gz", b"p3"),
        ("keys/site.asc", b"k"),
    ]);
    r.st.decide("deb", s1, true, "test").unwrap();
    r.st.publish("deb", s1, "test").unwrap();
    snapshot(&r.st, "deb", &[("dists/sid/InRelease", b"r3"), ("dists/sid/main/binary-amd64/Packages.gz", b"p4")]);
    assert_eq!(Client::login(&r, "admin").post("/api/repos/deb/settings", json!({ "private": true })).status, 200);
    // apk: only community is mirrored. Nothing is published at first, so
    // nothing is shown; then snapshot 1 is published.
    r.st.create_repo("alpine", "apk").unwrap();
    let a1 = snapshot(&r.st, "alpine", &[("community/x86_64/APKINDEX.tar.gz", b"i"), ("community/x86_64/fzf-0.60.0-r1.apk", b"a")]);

    let c = Client::login(&r, "vic");
    let deb = c.get("/api/repos/deb/client").json;
    assert_eq!(deb["apt_suites"], json!([{ "suite": "trixie", "components": ["main", "contrib"] }, { "suite": "trixie-updates", "components": ["main"] }]));
    assert_eq!((deb["private"].clone(), deb["live"].clone()), (json!(true), json!(1)));
    assert!(deb.get("apk_dirs").is_none());
    let alpine = c.get("/api/repos/alpine/client").json;
    assert_eq!((alpine["apk_dirs"].clone(), alpine["live"].clone()), (json!([]), Value::Null));
    r.st.decide("alpine", a1, true, "test").unwrap();
    r.st.publish("alpine", a1, "test").unwrap();
    let alpine = c.get("/api/repos/alpine/client").json;
    assert_eq!((alpine["apk_dirs"].clone(), alpine["live"].clone()), (json!(["community"]), json!(1)));
    assert_eq!(c.get("/api/repos/tools/client").json["apt_suites"], Value::Null);
    assert_eq!(c.get("/api/repos/nope/client").status, 404);
    assert_eq!(Client::new(&r).get("/api/repos/deb/client").status, 401);

    // Panel and packages on one listener, nothing configured: the panel uses its own address.
    assert_eq!((deb["public_url"].clone(), deb["packages_here"].clone()), (Value::Null, json!(true)));
    // Configured: every client line uses it.
    r.app.set_client_address(ClientAddress { public_url: Some("https://vault.example:8443".into()), packages_port: Some(8443), own_certificate: Some("/data/tls/cert.pem".into()) });
    let deb = c.get("/api/repos/deb/client").json;
    assert_eq!((deb["public_url"].clone(), deb["packages_port"].clone()), (json!("https://vault.example:8443"), json!(8443)));
    assert_eq!(deb["certificate"], "/data/tls/cert.pem", "the file clients are given to trust");

    // A panel on a listener of its own says so, and where the packages are.
    let admin_only = HttpServer::start(
        r.app.clone(),
        ServerConfig { listen: "127.0.0.1:0".into(), threads: 2, access_log: false, packages: false, ..Default::default() },
    )
    .unwrap();
    let mut adm = Client { base: format!("http://{}", admin_only.addr()), cookie: None, csrf: None };
    let login = adm.post("/api/login", json!({ "user": "vic", "password": PW }));
    adm.cookie = Some(login.set_cookie.unwrap().split(';').next().unwrap().to_string());
    r.app.set_client_address(ClientAddress { public_url: None, packages_port: Some(8443), own_certificate: None });
    let v = adm.get("/api/repos/deb/client").json;
    assert_eq!((v["public_url"].clone(), v["packages_here"].clone(), v["packages_port"].clone()), (Value::Null, json!(false), json!(8443)));
    admin_only.shutdown();
}

#[test]
fn the_public_url_is_an_origin_and_nothing_else() {
    for ok in ["https://vault.example:8443", "http://vault", "https://vault.example/", "http://10.0.0.5:8080", "https://[fd00::5]:8443", "http://[::1]"] {
        assert_eq!(parse_public_url(ok), Ok(ok.trim_end_matches('/').to_string()), "{ok}");
    }
    for bad in [
        "vault.example:8443",
        "ftp://vault",
        "https://",
        "https://vault.example:8443/mirror",
        "https://user:pw@vault.example",
        "https://vault.example?x=1",
        "https://vault.example:0",
        "https://vault.example:99999",
        "https://vault.example:",
        "https://fd00::5",
        "https://[fd00::5",
        "https://vault example",
        "https://[zz]",
        "https://ex%ample:8443",
        "https://a^b",
        "https://fd00::1:8443",
    ] {
        assert!(parse_public_url(bad).is_err(), "{bad}");
    }
}

const CHAN: mer_core::ChannelId = mer_core::ChannelId([0, 0, 0, 0, 0, 0, 0, 1]);

/// Record that `repo` waits on the vault, in the channel's import state.
fn stuck(st: &Storage, repo: &str, state: &str) {
    let id = st.repo(repo).unwrap().id;
    st.meta()
        .write(|t| {
            t.channel_ensure(&CHAN, 1)?;
            let row = mer_meta::RepoImport { applied_seq: 1, chain_root: mer_core::SnapshotId::genesis(), state: state.into(), detail: "over quota".into() };
            t.repo_import_set(&CHAN, id, &row)
        })
        .unwrap();
}

#[cfg(unix)]
#[test]
fn stuck_repositories_are_retried_by_hand_and_when_their_quota_is_raised() {
    let (r, _files) = jobs_rig();
    let (admin, olga, vic) = (Client::login(&r, "admin"), Client::login(&r, "olga"), Client::login(&r, "vic"));
    r.st.create_repo("deb", "raw").unwrap();
    stuck(&r.st, "deb", "quota_blocked");
    let deb = r.st.repo("deb").unwrap().id;
    r.st.meta().write(|t| t.repo_set_quota(deb, Some(1000))).unwrap();

    assert_eq!(vic.post("/api/bundles/retry", json!({ "channel": CHAN.to_hex() })).status, 403);
    assert_eq!(olga.post("/api/bundles/retry", json!({ "channel": "not hex" })).status, 400);
    assert_eq!(olga.post("/api/bundles/retry", json!({ "channel": "00000000000000ff" })).status, 404);
    let job = olga.post("/api/bundles/retry", json!({ "channel": CHAN.to_hex() }));
    assert_eq!(job.status, 200, "{}", job.text);
    let done = wait_job(&vic, job.json["job"].as_u64().unwrap());
    assert_eq!((done.json["kind"].as_str(), done.json["actor"].as_str()), (Some("retry"), Some("olga")));
    let log = done.json["log"].as_str().unwrap();
    assert!(log.contains("import retry --channel=0000000000000001") && !log.contains("--auto-publish"), "{log}");
    let published = wait_job(&vic, olga.post("/api/bundles/retry", json!({ "channel": CHAN.to_hex(), "auto_publish": true })).json["job"].as_u64().unwrap());
    assert!(published.json["log"].as_str().unwrap().contains("--auto-publish"));

    // Lowering a limit, or setting one where there was none, frees nothing.
    assert_eq!(admin.post("/api/repos/deb/settings", json!({ "quota_bytes": 500 })).json, json!({ "ok": true }));
    // Raising it applies what waited.
    let raised = admin.post("/api/repos/deb/settings", json!({ "quota_bytes": 5_000_000 }));
    assert_eq!(raised.json["retry"], "queued", "{}", raised.text);
    let retry = wait_job(&vic, raised.json["jobs"][0].as_u64().unwrap());
    assert!(retry.json["log"].as_str().unwrap().contains("import retry --channel=0000000000000001"));
    assert_eq!(retry.json["actor"], "admin");
    // A repository that is not waiting is left alone.
    stuck(&r.st, "deb", "ok");
    assert_eq!(admin.post("/api/repos/deb/settings", json!({ "quota_bytes": null })).json, json!({ "ok": true }));

    // One retry at a time: a second waits for nothing while the first is queued.
    admin.post("/api/repos", json!({ "name": "rust", "format": "cargo" }));
    admin.post("/api/repos/rust/source", json!({ "spec": { "crate": ["slow"] } }));
    let slow = olga.post("/api/repos/rust/sync", json!({})).json["job"].as_u64().unwrap();
    // Asked for at the same moment, still only one is queued.
    let statuses: Vec<u16> = std::thread::scope(|s| {
        let asks: Vec<_> = (0..8).map(|_| s.spawn(|| olga.post("/api/bundles/retry", json!({ "channel": CHAN.to_hex() })).status)).collect();
        asks.into_iter().map(|a| a.join().unwrap()).collect()
    });
    assert_eq!((statuses.iter().filter(|&&s| s == 200).count(), statuses.iter().filter(|&&s| s == 409).count()), (1, 7), "{statuses:?}");
    // A raise while one waits names that job instead of an empty list.
    stuck(&r.st, "deb", "quota_blocked");
    r.st.meta().write(|t| t.repo_set_quota(deb, Some(1000))).unwrap();
    let again = admin.post("/api/repos/deb/settings", json!({ "quota_bytes": 5_000_000 }));
    assert_eq!(again.json["jobs"].as_array().unwrap().len(), 1, "{}", again.text);
    // Two exports cannot be queued into one directory.
    r.st.meta().write(|t| t.bundle_insert(&CHAN, 1, &mer_core::BundleId([5; 32]), 1)).unwrap();
    let export = json!({ "seq": 1, "out": "usb-twice" });
    assert_eq!(olga.post("/api/bundles/export", export.clone()).status, 200);
    assert_eq!(olga.post("/api/bundles/export", export).status, 400);
    // Who skipped the review stays in the audit log.
    assert!(admin.get("/api/audit").text.contains("job.publish_without_review"));
    olga.post(&format!("/api/jobs/{slow}/cancel"), json!({}));
    assert!(admin.get("/api/audit").text.contains("job.retry"));

    // A retry that is already running does not stand in for a new one: it
    // may have passed a repository before the change that asks again.
    const SLOW: mer_core::ChannelId = mer_core::ChannelId([0, 0, 0, 0, 0, 0, 0, 2]);
    r.st.meta().write(|t| t.channel_ensure(&SLOW, 1)).unwrap();
    let running = olga.post("/api/bundles/retry", json!({ "channel": SLOW.to_hex() })).json["job"].as_u64().unwrap();
    for _ in 0..100 {
        if olga.get(&format!("/api/jobs/{running}")).json["state"] == "running" {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    let next = olga.post("/api/bundles/retry", json!({ "channel": SLOW.to_hex() }));
    assert_eq!(next.status, 200, "{}", next.text);
    assert_ne!(next.json["job"].as_u64(), Some(running));
    olga.post(&format!("/api/jobs/{running}/cancel"), json!({}));
}

#[test]
fn without_jobs_a_raised_quota_says_a_retry_is_needed() {
    let r = rig();
    let admin = Client::login(&r, "admin");
    stuck(&r.st, "tools", "quota_blocked");
    let tools = r.st.repo("tools").unwrap().id;
    r.st.meta().write(|t| t.repo_set_quota(tools, Some(10))).unwrap();
    let resp = admin.post("/api/repos/tools/settings", json!({ "quota_bytes": null }));
    assert_eq!(resp.json, json!({ "ok": true, "retry": "needed" }));
    assert_eq!(r.st.repo("tools").unwrap().quota_bytes, None, "the setting is saved all the same");
    let retry = admin.post("/api/bundles/retry", json!({ "channel": CHAN.to_hex() }));
    assert_eq!(retry.status, 409);
    assert!(retry.text.contains("--jobs"));
}

#[test]
fn bundles_sealed_here_and_bundles_partly_received_are_listed() {
    let r = rig();
    let vic = Client::login(&r, "vic");
    assert_eq!(vic.get("/api/bundles/sealed").json, json!([]));
    assert_eq!(vic.get("/api/bundles/receiving").json, json!([]));
    assert_eq!(vic.get("/api/jobs/forms").json["role"], Value::Null, "nothing sealed or received yet");
    // A vault as installed: no trust file yet, nothing imported, but a public address.
    r.app.set_client_address(ClientAddress { public_url: Some("https://vault.example:8443".into()), packages_port: None, own_certificate: None });
    assert_eq!(vic.get("/api/jobs/forms").json["role"], "vault");
    r.app.set_client_address(ClientAddress::default());

    // A collector's ledger: bundle 1 carries tools; its files are not on disk.
    let id = mer_core::BundleId([5; 32]);
    let tools = r.st.repo("tools").unwrap().id;
    r.st.meta()
        .write(|t| {
            t.channel_ensure(&CHAN, 1)?;
            t.bundle_insert(&CHAN, 1, &id, 1_700_000_000_000)?;
            let g = mer_core::SnapshotId::genesis();
            let ops = mer_core::Digest([1; 32]);
            t.step_insert(&CHAN, &mer_meta::StepRow { repo_id: tools, bundle_seq: 1, snapshot_seq: 1, prev_bundle_seq: 0, prev_root: g, root: g, ops, op_count: 2, added_bytes: 6 })?;
            t.channel_set_head(&CHAN, 1)
        })
        .unwrap();
    let sealed = vic.get("/api/bundles/sealed").json;
    assert_eq!(sealed[0]["seq"], 1);
    assert_eq!(sealed[0]["channel"], "0000000000000001");
    assert_eq!((sealed[0]["on_disk"].clone(), sealed[0]["bytes"].clone()), (json!(false), Value::Null));
    assert_eq!(sealed[0]["repos"], json!([{ "repo": "tools", "files": 2, "bytes": 6 }]));
    assert_eq!(vic.get("/api/jobs/forms").json["role"], "collector");

    // A vault's: bundle 2 is being received.
    r.st.meta().write(|t| t.bundle_import_set(&CHAN, 2, &mer_core::BundleId([6; 32]), "receiving", 1)).unwrap();
    let receiving = vic.get("/api/bundles/receiving").json;
    assert_eq!((receiving[0]["seq"].clone(), receiving[0]["segments_have"].clone()), (json!(2), Value::Null));
    assert_eq!(vic.get("/api/jobs/forms").json["role"], "vault");
    let _ = &r.app;
}

#[cfg(unix)]
#[test]
fn exports_are_of_a_sealed_bundle_and_say_its_channel() {
    let (r, _files) = jobs_rig();
    let (olga, vic) = (Client::login(&r, "olga"), Client::login(&r, "vic"));
    r.st.meta().write(|t| t.channel_ensure(&CHAN, 1).map(|_| ())).unwrap();
    assert_eq!(olga.post("/api/bundles/export", json!({ "seq": 3, "out": "usb/b3" })).status, 404, "nothing sealed");
    r.st.meta().write(|t| t.bundle_insert(&CHAN, 3, &mer_core::BundleId([5; 32]), 1)).unwrap();
    assert_eq!(olga.post("/api/bundles/export", json!({ "seq": 3, "out": "usb/b3", "channel": "00000000000000ff" })).status, 404);
    let job = olga.post("/api/bundles/export", json!({ "seq": 3, "out": "usb/b3", "channel": CHAN.to_hex() }));
    assert_eq!(job.status, 200, "{}", job.text);
    let log = wait_job(&vic, job.json["job"].as_u64().unwrap()).json["log"].as_str().unwrap().to_string();
    assert!(log.contains("export media --channel=0000000000000001 --seq=3 --out=/"), "{log}");
}

#[test]
fn garbage_collection_is_for_admins_and_audited() {
    let r = rig();
    let admin = Client::login(&r, "admin");
    let resp = admin.post("/api/maintenance/gc", json!({ "grace_hours": 0 }));
    assert_eq!(resp.status, 200, "{}", resp.text);
    assert!(resp.json["deleted"].is_u64());
    let audit = admin.get("/api/audit").json;
    let row = audit["rows"].as_array().unwrap().iter().find(|r| r["action"] == "maintenance.gc").expect("audited").clone();
    assert_eq!(row["actor"], "admin");
    assert!(row["detail"].as_str().unwrap().starts_with("grace 1 h"), "never less than an hour: {}", row["detail"]);
}

#[cfg(unix)]
#[test]
fn garbage_collection_is_a_job_where_jobs_run() {
    let (r, _files) = jobs_rig();
    let admin = Client::login(&r, "admin");
    let job = admin.post("/api/maintenance/gc", json!({ "grace_hours": 48 }));
    assert_eq!(job.status, 200, "{}", job.text);
    let done = wait_job(&admin, job.json["job"].as_u64().unwrap());
    assert_eq!(done.json["kind"], "gc");
    assert!(done.json["log"].as_str().unwrap().contains(" gc --grace-hours=48"));
}

#[test]
fn an_admin_sets_the_password_of_another_local_user() {
    let r = rig();
    let (admin, olga) = (Client::login(&r, "admin"), Client::login(&r, "olga"));
    let vic = Client::login(&r, "vic");
    assert_eq!(olga.post("/api/users/vic", json!({ "password": "a brand new password" })).status, 403);
    assert_eq!(admin.post("/api/users/vic", json!({ "password": "short" })).status, 400);
    assert_eq!(admin.post("/api/users/vic", json!({ "password": "a brand new password" })).status, 200);
    assert_eq!(vic.get("/api/me").status, 401, "their sessions end");
    assert_eq!(Client::new(&r).post("/api/login", json!({ "user": "vic", "password": "a brand new password" })).status, 200);
    // Your own goes through Change my password, which asks for the current one.
    assert_eq!(admin.post("/api/users/admin", json!({ "password": "a brand new password" })).status, 400);
    // Directory users have their password in the directory.
    r.st.meta().write(|t| t.user_create("dana", mer_auth::DIRECTORY_USER, "viewer", 0)).unwrap();
    let dana = admin.post("/api/users/dana", json!({ "password": "a brand new password" }));
    assert_eq!(dana.status, 400);
    assert!(dana.text.contains("directory"));
    let audit = admin.get("/api/audit").text;
    assert!(audit.contains("user.password"));
}

/// `mer run` on an empty data directory: the panel's first-run screen
/// creates the administrator with the token the server printed, once.
#[test]
fn the_setup_token_creates_the_first_administrator_once() {
    let dir = tempfile::tempdir().unwrap();
    let st = Arc::new(Storage::open(dir.path()).unwrap());
    let app = App::new(st.clone());
    let cfg = ServerConfig { listen: "127.0.0.1:0".into(), threads: 4, access_log: false, ..Default::default() };
    let server = HttpServer::start(app.clone(), cfg).unwrap();
    let r = Rig { _dir: dir, st, app: app.clone(), base: format!("http://{}", server.addr()), server: Some(server) };
    let anon = Client::new(&r);
    let setup = anon.get("/api/setup").json;
    assert_eq!((setup["needs_setup"].as_bool(), setup["setup_token"].as_bool()), (Some(true), Some(false)), "`mer serve` offers no token");

    let token = app.auth().new_setup_token();
    assert_eq!(anon.get("/api/setup").json["setup_token"], json!(true));
    let wrong = anon.post("/api/setup", json!({ "token": "0".repeat(32), "user": "root", "password": PW }));
    assert_eq!(wrong.status, 400, "{}", wrong.text);
    let made = anon.post("/api/setup", json!({ "token": token, "user": "root", "password": PW }));
    assert_eq!(made.status, 200, "{}", made.text);
    assert_eq!(made.json["role"], json!("admin"));
    let mut c = Client::new(&r);
    c.cookie = Some(made.set_cookie.expect("signed in").split(';').next().unwrap().to_string());
    assert_eq!(c.get("/api/me").json["user"], json!("root"));

    let after = anon.get("/api/setup").json;
    assert_eq!((after["needs_setup"].as_bool(), after["setup_token"].as_bool()), (Some(false), Some(false)));
    assert_eq!(anon.post("/api/setup", json!({ "token": token, "user": "eve", "password": PW })).status, 403, "used up");
    assert!(r.st.meta().read(|t| t.audit_list(10)).unwrap().iter().any(|a| a.detail.contains("setup token")));
}

/// Behind a trusted proxy, sign-in limits count each client it names, so
/// one client's wrong passwords do not lock out everybody else. From
/// anywhere else the header is ignored.
#[test]
fn sign_in_limits_count_the_client_a_trusted_proxy_names() {
    let r = rig();
    let proxied = HttpServer::start(
        r.app.clone(),
        ServerConfig {
            listen: "127.0.0.1:0".into(),
            threads: 2,
            access_log: false,
            trusted_proxies: vec![IpNet::parse("127.0.0.0/8").unwrap()],
            ..Default::default()
        },
    )
    .unwrap();
    let via = Client { base: format!("http://{}", proxied.addr()), cookie: None, csrf: None };
    let as_client = |c: &Client, ip: &str, password: &str| {
        c.send("POST", "/api/login", Some(json!({ "user": "admin", "password": password })), &[("X-Forwarded-For", ip)]).status
    };
    for _ in 0..5 {
        assert_eq!(as_client(&via, "192.0.2.1", "wrong"), 401);
    }
    assert_eq!(as_client(&via, "192.0.2.1", PW), 429, "that client is locked out");
    assert_eq!(as_client(&via, "192.0.2.2", PW), 200, "another one behind the same proxy is not");
    // Not a trusted proxy: the header is the client's own claim, ignored.
    let direct = Client::new(&r);
    for _ in 0..5 {
        assert_eq!(as_client(&direct, "192.0.2.3", "wrong"), 401);
    }
    assert_eq!(as_client(&direct, "192.0.2.4", PW), 429, "counted as 127.0.0.1, whatever it says");
    proxied.shutdown();
}

/// Connections that never finish a TLS handshake are closed after 2 s
/// while the server is short of connection slots (10 s otherwise).
#[test]
fn silent_tls_handshakes_are_cut_short_when_crowded() {
    use std::io::Read;
    use std::process::Command;
    if !Command::new("openssl").arg("version").output().is_ok_and(|o| o.status.success()) {
        eprintln!("skipped: needs openssl");
        return;
    }
    let r = rig();
    let dir = tempfile::tempdir().unwrap();
    let (cert, key) = (dir.path().join("cert.pem"), dir.path().join("key.pem"));
    let made = Command::new("openssl")
        .args(["req", "-x509", "-newkey", "ec", "-pkeyopt", "ec_paramgen_curve:P-256", "-nodes", "-days", "1", "-subj", "/CN=localhost"])
        .arg("-keyout").arg(&key).arg("-out").arg(&cert)
        .output()
        .unwrap();
    assert!(made.status.success(), "{}", String::from_utf8_lossy(&made.stderr));
    let server = HttpServer::start(
        r.app.clone(),
        ServerConfig {
            listen: "127.0.0.1:0".into(),
            threads: 2,
            access_log: false,
            max_connections: 20,
            max_connections_per_client: Some(20),
            tls: Some((std::fs::read(&cert).unwrap(), std::fs::read(&key).unwrap())),
            ..Default::default()
        },
    )
    .unwrap();
    let silent: Vec<std::net::TcpStream> = (0..19).map(|_| std::net::TcpStream::connect(server.addr()).unwrap()).collect();
    // Closed until the server has room again, after 2 s and not 10.
    std::thread::sleep(std::time::Duration::from_secs(3));
    let closed = silent
        .into_iter()
        .filter(|s| {
            s.set_nonblocking(true).unwrap();
            matches!((&*s).read(&mut [0u8; 16]), Ok(0)) || matches!((&*s).read(&mut [0u8; 16]), Err(e) if e.kind() != std::io::ErrorKind::WouldBlock)
        })
        .count();
    assert!((2..19).contains(&closed), "{closed} closed");
    server.shutdown();
}
