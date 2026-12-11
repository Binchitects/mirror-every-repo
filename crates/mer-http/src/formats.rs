//! Requests that package clients make which are not plain file paths.
//!
//! Most formats are served as the files of the snapshot. A few client
//! conventions need translating first; that translation lives here so the
//! snapshot stays a plain tree of files.
use crate::{header, percent_decode, App, Method, Reply, Request};
use mer_meta::Repo;
use mer_storage::Lookup;
use serde_json::json;
use std::io::Read;
use std::sync::atomic::Ordering;

pub(crate) enum Route {
    /// Serve the path as it was asked for.
    Unhandled,
    /// The answer is not a stored file; here it is.
    Done(Reply),
    /// Send the client to the canonical URL.
    Redirect(String),
    /// Serve `path` instead. If it is missing, record `wish` on the wishlist
    /// (`None`: a miss here is not a wish).
    Mapped { path: String, wish: Option<String> },
    /// As `Mapped`, but always the whole file, whatever `Range` asks: for
    /// indexes that change between snapshots, where a client appending a
    /// range to its old copy would end up with neither version.
    Whole { path: String, wish: Option<String> },
}

/// PEP 503 name normalisation: lower-case, runs of `-`, `_`, `.` become `-`.
fn pypi_name(name: &str) -> Option<String> {
    let ok = !name.is_empty()
        && name.len() <= 128
        && name.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'));
    if !ok {
        return None;
    }
    let mut out = String::new();
    let mut sep = false;
    for c in name.chars() {
        if matches!(c, '-' | '_' | '.') {
            sep = true;
        } else {
            if sep && !out.is_empty() {
                out.push('-');
            }
            sep = false;
            out.push(c.to_ascii_lowercase());
        }
    }
    (!out.is_empty()).then_some(out)
}

/// pip asks for `/simple/<project>/` and expects an HTML page of links.
fn pypi(repo: &Repo, path: &str) -> Route {
    if path == "simple" {
        return Route::Redirect(format!("/{}/simple/", repo.name));
    }
    let Some(rest) = path.strip_prefix("simple/") else { return Route::Unhandled };
    if rest.is_empty() {
        return Route::Mapped { path: "simple/index.html".into(), wish: None };
    }
    let (name, slash) = match rest.strip_suffix('/') {
        Some(n) => (n, true),
        None => (rest, false),
    };
    let Some(norm) = pypi_name(name) else { return Route::Unhandled };
    if !slash || norm != name {
        // Links on the page are relative, so the URL must end in a slash; and
        // "Foo_Bar" must lead to the same page as "foo-bar".
        return Route::Redirect(format!("/{}/simple/{norm}/", repo.name));
    }
    Route::Mapped { path: format!("simple/{norm}/index.html"), wish: Some(format!("simple/{norm}")) }
}

/// npm package names: an optional `@scope/`, then URL-safe characters.
fn npm_name(name: &str) -> bool {
    let part = |p: &str| {
        !p.is_empty()
            && !p.starts_with(['.', '_'])
            && p.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'~' | b'-'))
    };
    name.len() <= 214
        && match name.strip_prefix('@') {
            Some(rest) => rest.split_once('/').is_some_and(|(scope, pkg)| part(scope) && part(pkg)),
            None => part(name),
        }
}

/// The address the client used to reach this server, from its Host header.
fn own_base(req: &Request, tls: bool, repo: &Repo) -> Option<String> {
    let host = header(req, "Host")?.trim();
    let ok = !host.is_empty()
        && host.len() <= 255
        && host.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b':' | b'[' | b']'));
    ok.then(|| format!("{}://{host}/{}/", if tls { "https" } else { "http" }, repo.name))
}

const NPM_PLACEHOLDER: &str = "mer://base/";
/// What `mer_format_composer::BASE_PLACEHOLDER` writes into the metadata.
const COMPOSER_PLACEHOLDER: &str = "mer://base/";
const MAX_PACKUMENT: u64 = 512 << 20;

