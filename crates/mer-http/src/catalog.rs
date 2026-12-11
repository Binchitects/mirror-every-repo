//! Reading stored paths as packages, for the panel.
//!
//! Each format keeps its files under a layout of its own. This module knows
//! those layouts well enough to say "this file is version 1.2.3 of package
//! foo", so the panel can list packages instead of paths, summarise a
//! snapshot by package, and say what to add on the collector for a wish.

use std::collections::{BTreeMap, BTreeSet};

/// (package, version) of a stored file. `None` for index files, signatures
/// and anything else that is not itself a package.
pub(crate) fn package_of(format: &str, path: &str) -> Option<(String, String)> {
    let own = |name: &str, version: &str| (!name.is_empty() && !version.is_empty()).then(|| (name.to_string(), version.to_string()));
    match format {
        "apt" => {
            // pool/main/c/curl/curl_8.5.0-2_amd64.deb
            let file = path.strip_prefix("pool/")?.rsplit('/').next()?;
            let stem = file.strip_suffix(".deb").or_else(|| file.strip_suffix(".udeb"))?;
            let mut parts = stem.split('_');
            let (name, version) = (parts.next()?, parts.next()?);
            own(name, &version.replace("%3a", ":").replace("%3A", ":"))
        }
        "pypi" => {
            // packages/requests/requests-2.32.3-py3-none-any.whl, .../requests-2.32.3.tar.gz
            let (name, file) = path.strip_prefix("packages/")?.split_once('/')?;
            if let Some(stem) = file.strip_suffix(".whl") {
                return own(name, stem.split('-').nth(1)?);
            }
            let stem = [".tar.gz", ".zip", ".tar.bz2", ".tgz"].iter().find_map(|ext| file.strip_suffix(ext))?;
            own(name, stem.rsplit_once('-')?.1)
        }
        "npm" => {
            // tarballs/express/express-4.19.2.tgz, tarballs/@types/node/node-20.1.0.tgz
            let (name, file) = path.strip_prefix("tarballs/")?.rsplit_once('/')?;
            let base = name.rsplit('/').next()?;
            own(name, file.strip_suffix(".tgz")?.strip_prefix(base)?.strip_prefix('-')?)
        }
        "nuget" => {
            // flat/serilog/4.0.0/serilog.4.0.0.nupkg
            let mut parts = path.strip_prefix("flat/")?.split('/');
            let (id, version, file) = (parts.next()?, parts.next()?, parts.next()?);
            file.ends_with(".nupkg").then(|| own(id, version)).flatten()
        }
        "oci" => {
            // tags/library/alpine/3.20
            let (name, tag) = path.strip_prefix("tags/")?.rsplit_once('/')?;
            own(name, tag)
        }
        "helm" => {
            // charts/cert-manager-v1.16.5.tgz, charts/ingress-nginx-4.15.1.tgz: the version
            // starts at the first "-" followed by "<digits>." or "v<digits>.".
            let stem = path.strip_prefix("charts/")?.strip_suffix(".tgz")?;
            let looks_like_version = |r: &str| {
                let r = r.strip_prefix('v').unwrap_or(r);
                let digits = r.bytes().take_while(u8::is_ascii_digit).count();
                digits > 0 && r[digits..].starts_with('.')
            };
            let at = stem.char_indices().find(|&(i, c)| c == '-' && looks_like_version(&stem[i + 1..])).map(|(i, _)| i)?;
            own(&stem[..at], &stem[at + 1..])
        }
        "composer" => {
            // dists/monolog/monolog/3.9.0.0-1f5f55bb4a9a.zip: the version, then
            // the start of the commit it was made from.
            let rest = path.strip_prefix("dists/")?.strip_suffix(".zip")?;
            let (vendor, rest) = rest.split_once('/')?;
            let (name, file) = rest.split_once('/')?;
            let version = match file.rsplit_once('-') {
                Some((v, r)) if r.len() == 12 && r.bytes().all(|b| b.is_ascii_alphanumeric()) => v,
                _ => file,
            };
            own(&format!("{vendor}/{name}"), version)
        }
        "gem" => {
            // gems/nokogiri-1.19.7-x86_64-linux-gnu.gem, gems/http-2-1.0.0.gem:
            // the version starts at the first "-<digit>" after which a version
            // (and a platform, which starts with a letter) follows.
            let stem = path.strip_prefix("gems/")?.strip_suffix(".gem")?;
            gem_split(stem).map(|(n, v)| (n.to_string(), v.to_string()))
        }
        "apk" => {
            // main/x86_64/curl-8.23.0-r0.apk: the version is the last two
            // hyphenated parts (8.23.0 and r0).
            let stem = path.rsplit('/').next()?.strip_suffix(".apk")?;
            let (rest, release) = stem.rsplit_once('-')?;
            let (name, version) = rest.rsplit_once('-')?;
            release.starts_with('r').then(|| own(name, &format!("{version}-{release}"))).flatten()
        }
        "rpm" => {
            // Packages/c/curl-7.76.1-29.el9_4.x86_64.rpm: name-version-release.arch
            let stem = path.rsplit('/').next()?.strip_suffix(".rpm")?;
            let (nvr, _arch) = stem.rsplit_once('.')?;
            let (nv, release) = nvr.rsplit_once('-')?;
            let (name, version) = nv.rsplit_once('-')?;
            own(name, &format!("{version}-{release}"))
        }
        "maven" => {
            // com/google/guava/guava/33.3.1-jre/guava-33.3.1-jre.pom, ...-sources.jar:
            // every file of a version but checksums, signatures and metadata.
            let parts: Vec<&str> = path.split('/').collect();
            let n = parts.len();
            if n < 4 {
                return None;
            }
            let (artifact, version, file) = (parts[n - 3], parts[n - 2], parts[n - 1]);
            let bookkeeping = [".sha1", ".sha256", ".sha512", ".md5", ".asc"].iter().any(|e| file.ends_with(e));
            if bookkeeping || !file.starts_with(&format!("{artifact}-{version}")) {
                return None;
            }
            own(&format!("{}:{artifact}", parts[..n - 3].join(".")), version)
        }
        "cargo" => {
            // crates/serde/serde-1.0.200.crate
            let (name, file) = path.strip_prefix("crates/")?.split_once('/')?;
            own(name, file.strip_suffix(".crate")?.strip_prefix(name)?.strip_prefix('-')?)
        }
        "go" => {
            // github.com/!azure/sdk/@v/v1.2.3.zip
            let (module, file) = path.split_once("/@v/")?;
            own(&go_unescape(module), &go_unescape(file.strip_suffix(".zip")?))
        }
        _ => None,
    }
}

