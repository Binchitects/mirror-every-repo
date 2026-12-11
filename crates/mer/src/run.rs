//! `mer run`: start a collector or a vault in one step, from an empty data
//! directory if need be. The container image runs this; the role and
//! everything else come from flags or `MER_*` variables, and whatever is
//! missing is made under the data directory:
//!
//! - the database;
//! - collector: the bundle signing key and the apt site key, whose public
//!   parts are printed for the vault and for apt clients (only while no
//!   bundle was sealed and no apt repository exists: later, a new key
//!   would break vaults and clients, so a missing one stops the start);
//! - vault: the trust file, from `MER_TRUST_KEYS` or a mounted file;
//! - a self-signed TLS certificate, unless one is given or plain HTTP is
//!   asked for (behind a TLS proxy);
//! - the first administrator, from a password file, or else a one-time
//!   setup token printed to the log for the panel's first-run screen.
//!
//! The role is written to <data>/role on the first start, and a later start
//! as the other role is refused. Then it serves the packages and the panel
//! on two ports, with jobs.
use crate::{open, read_tls, ClientArgs, LdapArgs, ServeOpts};
use anyhow::{anyhow, bail, Context, Result};
use mer_core::PubKey;
use mer_crypto::{KeyPair, TrustStore};
use mer_http::SiteRole;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::time::Duration;

#[derive(clap::Args)]
pub(crate) struct RunArgs {
    /// `collector` (internet side: syncs, seals, exports) or `vault`
    /// (inside the air gap: imports, publishes, serves).
    #[arg(long, env = "MER_ROLE", value_parser = SiteRole::parse)]
    role: Option<SiteRole>,
    /// Listener for package clients.
    #[arg(long, env = "MER_LISTEN", default_value = "0.0.0.0:8443")]
    listen: String,
    /// Listener for the web panel, its API and jobs.
    #[arg(long, env = "MER_PANEL_LISTEN", default_value = "0.0.0.0:9443")]
    panel_listen: String,
    /// The address package clients use, for example https://vault.example:8443.
    #[arg(long, env = "MER_PUBLIC_URL", value_parser = mer_http::parse_public_url)]
    public_url: Option<String>,
    /// PEM certificate chain. Default: a self-signed certificate, made under
    /// <data>/tls on the first start.
    #[arg(long, env = "MER_TLS_CERT", requires = "tls_key")]
    tls_cert: Option<PathBuf>,
    /// PEM private key of --tls-cert.
    #[arg(long, env = "MER_TLS_KEY", requires = "tls_cert")]
    tls_key: Option<PathBuf>,
    /// More host names or addresses for the self-signed certificate
    /// (comma-separated). It always holds localhost, the host name and the
    /// host of --public-url.
    #[arg(long, env = "MER_TLS_NAMES", value_delimiter = ',')]
    tls_names: Vec<String>,
    /// Plain HTTP on both listeners, for a TLS proxy in front.
    #[arg(long, env = "MER_PLAIN_HTTP", conflicts_with = "tls_cert", value_parser = clap::builder::BoolishValueParser::new())]
    plain_http: bool,
    /// The directory panel jobs read and write (lockfiles, exports,
    /// imports). Default: /media when a volume is mounted there, else
    /// <data>/files.
    #[arg(long, env = "MER_FILES")]
    files: Option<PathBuf>,
    /// Vault: a trust file (as `mer key trust` writes) to use; it is
    /// copied to <data>/trust.txt at each start.
    #[arg(long, env = "MER_TRUST_FILE", conflicts_with = "trust_keys")]
    trust_file: Option<PathBuf>,
    /// Vault: public keys of the collectors to trust, hex, comma-separated;
    /// written to <data>/trust.txt at each start.
    #[arg(long, env = "MER_TRUST_KEYS", value_delimiter = ',')]
    trust_keys: Vec<String>,
    /// Vault: how many of the trusted keys must sign a bundle.
    #[arg(long, env = "MER_TRUST_THRESHOLD", default_value_t = 1)]
    trust_threshold: usize,
    /// A file holding the first administrator's password. Used only while
    /// no user exists; without it a one-time setup token is printed.
    #[arg(long, env = "MER_ADMIN_PASSWORD_FILE")]
    admin_password_file: Option<PathBuf>,
    /// Name of that first administrator.
    #[arg(long, env = "MER_ADMIN_USER", default_value = "admin")]
    admin_user: String,
    /// Requests worked on at once (sending files does not count).
    #[arg(long, env = "MER_THREADS", default_value_t = 16)]
    threads: usize,
    /// Open connections at most per listener.
    #[arg(long, env = "MER_MAX_CONNECTIONS", default_value_t = 1024)]
    max_connections: usize,
    /// Do not print one line per request.
    #[arg(long, env = "MER_QUIET", value_parser = clap::builder::BoolishValueParser::new())]
    quiet: bool,
    /// Collector: the bundle signing key. Default: <data>/keys/bundle.key,
    /// or /keys/bundle.key where an older set-up keeps it; made if missing.
    #[arg(long, env = "MER_BUNDLE_KEY")]
    bundle_key: Option<PathBuf>,
    /// Collector: GnuPG home of the apt site key. Default: <data>/keys/gnupg,
    /// or /keys/gnupg where an older set-up keeps it; made if missing.
    #[arg(long, env = "MER_APT_GNUPGHOME")]
    apt_gnupghome: Option<PathBuf>,
    /// Collector: make a new bundle key or apt site key even though the old
    /// one was used already (vaults and apt clients must then trust the new one).
    #[arg(long, env = "MER_NEW_KEYS", value_parser = clap::builder::BoolishValueParser::new())]
    new_keys: bool,
    #[command(flatten)]
    clients: ClientArgs,
    #[command(flatten)]
    ldap: LdapArgs,
}