/// npm asks for `/<name>` (a JSON document listing versions) and then for
/// the tarball URLs that document names. Those URLs must be absolute, so the
/// stored document carries a placeholder that is replaced here with the
/// address the client used to reach this server.
fn npm(app: &App, req: &Request, tls: bool, repo: &Repo, raw: &str) -> Route {
    let not_found = || Route::Done(Reply::json(404, json!({ "error": "not found" })));
    let Some(path) = percent_decode(raw) else { return Route::Done(Reply::json(400, json!({ "error": "bad request" }))) };
    if path == "-/ping" {
        return Route::Done(Reply::json(200, json!({})));
    }
    if path.starts_with("-/") {
        return not_found(); // search, audit and similar registry services are not offered
    }
    if let Some((name, file)) = path.split_once("/-/") {
        let safe = npm_name(name)
            && file.ends_with(".tgz")
            && !file.starts_with('.')
            && file.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-' | b'+'));
        if !safe {
            return not_found();
        }
        let stored = format!("tarballs/{name}/{file}");
        return Route::Mapped { wish: Some(stored.clone()), path: stored };
    }
    if !npm_name(&path) {
        return not_found();
    }
    match app.st.lookup_published(&repo.name, &format!("packuments/{path}.json"), false) {
        Ok(Lookup::Found(entry)) => {
            let Some(base) = own_base(req, tls, repo) else {
                return Route::Done(Reply::json(400, json!({ "error": "a Host header is required" })));
            };
            let mut text = String::new();
            let read = app.st.open_blob(&entry.digest, None).map(|r| r.take(MAX_PACKUMENT).read_to_string(&mut text));
            if !matches!(read, Ok(Ok(_))) {
                eprintln!("ERROR: package document of {}/{path} cannot be read", repo.name);
                return Route::Done(Reply::json(500, json!({ "error": "internal error" })));
            }
            // The placeholder only ever appears inside JSON strings, and the
            // base was checked to contain nothing that needs escaping.
            let body = text.replace(NPM_PLACEHOLDER, &base);
            Route::Done(Reply::bytes(200, "application/json", body.into_bytes()))
        }
        Ok(Lookup::Miss) => {
            // A package that is not mirrored: exactly what the wishlist is for.
            app.metrics.misses.fetch_add(1, Ordering::Relaxed);
            app.wish(&repo.name, &path, req.remote_addr().map(|a| a.ip()));
            not_found()
        }
        Ok(Lookup::NotPublished) => not_found(),
        Err(_) => Route::Done(Reply::json(500, json!({ "error": "internal error" }))),
    }
}

// ----------------------------------------------------------------- nuget

fn nuget_id(id: &str) -> bool {
    let b = id.as_bytes();
    !b.is_empty()
        && b.len() <= 100
        && b.iter().all(|c| c.is_ascii_alphanumeric() || matches!(c, b'.' | b'_' | b'-'))
        && b[0].is_ascii_alphanumeric()
        && b[b.len() - 1].is_ascii_alphanumeric()
        && !id.contains("..")
}

/// A NuGet client starts at `/v3/index.json`, which tells it where packages
/// are. That address must be absolute, so the stored file carries a
/// placeholder that is replaced with the address the client used. Package
/// ids and versions are case-insensitive; the feed is stored lower-case.
fn nuget(app: &App, req: &Request, tls: bool, repo: &Repo, raw: &str) -> Route {
    let Some(path) = percent_decode(raw) else { return Route::Done(Reply::json(400, json!({ "error": "bad request" }))) };
    let path = path.to_ascii_lowercase();
    if path == "v3/index.json" {
        let Some(base) = own_base(req, tls, repo) else {
            return Route::Done(Reply::json(400, json!({ "error": "a Host header is required" })));
        };
        return match small_blob(app, repo, "v3/index.json") {
            Ok(Some(body)) => {
                let text = String::from_utf8_lossy(&body).replace(NPM_PLACEHOLDER, &base);
                Route::Done(Reply::bytes(200, "application/json", text.into_bytes()))
            }
            Ok(None) => Route::Done(Reply::json(404, json!({ "error": "not found" }))),
            Err(()) => Route::Done(Reply::json(500, json!({ "error": "internal error" }))),
        };
    }
    // Nothing else exists in a feed. Probes for services this vault does not
    // offer (search, metadata) and malformed names are refused, not wished for.
    let not_found = || Route::Done(Reply::json(404, json!({ "error": "not found" })));
    let Some(rest) = path.strip_prefix("flat/") else { return not_found() };
    let parts: Vec<&str> = rest.split('/').collect();
    match parts.as_slice() {
        // The version list of a package: asking for one that is not mirrored is a wish.
        [id, "index.json"] if nuget_id(id) => Route::Mapped { path: path.clone(), wish: Some((*id).to_string()) },
        [id, version, _file] if nuget_id(id) => Route::Mapped { path: path.clone(), wish: Some(format!("{id}/{version}")) },
        _ => not_found(),
    }
}