/// `name-version[-platform]` into the gem name and `version[-platform]`.
///
/// Gem names may hold "-<digit>" (`http-2`), versions may hold hyphens
/// (`1.0.0-beta.1`) and platforms dots (`universal-java-1.8`), so each
/// place a version could start is ranked: best a version and a platform
/// that starts with a known CPU or platform word, then a plain version,
/// then a version with hyphens. The earliest of the best kind wins.
fn gem_split(stem: &str) -> Option<(&str, &str)> {
    let b = stem.as_bytes();
    let version_like = |v: &str| !v.is_empty() && v.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'.') && !v.ends_with('.') && !v.contains("..");
    let mut best: Option<(u8, usize)> = None;
    for i in 2..b.len() {
        if b[i - 1] != b'-' || !b[i].is_ascii_digit() {
            continue;
        }
        let rest = &stem[i..];
        let rank = match rest.split_once('-') {
            None if version_like(rest) => 2,
            Some((v, platform)) if version_like(v) && known_platform(platform) => 3,
            Some(_) if rest.split('-').all(|p| !p.is_empty() && p.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'.')) => 1,
            _ => 0,
        };
        if rank > 0 && best.is_none_or(|(r, _)| rank > r) {
            best = Some((rank, i));
        }
    }
    best.map(|(_, i)| (&stem[..i - 1], &stem[i..]))
}