/// Where `mer run` and `mer serve` write their listeners, for `mer healthcheck`.
pub(crate) fn listeners_file(data: &Path) -> PathBuf {
    data.join("listeners")
}

/// Where release 1.4.0's image kept the collector's keys (its `/keys` volume).
const OLDER_KEYS: &str = "/keys";

/// Where a key file or directory is when no option names it:
/// <data>/keys/<name>, unless only /keys/<name> exists (the volume of
/// release 1.4.0's image).
pub(crate) fn key_path(data: &Path, name: &str) -> PathBuf {
    key_path_in(data, Path::new(OLDER_KEYS), name)
}

fn key_path_in(data: &Path, older: &Path, name: &str) -> PathBuf {
    let ours = data.join("keys").join(name);
    let older = older.join(name);
    // A GnuPG home without a key (left by a key generation that failed) is
    // no key. Asked only when both exist.
    let holds = |p: &Path| !p.is_dir() || mer_format_apt::SiteKey::open(p).is_ok();
    if older.exists() && (!ours.exists() || (!holds(&ours) && holds(&older))) {
        older
    } else {
        ours
    }
}

/// With no option naming the key, refuse to choose between two different
/// keys of one name, one under <data>/keys and one in the older place:
/// the first would win, silently, and vaults or apt clients that trust
/// the other would refuse what this collector signs.
fn refuse_two_keys(data: &Path, older: &Path, name: &str, option: &str, same: impl Fn(&Path, &Path) -> bool) -> Result<()> {
    let ours = data.join("keys").join(name);
    let theirs = older.join(name);
    if ours.exists() && theirs.exists() && !same(&ours, &theirs) {
        bail!(
            "two different keys: {} and {}. Vaults and apt clients trust only one of them; \
             name the one they trust with {option}, or move the other away",
            ours.display(),
            theirs.display()
        );
    }
    Ok(())
}