// ----------------------------------------------------------------- cargo

fn crate_name(name: &str) -> bool {
    let b = name.as_bytes();
    !b.is_empty() && b.len() <= 64 && b[0].is_ascii_alphanumeric() && b.iter().all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_'))
}

/// The index path Cargo asks for, if `path` is one: `1/a`, `2/ab`,
/// `3/a/abc`, `ab/cd/abcd`. Returns the crate name.
fn cargo_index_name(path: &str) -> Option<&str> {
    let parts: Vec<&str> = path.split('/').collect();
    let name = *parts.last()?;
    if !crate_name(name) || name.bytes().any(|b| b.is_ascii_uppercase()) {
        return None;
    }
    let ok = match (name.len(), parts.as_slice()) {
        (1, ["1", _]) | (2, ["2", _]) => true,
        (3, ["3", a, _]) => *a == &name[..1],
        (n, [a, b, _]) if n >= 4 => *a == &name[..2] && *b == &name[2..4],
        _ => false,
    };
    ok.then_some(name)
}

/// Cargo starts at `config.json`, which says where crate files are. That
/// address must be absolute, so the stored file carries a placeholder that is
/// replaced with the address the client used. For a private repository it
/// also tells Cargo to send its token with every request.
fn cargo(app: &App, req: &Request, tls: bool, repo: &Repo, raw: &str) -> Route {
    let not_found = || Route::Done(Reply::json(404, json!({ "errors": [{ "detail": "not found" }] })));
    let Some(path) = percent_decode(raw) else { return Route::Done(Reply::json(400, json!({ "error": "bad request" }))) };
    if path == "config.json" {
        let Some(base) = own_base(req, tls, repo) else {
            return Route::Done(Reply::json(400, json!({ "error": "a Host header is required" })));
        };
        return match small_blob(app, repo, "config.json") {
            Ok(Some(body)) => {
                let text = String::from_utf8_lossy(&body).replace(NPM_PLACEHOLDER, &base);
                let mut doc: serde_json::Value = serde_json::from_str(&text).unwrap_or_else(|_| json!({}));
                if repo.private {
                    doc["auth-required"] = json!(true);
                }
                Route::Done(Reply::bytes(200, "application/json", doc.to_string().into_bytes()))
            }
            Ok(None) => not_found(),
            Err(()) => Route::Done(Reply::json(500, json!({ "error": "internal error" }))),
        };
    }
    if let Some(rest) = path.strip_prefix("crates/") {
        // crates/<name>/<name>-<version>.crate
        return match rest.split_once('/') {
            Some((name, file)) if crate_name(name) && file.strip_prefix(name).and_then(|f| f.strip_prefix('-')).is_some_and(|v| v.ends_with(".crate") && !v.contains('/')) => {
                let version = &file[name.len() + 1..file.len() - ".crate".len()];
                Route::Mapped { path: path.clone(), wish: Some(format!("{name}@={version}")) }
            }
            _ => not_found(),
        };
    }
    match cargo_index_name(&path) {
        // Asking for a crate that is not mirrored is a wish.
        Some(name) => Route::Mapped { wish: Some(name.to_string()), path },
        None => not_found(),
    }
}