/// Whether a platform starts as RubyGems platforms do: a CPU (`x86_64`,
/// `arm64`, `universal`) or a platform of its own (`java`, `mswin32`).
fn known_platform(p: &str) -> bool {
    let first = p.split(['-', '.']).next().unwrap_or("");
    const WORDS: &[&str] = &[
        "x86", "x86_64", "x64", "amd64", "i386", "i486", "i586", "i686", "arm", "arm64", "aarch64", "universal", "sparc", "sparcv9", "powerpc", "ppc",
        "ppc64", "ppc64le", "s390", "s390x", "riscv64", "loongarch64", "java", "jruby", "dalvik", "dotnet", "mswin32", "mswin64", "mingw32", "cygwin",
    ];
    WORDS.contains(&first) || first.starts_with("armv") || first.starts_with("mips")
}

fn go_unescape(s: &str) -> String {
    let mut out = String::new();
    let mut bang = false;
    for c in s.chars() {
        match (bang, c) {
            (false, '!') => bang = true,
            (true, c) => {
                out.push(c.to_ascii_uppercase());
                bang = false;
            }
            (false, c) => out.push(c),
        }
    }
    out
}

/// What to add to the sync command on the collector so that a wish is
/// fulfilled. `None` where the wish is a plain file.
pub(crate) fn wish_hint(format: &str, wish: &str) -> Option<String> {
    // The same names as the fields of the panel's source form.
    let add = |field: &str, value: &str| Some(format!("--{field}={value}"));
    match format {
        "pypi" => add("requirement", wish.strip_prefix("simple/")?),
        "npm" => match wish.strip_prefix("tarballs/") {
            Some(t) => package_of("npm", &format!("tarballs/{t}")).and_then(|(n, v)| add("package", &format!("{n}@{v}"))),
            None => add("package", wish),
        },
        "nuget" => match wish.split_once('/') {
            Some((id, version)) => add("package", &format!("{id}@{version}")),
            None => add("package", wish),
        },
        "oci" => add("image", wish.strip_prefix("images/")?),
        // A wish is the stem of the missing archive: cert-manager-v1.16.1.
        "helm" => package_of("helm", &format!("charts/{wish}.tgz")).and_then(|(n, v)| add("chart", &format!("{n}@{v}"))),
        // serde, or serde@=1.0.200 for a missing archive.
        "cargo" => add("crate", wish),
        "go" => add("module", wish),
        // group:artifact:version
        "maven" => add("artifact", wish),
        // The file name of a missing package: curl-7.76.1-29.el9_4.x86_64
        "rpm" => package_of("rpm", &format!("{wish}.rpm")).and_then(|(n, _)| add("package", &n)),
        // A package asked for by name: monolog/monolog
        "composer" => add("package", wish),
        // A gem asked for by name (info/<gem>) or as a file (<gem>-<version>).
        "gem" => match gem_split(wish) {
            Some((n, v)) => add("gem", &format!("{n}@{}", v.split('-').next().unwrap_or(v))),
            None => add("gem", wish),
        },
        // The file name of a missing package: jq-1.8.2-r0
        "apk" => package_of("apk", &format!("x/x/{wish}.apk")).and_then(|(n, _)| add("package", &n)),
        "apt" => package_of("apt", wish).and_then(|(n, _)| add("package", &n)),
        _ => None,
    }
}

/// The suites of an apt snapshot and the components of each, as a client
/// names them in sources.list: from `dists/<suite>/<component>/binary-<arch>/`.
/// A suite is what has a `Release` or `InRelease` (it may contain a `/`);
/// components come with `main` first, then by name.
pub(crate) fn apt_suites<'a>(paths: impl Iterator<Item = &'a str> + Clone) -> Vec<(String, Vec<String>)> {
    let releases: BTreeSet<&str> = paths
        .clone()
        .filter_map(|p| p.strip_prefix("dists/"))
        .filter_map(|p| p.strip_suffix("/InRelease").or_else(|| p.strip_suffix("/Release")))
        .collect();
    let mut suites: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for path in paths {
        let Some(rest) = path.strip_prefix("dists/") else { continue };
        let segments: Vec<&str> = rest.split('/').collect();
        let Some(bin) = segments.iter().position(|s| s.starts_with("binary-")) else { continue };
        if bin < 2 {
            continue;
        }
        // The longest prefix that is a suite with a Release; else one segment.
        let split = (1..bin).rev().find(|&n| releases.contains(segments[..n].join("/").as_str())).unwrap_or(1);
        suites.entry(segments[..split].join("/")).or_default().insert(segments[split..bin].join("/"));
    }
    suites
        .into_iter()
        .map(|(suite, comps)| {
            let mut comps: Vec<String> = comps.into_iter().collect();
            comps.sort_by_key(|c| (c != "main", c.clone()));
            (suite, comps)
        })
        .collect()
}