/// Make what is missing, then say what to serve.
pub(crate) fn prepare(data: &Path, a: RunArgs) -> Result<ServeOpts> {
    let role = a.role.ok_or_else(|| anyhow!("say what this server is: MER_ROLE=collector or MER_ROLE=vault (or --role)"))?;
    println!("mer {} starting as the {}", env!("CARGO_PKG_VERSION"), role.as_str());
    std::fs::create_dir_all(data).with_context(|| format!("creating {}", data.display()))?;
    if !data.join("meta.db").exists() {
        mer_storage::Storage::open(data).with_context(|| format!("creating {}", data.display()))?;
        println!("initialised {}", data.display());
    }
    check_role(data, role)?;
    // Temporary files (gpgv during apt syncs) go under the data directory,
    // so a read-only root file system works. Jobs inherit it.
    if std::env::var_os("TMPDIR").is_none() {
        let tmp = data.join("tmp");
        std::fs::create_dir_all(&tmp).with_context(|| format!("creating {}", tmp.display()))?;
        // Set before any thread is started.
        std::env::set_var("TMPDIR", &tmp);
    }
    let keys = data.join("keys");
    std::fs::create_dir_all(&keys).with_context(|| format!("creating {}", keys.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&keys, std::fs::Permissions::from_mode(0o700))?;
    }

    let (bundle_key, apt_gnupghome) = match role {
        SiteRole::Collector => collector_keys(data, &a)?,
        SiteRole::Vault => {
            vault_trust(data, &a.trust_file, &a.trust_keys, a.trust_threshold)?;
            (None, None)
        }
    };

    let mut made_certificate = None;
    let tls = if a.plain_http {
        println!("plain HTTP on both listeners: put a TLS proxy in front, or passwords cross the network in clear");
        None
    } else if let (Some(c), Some(k)) = (&a.tls_cert, &a.tls_key) {
        Some(read_tls(c, k)?)
    } else {
        let tls = own_certificate(data, a.public_url.as_deref(), &a.tls_names)?;
        // Made here (it wrote down its names), so self-signed.
        if data.join("tls/names").exists() {
            made_certificate = Some(data.join("tls/cert.pem"));
        }
        Some(tls)
    };

    let files = match a.files {
        Some(f) => f,
        None if is_mount_point(Path::new("/media")) => PathBuf::from("/media"),
        None => data.join("files"),
    };
    std::fs::create_dir_all(&files).with_context(|| format!("creating the files directory {}", files.display()))?;
    println!("files directory for jobs (exports, imports, lockfiles): {}", files.display());

    if let Some(path) = &a.admin_password_file {
        let auth = mer_auth::Auth::new(open(data)?);
        if auth.needs_setup()? {
            // The value is not repeated: it might be the password itself,
            // given where the file name belongs.
            let text = std::fs::read_to_string(path).map_err(|e| {
                let hint = if path.is_dir() {
                    " (it is a directory: Docker makes one when the file to mount is missing on the host, so create the file first)"
                } else {
                    ""
                };
                anyhow!("reading the file MER_ADMIN_PASSWORD_FILE (--admin-password-file) names: {e}{hint}")
            })?;
            let password = text.trim_end_matches(['\r', '\n']);
            auth.create_user(&a.admin_user, password, mer_auth::Role::Admin, "run")
                .with_context(|| format!("creating the administrator {} from {}", a.admin_user, path.display()))?;
            println!("created the administrator {} with the password in {}", a.admin_user, path.display());
        }
    }

    Ok(ServeOpts {
        listen: a.listen,
        admin_listen: Some(a.panel_listen),
        no_admin: false,
        public_url: a.public_url,
        site_role: Some(role),
        tls,
        threads: a.threads,
        max_connections: a.max_connections,
        quiet: a.quiet,
        jobs: true,
        files: Some(files),
        bundle_key,
        apt_gnupghome,
        clients: a.clients,
        ldap: a.ldap,
        setup_token: true,
        health_file: Some(listeners_file(data)),
        own_certificate: made_certificate,
    })
}

/// What a data directory was first started as, from <data>/role, or for
/// data from before that file, from what it holds.
fn recorded_role(data: &Path) -> Result<Option<(SiteRole, String)>> {
    let file = data.join("role");
    match std::fs::read_to_string(&file) {
        Ok(text) => {
            let role = SiteRole::parse(text.trim()).map_err(|e| anyhow!("{}: {e}", file.display()))?;
            Ok(Some((role, format!("as {} says", file.display()))))
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            let st = open(data)?;
            let (sealed, imported) = st.meta().read(|t| Ok((t.bundle_any()?, t.channel_list()?.iter().any(|c| c.imported_seq > 0))))?;
            Ok(if sealed {
                Some((SiteRole::Collector, "it has sealed bundles".into()))
            } else if imported {
                Some((SiteRole::Vault, "it has imported bundles".into()))
            } else {
                None
            })
        }
        Err(e) => Err(e).with_context(|| format!("reading {}", file.display())),
    }
}

/// Refuse to start data as the other role than it was made for: a typo in
/// MER_ROLE would give a vault's data a bundle key and a jobs panel, or
/// stop a collector from sealing. Records the role on the first start.
fn check_role(data: &Path, role: SiteRole) -> Result<()> {
    let file = data.join("role");
    if let Some((was, why)) = recorded_role(data)? {
        if was != role {
            bail!(
                "this data directory belongs to a {} ({why}), but this server was started as a {}. Check MER_ROLE; to use the data as a {} anyway, write {} into {}",
                was.as_str(),
                role.as_str(),
                role.as_str(),
                role.as_str(),
                file.display()
            );
        }
    }
    if !file.exists() {
        std::fs::write(&file, format!("{}\n", role.as_str())).with_context(|| format!("writing {}", file.display()))?;
    }
    Ok(())
}

/// The collector's bundle signing key and apt site key, made if missing,
/// but only while no vault or apt client can depend on the old ones yet.
fn collector_keys(data: &Path, a: &RunArgs) -> Result<(Option<PathBuf>, Option<PathBuf>)> {
    collector_keys_in(data, Path::new(OLDER_KEYS), a)
}