// -------------------------------------------------------------------- go

/// The module proxy protocol (`GOPROXY`) is plain files, which is how the
/// snapshot stores them. Only requests for modules count as wishes, named by
/// the module path as `go` spells it. The checksum database is not offered.
fn golang(app: &App, repo: &Repo, raw: &str) -> Route {
    let not_found = || Route::Done(Reply::text(404, "not found\n"));
    let Some(path) = percent_decode(raw) else { return Route::Done(Reply::text(400, "bad request\n")) };
    let module = |escaped: &str| go_unescape(escaped).filter(|m| go_module_path(m));
    // To find which module holds a package, go asks for every prefix of
    // its path. Prefixes that cannot be modules are not wishes.
    // A path inside a module that is mirrored is such a probe too.
    let inside_mirrored = |m: &str| {
        let parts: Vec<&str> = m.split('/').collect();
        (2..parts.len()).any(|n| matches!(app.st.lookup_published(&repo.name, &format!("{}/@v/list", go_escape(&parts[..n].join("/"))), false), Ok(Lookup::Found(_))))
    };
    let wish = |m: String, what: String| (go_could_be_module(&m) && !inside_mirrored(&m)).then_some(what);
    if let Some(escaped) = path.strip_suffix("/@latest") {
        return match module(escaped) {
            Some(m) => Route::Mapped { path: path.clone(), wish: wish(m.clone(), m) },
            None => not_found(),
        };
    }
    let Some((escaped, file)) = path.rsplit_once("/@v/") else { return not_found() };
    let Some(m) = module(escaped) else { return not_found() };
    if file == "list" {
        return Route::Mapped { path: path.clone(), wish: wish(m.clone(), m) };
    }
    let version = file.strip_suffix(".zip").or_else(|| file.strip_suffix(".mod")).or_else(|| file.strip_suffix(".info"));
    match version.and_then(go_unescape) {
        Some(v) if v.starts_with('v') && !v.contains('/') => Route::Mapped { path: path.clone(), wish: wish(m.clone(), format!("{m}@{v}")) },
        _ => not_found(),
    }
}

/// The proxy's case escaping: `Azure` -> `!azure`.
fn go_escape(s: &str) -> String {
    s.chars().flat_map(|c| if c.is_ascii_uppercase() { vec!['!', c.to_ascii_lowercase()] } else { vec![c] }).collect()
}

/// The proxy's case escaping undone: `!azure` -> `Azure`.
fn go_unescape(s: &str) -> Option<String> {
    let mut out = String::with_capacity(s.len());
    let mut bang = false;
    for c in s.chars() {
        match (bang, c) {
            (true, c) if c.is_ascii_lowercase() => {
                out.push(c.to_ascii_uppercase());
                bang = false;
            }
            (true, _) => return None,
            (false, '!') => bang = true,
            (false, c) if c.is_ascii_uppercase() => return None,
            (false, c) => out.push(c),
        }
    }
    (!bang).then_some(out)
}

/// A bare host is never a module, and on the big code hosts (and for
/// golang.org/x) a module is at least `host/owner/repo`.
fn go_could_be_module(path: &str) -> bool {
    let depth = path.split('/').count();
    let three = ["github.com", "gitlab.com", "bitbucket.org", "golang.org"];
    depth >= 2 && !(depth < 3 && three.contains(&path.split('/').next().unwrap_or("")))
}

fn go_module_path(path: &str) -> bool {
    !path.is_empty()
        && path.len() <= 512
        && path.split('/').all(|e| !e.is_empty() && !e.starts_with('.') && !e.ends_with('.') && e.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~')))
}

// ------------------------------------------------------------------ helm

/// A chart repository is `index.yaml` and the chart archives it names. Helm
/// looks a chart up in its local copy of the index, so a chart that is not
/// mirrored never reaches the vault; a missing archive is still a wish.
fn helm(raw: &str) -> Route {
    let not_found = || Route::Done(Reply::text(404, "not found\n"));
    let Some(path) = percent_decode(raw) else { return Route::Done(Reply::text(400, "bad request\n")) };
    if path == "index.yaml" {
        return Route::Mapped { path, wish: None };
    }
    match path.strip_prefix("charts/").and_then(|f| f.strip_suffix(".tgz")) {
        Some(stem) if !stem.is_empty() && !stem.starts_with('.') && stem.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_' | b'+')) => {
            Route::Mapped { wish: Some(stem.to_string()), path }
        }
        _ => not_found(),
    }
}