/// The repositories of an apk snapshot, as a client lists them in
/// /etc/apk/repositories: the `<dir>` of each `<dir>/<arch>/APKINDEX.tar.gz`.
pub(crate) fn apk_dirs<'a>(paths: impl Iterator<Item = &'a str>) -> Vec<String> {
    let dirs: BTreeSet<&str> = paths
        .filter_map(|p| p.strip_suffix("/APKINDEX.tar.gz"))
        .filter_map(|p| p.rsplit_once('/').map(|(dir, _arch)| dir))
        .filter(|d| !d.is_empty())
        .collect();
    let mut dirs: Vec<String> = dirs.into_iter().map(str::to_string).collect();
    dirs.sort_by_key(|d| (d != "main", d.clone()));
    dirs
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stored_paths_are_read_as_packages() {
        let cases = [
            ("apt", "pool/main/c/curl/curl_8.5.0-2_amd64.deb", Some(("curl", "8.5.0-2"))),
            ("apt", "pool/main/g/git/git_1%3a2.39.5-0+deb12u2_amd64.deb", Some(("git", "1:2.39.5-0+deb12u2"))),
            ("apt", "dists/bookworm/InRelease", None),
            ("pypi", "packages/requests/requests-2.32.3-py3-none-any.whl", Some(("requests", "2.32.3"))),
            ("pypi", "packages/charset-normalizer/charset_normalizer-3.4.0.tar.gz", Some(("charset-normalizer", "3.4.0"))),
            ("pypi", "packages/requests/requests-2.32.3-py3-none-any.whl.metadata", None),
            ("pypi", "simple/requests/index.html", None),
            ("npm", "tarballs/express/express-4.19.2.tgz", Some(("express", "4.19.2"))),
            ("npm", "tarballs/@types/node/node-20.1.0.tgz", Some(("@types/node", "20.1.0"))),
            ("npm", "tarballs/left-pad/left-pad-1.3.0-beta.1.tgz", Some(("left-pad", "1.3.0-beta.1"))),
            ("npm", "packuments/express.json", None),
            ("nuget", "flat/serilog/4.0.0/serilog.4.0.0.nupkg", Some(("serilog", "4.0.0"))),
            ("nuget", "flat/serilog/index.json", None),
            ("oci", "tags/library/alpine/3.20", Some(("library/alpine", "3.20"))),
            ("oci", "blobs/sha256/abcd", None),
            ("helm", "charts/cert-manager-v1.16.5.tgz", Some(("cert-manager", "v1.16.5"))),
            ("helm", "charts/my-chart-2-1.0.0.tgz", Some(("my-chart-2", "1.0.0"))),
            ("helm", "charts/ingress-nginx-4.15.1.tgz", Some(("ingress-nginx", "4.15.1"))),
            ("helm", "index.yaml", None),
            ("cargo", "crates/serde_json/serde_json-1.0.140.crate", Some(("serde_json", "1.0.140"))),
            ("cargo", "index/se/rd/serde", None),
            ("go", "github.com/!azure/sdk/@v/v1.2.3.zip", Some(("github.com/Azure/sdk", "v1.2.3"))),
            ("go", "github.com/gin-gonic/gin/@v/v1.10.0.mod", None),
            ("rpm", "Packages/c/curl-7.76.1-29.el9_4.x86_64.rpm", Some(("curl", "7.76.1-29.el9_4"))),
            ("rpm", "Packages/g/glibc-gconv-extra-2.34-100.el9.x86_64.rpm", Some(("glibc-gconv-extra", "2.34-100.el9"))),
            ("rpm", "repodata/repomd.xml", None),
            ("apk", "main/x86_64/curl-8.23.0-r0.apk", Some(("curl", "8.23.0-r0"))),
            ("apk", "community/x86_64/py3-pip-25.1-r0.apk", Some(("py3-pip", "25.1-r0"))),
            ("apk", "main/x86_64/lua5.4-5.4.8-r0.apk", Some(("lua5.4", "5.4.8-r0"))),
            ("apk", "main/x86_64/APKINDEX.tar.gz", None),
            ("gem", "gems/rack-3.2.9.gem", Some(("rack", "3.2.9"))),
            ("composer", "dists/monolog/monolog/3.9.0.0-1f5f55bb4a9a.zip", Some(("monolog/monolog", "3.9.0.0"))),
            ("composer", "dists/acme/lib/1.0.0.0-beta1-abcdef012345.zip", Some(("acme/lib", "1.0.0.0-beta1"))),
            ("composer", "p2/monolog/monolog.json", None),
            ("composer", "packages.json", None),
            ("gem", "gems/nokogiri-1.19.7-x86_64-linux-gnu.gem", Some(("nokogiri", "1.19.7-x86_64-linux-gnu"))),
            ("gem", "gems/http-2-1.0.0.gem", Some(("http-2", "1.0.0"))),
            ("gem", "info/rack", None),
            ("gem", "versions", None),
            ("gem", "quick/Marshal.4.8/rack-3.2.9.gemspec.rz", None),
            ("maven", "com/google/guava/guava/33.3.1-jre/guava-33.3.1-jre.pom", Some(("com.google.guava:guava", "33.3.1-jre"))),
            ("maven", "com/google/guava/guava/33.3.1-jre/guava-33.3.1-jre.jar", Some(("com.google.guava:guava", "33.3.1-jre"))),
            ("maven", "com/google/guava/guava/33.3.1-jre/guava-33.3.1-jre.jar.sha1", None),
            ("maven", "com/google/guava/guava/maven-metadata.xml", None),
            ("raw", "tools/a.txt", None),
        ];
        for (format, path, want) in cases {
            assert_eq!(package_of(format, path), want.map(|(n, v)| (n.to_string(), v.to_string())), "{format} {path}");
        }
    }

    #[test]
    fn wishes_are_turned_into_what_to_add_on_the_collector() {
        let cases = [
            ("pypi", "simple/flask", Some("--requirement=flask")),
            ("npm", "left-pad", Some("--package=left-pad")),
            ("npm", "tarballs/left-pad/left-pad-1.3.0.tgz", Some("--package=left-pad@1.3.0")),
            ("nuget", "dapper", Some("--package=dapper")),
            ("nuget", "dapper/2.1.35", Some("--package=dapper@2.1.35")),
            ("oci", "images/library/busybox:latest", Some("--image=library/busybox:latest")),
            ("helm", "cert-manager-v1.12.0", Some("--chart=cert-manager@v1.12.0")),
            ("cargo", "rand", Some("--crate=rand")),
            ("cargo", "rand@=0.8.5", Some("--crate=rand@=0.8.5")),
            ("go", "github.com/google/uuid", Some("--module=github.com/google/uuid")),
            ("go", "github.com/google/uuid@v1.6.0", Some("--module=github.com/google/uuid@v1.6.0")),
            ("maven", "org.slf4j:slf4j-api:2.0.16", Some("--artifact=org.slf4j:slf4j-api:2.0.16")),
            ("rpm", "htop-3.3.0-1.el9.x86_64", Some("--package=htop")),
            ("apk", "jq-1.8.2-r0", Some("--package=jq")),
            ("gem", "sinatra", Some("--gem=sinatra")),
            ("composer", "symfony/console", Some("--package=symfony/console")),
            ("gem", "nokogiri-1.19.7-x86_64-linux-gnu", Some("--gem=nokogiri@1.19.7")),
            ("apk", "py3-pip-25.1-r0", Some("--package=py3-pip")),
            ("apt", "pool/main/h/htop/htop_3.2.2-2_amd64.deb", Some("--package=htop")),
            ("raw", "tools/missing.tgz", None),
        ];
        for (format, wish, want) in cases {
            assert_eq!(wish_hint(format, wish).as_deref(), want, "{format} {wish}");
        }
    }
}