fn collector_keys_in(data: &Path, older: &Path, a: &RunArgs) -> Result<(Option<PathBuf>, Option<PathBuf>)> {
    let keys = data.join("keys");
    if a.bundle_key.is_none() {
        refuse_two_keys(data, older, "bundle.key", "MER_BUNDLE_KEY", |x, y| {
            matches!((KeyPair::load(x), KeyPair::load(y)), (Ok(x), Ok(y)) if x.public() == y.public())
        })?;
    }
    if a.apt_gnupghome.is_none() {
        refuse_two_keys(data, older, "gnupg", "MER_APT_GNUPGHOME", |x, y| {
            let public = |home: &Path| mer_format_apt::SiteKey::open(home).ok().and_then(|k| k.public_armored().ok());
            // A GnuPG home without a key is no key.
            match (public(x), public(y)) {
                (Some(x), Some(y)) => x == y,
                _ => true,
            }
        })?;
    }
    let bundle_key = a.bundle_key.clone().unwrap_or_else(|| key_path_in(data, older, "bundle.key"));
    let gnupg = a.apt_gnupghome.clone().unwrap_or_else(|| key_path_in(data, older, "gnupg"));
    let site = mer_format_apt::SiteKey::open(&gnupg).ok();
    let have_gpg = site.is_some() || std::process::Command::new("gpg").arg("--version").output().is_ok();

    // Every check comes before anything is made: a key made by a start that
    // then stops would be found first by the next start, and hide the old
    // key that vaults or apt clients trust once it is mounted.
    let new_bundle_key = !bundle_key.exists();
    if new_bundle_key && !a.new_keys && open(data)?.meta().read(|t| t.bundle_any())? {
        bail!(
            "the bundle signing key {} is missing, but this collector has sealed bundles with a key: vaults refuse bundles signed by a new one. \
             Mount the old key there or name it with MER_BUNDLE_KEY; or set MER_NEW_KEYS=true to make a new key, then trust its public key on every vault",
            bundle_key.display()
        );
    }
    if site.is_none() && have_gpg && !a.new_keys && open(data)?.meta().read(|t| t.repo_list())?.iter().any(|r| r.format == "apt") {
        bail!(
            "the apt site key is not in {}, but this collector has apt repositories, whose clients trust the old key. \
             Mount the old GnuPG home there or name it with MER_APT_GNUPGHOME; or set MER_NEW_KEYS=true to make a new key, then give apt clients its public part",
            gnupg.display()
        );
    }

    if new_bundle_key {
        KeyPair::generate().save(&bundle_key).with_context(|| format!("writing {}", bundle_key.display()))?;
        println!("created the bundle signing key {}", bundle_key.display());
    }
    let public = KeyPair::load(&bundle_key).with_context(|| format!("reading the bundle signing key {}", bundle_key.display()))?.public();
    println!("bundle signing key: {}", bundle_key.display());
    println!("bundle public key (the vault trusts it, for example with MER_TRUST_KEYS): {public}");

    let site_asc = keys.join("site.asc");
    if let Some(site) = site {
        // Written at each start, also for a key kept elsewhere.
        std::fs::write(&site_asc, site.public_armored()?).with_context(|| format!("writing {}", site_asc.display()))?;
        println!("apt site key: {} (public part: {})", gnupg.display(), site_asc.display());
        return Ok((Some(bundle_key), Some(gnupg)));
    }
    if !have_gpg {
        println!("note: gpg is not installed, so there is no apt site key and apt repositories cannot be synced");
        return Ok((Some(bundle_key), None));
    }
    let site = mer_format_apt::SiteKey::generate(&gnupg, "mirror-every-repo site key").context("creating the apt site key")?;
    let armored = site.public_armored()?;
    std::fs::write(&site_asc, &armored).with_context(|| format!("writing {}", site_asc.display()))?;
    println!("created the apt site key in {}; apt clients trust its public part, {}:", gnupg.display(), site_asc.display());
    print!("{}", String::from_utf8_lossy(&armored));
    Ok((Some(bundle_key), Some(gnupg)))
}

/// The vault's trust file, <data>/trust.txt, which imports read.
fn vault_trust(data: &Path, from_file: &Option<PathBuf>, from_keys: &[String], threshold: usize) -> Result<()> {
    let trust = data.join("trust.txt");
    let keys: Vec<&str> = from_keys.iter().map(|k| k.trim()).filter(|k| !k.is_empty()).collect();
    if let Some(file) = from_file {
        let store = TrustStore::load(file).with_context(|| format!("reading the trust file {}", file.display()))?;
        store.save(&trust)?;
        println!("trusting {} collector key(s) from {}", store.keys().len(), file.display());
    } else if !keys.is_empty() {
        let keys = keys
            .iter()
            .map(|k| PubKey::from_hex(k).map_err(|_| anyhow!("MER_TRUST_KEYS: {k:?} is not a public key")))
            .collect::<Result<Vec<_>>>()?;
        if threshold > keys.len() {
            return Err(anyhow!("MER_TRUST_THRESHOLD {threshold} is higher than the number of keys ({})", keys.len()));
        }
        let n = keys.len();
        TrustStore::new(keys, threshold).save(&trust)?;
        println!("trusting {n} collector key(s), written to {}", trust.display());
    } else if let Ok(store) = TrustStore::load(&trust) {
        println!("trusting {} collector key(s) from {}", store.keys().len(), trust.display());
    } else {
        println!("note: no collector key is trusted yet, so imports will fail. Add the collector's bundle public key");
        println!("  now:   mer key trust {} <public key>   (docker exec <container> ...; no restart needed)", trust.display());
        println!("  or:    set MER_TRUST_KEYS=<public key> (or mount a trust file as MER_TRUST_FILE) and restart");
    }
    Ok(())
}