// ------------------------------------------------------------------- rpm

/// yum and dnf read `repodata/` and then the packages it names. Like apt,
/// they resolve against the metadata locally, so only a missing package file
/// (stale metadata) is a wish.
fn rpm(raw: &str) -> Route {
    let Some(path) = percent_decode(raw) else { return Route::Done(Reply::text(400, "bad request\n")) };
    if path.starts_with("repodata/") {
        return Route::Mapped { path, wish: None };
    }
    if path.ends_with(".rpm") && mer_core::validate_path(&path).is_ok() {
        let name = path.rsplit('/').next().unwrap_or("").trim_end_matches(".rpm").to_string();
        return Route::Mapped { path, wish: (!name.is_empty()).then_some(name) };
    }
    Route::Done(Reply::text(404, "not found\n"))
}

// ------------------------------------------------------------------- apk

/// apk reads `<repository>/<arch>/APKINDEX.tar.gz`, then the packages it
/// names, at `<repository>/<arch>/<name>-<version>.apk`. The index is
/// Alpine's own and lists packages that are not mirrored, so asking for a
/// missing package is a wish, named like the file: `jq-1.8.2-r0`.
fn apk(raw: &str) -> Route {
    let not_found = || Route::Done(Reply::text(404, "not found\n"));
    let Some(path) = percent_decode(raw) else { return Route::Done(Reply::text(400, "bad request\n")) };
    let parts: Vec<&str> = path.split('/').collect();
    let plain = |s: &str| !s.is_empty() && !s.starts_with('.') && s.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-' | b'+'));
    match parts.as_slice() {
        [repo, arch, "APKINDEX.tar.gz"] if plain(repo) && plain(arch) => Route::Mapped { path, wish: None },
        [repo, arch, file] if plain(repo) && plain(arch) && plain(file) && file.ends_with(".apk") => {
            let stem = file.trim_end_matches(".apk").to_string();
            Route::Mapped { path, wish: Some(stem) }
        }
        _ => not_found(),
    }
}

// -------------------------------------------------------------- composer

/// Composer reads `packages.json`, then `p2/<vendor>/<name>.json` for each
/// package it considers, then the archives those name. The metadata names
/// the vault's own archives through a placeholder replaced here with the
/// address the client used. A package that is not mirrored is a wish; its
/// branches (`~dev`) are not offered.
fn composer(app: &App, req: &Request, tls: bool, repo: &Repo, raw: &str) -> Route {
    let not_found = || Route::Done(Reply::json(404, json!({ "error": "not found" })));
    let Some(path) = percent_decode(raw) else { return Route::Done(Reply::json(400, json!({ "error": "bad request" }))) };
    let part = |s: &str| !s.is_empty() && s.len() <= 100 && !s.starts_with(['.', '-', '_']) && s.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'.' | b'_' | b'-'));
    let name = match path.as_str() {
        "packages.json" => None,
        p => match p.strip_prefix("p2/").and_then(|r| r.strip_suffix(".json")).and_then(|r| r.split_once('/')) {
            Some((v, n)) if part(v) && part(n) => Some(format!("{v}/{n}")),
            Some((v, n)) if part(v) && n.strip_suffix("~dev").is_some_and(part) => return not_found(),
            _ => {
                let ok = p.strip_prefix("dists/").is_some_and(|r| r.ends_with(".zip") && r.split('/').count() == 3 && r.split('/').all(|s| !s.is_empty() && !s.starts_with('.') && s.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))));
                return if ok { Route::Mapped { path, wish: None } } else { not_found() };
            }
        },
    };
    let stored = match &name {
        Some(n) => format!("p2/{n}.json"),
        None => "packages.json".to_string(),
    };
    match app.st.lookup_published(&repo.name, &stored, false) {
        Ok(Lookup::Found(entry)) => {
            let Some(base) = own_base(req, tls, repo) else {
                return Route::Done(Reply::json(400, json!({ "error": "a Host header is required" })));
            };
            let mut text = String::new();
            let read = app.st.open_blob(&entry.digest, None).map(|r| r.take(MAX_PACKUMENT).read_to_string(&mut text));
            if !matches!(read, Ok(Ok(_))) {
                return Route::Done(Reply::json(500, json!({ "error": "internal error" })));
            }
            let body = text.replace(COMPOSER_PLACEHOLDER, &base);
            Route::Done(Reply::bytes(200, "application/json", body.into_bytes()))
        }
        Ok(Lookup::Miss) => {
            if let Some(n) = &name {
                app.metrics.misses.fetch_add(1, Ordering::Relaxed);
                app.wish(&repo.name, n, req.remote_addr().map(|a| a.ip()));
            }
            not_found()
        }
        Ok(Lookup::NotPublished) => not_found(),
        Err(_) => Route::Done(Reply::json(500, json!({ "error": "internal error" }))),
    }
}