#[cfg(test)]
mod gem_names {
    use super::*;

    /// Real gem names, versions and platforms (tests/names.txt of the gem
    /// format, from rubygems.org) survive the trip through their file names.
    #[test]
    fn real_gems_are_read_back_from_their_file_names() {
        let text = std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/../mer-format-gem/tests/names.txt")).unwrap();
        let mut wrong = Vec::new();
        for line in text.lines() {
            let (name, full) = line.split_once(' ').unwrap();
            let path = format!("gems/{name}-{full}.gem");
            if package_of("gem", &path) != Some((name.to_string(), full.to_string())) {
                wrong.push(format!("{path}: {:?}", package_of("gem", &path)));
            }
        }
        // A version whose hyphenated part reads as a version of its own
        // (pico_phone 0.9.0.pre.ca1-4d668159) cannot be told from a name; one does.
        assert!(wrong.len() <= 1, "{} of {} wrong:\n{}", wrong.len(), text.lines().count(), wrong.join("\n"));
    }
}

#[cfg(test)]
mod apk_names {
    use super::*;

    /// Every name and version in a real Alpine index survives the trip
    /// through its file name, as a stored path and as a wish.
    #[test]
    fn real_alpine_packages_are_read_back_from_their_file_names() {
        let raw = std::fs::read(concat!(env!("CARGO_MANIFEST_DIR"), "/../mer-format-apk/tests/oracle/APKINDEX.gz")).unwrap();
        let mut text = String::new();
        std::io::Read::read_to_string(&mut flate2::read::GzDecoder::new(&raw[..]), &mut text).unwrap();
        let mut n = 0;
        for block in text.split("\n\n").filter(|b| !b.trim().is_empty()) {
            let field = |k: &str| block.lines().find_map(|l| l.strip_prefix(k)).unwrap().to_string();
            let (name, version) = (field("P:"), field("V:"));
            let stem = format!("{name}-{version}");
            assert_eq!(package_of("apk", &format!("main/x86_64/{stem}.apk")), Some((name.clone(), version.clone())), "{stem}");
            assert_eq!(wish_hint("apk", &stem), Some(format!("--package={name}")), "{stem}");
            n += 1;
        }
        assert!(n > 600, "{n}");
    }
}