/// <data>/tls/cert.pem and key.pem, made on the first start. It is never
/// made again by itself, because clients trust that very file; when the
/// names asked for change, a warning says so.
fn own_certificate(data: &Path, public_url: Option<&str>, extra: &[String]) -> Result<(Vec<u8>, Vec<u8>)> {
    let dir = data.join("tls");
    let (cert, key, names_file) = (dir.join("cert.pem"), dir.join("key.pem"), dir.join("names"));
    // The names clients may use: the host of the public URL and the extra
    // ones. (The host name is in it too, but a container's changes with
    // each new container and nobody uses it.)
    let mut wanted: Vec<String> = public_url.and_then(url_host).into_iter().collect();
    wanted.extend(extra.iter().map(|n| n.trim().to_string()));
    wanted.retain(|n| !n.is_empty());
    if !(cert.exists() && key.exists()) {
        std::fs::create_dir_all(&dir)?;
        let mut names = vec!["localhost".to_string()];
        if let Ok(h) = std::fs::read_to_string("/proc/sys/kernel/hostname") {
            names.push(h.trim().to_string());
        }
        names.extend(wanted);
        names.extend(["127.0.0.1".to_string(), "::1".to_string()]);
        names.retain(|n| !n.is_empty());
        let mut seen = std::collections::BTreeSet::new();
        names.retain(|n| seen.insert(n.clone()));
        let (cert_pem, key_pem, fingerprint) = self_signed(&names)?;
        write_private(&key, key_pem.as_bytes())?;
        std::fs::write(&cert, cert_pem).with_context(|| format!("writing {}", cert.display()))?;
        std::fs::write(&names_file, names.join("\n") + "\n").with_context(|| format!("writing {}", names_file.display()))?;
        println!("created a self-signed TLS certificate for {} in {}", names.join(", "), cert.display());
        println!("  SHA-256 fingerprint: {fingerprint}");
        println!("  clients trust that file, or use --tls-cert and --tls-key for one of your own (delete {} to make a new one)", dir.display());
    } else {
        println!("TLS certificate: {}", cert.display());
        // Only for a certificate made here, which wrote down its names.
        if let Ok(text) = std::fs::read_to_string(&names_file) {
            let has: Vec<&str> = text.lines().map(str::trim).collect();
            let missing: Vec<&str> = wanted.iter().map(String::as_str).filter(|n| !has.contains(n)).collect();
            if !missing.is_empty() {
                println!(
                    "WARNING: the TLS certificate was made for {} and does not name {}, so clients that use that name will refuse it. \
                     Delete {} and restart to make a new one (clients must then trust the new file), or give your own with MER_TLS_CERT and MER_TLS_KEY",
                    has.join(", "),
                    missing.join(", "),
                    dir.display()
                );
            }
        }
    }
    read_tls(&cert, &key)
}

/// The host of `https://host:port`, without brackets around IPv6.
fn url_host(url: &str) -> Option<String> {
    let rest = url.split_once("://")?.1;
    let host = match rest.strip_prefix('[') {
        Some(v6) => v6.split_once(']')?.0,
        None => rest.split(':').next()?,
    };
    Some(host.to_string())
}

/// A self-signed certificate (ECDSA P-256, ten years) for `names`: PEM
/// certificate, PEM key, and the certificate's SHA-256 fingerprint.
fn self_signed(names: &[String]) -> Result<(String, String, String)> {
    let mut params = rcgen::CertificateParams::new(names.to_vec()).context("certificate names")?;
    params.distinguished_name = rcgen::DistinguishedName::new();
    params.distinguished_name.push(rcgen::DnType::CommonName, names.first().cloned().unwrap_or_default());
    // A day early, for clocks that are a little behind.
    let now = time::OffsetDateTime::now_utc();
    params.not_before = now - time::Duration::days(1);
    params.not_after = now + time::Duration::days(3650);
    let key = rcgen::KeyPair::generate().context("making a TLS key")?;
    let cert = params.self_signed(&key).context("making the TLS certificate")?;
    let hex = mer_core::Digest::of(cert.der()).to_string().to_uppercase();
    let fingerprint = hex.as_bytes().chunks(2).map(|c| String::from_utf8_lossy(c).into_owned()).collect::<Vec<_>>().join(":");
    Ok((cert.pem(), key.serialize_pem(), fingerprint))
}