// ------------------------------------------------------------------- gem

/// `gem install` and Bundler read the compact index (`HEAD`/`GET versions`,
/// then `info/<gem>`), then `gems/<gem>-<version>.gem`; `gem install` also
/// reads `quick/Marshal.4.8/<gem>-<version>.gemspec.rz`. The index files are
/// the vault's own and change between snapshots, so they are always sent
/// whole: Bundler appends a range to its cached copy otherwise. Asking for
/// a gem that is not mirrored is a wish; the older Marshal indexes
/// (`specs.4.8.gz`) and the dependency API are not offered.
fn gem(raw: &str) -> Route {
    let not_found = || Route::Done(Reply::text(404, "not found\n"));
    let Some(path) = percent_decode(raw) else { return Route::Done(Reply::text(400, "bad request\n")) };
    let plain = |s: &str| !s.is_empty() && s.len() <= 200 && !s.starts_with(['.', '-']) && s.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'));
    if path == "versions" {
        return Route::Whole { path, wish: None };
    }
    if let Some(name) = path.strip_prefix("info/") {
        return if plain(name) { Route::Whole { wish: Some(name.to_string()), path } } else { not_found() };
    }
    if let Some(file) = path.strip_prefix("gems/").and_then(|f| f.strip_suffix(".gem")) {
        return if plain(file) { Route::Mapped { wish: Some(file.to_string()), path } } else { not_found() };
    }
    match path.strip_prefix("quick/Marshal.4.8/").and_then(|f| f.strip_suffix(".gemspec.rz")) {
        Some(file) if plain(file) => Route::Mapped { path, wish: None },
        _ => not_found(),
    }
}

// ----------------------------------------------------------------- maven

/// A Maven repository is plain files. A missing POM or artifact is a wish,
/// named `group:artifact:version`; checksums and metadata are not.
fn maven(raw: &str) -> Route {
    let Some(path) = percent_decode(raw) else { return Route::Done(Reply::text(400, "bad request\n")) };
    if mer_core::validate_path(&path).is_err() {
        return Route::Done(Reply::text(404, "not found\n"));
    }
    let file = path.rsplit('/').next().unwrap_or("");
    let bookkeeping = [".sha1", ".sha256", ".sha512", ".md5", ".asc"].iter().any(|e| file.ends_with(e)) || file.starts_with("maven-metadata");
    let parts: Vec<&str> = path.split('/').collect();
    let wish = (!bookkeeping && parts.len() >= 4).then(|| {
        let n = parts.len();
        format!("{}:{}:{}", parts[..n - 3].join("."), parts[n - 3], parts[n - 2])
    });
    Route::Mapped { path, wish }
}

// ------------------------------------------------------------ containers