#[cfg(test)]
mod client_layout {
    use super::*;

    #[test]
    fn apt_suites_and_components_come_from_the_index_paths() {
        let paths = [
            "dists/trixie/InRelease",
            "dists/trixie/Release",
            "dists/trixie/non-free/binary-amd64/Packages.gz",
            "dists/trixie/main/binary-amd64/Packages",
            "dists/trixie/main/binary-arm64/by-hash/SHA256/ab12",
            "dists/trixie/contrib/binary-amd64/Packages.gz",
            "dists/trixie-updates/InRelease",
            "dists/trixie-updates/main/binary-amd64/Packages.gz",
            // A suite with a slash in its name, as old security suites had.
            "dists/buster/updates/Release",
            "dists/buster/updates/main/binary-amd64/Packages.gz",
            "pool/main/h/hello/hello_2.10-3_amd64.deb",
            "keys/site.asc",
            "evidence/trixie/InRelease",
        ];
        let suites = apt_suites(paths.iter().copied());
        let want = |s: &str, c: &[&str]| (s.to_string(), c.iter().map(|c| c.to_string()).collect::<Vec<_>>());
        assert_eq!(
            suites,
            vec![want("buster/updates", &["main"]), want("trixie", &["main", "contrib", "non-free"]), want("trixie-updates", &["main"])]
        );
        assert!(apt_suites(["pool/main/h/hello/hello_2.10-3_amd64.deb"].iter().copied()).is_empty());
    }

    #[test]
    fn apk_repositories_are_the_directories_with_an_index() {
        let paths = [
            "community/x86_64/APKINDEX.tar.gz",
            "community/x86_64/fzf-0.60.0-r1.apk",
            "main/aarch64/APKINDEX.tar.gz",
            "main/x86_64/APKINDEX.tar.gz",
            "testing/x86_64/foo-1-r0.apk",
        ];
        assert_eq!(apk_dirs(paths.iter().copied()), ["main", "community"]);
        assert_eq!(apk_dirs(["community/x86_64/APKINDEX.tar.gz"].iter().copied()), ["community"]);
    }
}