/// Write a file only its owner can read.
fn write_private(path: &Path, bytes: &[u8]) -> Result<()> {
    use std::io::Write;
    let mut o = std::fs::OpenOptions::new();
    o.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        o.mode(0o600);
    }
    o.open(path).and_then(|mut f| f.write_all(bytes)).with_context(|| format!("writing {}", path.display()))
}

/// Whether something is mounted at `dir` (it is on another device than
/// its parent), so that a volume given for /media is used and the empty
/// directory of the image is not.
fn is_mount_point(dir: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let parent = dir.parent().unwrap_or(Path::new("/"));
        match (std::fs::metadata(dir), std::fs::metadata(parent)) {
            (Ok(d), Ok(p)) => d.is_dir() && d.dev() != p.dev(),
            _ => false,
        }
    }
    #[cfg(not(unix))]
    {
        let _ = dir;
        false
    }
}

/// `mer healthcheck`: every listener the server wrote down answers `/healthz`.
pub(crate) fn healthcheck(data: &Path) -> Result<()> {
    let path = listeners_file(data);
    let text = std::fs::read_to_string(&path).with_context(|| format!("reading {} (is `mer run` started?)", path.display()))?;
    for line in text.lines().filter(|l| !l.trim().is_empty()) {
        let (scheme, addr) = line.split_once(' ').ok_or_else(|| anyhow!("{}: bad line {line:?}", path.display()))?;
        let addr: SocketAddr = addr.parse().map_err(|_| anyhow!("{}: bad address {addr:?}", path.display()))?;
        mer_http::probe(addr, scheme == "https", Duration::from_secs(3)).map_err(|e| anyhow!("not healthy: {e}"))?;
    }
    println!("ok");
    Ok(())
}