const API_VERSION: (&str, &str) = ("Docker-Distribution-API-Version", "registry/2.0");
const MAX_MANIFEST: u64 = 4 << 20;

fn oci_error(status: u16, code: &str, message: &str) -> Reply {
    Reply::json(status, json!({ "errors": [{ "code": code, "message": message }] })).with(API_VERSION.0, API_VERSION.1)
}

fn oci_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 255
        && name.split('/').all(|part| {
            let b = part.as_bytes();
            !b.is_empty()
                && b[0].is_ascii_alphanumeric()
                && b[b.len() - 1].is_ascii_alphanumeric()
                && b.iter().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, b'.' | b'_' | b'-'))
        })
}

fn oci_tag(tag: &str) -> bool {
    let b = tag.as_bytes();
    !b.is_empty()
        && b.len() <= 128
        && (b[0].is_ascii_alphanumeric() || b[0] == b'_')
        && b.iter().all(|c| c.is_ascii_alphanumeric() || matches!(c, b'.' | b'_' | b'-'))
}

/// `sha256:<64 lower-case hex>` -> the hex part.
fn oci_digest(text: &str) -> Option<&str> {
    let hex = text.strip_prefix("sha256:")?;
    (hex.len() == 64 && hex.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))).then_some(hex)
}

fn small_blob(app: &App, repo: &Repo, path: &str) -> Result<Option<Vec<u8>>, ()> {
    match app.st.lookup_published(&repo.name, path, false) {
        Ok(Lookup::Found(entry)) => {
            let mut body = Vec::new();
            match app.st.open_blob(&entry.digest, None).map(|r| r.take(MAX_MANIFEST).read_to_end(&mut body)) {
                Ok(Ok(_)) => Ok(Some(body)),
                _ => Err(()),
            }
        }
        Ok(_) => Ok(None),
        Err(_) => Err(()),
    }
}

/// The registry API root, and the hand-over to normal serving for the rest.
pub(crate) fn oci_entry(app: &App, req: &Request, rest: &str, tls: bool) -> Reply {
    if rest.is_empty() && !matches!(req.method(), Method::Get | Method::Head) {
        return oci_error(405, "UNSUPPORTED", "method not allowed").with("Allow", "GET, HEAD");
    }
    if rest.is_empty() {
        // Clients ping here first and only learn at this point that
        // credentials are needed. If any image repository is private and the
        // client sent none, ask for them now.
        let needs_login = app.st.meta().read(|t| Ok(t.repo_list()?.iter().any(|r| r.format == "oci" && r.private))).unwrap_or(false);
        if needs_login && header(req, "Authorization").is_none() {
            return oci_error(401, "UNAUTHORIZED", "authentication required")
                .with("WWW-Authenticate", "Basic realm=\"mirror-every-repo\"");
        }
        return Reply::json(200, json!({})).with(API_VERSION.0, API_VERSION.1);
    }
    let mut reply = crate::packages::serve(app, req, rest, tls, true);
    reply.headers.push((API_VERSION.0, API_VERSION.1.to_string()));
    reply
}