/// Run as the first process of a container: start this command again as a
/// child, pass SIGTERM, SIGINT and SIGHUP on to it, reap every process that
/// ends up here (gpg starts an agent that outlives it), and exit with the
/// child's status. Jobs are children of the child, so their exit codes are
/// never taken from it.
#[cfg(unix)]
pub(crate) fn be_init() -> ! {
    use std::sync::atomic::{AtomicI32, Ordering};
    static CHILD: AtomicI32 = AtomicI32::new(0);
    extern "C" fn pass_on(sig: libc::c_int) {
        let pid = CHILD.load(Ordering::Relaxed);
        if pid > 0 {
            // SAFETY: kill() is async-signal-safe.
            unsafe { libc::kill(pid, sig) };
        }
    }
    // SAFETY: the handler only reads an atomic and calls kill(); it is
    // installed before any thread exists. Without SA_RESTART, waitpid
    // returns EINTR after a signal and the loop below goes on.
    unsafe {
        for sig in [libc::SIGTERM, libc::SIGINT, libc::SIGHUP] {
            let mut sa: libc::sigaction = std::mem::zeroed();
            sa.sa_sigaction = pass_on as extern "C" fn(libc::c_int) as usize;
            libc::sigemptyset(&mut sa.sa_mask);
            libc::sigaction(sig, &sa, std::ptr::null_mut());
        }
    }
    let child = std::env::current_exe().and_then(|exe| std::process::Command::new(exe).args(std::env::args_os().skip(1)).spawn());
    let pid = match child {
        Ok(c) => c.id() as i32,
        Err(e) => {
            eprintln!("ERROR: starting the server: {e}");
            std::process::exit(1);
        }
    };
    CHILD.store(pid, Ordering::Relaxed);
    loop {
        let mut status: libc::c_int = 0;
        // SAFETY: `status` is a valid place for the result.
        let got = unsafe { libc::waitpid(-1, &mut status, 0) };
        if got == pid {
            let code = if libc::WIFEXITED(status) {
                libc::WEXITSTATUS(status)
            } else if libc::WIFSIGNALED(status) {
                128 + libc::WTERMSIG(status)
            } else {
                1
            };
            std::process::exit(code);
        }
        if got < 0 && std::io::Error::last_os_error().raw_os_error() != Some(libc::EINTR) {
            std::process::exit(1);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    #[derive(Parser)]
    struct Cli {
        #[command(flatten)]
        run: RunArgs,
    }

    fn args(extra: &[&str]) -> RunArgs {
        Cli::try_parse_from(std::iter::once("mer").chain(extra.iter().copied())).unwrap().run
    }

    #[test]
    fn a_data_directory_keeps_its_role() {
        let dir = tempfile::tempdir().unwrap();
        mer_storage::Storage::open(dir.path()).unwrap();
        check_role(dir.path(), SiteRole::Vault).unwrap();
        check_role(dir.path(), SiteRole::Vault).unwrap();
        let err = check_role(dir.path(), SiteRole::Collector).unwrap_err().to_string();
        assert!(err.contains("belongs to a vault") && err.contains("MER_ROLE"), "{err}");
        // On purpose: write the other role into the file.
        std::fs::write(dir.path().join("role"), "collector\n").unwrap();
        check_role(dir.path(), SiteRole::Collector).unwrap();

        // Data from before the file: a collector that sealed bundles.
        let old = tempfile::tempdir().unwrap();
        let st = mer_storage::Storage::open(old.path()).unwrap();
        let ch = mer_core::ChannelId::from_hex("0000000000000001").unwrap();
        st.meta()
            .write(|t| {
                t.channel_ensure(&ch, 1)?;
                t.bundle_insert(&ch, 1, &mer_core::BundleId::compute(&mer_core::Digest::of(b"m"), &mer_core::Digest::of(b"i")), 1)
            })
            .unwrap();
        let err = check_role(old.path(), SiteRole::Vault).unwrap_err().to_string();
        assert!(err.contains("belongs to a collector (it has sealed bundles)"), "{err}");
        check_role(old.path(), SiteRole::Collector).unwrap();
        assert_eq!(std::fs::read_to_string(old.path().join("role")).unwrap(), "collector\n");
    }

    #[test]
    fn a_used_bundle_key_is_never_replaced_silently() {
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path();
        let st = mer_storage::Storage::open(data).unwrap();
        std::fs::create_dir_all(data.join("keys")).unwrap();
        // No apt site key wanted here: point it at a key that is not there,
        // with gpg or without.
        let gnupg = data.join("no-gnupg");
        let a = args(&["--role", "collector", "--apt-gnupghome", gnupg.to_str().unwrap()]);
        let (key, _) = collector_keys(data, &a).unwrap();
        let key = key.unwrap();
        assert_eq!(key, data.join("keys/bundle.key"));
        let first = KeyPair::load(&key).unwrap().public();
        collector_keys(data, &a).unwrap();
        assert_eq!(KeyPair::load(&key).unwrap().public(), first, "kept");

        // Bundles were sealed with it; then it went missing.
        let ch = mer_core::ChannelId::from_hex("0000000000000001").unwrap();
        st.meta()
            .write(|t| {
                t.channel_ensure(&ch, 1)?;
                t.bundle_insert(&ch, 1, &mer_core::BundleId::compute(&mer_core::Digest::of(b"m"), &mer_core::Digest::of(b"i")), 1)
            })
            .unwrap();
        std::fs::remove_file(&key).unwrap();
        let err = collector_keys(data, &a).unwrap_err().to_string();
        assert!(err.contains("is missing") && err.contains("MER_BUNDLE_KEY") && err.contains("MER_NEW_KEYS"), "{err}");
        assert!(!key.exists());
        // A key named elsewhere is used as it is.
        let elsewhere = data.join("old.key");
        KeyPair::generate().save(&elsewhere).unwrap();
        let a2 = args(&["--role", "collector", "--apt-gnupghome", gnupg.to_str().unwrap(), "--bundle-key", elsewhere.to_str().unwrap()]);
        assert_eq!(collector_keys(data, &a2).unwrap().0.unwrap(), elsewhere);
        // Or a new one, when asked for.
        let a3 = args(&["--role", "collector", "--apt-gnupghome", gnupg.to_str().unwrap(), "--new-keys"]);
        collector_keys(data, &a3).unwrap();
        assert!(key.exists());
    }

    /// A collector of 1.4.0's image that has an apt repository but has
    /// sealed nothing yet, first started without its /keys volume: the start
    /// stops, and makes no key that the next start, with the volume, would
    /// take in place of the old one.
    #[test]
    fn a_failed_start_makes_no_key_that_hides_the_old_one() {
        if std::process::Command::new("gpg").arg("--version").output().is_err() {
            eprintln!("skipped: no gpg");
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path().join("data");
        let older = dir.path().join("keys");
        let st = mer_storage::Storage::open(&data).unwrap();
        st.meta().write(|t| t.repo_create("debian", "apt").map(|_| ())).unwrap();
        std::fs::create_dir_all(data.join("keys")).unwrap();
        let a = args(&["--role", "collector"]);
        let err = collector_keys_in(&data, &older, &a).unwrap_err().to_string();
        assert!(err.contains("apt site key is not in"), "{err}");
        assert!(!data.join("keys/bundle.key").exists(), "a key made by a start that stopped");
        assert!(!data.join("keys/gnupg").exists());

        // The old volume is mounted: its keys are the ones used.
        std::fs::create_dir_all(&older).unwrap();
        let old_key = KeyPair::generate();
        old_key.save(&older.join("bundle.key")).unwrap();
        mer_format_apt::SiteKey::generate(older.join("gnupg"), "Old Site Key").unwrap();
        // An empty GnuPG home (a key generation that failed) hides nothing.
        std::fs::create_dir_all(data.join("keys/gnupg")).unwrap();
        let (key, gnupg) = collector_keys_in(&data, &older, &a).unwrap();
        assert_eq!((key.unwrap(), gnupg.unwrap()), (older.join("bundle.key"), older.join("gnupg")));

        // A different key under <data>/keys next to the old one: refused,
        // whichever would have won.
        KeyPair::generate().save(&data.join("keys/bundle.key")).unwrap();
        let err = collector_keys_in(&data, &older, &a).unwrap_err().to_string();
        assert!(err.contains("two different keys") && err.contains("MER_BUNDLE_KEY"), "{err}");
        // Unless an option names the one to use.
        let named = args(&["--role", "collector", "--bundle-key", older.join("bundle.key").to_str().unwrap()]);
        assert_eq!(collector_keys_in(&data, &older, &named).unwrap().0.unwrap(), older.join("bundle.key"));
        // The same key in both places is no conflict.
        std::fs::copy(older.join("bundle.key"), data.join("keys/bundle.key")).unwrap();
        let (key, _) = collector_keys_in(&data, &older, &a).unwrap();
        assert_eq!(KeyPair::load(&key.unwrap()).unwrap().public(), old_key.public());
        // Two different apt site keys: refused too.
        mer_format_apt::SiteKey::generate(data.join("keys/gnupg"), "Stray Site Key").unwrap();
        let err = collector_keys_in(&data, &older, &a).unwrap_err().to_string();
        assert!(err.contains("two different keys") && err.contains("MER_APT_GNUPGHOME"), "{err}");
    }

    /// `docker exec <container> mer apt keygen` (or `apt sync`, `export
    /// seal`) uses the keys `mer run` was given, not a new set under <data>/keys.
    #[test]
    fn key_commands_read_the_variables_mer_run_reads() {
        use clap::CommandFactory;
        let cli = crate::Cli::command();
        let env = |path: &[&str], arg: &str| {
            let mut c = &cli;
            for p in path {
                c = c.find_subcommand(p).unwrap_or_else(|| panic!("no command {p}"));
            }
            let a = c.get_arguments().find(|a| a.get_id() == arg).unwrap_or_else(|| panic!("no option {arg}"));
            a.get_env().map(|e| e.to_string_lossy().into_owned())
        };
        assert_eq!(env(&["apt", "keygen"], "gnupghome").as_deref(), Some("MER_APT_GNUPGHOME"));
        assert_eq!(env(&["apt", "sync"], "gnupghome").as_deref(), Some("MER_APT_GNUPGHOME"));
        assert_eq!(env(&["export", "seal"], "key").as_deref(), Some("MER_BUNDLE_KEY"));
        assert_eq!(env(&["run"], "apt_gnupghome").as_deref(), Some("MER_APT_GNUPGHOME"));
        assert_eq!(env(&["run"], "bundle_key").as_deref(), Some("MER_BUNDLE_KEY"));
    }

    #[test]
    fn the_certificate_names_every_host_and_address() {
        assert_eq!(url_host("https://vault.example:8443").as_deref(), Some("vault.example"));
        assert_eq!(url_host("http://[fd00::1]:8443").as_deref(), Some("fd00::1"));
        assert_eq!(url_host("https://vault").as_deref(), Some("vault"));
        let names = ["vault".to_string(), "localhost".to_string(), "10.0.0.5".to_string(), "::1".to_string()];
        let (cert, key, fp) = self_signed(&names).unwrap();
        assert!(cert.starts_with("-----BEGIN CERTIFICATE-----"));
        assert!(key.contains("PRIVATE KEY"));
        assert_eq!(fp.len(), 32 * 3 - 1);
        // The server takes it as it is.
        let dir = tempfile::tempdir().unwrap();
        let st = std::sync::Arc::new(mer_storage::Storage::open(dir.path()).unwrap());
        let cfg = mer_http::ServerConfig { listen: "127.0.0.1:0".into(), tls: Some((cert.into_bytes(), key.into_bytes())), ..Default::default() };
        let server = mer_http::HttpServer::start(mer_http::App::new(st), cfg).unwrap();
        mer_http::probe(server.addr(), true, Duration::from_secs(5)).unwrap();
        assert!(mer_http::probe(server.addr(), false, Duration::from_secs(5)).is_err(), "plain HTTP to a TLS port");
        server.shutdown();
    }
}