/// `<name>/manifests/<tag or digest>`, `<name>/blobs/<digest>`, `<name>/tags/list`.
fn oci(app: &App, req: &Request, repo: &Repo, path: &str) -> Route {
    let unknown = |code: &str, what: &str| Route::Done(oci_error(404, code, what));
    let internal = || Route::Done(oci_error(500, "UNKNOWN", "internal error"));

    if let Some(name) = path.strip_suffix("/tags/list") {
        if !oci_name(name) {
            return unknown("NAME_INVALID", "invalid repository name");
        }
        let prefix = format!("tags/{name}/");
        return match app.st.list_published(&repo.name, &prefix, 10_000) {
            Ok(entries) => {
                let tags: Vec<&str> = entries.iter().filter_map(|e| e.path.strip_prefix(&prefix)).filter(|t| !t.contains('/')).collect();
                if tags.is_empty() {
                    unknown("NAME_UNKNOWN", "repository name not known to registry")
                } else {
                    Route::Done(Reply::json(200, json!({ "name": name, "tags": tags })))
                }
            }
            Err(_) => internal(),
        };
    }
    if let Some((name, digest)) = path.rsplit_once("/blobs/") {
        return match (oci_name(name), oci_digest(digest)) {
            // Layers are plain files of the snapshot: range requests and
            // conditional requests work as for any other file.
            (true, Some(hex)) => Route::Mapped { path: format!("blobs/sha256/{hex}"), wish: None },
            _ => unknown("BLOB_UNKNOWN", "blob unknown to registry"),
        };
    }
    let Some((name, reference)) = path.rsplit_once("/manifests/") else {
        return unknown("UNSUPPORTED", "not a registry API path");
    };
    if !oci_name(name) {
        return unknown("NAME_INVALID", "invalid repository name");
    }
    // A tag is a small file holding the digest it points at.
    let hex = match oci_digest(reference) {
        Some(hex) => hex.to_string(),
        None if oci_tag(reference) => match small_blob(app, repo, &format!("tags/{name}/{reference}")) {
            Ok(Some(body)) => match std::str::from_utf8(&body).ok().map(str::trim).and_then(oci_digest) {
                Some(hex) => hex.to_string(),
                None => return internal(),
            },
            Ok(None) => {
                // An image or tag that is not mirrored: a wish.
                app.metrics.misses.fetch_add(1, Ordering::Relaxed);
                app.wish(&repo.name, &format!("images/{name}:{reference}"), req.remote_addr().map(|a| a.ip()));
                return unknown("MANIFEST_UNKNOWN", "manifest unknown");
            }
            Err(()) => return internal(),
        },
        None => return unknown("MANIFEST_INVALID", "invalid reference"),
    };
    match small_blob(app, repo, &format!("manifests/{name}/sha256/{hex}")) {
        Ok(Some(body)) => {
            // The media type is part of the manifest; older ones leave it out.
            let doc: serde_json::Value = serde_json::from_slice(&body).unwrap_or(serde_json::Value::Null);
            let media_type = doc["mediaType"].as_str().filter(|m| m.is_ascii() && !m.contains(['\r', '\n'])).map(str::to_string).unwrap_or_else(|| {
                if doc["manifests"].is_array() { "application/vnd.oci.image.index.v1+json" } else { "application/vnd.oci.image.manifest.v1+json" }.to_string()
            });
            Route::Done(
                Reply::bytes(200, &media_type, body)
                    .with("Docker-Content-Digest", format!("sha256:{hex}"))
                    .with("ETag", format!("\"sha256:{hex}\"")),
            )
        }
        Ok(None) => unknown("MANIFEST_UNKNOWN", "manifest unknown"),
        Err(()) => internal(),
    }
}

/// A format handler sees the method and the query string (`req.query()`),
/// but no body: `body_cap` keeps none outside the panel's API, so
/// `req.body` is always empty here (a body sent is read and dropped).
/// Requests other than GET and HEAD go to `send`.
pub(crate) fn route(app: &App, req: &Request, tls: bool, repo: &Repo, path: &str) -> Route {
    if !matches!(req.method(), Method::Get | Method::Head) {
        return send(app, req, repo, path);
    }
    match repo.format.as_str() {
        "pypi" => pypi(repo, path),
        "npm" => npm(app, req, tls, repo, path),
        "oci" => oci(app, req, repo, path),
        "nuget" => nuget(app, req, tls, repo, path),
        "cargo" => cargo(app, req, tls, repo, path),
        "go" => golang(app, repo, path),
        "helm" => helm(path),
        "rpm" => rpm(path),
        "apk" => apk(path),
        "gem" => gem(path),
        "composer" => composer(app, req, tls, repo, path),
        "maven" => maven(path),
        _ => Route::Unhandled,
    }
}

/// Requests that send something (a search or an audit by POST, for
/// example). No format takes one yet: every such request is a 405.
fn send(_app: &App, _req: &Request, _repo: &Repo, _path: &str) -> Route {
    Route::Unhandled
}
