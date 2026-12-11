//! `mer`: one binary for both sides of the air gap.
use anyhow::{anyhow, bail, Context, Result};
use clap::{Parser, Subcommand};
use mer_blob::Expect;
use mer_bundle::{seal_bundle, ApplyState, ImportPolicy, ImportReport, SealOptions, SealedBundle, Vault};
use mer_bundle_format::{SegmentSink, SegmentSource};
use mer_core::{ChannelId, EntryRole};
use mer_crypto::{KeyPair, LinkKey, TrustStore};
use mer_storage::{Lookup, Storage};
use mer_transport_diode::{Receiver, ReceiverConfig, RxEvent, Sender, SenderConfig};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

mod run;

#[derive(Parser)]
#[command(name = "mer", version, about = "Package repository mirror for air-gapped networks")]
struct Cli {
    /// Data directory (blob store, database, staging).
    #[arg(long, env = "MER_DATA", default_value = "/data", global = true)]
    data: PathBuf,
    #[command(subcommand)]
    cmd: Cmd,
}

// Parsed once at start-up; the size of the largest command does not matter.
#[allow(clippy::large_enum_variant)]
#[derive(Subcommand)]
enum Cmd {
    /// Create the data directory.
    Init,
    /// Signing keys and the diode link key.
    Key {
        #[command(subcommand)]
        cmd: KeyCmd,
    },
    /// Repositories.
    Repo {
        #[command(subcommand)]
        cmd: RepoCmd,
    },
    /// Approve a quarantined snapshot.
    Approve { repo: String, seq: u64 },
    /// Reject a quarantined snapshot. It can never be published.
    Reject { repo: String, seq: u64 },
    /// Make an approved snapshot the one clients see.
    Publish { repo: String, seq: u64 },
    /// Go back to an older approved snapshot.
    Rollback { repo: String, seq: u64 },
    /// Read a file from the published view of a repo.
    Get {
        repo: String,
        path: String,
        /// Write to this file instead of standard output.
        #[arg(long)]
        out: Option<PathBuf>,
    },
    /// Collector side: seal bundles and send them.
    Export {
        #[command(subcommand)]
        cmd: ExportCmd,
    },
    /// Vault side: receive bundles and import them.
    Import {
        #[command(subcommand)]
        cmd: ImportCmd,
    },
    /// Debian/Ubuntu repositories (collector side).
    Apt {
        #[command(subcommand)]
        cmd: AptCmd,
    },
    /// Python package indexes (collector side).
    Pypi {
        #[command(subcommand)]
        cmd: PypiCmd,
    },
    /// npm registries (collector side).
    Npm {
        #[command(subcommand)]
        cmd: NpmCmd,
    },
    /// Container images (collector side).
    Oci {
        #[command(subcommand)]
        cmd: OciCmd,
    },
    /// NuGet feeds for .NET (collector side).
    Nuget {
        #[command(subcommand)]
        cmd: NugetCmd,
    },
    /// Cargo registries for Rust (collector side).
    Cargo {
        #[command(subcommand)]
        cmd: CargoCmd,
    },
    /// Go modules (collector side).
    Go {
        #[command(subcommand)]
        cmd: GoCmd,
    },
    /// Helm chart repositories (collector side).
    Helm {
        #[command(subcommand)]
        cmd: HelmCmd,
    },
    /// Composer repositories for PHP (collector side).
    Composer {
        #[command(subcommand)]
        cmd: ComposerCmd,
    },
    /// RubyGems sources for gem and bundle (collector side).
    Gem {
        #[command(subcommand)]
        cmd: GemCmd,
    },
    /// Alpine Linux repositories for apk (collector side).
    Apk {
        #[command(subcommand)]
        cmd: ApkCmd,
    },
    /// RPM repositories for yum and dnf (collector side).
    Rpm {
        #[command(subcommand)]
        cmd: RpmCmd,
    },
    /// Maven repositories for Java and other JVM languages (collector side).
    Maven {
        #[command(subcommand)]
        cmd: MavenCmd,
    },
    /// Serve published snapshots to package clients, and the web panel.
    Serve {
        /// Listener for package clients (and the panel, unless --admin-listen is given).
        #[arg(long, default_value = "0.0.0.0:8080")]
        listen: String,
        /// Put the web panel on its own listener, away from package clients.
        #[arg(long)]
        admin_listen: Option<String>,
        /// Do not serve the web panel at all.
        #[arg(long, conflicts_with = "admin_listen")]
        no_admin: bool,
        /// The address package clients use, for example
        /// https://vault.example:8443. The panel's client setup writes it into
        /// every line it shows. Default: the address the panel is opened at,
        /// when it shares the listener with the packages.
        #[arg(long, value_parser = mer_http::parse_public_url)]
        public_url: Option<String>,
        /// What this server is: `collector` (internet side) or `vault` (inside
        /// the air gap). The panel shows it and words its pages for it.
        /// Default: guessed from the keys, trust file and bundles it has.
        #[arg(long, env = "MER_ROLE", value_parser = mer_http::SiteRole::parse)]
        site_role: Option<mer_http::SiteRole>,
        /// PEM certificate chain. With --tls-key, every listener speaks HTTPS.
        #[arg(long, requires = "tls_key")]
        tls_cert: Option<PathBuf>,
        #[arg(long, requires = "tls_cert")]
        tls_key: Option<PathBuf>,
        /// Requests worked on at once (sending files does not count).
        #[arg(long, default_value_t = 16)]
        threads: usize,
        /// Open connections at most per listener (kept within the open-file
        /// limit). Beyond it, new connections wait and idle ones are closed
        /// early.
        #[arg(long, default_value_t = 1024)]
        max_connections: usize,
        /// Do not print one line per request.
        #[arg(long)]
        quiet: bool,
        /// Let the web panel run syncs, seals, exports and imports (as this
        /// program, one at a time). The panel must then be on its own,
        /// non-public listener: --admin-listen, or --listen on loopback.
        #[arg(long)]
        jobs: bool,
        /// The directory panel users may name files in: lockfiles, local
        /// Maven repositories, keyrings, export targets, import sources.
        #[arg(long, requires = "jobs")]
        files: Option<PathBuf>,
        /// Bundle signing key, for sealing from the panel.
        #[arg(long, requires = "jobs")]
        bundle_key: Option<PathBuf>,
        /// GnuPG home of the apt site key, for apt syncs from the panel.
        #[arg(long, requires = "jobs")]
        apt_gnupghome: Option<PathBuf>,
        #[command(flatten)]
        clients: ClientArgs,
        #[command(flatten)]
        ldap: LdapArgs,
    },
    /// Start a collector or a vault in one step, as the container image
    /// does: create what is missing under the data directory (database,
    /// keys, trust file, TLS certificate), then serve the packages and the
    /// web panel on separate ports, with jobs.
    Run(run::RunArgs),
    /// Exit 0 when the server started by `mer run` answers on every listener.
    Healthcheck,
    /// Users of the web panel.
    User {
        #[command(subcommand)]
        cmd: UserCmd,
    },
    /// Access tokens for package clients of private repositories.
    Token {
        #[command(subcommand)]
        cmd: TokenCmd,
    },
    /// Repos, channels, bundles and disk use.
    Status,
    /// What clients asked for that the vault does not have.
    Wishlist {
        #[arg(long, default_value_t = 50)]
        limit: u32,
    },
    /// Delete content no retained snapshot refers to.
    Gc {
        /// Only delete content that has been unreferenced for this long.
        #[arg(long, default_value_t = 24)]
        grace_hours: i64,
    },
    /// Retention: forget history of a repo older than snapshot `keep_from`.
    Compact { repo: String, keep_from: u64 },
    /// Check the store against the database.
    Fsck {
        /// Re-hash every blob.
        #[arg(long)]
        deep: bool,
    },
    /// Show the audit log and verify its hash chain.
    Audit {
        #[arg(long, default_value_t = 20)]
        limit: u32,
    },
}

#[derive(Subcommand)]
enum KeyCmd {
    /// Generate a bundle signing key. Prints the public key.
    Gen { file: PathBuf },
    /// Print the public key of a signing key file.
    Pub { file: PathBuf },
    /// Generate a diode link key (shared secret for both ends).
    Link { file: PathBuf },
    /// Write a trust file for the vault from public keys.
    Trust {
        file: PathBuf,
        /// Hex public keys of the collectors to trust.
        #[arg(required = true)]
        pubkeys: Vec<String>,
        #[arg(long, default_value_t = 1)]
        threshold: usize,
    },
}

#[derive(Subcommand)]
enum PypiCmd {
    /// Mirror Python packages and their dependencies into a new snapshot of a pypi repo.
    Sync {
        repo: String,
        /// Simple API of the upstream index (it must answer in JSON, PEP 691).
        #[arg(long, default_value = "https://pypi.org/simple")]
        index_url: String,
        /// What to mirror, as pip would write it: requests, "django>=4.2,<5", "uvicorn[standard]".
        #[arg(long = "requirement", short = 'r', required = true)]
        requirements: Vec<String>,
        /// CPython version used inside the air gap (repeatable), for example 3.11.
        #[arg(long = "python", required = true)]
        pythons: Vec<String>,
        /// CPU architecture as wheel tags spell it.
        #[arg(long, default_value = "x86_64")]
        arch: String,
        /// Accepted Linux wheel families (repeatable): manylinux, musllinux.
        #[arg(long = "libc", default_value = "manylinux")]
        libcs: Vec<String>,
        /// Source archives: never, if-no-wheel or always.
        #[arg(long, default_value = "if-no-wheel")]
        sdists: String,
        /// Allow pre-release versions.
        #[arg(long)]
        pre: bool,
        /// Additional host the collector may download files from (repeatable).
        #[arg(long = "allow-host")]
        allow_hosts: Vec<String>,
    },
}

#[derive(Subcommand)]
enum NpmCmd {
    /// Mirror npm packages and their dependencies into a new snapshot of an npm repo.
    Sync {
        repo: String,
        #[arg(long, default_value = "https://registry.npmjs.org")]
        registry: String,
        /// What to mirror: express, "lodash@^4.17", "@types/node@20", typescript@latest.
        #[arg(long = "package", short = 'p', required = true)]
        packages: Vec<String>,
        /// Platform of the machines inside the air gap, in Node terms.
        #[arg(long, default_value = "linux")]
        os: String,
        #[arg(long, default_value = "x64")]
        cpu: String,
        #[arg(long, default_value = "glibc")]
        libc: String,
        /// Additional host the collector may download tarballs from (repeatable).
        #[arg(long = "allow-host")]
        allow_hosts: Vec<String>,
    },
}

#[derive(Subcommand)]
enum OciCmd {
    /// Mirror container images into a new snapshot of an oci repo.
    Sync {
        repo: String,
        #[arg(long, default_value = "https://registry-1.docker.io")]
        registry: String,
        /// Image to mirror (repeatable): library/alpine:3.20, or name@sha256:... to pin.
        #[arg(long = "image", short = 'i', required = true)]
        images: Vec<String>,
        /// Platform to keep from multi-platform images (repeatable).
        #[arg(long = "platform", default_value = "linux/amd64")]
        platforms: Vec<String>,
        /// Additional host the collector may contact (repeatable), for
        /// example the token service of a private registry.
        #[arg(long = "allow-host")]
        allow_hosts: Vec<String>,
    },
}

/// Who may hold how many connections, and who a request comes from.
#[derive(clap::Args)]
struct ClientArgs {
    /// Open connections at most from one client address (an IPv6 /64), per
    /// listener. Beyond it, that client's oldest idle connection is closed,
    /// or the new one refused. Default: a quarter of --max-connections.
    #[arg(long, env = "MER_MAX_CONNECTIONS_PER_CLIENT")]
    max_connections_per_client: Option<usize>,
    /// Proxies in front of this server (addresses or networks,
    /// comma-separated, as 10.0.0.5 or 172.16.0.0/12). Requests through
    /// them are taken to come from the client their X-Forwarded-For header
    /// names, for the sign-in limits, the access log and the traffic page,
    /// and they are exempt from the limit above.
    #[arg(long, env = "MER_TRUSTED_PROXIES", value_delimiter = ',', value_parser = mer_http::IpNet::parse)]
    trusted_proxies: Vec<mer_http::IpNet>,
}

/// Sign-in to the web panel through an LDAP directory. Local users (made
/// with `mer user add`) keep working and are checked first.
#[derive(clap::Args)]
struct LdapArgs {
    /// The directory: ldap://host:389 or ldaps://host:636. Without this,
    /// only local users can sign in.
    #[arg(long, env = "MER_LDAP_URL")]
    ldap_url: Option<String>,
    /// Upgrade an ldap:// connection to TLS before anything is sent.
    #[arg(long, env = "MER_LDAP_STARTTLS")]
    ldap_starttls: bool,
    /// Account used to look users up (default: anonymous search).
    #[arg(long, env = "MER_LDAP_BIND_DN", requires = "ldap_bind_password_file")]
    ldap_bind_dn: Option<String>,
    /// File holding the password of that account.
    #[arg(long, env = "MER_LDAP_BIND_PASSWORD_FILE", requires = "ldap_bind_dn")]
    ldap_bind_password_file: Option<PathBuf>,
    /// The CA (PEM) that signed the directory's certificate, for a directory
    /// with a certificate from a company CA. Only these CAs are trusted for
    /// the directory; without it, the system's CAs are.
    #[arg(long, env = "MER_LDAP_CA_FILE", requires = "ldap_url")]
    ldap_ca_file: Option<PathBuf>,
    /// Where users are: ou=people,dc=example,dc=org
    #[arg(long, env = "MER_LDAP_USER_BASE", requires = "ldap_url")]
    ldap_user_base: Option<String>,
    /// How a user is found; {user} is the name typed at sign-in. For
    /// Active Directory: (sAMAccountName={user})
    #[arg(long, env = "MER_LDAP_USER_FILTER", default_value = "(uid={user})")]
    ldap_user_filter: String,
    /// Where groups are. Without it only the memberOf attribute of the user is read.
    #[arg(long, env = "MER_LDAP_GROUP_BASE")]
    ldap_group_base: Option<String>,
    /// How the groups of a user are found; {dn} is the entry of the user.
    #[arg(long, env = "MER_LDAP_GROUP_FILTER", default_value = "(|(member={dn})(uniqueMember={dn})(memberUid={user}))")]
    ldap_group_filter: String,
    /// Group whose members are admins: its name (cn) or full DN (repeatable).
    #[arg(long = "ldap-admin-group", env = "MER_LDAP_ADMIN_GROUP")]
    ldap_admin_groups: Vec<String>,
    /// Group whose members are operators (repeatable).
    #[arg(long = "ldap-operator-group", env = "MER_LDAP_OPERATOR_GROUP")]
    ldap_operator_groups: Vec<String>,
    /// Group whose members are viewers (repeatable).
    #[arg(long = "ldap-viewer-group", env = "MER_LDAP_VIEWER_GROUP")]
    ldap_viewer_groups: Vec<String>,
}

impl LdapArgs {
    fn config(self) -> Result<Option<mer_ldap::LdapConfig>> {
        let Some(url) = self.ldap_url else { return Ok(None) };
        let bind_password = match &self.ldap_bind_password_file {
            Some(path) => Some(std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?.trim_end_matches(['\r', '\n']).to_string()),
            None => None,
        };
        let cfg = mer_ldap::LdapConfig {
            url,
            starttls: self.ldap_starttls,
            bind_dn: self.ldap_bind_dn,
            bind_password,
            user_base: self.ldap_user_base.ok_or_else(|| anyhow!("--ldap-user-base is needed with --ldap-url"))?,
            user_filter: self.ldap_user_filter,
            group_base: self.ldap_group_base,
            group_filter: self.ldap_group_filter,
            admin_groups: self.ldap_admin_groups,
            operator_groups: self.ldap_operator_groups,
            viewer_groups: self.ldap_viewer_groups,
            timeout: std::time::Duration::from_secs(10),
            tls: match &self.ldap_ca_file {
                Some(path) => {
                    let pem = std::fs::read(path).with_context(|| format!("reading {}", path.display()))?;
                    Some(mer_ldap::tls_trusting(&pem).map_err(|e| anyhow!("--ldap-ca-file {}: {e}", path.display()))?)
                }
                None => None,
            },
        };
        cfg.validate().map_err(|e| anyhow!("LDAP settings: {e}"))?;
        Ok(Some(cfg))
    }
}

#[derive(Subcommand)]
enum NugetCmd {
    /// Mirror NuGet packages and their dependencies into a new snapshot of a nuget repo.
    Sync {
        repo: String,
        /// Service index of the upstream feed.
        #[arg(long, default_value = "https://api.nuget.org/v3/index.json")]
        feed: String,
        /// What to mirror (repeatable): Serilog (newest stable),
        /// Newtonsoft.Json@13.0.3, "Foo@[1.0,2.0)".
        #[arg(long = "package", short = 'p', required = true)]
        packages: Vec<String>,
        /// Target framework of the projects inside the air gap (repeatable):
        /// net8.0, netstandard2.0, net48.
        #[arg(long = "framework", required = true)]
        frameworks: Vec<String>,
        /// Let a package named without a version resolve to a pre-release.
        #[arg(long)]
        pre: bool,
        /// Additional host the collector may contact (repeatable), if the
        /// feed keeps packages or metadata on another host.
        #[arg(long = "allow-host")]
        allow_hosts: Vec<String>,
    },
}

#[derive(Subcommand)]
enum CargoCmd {
    /// Mirror Rust crates and their dependencies into a new snapshot of a cargo repo.
    Sync {
        repo: String,
        /// Sparse index of the upstream registry.
        #[arg(long, default_value = "https://index.crates.io/")]
        index: String,
        /// What to mirror (repeatable): serde (newest), "serde@1.0",
        /// "tokio@1:full,macros" (with features), "rand@=0.8.5" (exact).
        #[arg(long = "crate", short = 'c')]
        crates: Vec<String>,
        /// Mirror the registry packages of this Cargo.lock at exactly the
        /// versions it names (repeatable).
        #[arg(long = "lockfile")]
        lockfiles: Vec<PathBuf>,
        /// Rust toolchain inside the air gap (1.80): versions declaring a
        /// newer rust-version are passed over when an older one fits.
        #[arg(long = "rust-version")]
        rust_version: Option<String>,
        /// Additional host the collector may contact (repeatable). For the
        /// crates.io index, static.crates.io is allowed already.
        #[arg(long = "allow-host")]
        allow_hosts: Vec<String>,
    },
}

#[derive(Subcommand)]
enum GoCmd {
    /// Mirror Go modules and what they require into a new snapshot of a go repo.
    Sync {
        repo: String,
        /// Upstream module proxy.
        #[arg(long, default_value = "https://proxy.golang.org")]
        proxy: String,
        /// Checksum database every download is checked against.
        #[arg(long, default_value = "https://sum.golang.org")]
        sumdb: String,
        /// Do not consult the checksum database (private modules); downloads
        /// are then checked only against the hashes of the given go.sum files.
        #[arg(long)]
        no_sumdb: bool,
        /// Module to mirror (repeatable): rsc.io/quote@v1.5.2, or a path
        /// alone for its newest release.
        #[arg(long = "module", short = 'm')]
        modules: Vec<String>,
        /// A project's go.mod: its requirements are mirrored with what they need (repeatable).
        #[arg(long = "gomod")]
        gomods: Vec<PathBuf>,
        /// A project's go.sum: exactly what it lists is mirrored and checked
        /// against its hashes (repeatable).
        #[arg(long = "gosum")]
        gosums: Vec<PathBuf>,
        /// Additional host the collector may contact (repeatable).
        #[arg(long = "allow-host")]
        allow_hosts: Vec<String>,
    },
}

#[derive(Subcommand)]
enum HelmCmd {
    /// Mirror Helm charts into a new snapshot of a helm repo.
    Sync {
        repo: String,
        /// Chart repository URL, as given to `helm repo add`.
        #[arg(long)]
        upstream: String,
        /// Chart to mirror (repeatable): cert-manager (newest stable), or
        /// cert-manager@v1.16.1. Repeat a chart to keep several versions.
        #[arg(long = "chart", short = 'c', required = true)]
        charts: Vec<String>,
        /// Additional host the collector may contact (repeatable), for
        /// repositories that keep chart files elsewhere (github.com releases).
        #[arg(long = "allow-host")]
        allow_hosts: Vec<String>,
    },
}

#[derive(Subcommand)]
enum ComposerCmd {
    /// Mirror PHP packages and what they require into a new snapshot of a composer repo.
    Sync {
        repo: String,
        /// The Composer repository.
        #[arg(long, default_value = "https://repo.packagist.org")]
        upstream: String,
        /// Package to mirror (repeatable): monolog/monolog (newest stable),
        /// "symfony/console:^7.1", psr/log@3.0.2.
        #[arg(long = "package", short = 'p')]
        packages: Vec<String>,
        /// A composer.lock whose exact packages are mirrored (repeatable), so
        /// that `composer install` of that project works inside the air gap.
        #[arg(long = "lockfile")]
        lockfiles: Vec<PathBuf>,
        /// The PHP inside the air gap, for example 8.3.14: versions that
        /// need another PHP are left out. Without it, any PHP.
        #[arg(long)]
        php: Option<String>,
        /// Let packages named without a constraint resolve to an unstable version.
        #[arg(long)]
        pre: bool,
        /// Additional host the collector may contact (repeatable), for
        /// archives kept elsewhere than GitHub.
        #[arg(long = "allow-host")]
        allow_hosts: Vec<String>,
    },
}

#[derive(Subcommand)]
enum GemCmd {
    /// Mirror gems and what they depend on into a new snapshot of a gem repo.
    Sync {
        repo: String,
        /// The gem source.
        #[arg(long, default_value = "https://rubygems.org")]
        upstream: String,
        /// Gem to mirror (repeatable): rails (newest), "rails:~> 8.0", rack@3.2.9.
        #[arg(long = "gem", short = 'g')]
        gems: Vec<String>,
        /// A Gemfile.lock whose exact gems are mirrored (repeatable), so that
        /// `bundle install` of that project works inside the air gap.
        #[arg(long = "lockfile")]
        lockfiles: Vec<PathBuf>,
        /// The Ruby inside the air gap, for example 3.4.1: gems that need
        /// another Ruby are left out. Without it, any Ruby.
        #[arg(long)]
        ruby: Option<String>,
        /// Platform to keep besides pure Ruby (repeatable), as Bundler names
        /// them: x86_64-linux, x86_64-linux-gnu, aarch64-linux-musl, arm64-darwin.
        #[arg(long = "platform", default_values = ["x86_64-linux", "x86_64-linux-gnu"])]
        platforms: Vec<String>,
        /// Let gems named without a requirement resolve to a prerelease.
        #[arg(long)]
        pre: bool,
        /// Additional host the collector may contact (repeatable).
        #[arg(long = "allow-host")]
        allow_hosts: Vec<String>,
    },
}

#[derive(Subcommand)]
enum ApkCmd {
    /// Mirror Alpine packages and what they need into a new snapshot of an apk repo.
    Sync {
        repo: String,
        /// Repository, as in /etc/apk/repositories (repeatable; community
        /// needs main): https://dl-cdn.alpinelinux.org/alpine/v3.24/main
        #[arg(long = "upstream", required = true)]
        upstreams: Vec<String>,
        /// Package to mirror (repeatable). What it needs is added automatically.
        #[arg(long = "package", short = 'p')]
        packages: Vec<String>,
        /// A file listing packages, one per line, as `apk info` or
        /// /etc/apk/world give them (repeatable). Name what a client image
        /// already has, so that `apk upgrade` works against the vault too.
        #[arg(long = "packages-from")]
        packages_from: Vec<PathBuf>,
        /// Architecture (repeatable).
        #[arg(long = "arch", default_values = ["x86_64"])]
        arches: Vec<String>,
        /// The trusted keys, as /etc/apk/keys of an Alpine machine: each
        /// index must be signed by one of them.
        #[arg(long)]
        keys: Option<PathBuf>,
        /// Additional host the collector may contact (repeatable).
        #[arg(long = "allow-host")]
        allow_hosts: Vec<String>,
    },
}

/// Package names from a list as `apk info` or /etc/apk/world give it.
fn package_list(path: &Path) -> Result<Vec<String>> {
    let text = std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
    Ok(text
        .lines()
        .filter_map(|l| l.split_whitespace().next())
        .filter(|w| !w.starts_with('#') && !w.starts_with('!'))
        // world entries may carry a version or a repository tag: curl>=8, curl@edge
        .map(|w| mer_format_apk::bare(w).split('@').next().unwrap_or("").to_string())
        .filter(|w| !w.is_empty())
        .collect())
}

#[derive(Subcommand)]
enum RpmCmd {
    /// Mirror RPM packages and what they require into a new snapshot of an rpm repo.
    Sync {
        repo: String,
        /// Repository base URL, the directory holding repodata/ (repeatable:
        /// several are merged, as BaseOS and AppStream need each other).
        #[arg(long = "upstream", required = true)]
        upstreams: Vec<String>,
        /// Package to mirror (repeatable). What it requires is added automatically.
        #[arg(long = "package", short = 'p', required = true)]
        packages: Vec<String>,
        /// Architecture to keep (repeatable).
        #[arg(long = "arch", default_values = ["x86_64", "noarch"])]
        arches: Vec<String>,
        /// Distribution key (armored or binary) that repomd.xml.asc must verify
        /// against, for example RPM-GPG-KEY-Rocky-9.
        #[arg(long)]
        keyring: Option<PathBuf>,
        /// Additional host the collector may contact (repeatable).
        #[arg(long = "allow-host")]
        allow_hosts: Vec<String>,
    },
}

#[derive(Subcommand)]
enum MavenCmd {
    /// Mirror Maven artifacts into a new snapshot of a maven repo.
    Sync {
        repo: String,
        /// Upstream repository root.
        #[arg(long, default_value = "https://repo.maven.apache.org/maven2")]
        upstream: String,
        /// Artifact to mirror with its compile and runtime dependencies
        /// (repeatable): com.google.guava:guava:33.3.1-jre, or group:artifact
        /// for the newest release.
        #[arg(long = "artifact", short = 'a')]
        artifacts: Vec<String>,
        /// A local repository (~/.m2/repository) filled by a build on a
        /// connected machine: exactly what it holds is mirrored, build
        /// plugins included (repeatable).
        #[arg(long = "from-m2")]
        m2_dirs: Vec<PathBuf>,
        /// Additional host the collector may contact (repeatable).
        #[arg(long = "allow-host")]
        allow_hosts: Vec<String>,
    },
}

#[derive(Subcommand)]
enum UserCmd {
    /// Create a user. Without --password-stdin a password is generated and shown once.
    Add {
        name: String,
        /// viewer, operator or admin. The first user must be an admin.
        #[arg(long, default_value = "viewer")]
        role: String,
        /// Read the password from standard input instead of generating one.
        #[arg(long)]
        password_stdin: bool,
    },
    List,
    /// Set a new password (ends the sessions of that user).
    Passwd {
        name: String,
        #[arg(long)]
        password_stdin: bool,
    },
    Role { name: String, role: String },
    Disable { name: String },
    Enable { name: String },
}

#[derive(Subcommand)]
enum TokenCmd {
    /// Create a token. The secret is shown once.
    Add {
        name: String,
        /// Limit the token to one repository (default: every repository).
        #[arg(long)]
        repo: Option<String>,
    },
    List,
    Revoke { name: String },
}

#[derive(Subcommand)]
enum AptCmd {
    /// Create the site signing key that clients will trust.
    Keygen {
        /// GnuPG home directory to create the key in. Default:
        /// <data>/keys/gnupg (or /keys/gnupg where an older set-up has it).
        #[arg(long, env = "MER_APT_GNUPGHOME")]
        gnupghome: Option<PathBuf>,
        #[arg(long, default_value = "mirror-every-repo site key")]
        name: String,
    },
    /// Mirror packages and their dependencies from an upstream archive into a
    /// new snapshot of an apt repo.
    Sync {
        repo: String,
        /// Upstream archive: an http(s) URL or a directory holding a mirror.
        #[arg(long)]
        upstream: String,
        /// Suite or codename under dists/, for example bookworm.
        #[arg(long)]
        suite: String,
        #[arg(long = "component", default_value = "main")]
        components: Vec<String>,
        #[arg(long = "arch", default_value = "amd64")]
        architectures: Vec<String>,
        /// Package to mirror (repeatable). Dependencies are added automatically.
        #[arg(long = "package", required = true)]
        packages: Vec<String>,
        /// Also follow Recommends.
        #[arg(long)]
        recommends: bool,
        /// Public keys of the upstream archive.
        #[arg(long, default_value = "/usr/share/keyrings/debian-archive-keyring.gpg")]
        keyring: PathBuf,
        /// GnuPG home of the site key. Default: as for `apt keygen`.
        #[arg(long, env = "MER_APT_GNUPGHOME")]
        gnupghome: Option<PathBuf>,
        /// Accept an upstream Release whose Valid-Until has passed.
        #[arg(long)]
        ignore_valid_until: bool,
        #[arg(long, default_value = "mirror-every-repo")]
        origin: String,
        /// Additional host the upstream may redirect to (repeatable), for
        /// mirrors that hand downloads to another server.
        #[arg(long = "allow-host")]
        allow_hosts: Vec<String>,
    },
}

#[derive(Subcommand)]
enum RepoCmd {
    Add {
        name: String,
        #[arg(long, default_value = "raw")]
        format: String,
    },
    List,
    /// Snapshots of a repo.
    Snapshots { repo: String },
    /// Make a raw repo equal to a directory tree and seal a snapshot.
    SyncDir {
        repo: String,
        dir: PathBuf,
        /// Also approve and publish the new snapshot locally.
        #[arg(long)]
        publish: bool,
    },
    /// Limit the size of a repo (0 removes the limit).
    Quota { repo: String, bytes: String },
    /// Require an access token to download from a repo (on) or not (off).
    Private { repo: String, state: String },
    /// Report a repository as out of date when what is published is older
    /// than this many days ("off" to stop reporting).
    Stale { repo: String, days: String },
}

#[derive(Subcommand)]
enum ExportCmd {
    /// Seal everything that changed since the last bundle.
    Seal {
        #[arg(long, default_value = "0000000000000001")]
        channel: String,
        /// Bundle signing key file. Default: <data>/keys/bundle.key (or
        /// /keys/bundle.key where an older set-up has it).
        #[arg(long, env = "MER_BUNDLE_KEY")]
        key: Option<PathBuf>,
        #[arg(long, default_value = "4M")]
        segment_size: String,
        #[arg(long, default_value_t = 8)]
        step_window: u64,
    },
    /// Write a sealed bundle as volume files for removable media.
    Media {
        #[arg(long, default_value = "0000000000000001")]
        channel: String,
        #[arg(long)]
        seq: u64,
        #[arg(long)]
        out: PathBuf,
        /// Size of one medium: a number with K/M/G suffix, or fat32, dvd, bd25.
        #[arg(long, default_value = "fat32")]
        volume_size: String,
    },
    /// Send a sealed bundle through a data diode (one-way UDP).
    Diode {
        #[arg(long, default_value = "0000000000000001")]
        channel: String,
        #[arg(long)]
        seq: u64,
        /// Destination host:port.
        #[arg(long)]
        to: String,
        #[arg(long)]
        link_key: PathBuf,
        /// Must not exceed what the diode can carry: the excess is lost silently.
        #[arg(long, default_value_t = 100.0)]
        rate_mbit: f64,
        /// How many times to send the bundle (each pass adds new repair data).
        #[arg(long, default_value_t = 2)]
        passes: u16,
        /// Extra repair data per pass, as a fraction.
        #[arg(long, default_value_t = 0.10)]
        overhead: f64,
    },
}

#[derive(Subcommand)]
enum ImportCmd {
    /// Read volume files from a mounted medium.
    Media {
        dir: PathBuf,
        /// Trust file (defaults to <data>/trust.txt).
        #[arg(long)]
        trust: Option<PathBuf>,
        /// Publish imported snapshots without manual approval.
        #[arg(long)]
        auto_publish: bool,
    },
    /// Listen on the receiving end of a data diode.
    Diode {
        #[arg(long, default_value = "0.0.0.0:9000")]
        listen: String,
        #[arg(long)]
        link_key: PathBuf,
        #[arg(long)]
        trust: Option<PathBuf>,
        #[arg(long)]
        auto_publish: bool,
        /// Exit after this many seconds without any packet (default: run forever).
        #[arg(long)]
        idle_exit: Option<u64>,
    },
    /// Retry repos that were waiting (after raising a quota, for example).
    Retry {
        #[arg(long, default_value = "0000000000000001")]
        channel: String,
        #[arg(long)]
        trust: Option<PathBuf>,
        #[arg(long)]
        auto_publish: bool,
    },
}

fn parse_size(s: &str) -> Result<u64> {
    let s = s.trim();
    match s.to_ascii_lowercase().as_str() {
        "fat32" => return Ok(4 * (1 << 30) - 4096),
        "dvd" => return Ok(4_700_000_000),
        "bd25" => return Ok(25_000_000_000),
        _ => {}
    }
    let (num, mult) = match s.chars().last().map(|c| c.to_ascii_uppercase()) {
        Some('K') => (&s[..s.len() - 1], 1u64 << 10),
        Some('M') => (&s[..s.len() - 1], 1 << 20),
        Some('G') => (&s[..s.len() - 1], 1 << 30),
        Some('T') => (&s[..s.len() - 1], 1 << 40),
        _ => (s, 1),
    };
    let n: u64 = num.trim().parse().map_err(|_| anyhow!("cannot read size {s:?}"))?;
    n.checked_mul(mult).ok_or_else(|| anyhow!("size {s:?} is too large"))
}

/// A password from standard input, or a freshly generated one (true = generated).
fn read_or_generate_password(from_stdin: bool) -> Result<(String, bool)> {
    if from_stdin {
        let mut line = String::new();
        std::io::stdin().read_line(&mut line)?;
        let password = line.trim_end_matches(['\r', '\n']).to_string();
        if password.is_empty() {
            bail!("no password on standard input");
        }
        return Ok((password, false));
    }
    use rand::RngCore;
    let mut raw = [0u8; 15];
    rand::rngs::OsRng.fill_bytes(&mut raw);
    Ok((hex::encode(raw), true))
}

/// The collector's HTTP client, saying when traffic goes through a proxy.
fn http_client(hosts: &[String]) -> mer_fetch::HttpClient {
    let client = mer_fetch::HttpClient::new(hosts);
    if let Some(p) = hosts.first().and_then(|h| client.proxy_for(&format!("https://{h}/"))) {
        println!("using proxy {}", redact(p));
    }
    client
}

fn note_proxy(url: &str) {
    if let Some(p) = mer_fetch::HttpClient::new(&[]).proxy_for(url) {
        println!("using proxy {}", redact(p));
    }
}

/// A proxy URL without its password.
fn redact(url: &str) -> String {
    match url.split_once("://").and_then(|(s, r)| r.rsplit_once('@').map(|(_, h)| (s, h))) {
        Some((scheme, host)) => format!("{scheme}://***@{host}"),
        None => url.to_string(),
    }
}

fn human(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];
    let mut v = bytes as f64;
    let mut u = 0;
    while v >= 1024.0 && u < UNITS.len() - 1 {
        v /= 1024.0;
        u += 1;
    }
    if u == 0 {
        format!("{bytes} B")
    } else {
        format!("{v:.1} {}", UNITS[u])
    }
}

fn channel(hex: &str) -> Result<ChannelId> {
    ChannelId::from_hex(hex).map_err(|_| anyhow!("channel id must be 16 hex characters, got {hex:?}"))
}

fn open(data: &Path) -> Result<Arc<Storage>> {
    if !data.join("meta.db").exists() {
        bail!("{} is not initialised; run `mer --data {} init` first", data.display(), data.display());
    }
    Ok(Arc::new(Storage::open(data).with_context(|| format!("opening {}", data.display()))?))
}

fn open_vault(data: &Path, trust: Option<PathBuf>, auto_publish: bool) -> Result<Arc<Vault>> {
    let trust_path = trust.unwrap_or_else(|| data.join("trust.txt"));
    let trust = TrustStore::load(&trust_path)
        .with_context(|| format!("loading trust file {} (create it with `mer key trust`)", trust_path.display()))?;
    Ok(Arc::new(Vault::new(open(data)?, trust, ImportPolicy { auto_publish })?))
}

fn print_import(report: &ImportReport) {
    println!(
        "imported bundle {} (id {}): {} blobs, {} new ({})",
        report.seq,
        &report.bundle_id.to_hex()[..16],
        report.blobs_total,
        report.blobs_new,
        human(report.bytes_new)
    );
    for r in &report.repos {
        let what = match r.state {
            ApplyState::Applied => match r.snapshot {
                Some(s) => format!("applied, snapshot {s}"),
                None => "applied, no change".to_string(),
            },
            ApplyState::UpToDate => "already up to date".to_string(),
            ApplyState::Incomplete => format!("INCOMPLETE: {}", r.detail),
            ApplyState::WaitingBase => format!("WAITING for an earlier bundle: {}", r.detail),
            ApplyState::Diverged => format!("DIVERGED: {}", r.detail),
            ApplyState::QuotaBlocked => format!("QUOTA: {}", r.detail),
        };
        println!("  repo {:<20} at bundle {:<4} {what}", r.repo, r.applied_seq);
    }
}

/// Every regular file under `root`, as (repo path, file path). Symlinks are not followed.
fn walk(root: &Path) -> Result<Vec<(String, PathBuf)>> {
    let mut out = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        for entry in std::fs::read_dir(&dir).with_context(|| format!("reading {}", dir.display()))? {
            let entry = entry?;
            let ty = entry.file_type()?;
            let path = entry.path();
            if ty.is_dir() {
                stack.push(path);
            } else if ty.is_file() {
                let rel = path.strip_prefix(root)?;
                let parts: Vec<&str> = rel
                    .components()
                    .map(|c| c.as_os_str().to_str().ok_or_else(|| anyhow!("non UTF-8 name under {}", dir.display())))
                    .collect::<Result<_>>()?;
                out.push((parts.join("/"), path));
            }
        }
    }
    out.sort();
    Ok(out)
}

fn sync_dir(st: &Storage, repo: &str, dir: &Path, publish: bool) -> Result<()> {
    let files = walk(dir)?;
    let repo_row = st.repo(repo)?;
    let before: BTreeSet<String> = match st.head(repo)? {
        Some(head) => st.meta().read(|t| t.entries_at(repo_row.id, head.seq))?.into_iter().map(|e| e.path).collect(),
        None => BTreeSet::new(),
    };
    let mut writer = st.begin(repo)?;
    let mut bytes = 0u64;
    let mut now: BTreeSet<&str> = BTreeSet::new();
    for (rel, path) in &files {
        let mut f = std::fs::File::open(path).with_context(|| format!("opening {}", path.display()))?;
        let (digest, size) = st.ingest(&mut f, Expect::default())?;
        writer.put(rel, EntryRole::Artifact, &digest)?;
        bytes += size;
        now.insert(rel);
    }
    let mut removed = 0;
    for gone in before.iter().filter(|p| !now.contains(p.as_str())) {
        writer.remove(gone)?;
        removed += 1;
    }
    match writer.seal(None)? {
        None => println!("repo {repo}: no change"),
        Some(snap) => {
            println!(
                "repo {repo}: snapshot {} sealed, {} files ({}), {removed} removed",
                snap.seq,
                files.len(),
                human(bytes)
            );
            if publish {
                st.decide(repo, snap.seq, true, "cli")?;
                st.publish(repo, snap.seq, "cli")?;
                println!("repo {repo}: snapshot {} published", snap.seq);
            }
        }
    }
    Ok(())
}

fn status(st: &Storage) -> Result<()> {
    let (blobs, bytes) = st.meta().read(|t| t.blob_count())?;
    println!("store: {blobs} blobs, {}", human(bytes));
    println!("repos:");
    for repo in st.meta().read(|t| t.repo_list())? {
        let (head, live, usage) =
            st.meta().read(|t| Ok((t.snapshot_head(repo.id)?, t.live(repo.id)?, t.repo_usage(repo.id)?)))?;
        let head = head.map_or("none".to_string(), |h| format!("{} ({})", h.seq, h.state.as_str()));
        let live = live.map_or("nothing published".to_string(), |l| format!("snapshot {}", l.seq));
        let quota = repo.quota_bytes.map_or(String::new(), |q| format!(" of {}", human(q)));
        println!(
            "  {:<20} {:<6} newest {:<14} live: {:<18} {}{quota}",
            repo.name,
            repo.format,
            head,
            live,
            human(usage)
        );
    }
    for ch in st.meta().read(|t| t.channel_list())? {
        println!("channel {}: sealed up to {}, imported up to {}", ch.id, ch.head_seq, ch.imported_seq);
        for b in st.meta().read(|t| t.bundle_import_list(&ch.id))? {
            println!("  bundle {:<4} {:<10} id {}", b.seq, b.state, &b.bundle_id.to_hex()[..16]);
        }
        for repo in st.meta().read(|t| t.repo_list())? {
            if let Some(r) = st.meta().read(|t| t.repo_import_get(&ch.id, repo.id))? {
                let detail = if r.detail.is_empty() { String::new() } else { format!(" ({})", r.detail) };
                println!("  repo {:<20} at bundle {:<4} {}{detail}", repo.name, r.applied_seq, r.state);
            }
        }
    }
    Ok(())
}

/// Let the process end quietly when its output is piped into something that
/// stops reading (`mer status | head`, a pager that is closed early).
///
/// Rust ignores SIGPIPE by default, which turns a closed pipe into a panic in
/// `println!`. Restoring the default action is right for one-shot commands.
/// It must not be done for the server: there, a client that disconnects in
/// the middle of a download must end that one response, not the process.
fn quiet_on_closed_pipe() {
    #[cfg(unix)]
    // SAFETY: called once at startup, before any other thread exists;
    // SIGPIPE and SIG_DFL are valid arguments for signal().
    unsafe {
        libc::signal(libc::SIGPIPE, libc::SIG_DFL);
    }
}

/// What `mer serve` and `mer run` start.
struct ServeOpts {
    listen: String,
    admin_listen: Option<String>,
    no_admin: bool,
    public_url: Option<String>,
    site_role: Option<mer_http::SiteRole>,
    tls: Option<(Vec<u8>, Vec<u8>)>,
    threads: usize,
    max_connections: usize,
    quiet: bool,
    jobs: bool,
    files: Option<PathBuf>,
    bundle_key: Option<PathBuf>,
    apt_gnupghome: Option<PathBuf>,
    clients: ClientArgs,
    ldap: LdapArgs,
    /// While no user exists, print a one-time token that creates the first
    /// administrator from the panel.
    setup_token: bool,
    /// Write the addresses listened on here, for `mer healthcheck`.
    health_file: Option<PathBuf>,
    /// The self-signed certificate `mer run` made, for the panel's client setup.
    own_certificate: Option<PathBuf>,
}

/// Make the directory a key file goes in (such as <data>/keys) if it is
/// missing, readable by its owner only.
fn key_dir(file: &Path) -> Result<()> {
    let Some(dir) = file.parent().filter(|d| !d.as_os_str().is_empty() && !d.exists()) else { return Ok(()) };
    std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

fn read_tls(cert: &Path, key: &Path) -> Result<(Vec<u8>, Vec<u8>)> {
    Ok((
        std::fs::read(cert).with_context(|| format!("reading {}", cert.display()))?,
        std::fs::read(key).with_context(|| format!("reading {}", key.display()))?,
    ))
}

/// The same port on loopback when `addr` is "every address".
fn loopback(addr: std::net::SocketAddr) -> std::net::SocketAddr {
    match addr.ip() {
        std::net::IpAddr::V4(ip) if ip.is_unspecified() => (std::net::Ipv4Addr::LOCALHOST, addr.port()).into(),
        std::net::IpAddr::V6(ip) if ip.is_unspecified() => (std::net::Ipv6Addr::LOCALHOST, addr.port()).into(),
        _ => addr,
    }
}

/// Serve until SIGTERM or SIGINT, then stop cleanly.
fn serve(data: &Path, opts: ServeOpts) -> Result<()> {
    let ServeOpts { listen, admin_listen, no_admin, public_url, site_role, tls, threads, max_connections, quiet, jobs, files, bundle_key, apt_gnupghome, clients, ldap, setup_token, health_file, own_certificate } = opts;
    let app = if jobs {
        if no_admin {
            bail!("--jobs needs the web panel; drop --no-admin");
        }
        // Jobs reach the internet and the file system: never from a panel
        // that package clients can reach.
        let panel_addr = admin_listen.as_deref().unwrap_or(&listen);
        let loopback = panel_addr.starts_with("127.") || panel_addr.starts_with("[::1]") || panel_addr.starts_with("localhost:");
        if admin_listen.is_none() && !loopback {
            bail!("--jobs: put the panel on its own listener (--admin-listen 127.0.0.1:8081) or serve on loopback only");
        }
        for (what, p) in [("--files", files.as_ref()), ("--bundle-key", bundle_key.as_ref()), ("--apt-gnupghome", apt_gnupghome.as_ref())] {
            if let Some(p) = p {
                if !p.exists() {
                    bail!("{what} {} does not exist", p.display());
                }
            }
        }
        let exe = std::env::current_exe().context("finding this program")?;
        let data = std::fs::canonicalize(data).with_context(|| format!("{}", data.display()))?;
        let cfg = mer_http::jobs::JobsConfig { exe, data, files, bundle_key, apt_gnupghome };
        mer_http::App::with_jobs(open(&cfg.data)?, cfg)
    } else {
        mer_http::App::new(open(data)?)
    };
    if let Some(role) = site_role {
        app.set_site_role(role);
    }
    let directory = ldap.config()?;
    if let Some(cfg) = &directory {
        println!("sign-in also through LDAP: {}", cfg.describe());
        if cfg.url.starts_with("ldap://") && !cfg.starttls {
            println!("note: the LDAP connection is not encrypted, so passwords cross the network in clear (use ldaps:// or --ldap-starttls)");
        }
        app.auth().set_directory(std::sync::Arc::new(cfg.clone()));
    }
    let scheme = if tls.is_some() { "https" } else { "http" };
    let base = mer_http::ServerConfig {
        listen,
        threads,
        max_connections,
        access_log: !quiet,
        packages: true,
        admin: true,
        tls,
        max_connections_per_client: clients.max_connections_per_client,
        trusted_proxies: clients.trusted_proxies,
    };
    let separate_panel = admin_listen.is_some();
    let main = mer_http::HttpServer::start(
        app.clone(),
        mer_http::ServerConfig { admin: !no_admin && !separate_panel, ..base.clone() },
    )?;
    println!("packages: {scheme}://{}/<repo>/", main.addr());
    if let Some(url) = &public_url {
        println!("clients use: {url}/<repo>/");
        if !url.starts_with(&format!("{scheme}://")) {
            println!("note: --public-url is {url} but the server speaks {scheme}; that is right only behind a proxy that changes it");
        }
    }
    app.set_client_address(mer_http::ClientAddress {
        public_url,
        packages_port: Some(main.addr().port()),
        own_certificate: own_certificate.map(|p| p.display().to_string()),
    });
    let panel = match admin_listen {
        Some(addr) => {
            let s = mer_http::HttpServer::start(
                app.clone(),
                mer_http::ServerConfig { listen: addr, packages: false, ..base },
            )?;
            println!("web panel: {scheme}://{}/ui/", s.addr());
            Some(s)
        }
        None => {
            if !no_admin {
                println!("web panel: {scheme}://{}/ui/", main.addr());
            }
            None
        }
    };
    if !no_admin && scheme == "http" {
        println!("note: the web panel is on plain HTTP, so passwords and sessions are not encrypted on the wire (use --tls-cert and --tls-key)");
    }
    if !no_admin && app.auth().needs_setup()? {
        if setup_token {
            let token = app.auth().new_setup_token();
            println!("no user exists yet: open the web panel and create the first administrator with this one-time setup token:");
            println!("  setup token: {token}");
            println!("  (it works once, only until an administrator exists; a new one is printed at each start)");
        } else if directory.is_none() {
            println!("note: no user exists yet; create the first administrator with `mer user add admin --role admin`");
        }
    }
    if let Some(path) = &health_file {
        // Where `mer healthcheck` finds this server: one "<scheme> <address>"
        // line per listener, on loopback when it listens on every address.
        let mut text = format!("{scheme} {}\n", loopback(main.addr()));
        if let Some(p) = &panel {
            text.push_str(&format!("{scheme} {}\n", loopback(p.addr())));
        }
        std::fs::write(path, text).with_context(|| format!("writing {}", path.display()))?;
    }
    // Stop cleanly when asked (systemctl stop, docker stop, Ctrl-C):
    // finish what is in progress and write the download counters.
    let signal = mer_http::wait_for_stop_signal().context("waiting for a stop signal")?;
    println!("{signal}: stopping");
    main.stop_accepting();
    if let Some(p) = &panel {
        p.stop_accepting();
    }
    app.flush_traffic();
    // Both at once, so a stop stays within the few seconds one takes.
    let panel = panel.map(|p| std::thread::spawn(move || p.shutdown()));
    main.shutdown();
    if let Some(p) = panel {
        let _ = p.join();
    }
    Ok(())
}

fn main() -> Result<()> {
    // `MER_X=` (as Compose writes `${MX:-}`) means "not set", not "empty".
    // Set before any thread is started.
    for (name, value) in std::env::vars_os() {
        if value.is_empty() && name.to_str().is_some_and(|n| n.starts_with("MER_")) {
            std::env::remove_var(name);
        }
    }
    let cli = Cli::parse();
    // The image points TMPDIR into the data volume (its root is read-only);
    // make it, so `docker exec <container> mer ...` works too.
    if let Some(tmp) = std::env::var_os("TMPDIR") {
        let _ = std::fs::create_dir_all(tmp);
    }
    // In a container `mer run` is the first process, which has to pass on
    // stop signals and reap orphans; it starts the real server as its child.
    #[cfg(unix)]
    if matches!(cli.cmd, Cmd::Run(_)) && std::process::id() == 1 {
        run::be_init();
    }
    if !matches!(cli.cmd, Cmd::Serve { .. } | Cmd::Run(_) | Cmd::Import { .. }) {
        quiet_on_closed_pipe();
    }
    let data = cli.data;
    match cli.cmd {
        Cmd::Init => {
            Storage::open(&data).with_context(|| format!("creating {}", data.display()))?;
            println!("initialised {}", data.display());
        }
        Cmd::Key { cmd } => match cmd {
            KeyCmd::Gen { file } => {
                key_dir(&file)?;
                let k = KeyPair::generate();
                k.save(&file)?;
                println!("{}", k.public());
            }
            KeyCmd::Pub { file } => println!("{}", KeyPair::load(&file)?.public()),
            KeyCmd::Link { file } => {
                key_dir(&file)?;
                LinkKey::generate().save(&file)?;
                println!("link key written to {}", file.display());
            }
            KeyCmd::Trust { file, pubkeys, threshold } => {
                let keys = pubkeys
                    .iter()
                    .map(|p| mer_core::PubKey::from_hex(p).map_err(|_| anyhow!("not a public key: {p:?}")))
                    .collect::<Result<Vec<_>>>()?;
                if threshold > keys.len() {
                    bail!("threshold {threshold} is higher than the number of keys ({})", keys.len());
                }
                TrustStore::new(keys, threshold).save(&file)?;
                println!("trust file written to {}", file.display());
            }
        },
        Cmd::Repo { cmd } => {
            let st = open(&data)?;
            match cmd {
                RepoCmd::Add { name, format } => {
                    st.create_repo(&name, &format)?;
                    println!("repo {name} created");
                }
                RepoCmd::List => {
                    for r in st.meta().read(|t| t.repo_list())? {
                        println!("{:<20} {}", r.name, r.format);
                    }
                }
                RepoCmd::Snapshots { repo } => {
                    let r = st.repo(&repo)?;
                    let live = st.live(&repo)?.map(|l| l.seq);
                    for s in st.meta().read(|t| t.snapshot_list(r.id))? {
                        let mark = if Some(s.seq) == live { "  <- live" } else { "" };
                        println!(
                            "{:<5} {:<9} {:>8} files {:>10}{mark}",
                            s.seq,
                            s.state.as_str(),
                            s.entry_count,
                            human(s.total_bytes)
                        );
                    }
                }
                RepoCmd::SyncDir { repo, dir, publish } => sync_dir(&st, &repo, &dir, publish)?,
                RepoCmd::Private { repo, state } => {
                    let private = match state.as_str() {
                        "on" => true,
                        "off" => false,
                        other => bail!("expected on or off, got {other:?}"),
                    };
                    let r = st.repo(&repo)?;
                    st.meta().write(|t| {
                        t.repo_set_private(r.id, private)?;
                        t.audit(mer_storage::now_ms(), "cli", "repo.settings", &format!("{repo} private={private}"))?;
                        Ok(())
                    })?;
                    println!("repo {repo}: {}", if private { "an access token is now required" } else { "open to every client" });
                }
                RepoCmd::Stale { repo, days } => {
                    let limit = match days.as_str() {
                        "off" => None,
                        d => Some(d.parse::<u32>().ok().filter(|d| (1..=3650).contains(d)).ok_or_else(|| anyhow!("expected a number of days (1 to 3650) or off, got {d:?}"))?),
                    };
                    let r = st.repo(&repo)?;
                    st.meta().write(|t| {
                        t.repo_set_stale_days(r.id, limit)?;
                        t.audit(mer_storage::now_ms(), "cli", "repo.settings", &format!("{repo} stale_after_days={limit:?}"))?;
                        Ok(())
                    })?;
                    match limit {
                        Some(d) => println!("repo {repo}: reported as out of date when what is published is older than {d} days"),
                        None => println!("repo {repo}: never reported as out of date"),
                    }
                }
                RepoCmd::Quota { repo, bytes } => {
                    let r = st.repo(&repo)?;
                    let q = parse_size(&bytes)?;
                    st.meta().write(|t| t.repo_set_quota(r.id, (q > 0).then_some(q)))?;
                    println!("repo {repo}: quota {}", if q > 0 { human(q) } else { "removed".into() });
                }
            }
        }
        Cmd::Approve { repo, seq } => {
            open(&data)?.decide(&repo, seq, true, "cli")?;
            println!("{repo}@{seq} approved");
        }
        Cmd::Reject { repo, seq } => {
            open(&data)?.decide(&repo, seq, false, "cli")?;
            println!("{repo}@{seq} rejected");
        }
        Cmd::Publish { repo, seq } => {
            open(&data)?.publish(&repo, seq, "cli")?;
            println!("{repo}@{seq} is live");
        }
        Cmd::Rollback { repo, seq } => {
            open(&data)?.rollback(&repo, seq, "cli")?;
            println!("{repo} rolled back to {seq}");
        }
        Cmd::Get { repo, path, out } => {
            let st = open(&data)?;
            match st.get(&repo, &path)? {
                Lookup::Found(e) => {
                    let mut src = st.open_blob(&e.digest, None)?;
                    match out {
                        Some(file) => {
                            std::io::copy(&mut src, &mut std::fs::File::create(&file)?)?;
                            eprintln!("{} bytes, sha256 {}", e.size, e.digest);
                        }
                        None => {
                            std::io::copy(&mut src, &mut std::io::stdout().lock())?;
                        }
                    }
                }
                Lookup::Miss => bail!("{repo}: {path} not found (recorded on the wishlist)"),
                Lookup::NotPublished => bail!("{repo}: nothing has been published yet"),
            }
        }
        Cmd::Export { cmd } => {
            let st = open(&data)?;
            match cmd {
                ExportCmd::Seal { channel: ch, key, segment_size, step_window } => {
                    let key = key.unwrap_or_else(|| run::key_path(&data, "bundle.key"));
                    let key = KeyPair::load(&key).with_context(|| format!("reading the bundle signing key {} (--key)", key.display()))?;
                    let opts = SealOptions {
                        segment_size: u32::try_from(parse_size(&segment_size)?)
                            .map_err(|_| anyhow!("segment size too large"))?,
                        step_window,
                        collector: "mer".into(),
                    };
                    match seal_bundle(&st, channel(&ch)?, &[&key], &opts)? {
                        None => println!("nothing changed since the last bundle"),
                        Some(b) => println!(
                            "sealed bundle {} (id {}): {} blobs, {} in {} segments",
                            b.seq(),
                            &b.id().to_hex()[..16],
                            b.blob_count(),
                            human(b.stream_len()),
                            b.params().segment_count
                        ),
                    }
                }
                ExportCmd::Media { channel: ch, seq, out, volume_size } => {
                    let b = SealedBundle::open(&st, channel(&ch)?, seq)?;
                    let vols = mer_transport_media::write_volumes(&b, &out, parse_size(&volume_size)?)?;
                    println!("bundle {seq}: {} volume(s) written to {}", vols.len(), out.display());
                    for v in vols {
                        println!("  {}  {}", v.display(), human(std::fs::metadata(&v)?.len()));
                    }
                }
                ExportCmd::Diode { channel: ch, seq, to, link_key, rate_mbit, passes, overhead } => {
                    let b = SealedBundle::open(&st, channel(&ch)?, seq)?;
                    let sock = std::net::UdpSocket::bind("0.0.0.0:0")?;
                    sock.connect(&to).with_context(|| format!("resolving {to}"))?;
                    let cfg = SenderConfig {
                        rate_bps: (rate_mbit * 1_000_000.0) as u64,
                        overhead,
                        ..Default::default()
                    };
                    let session = (mer_storage::now_ms() / 1000) as u32;
                    let mut tx = Sender::new(sock, LinkKey::load(&link_key)?, session, cfg);
                    for pass in 0..passes {
                        let s = tx.send_pass(&b, pass)?;
                        println!("bundle {seq} pass {pass}: {} packets, {}", s.packets, human(s.bytes));
                    }
                }
            }
        }
        Cmd::Import { cmd } => match cmd {
            ImportCmd::Media { dir, trust, auto_publish } => {
                let vault = open_vault(&data, trust, auto_publish)?;
                let rep = mer_transport_media::import_dir(&dir, vault.as_ref())?;
                println!(
                    "{} volume(s) read: {} segments new, {} already held, {} damaged",
                    rep.volumes_read, rep.slots_accepted, rep.slots_already_had, rep.slots_damaged
                );
                for (path, why) in &rep.skipped {
                    println!("  skipped {}: {why}", path.display());
                }
                for (id, missing) in &rep.bundles {
                    if !missing.is_empty() {
                        let ranges: Vec<String> = missing.iter().map(|r| format!("{}..{}", r.start, r.end)).collect();
                        println!(
                            "  bundle {} still needs segments {} (insert the next medium)",
                            &id.to_hex()[..16],
                            ranges.join(", ")
                        );
                    }
                }
                for report in vault.import_ready()? {
                    print_import(&report);
                }
            }
            ImportCmd::Diode { listen, link_key, trust, auto_publish, idle_exit } => {
                let vault = open_vault(&data, trust, auto_publish)?;
                let sock = std::net::UdpSocket::bind(&listen).with_context(|| format!("binding {listen}"))?;
                println!("listening on {listen}");
                let mut rx = Receiver::new(vault.clone(), LinkKey::load(&link_key)?, ReceiverConfig::default());
                let mut failure = None;
                rx.run(&sock, idle_exit.map(Duration::from_secs), &mut |ev| {
                    match ev {
                        RxEvent::SegmentStored { bundle, .. } if vault.missing(&bundle).is_empty() => {
                            match vault.import_ready() {
                                Ok(reports) => reports.iter().for_each(print_import),
                                Err(e) => {
                                    failure = Some(e);
                                    return false;
                                }
                            }
                        }
                        RxEvent::PassEnded { seq, pass } => {
                            for s in vault.staged().iter().filter(|s| s.seq == seq) {
                                println!(
                                    "bundle {seq} pass {pass} ended: {} of {} segments",
                                    s.segments_have, s.segments_total
                                );
                            }
                        }
                        _ => {}
                    }
                    true
                })?;
                let s = rx.stats();
                println!(
                    "link: {} packets, {} lost, {} bad MAC, {} malformed, {} segments rebuilt",
                    s.packets, s.lost, s.bad_mac, s.malformed, s.segments_completed
                );
                if let Some(e) = failure {
                    return Err(e.into());
                }
            }
            ImportCmd::Retry { channel: ch, trust, auto_publish } => {
                let vault = open_vault(&data, trust, auto_publish)?;
                for r in vault.apply_pending(&channel(&ch)?)? {
                    println!("repo {:<20} at bundle {:<4} {:?} {}", r.repo, r.applied_seq, r.state, r.detail);
                }
            }
        },
        Cmd::Apt { cmd } => match cmd {
            AptCmd::Keygen { gnupghome, name } => {
                let gnupghome = gnupghome.unwrap_or_else(|| run::key_path(&data, "gnupg"));
                let key = mer_format_apt::SiteKey::generate(&gnupghome, &name)?;
                println!("site key created in {}", gnupghome.display());
                print!("{}", String::from_utf8_lossy(&key.public_armored()?));
            }
            AptCmd::Sync {
                repo,
                upstream,
                suite,
                components,
                architectures,
                packages,
                recommends,
                keyring,
                gnupghome,
                ignore_valid_until,
                origin,
                allow_hosts,
            } => {
                let st = open(&data)?;
                let up = mer_fetch::upstream_with_hosts(&upstream, &allow_hosts)?;
                note_proxy(&upstream);
                let gnupghome = gnupghome.unwrap_or_else(|| run::key_path(&data, "gnupg"));
                let site = mer_format_apt::SiteKey::open(&gnupghome).with_context(|| format!("the apt site key in {} (--gnupghome)", gnupghome.display()))?;
                let cfg = mer_format_apt::AptConfig {
                    suite,
                    components,
                    architectures,
                    packages,
                    recommends,
                    keyring,
                    ignore_valid_until,
                    origin,
                };
                println!("syncing {repo} from {} (suite {})", up.describe(), cfg.suite);
                let rep = mer_format_apt::sync(&st, &repo, up.as_ref(), &cfg, &site, mer_storage::now_ms() / 1000)?;
                println!(
                    "upstream signature verified; {} packages upstream, {} selected ({})",
                    rep.upstream_packages,
                    rep.selected,
                    human(rep.total_bytes)
                );
                println!(
                    "downloaded {} ({}), {} already in the store",
                    rep.downloaded,
                    human(rep.downloaded_bytes),
                    rep.reused
                );
                for (pkg, dep) in &rep.unresolved {
                    println!("  WARNING: {pkg} depends on {dep}, which upstream does not provide");
                }
                match rep.snapshot {
                    Some(seq) => println!("repo {repo}: snapshot {seq} sealed"),
                    None => println!("repo {repo}: no change"),
                }
            }
        },
        Cmd::Pypi { cmd } => match cmd {
            PypiCmd::Sync { repo, index_url, requirements, pythons, arch, libcs, sdists, pre, allow_hosts } => {
                let st = open(&data)?;
                let sdists = match sdists.as_str() {
                    "never" => mer_format_pypi::Sdists::Never,
                    "if-no-wheel" => mer_format_pypi::Sdists::IfNoWheel,
                    "always" => mer_format_pypi::Sdists::Always,
                    other => bail!("--sdists must be never, if-no-wheel or always, got {other:?}"),
                };
                // The collector contacts the index host, the host PyPI serves
                // files from, and whatever else was explicitly allowed.
                let mut hosts = allow_hosts;
                let index_host = mer_fetch::host_of(&index_url).ok_or_else(|| anyhow!("{index_url:?} is not an http(s) URL"))?;
                if index_host == "pypi.org" {
                    hosts.push("files.pythonhosted.org".into());
                }
                hosts.push(index_host);
                let client = http_client(&hosts);
                let cfg = mer_format_pypi::PyConfig { index_url, requirements, pythons, arch, libcs, sdists, prereleases: pre };
                println!("syncing {repo} from {} (allowed hosts: {})", cfg.index_url, hosts.join(", "));
                let rep = mer_format_pypi::sync(&st, &repo, &client, &cfg)?;
                for (name, version) in &rep.projects {
                    println!("  {name} {version}");
                }
                println!(
                    "{} projects, {} files; downloaded {} ({}), {} already in the store",
                    rep.projects.len(),
                    rep.files,
                    rep.downloaded,
                    human(rep.downloaded_bytes),
                    rep.reused
                );
                for w in &rep.warnings {
                    println!("  WARNING: {w}");
                }
                match rep.snapshot {
                    Some(seq) => println!("repo {repo}: snapshot {seq} sealed"),
                    None => println!("repo {repo}: no change"),
                }
            }
        },
        Cmd::Npm { cmd } => match cmd {
            NpmCmd::Sync { repo, registry, packages, os, cpu, libc, allow_hosts } => {
                let st = open(&data)?;
                let mut hosts = allow_hosts;
                hosts.push(mer_fetch::host_of(&registry).ok_or_else(|| anyhow!("{registry:?} is not an http(s) URL"))?);
                let client = http_client(&hosts);
                let cfg = mer_format_npm::NpmConfig { registry, packages, os, cpu, libc };
                println!("syncing {repo} from {} (allowed hosts: {})", cfg.registry, hosts.join(", "));
                let rep = mer_format_npm::sync(&st, &repo, &client, &cfg)?;
                println!(
                    "{} packages, {} versions; downloaded {} ({}), {} already in the store",
                    rep.packages,
                    rep.versions,
                    rep.downloaded,
                    human(rep.downloaded_bytes),
                    rep.reused
                );
                for w in &rep.warnings {
                    println!("  WARNING: {w}");
                }
                match rep.snapshot {
                    Some(seq) => println!("repo {repo}: snapshot {seq} sealed"),
                    None => println!("repo {repo}: no change"),
                }
            }
        },
        Cmd::Oci { cmd } => match cmd {
            OciCmd::Sync { repo, registry, images, platforms, allow_hosts } => {
                let st = open(&data)?;
                let mut hosts = allow_hosts;
                let host = mer_fetch::host_of(&registry).ok_or_else(|| anyhow!("{registry:?} is not an http(s) URL"))?;
                // Where well-known registries hand out pull tokens and send
                // blob downloads (the collector follows redirects only to
                // allowed hosts).
                let extra: &[&str] = match host.as_str() {
                    "registry-1.docker.io" => &["auth.docker.io", "production.cloudfront.docker.com", "production.cloudflare.docker.com"],
                    "quay.io" => &["cdn01.quay.io", "cdn02.quay.io", "cdn03.quay.io"],
                    "ghcr.io" => &["pkg-containers.githubusercontent.com"],
                    _ => &[],
                };
                hosts.extend(extra.iter().map(|h| h.to_string()));
                hosts.push(host);
                hosts.sort();
                hosts.dedup();
                let client = http_client(&hosts);
                let cfg = mer_format_oci::OciConfig { registry, images, platforms };
                println!("syncing {repo} from {} (allowed hosts: {})", cfg.registry, hosts.join(", "));
                let rep = mer_format_oci::sync(&st, &repo, &client, &cfg)?;
                for (image, digest) in &rep.images {
                    println!("  {image} -> {digest}");
                }
                println!(
                    "{} image manifests, {} blobs; downloaded {} ({}), {} already in the store",
                    rep.manifests,
                    rep.blobs,
                    rep.downloaded,
                    human(rep.downloaded_bytes),
                    rep.reused
                );
                for w in &rep.warnings {
                    println!("  WARNING: {w}");
                }
                match rep.snapshot {
                    Some(seq) => println!("repo {repo}: snapshot {seq} sealed"),
                    None => println!("repo {repo}: no change"),
                }
            }
        },
        Cmd::Nuget { cmd } => match cmd {
            NugetCmd::Sync { repo, feed, packages, frameworks, pre, allow_hosts } => {
                let st = open(&data)?;
                let mut hosts = allow_hosts;
                hosts.push(mer_fetch::host_of(&feed).ok_or_else(|| anyhow!("{feed:?} is not an http(s) URL"))?);
                let client = http_client(&hosts);
                let cfg = mer_format_nuget::NugetConfig { service_index: feed, packages, frameworks, prerelease: pre };
                println!("syncing {repo} from {} (allowed hosts: {})", cfg.service_index, hosts.join(", "));
                let rep = mer_format_nuget::sync(&st, &repo, &client, &cfg)?;
                println!(
                    "{} packages, {} versions; downloaded {} ({}), {} already in the store",
                    rep.packages,
                    rep.versions,
                    rep.downloaded,
                    human(rep.downloaded_bytes),
                    rep.reused
                );
                for w in &rep.warnings {
                    println!("  WARNING: {w}");
                }
                match rep.snapshot {
                    Some(seq) => println!("repo {repo}: snapshot {seq} sealed"),
                    None => println!("repo {repo}: no change"),
                }
            }
        },
        Cmd::Cargo { cmd } => match cmd {
            CargoCmd::Sync { repo, index, crates, lockfiles, rust_version, allow_hosts } => {
                let st = open(&data)?;
                let url = index.strip_prefix("sparse+").unwrap_or(&index);
                let mut hosts = allow_hosts;
                hosts.push(mer_fetch::host_of(url).ok_or_else(|| anyhow!("{index:?} is not an http(s) URL"))?);
                if hosts.iter().any(|h| h == "index.crates.io") {
                    hosts.push("static.crates.io".into());
                }
                let mut locks = Vec::new();
                for path in &lockfiles {
                    locks.push(std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?);
                }
                let client = http_client(&hosts);
                let cfg = mer_format_cargo::CargoConfig { index, crates, lockfiles: locks, rust_version };
                println!("syncing {repo} from {} (allowed hosts: {})", cfg.index, hosts.join(", "));
                let rep = mer_format_cargo::sync(&st, &repo, &client, &cfg)?;
                println!(
                    "{} crates, {} versions; downloaded {} ({}), {} already in the store",
                    rep.crates,
                    rep.versions,
                    rep.downloaded,
                    human(rep.downloaded_bytes),
                    rep.reused
                );
                for w in &rep.warnings {
                    println!("  WARNING: {w}");
                }
                match rep.snapshot {
                    Some(seq) => println!("repo {repo}: snapshot {seq} sealed"),
                    None => println!("repo {repo}: no change"),
                }
            }
        },
        Cmd::Go { cmd } => match cmd {
            GoCmd::Sync { repo, proxy, sumdb, no_sumdb, modules, gomods, gosums, allow_hosts } => {
                let st = open(&data)?;
                let sumdb = (!no_sumdb).then_some(sumdb);
                let mut hosts = allow_hosts;
                for url in std::iter::once(&proxy).chain(sumdb.iter()) {
                    hosts.push(mer_fetch::host_of(url).ok_or_else(|| anyhow!("{url:?} is not an http(s) URL"))?);
                }
                let read = |paths: &[PathBuf]| -> Result<Vec<String>> {
                    paths.iter().map(|p| std::fs::read_to_string(p).with_context(|| format!("reading {}", p.display()))).collect()
                };
                let cfg = mer_format_go::GoConfig { proxy, sumdb, modules, gomods: read(&gomods)?, gosums: read(&gosums)? };
                let client = http_client(&hosts);
                println!("syncing {repo} from {} (allowed hosts: {})", cfg.proxy, hosts.join(", "));
                let rep = mer_format_go::sync(&st, &repo, &client, &cfg)?;
                println!(
                    "{} modules, {} zips, {} go.mod files; downloaded {} ({}), {} already in the store, {} without a checksum",
                    rep.modules,
                    rep.zips,
                    rep.gomods,
                    rep.downloaded,
                    human(rep.downloaded_bytes),
                    rep.reused,
                    rep.unverified
                );
                for w in &rep.warnings {
                    println!("  WARNING: {w}");
                }
                match rep.snapshot {
                    Some(seq) => println!("repo {repo}: snapshot {seq} sealed"),
                    None => println!("repo {repo}: no change"),
                }
            }
        },
        Cmd::Helm { cmd } => match cmd {
            HelmCmd::Sync { repo, upstream, charts, allow_hosts } => {
                let st = open(&data)?;
                let mut hosts = allow_hosts;
                hosts.push(mer_fetch::host_of(&upstream).ok_or_else(|| anyhow!("{upstream:?} is not an http(s) URL"))?);
                // GitHub release downloads redirect to its asset hosts.
                if hosts.iter().any(|h| h == "github.com") {
                    hosts.extend(["release-assets.githubusercontent.com".to_string(), "objects.githubusercontent.com".to_string()]);
                }
                hosts.sort();
                hosts.dedup();
                let client = http_client(&hosts);
                let cfg = mer_format_helm::HelmConfig { repo: upstream, charts };
                println!("syncing {repo} from {} (allowed hosts: {})", cfg.repo, hosts.join(", "));
                let rep = mer_format_helm::sync(&st, &repo, &client, &cfg)?;
                println!(
                    "{} charts, {} versions; downloaded {} ({}), {} already in the store, {} without a digest",
                    rep.charts,
                    rep.versions,
                    rep.downloaded,
                    human(rep.downloaded_bytes),
                    rep.reused,
                    rep.unverified
                );
                for w in &rep.warnings {
                    println!("  WARNING: {w}");
                }
                match rep.snapshot {
                    Some(seq) => println!("repo {repo}: snapshot {seq} sealed"),
                    None => println!("repo {repo}: no change"),
                }
            }
        },
        Cmd::Composer { cmd } => match cmd {
            ComposerCmd::Sync { repo, upstream, packages, lockfiles, php, pre, allow_hosts } => {
                let st = open(&data)?;
                let mut hosts = allow_hosts;
                hosts.push(mer_fetch::host_of(&upstream).ok_or_else(|| anyhow!("{upstream:?} is not an http(s) URL"))?);
                // Packagist points most archives at GitHub, fetched from codeload.
                hosts.push("codeload.github.com".into());
                hosts.sort();
                hosts.dedup();
                let client = http_client(&hosts);
                let cfg = mer_format_composer::ComposerConfig { upstream, packages, lockfiles, php, pre };
                println!("syncing {repo} from {} (allowed hosts: {})", cfg.upstream, hosts.join(", "));
                let rep = mer_format_composer::sync(&st, &repo, &client, &cfg)?;
                println!("{} packages; downloaded {} ({}), {} already in the store", rep.packages, rep.downloaded, human(rep.downloaded_bytes), rep.reused);
                for w in &rep.warnings {
                    println!("  WARNING: {w}");
                }
                match rep.snapshot {
                    Some(seq) => println!("repo {repo}: snapshot {seq} sealed"),
                    None => println!("repo {repo}: no change"),
                }
            }
        },
        Cmd::Gem { cmd } => match cmd {
            GemCmd::Sync { repo, upstream, gems, lockfiles, ruby, platforms, pre, allow_hosts } => {
                let st = open(&data)?;
                let mut hosts = allow_hosts;
                hosts.push(mer_fetch::host_of(&upstream).ok_or_else(|| anyhow!("{upstream:?} is not an http(s) URL"))?);
                hosts.sort();
                hosts.dedup();
                let client = http_client(&hosts);
                let cfg = mer_format_gem::GemConfig { upstream, gems, lockfiles, ruby, platforms, pre };
                println!("syncing {repo} from {} (allowed hosts: {})", cfg.upstream, hosts.join(", "));
                let rep = mer_format_gem::sync(&st, &repo, &client, &cfg)?;
                println!("{} gems; downloaded {} ({}), {} already in the store", rep.gems, rep.downloaded, human(rep.downloaded_bytes), rep.reused);
                for w in &rep.warnings {
                    println!("  WARNING: {w}");
                }
                match rep.snapshot {
                    Some(seq) => println!("repo {repo}: snapshot {seq} sealed"),
                    None => println!("repo {repo}: no change"),
                }
            }
        },
        Cmd::Apk { cmd } => match cmd {
            ApkCmd::Sync { repo, upstreams, mut packages, packages_from, arches, keys, allow_hosts } => {
                let st = open(&data)?;
                for f in &packages_from {
                    packages.extend(package_list(f)?);
                }
                packages.sort();
                packages.dedup();
                if packages.is_empty() {
                    bail!("name a package (--package) or a list of them (--packages-from)");
                }
                let mut hosts = allow_hosts;
                for u in &upstreams {
                    hosts.push(mer_fetch::host_of(u).ok_or_else(|| anyhow!("{u:?} is not an http(s) URL"))?);
                }
                hosts.sort();
                hosts.dedup();
                let client = http_client(&hosts);
                let cfg = mer_format_apk::ApkConfig { upstreams, packages, arches, keys };
                println!("syncing {repo} from {} (allowed hosts: {})", cfg.upstreams.join(", "), hosts.join(", "));
                let rep = mer_format_apk::sync(&st, &repo, &client, &cfg)?;
                println!("{} packages; downloaded {} ({}), {} already in the store", rep.packages, rep.downloaded, human(rep.downloaded_bytes), rep.reused);
                for w in &rep.warnings {
                    println!("  WARNING: {w}");
                }
                match rep.snapshot {
                    Some(seq) => println!("repo {repo}: snapshot {seq} sealed"),
                    None => println!("repo {repo}: no change"),
                }
            }
        },
        Cmd::Rpm { cmd } => match cmd {
            RpmCmd::Sync { repo, upstreams, packages, arches, keyring, allow_hosts } => {
                let st = open(&data)?;
                let mut hosts = allow_hosts;
                for u in &upstreams {
                    hosts.push(mer_fetch::host_of(u).ok_or_else(|| anyhow!("{u:?} is not an http(s) URL"))?);
                }
                hosts.sort();
                hosts.dedup();
                let client = http_client(&hosts);
                let cfg = mer_format_rpm::RpmConfig { upstreams, packages, arches, keyring };
                println!("syncing {repo} from {} (allowed hosts: {})", cfg.upstreams.join(", "), hosts.join(", "));
                let rep = mer_format_rpm::sync(&st, &repo, &client, &cfg)?;
                println!("{} packages; downloaded {} ({}), {} already in the store", rep.packages, rep.downloaded, human(rep.downloaded_bytes), rep.reused);
                for w in &rep.warnings {
                    println!("  WARNING: {w}");
                }
                match rep.snapshot {
                    Some(seq) => println!("repo {repo}: snapshot {seq} sealed"),
                    None => println!("repo {repo}: no change"),
                }
            }
        },
        Cmd::Maven { cmd } => match cmd {
            MavenCmd::Sync { repo, upstream, artifacts, m2_dirs, allow_hosts } => {
                let st = open(&data)?;
                let mut hosts = allow_hosts;
                hosts.push(mer_fetch::host_of(&upstream).ok_or_else(|| anyhow!("{upstream:?} is not an http(s) URL"))?);
                let client = http_client(&hosts);
                let cfg = mer_format_maven::MavenConfig { repo: upstream, artifacts, m2_dirs };
                println!("syncing {repo} from {} (allowed hosts: {})", cfg.repo, hosts.join(", "));
                let rep = mer_format_maven::sync(&st, &repo, &client, &cfg)?;
                println!(
                    "{} files; downloaded {} ({}), {} already in the store, {} without a checksum",
                    rep.files,
                    rep.downloaded,
                    human(rep.downloaded_bytes),
                    rep.reused,
                    rep.unverified
                );
                for w in &rep.warnings {
                    println!("  WARNING: {w}");
                }
                match rep.snapshot {
                    Some(seq) => println!("repo {repo}: snapshot {seq} sealed"),
                    None => println!("repo {repo}: no change"),
                }
            }
        },
        Cmd::Serve { listen, admin_listen, no_admin, public_url, site_role, tls_cert, tls_key, threads, max_connections, quiet, jobs, files, bundle_key, apt_gnupghome, clients, ldap } => {
            let tls = match (tls_cert, tls_key) {
                (Some(c), Some(k)) => Some(read_tls(&c, &k)?),
                _ => None,
            };
            let opts = ServeOpts { listen, admin_listen, no_admin, public_url, site_role, tls, threads, max_connections, quiet, jobs, files, bundle_key, apt_gnupghome, clients, ldap, setup_token: false, health_file: Some(run::listeners_file(&data)), own_certificate: None };
            serve(&data, opts)?;
        }
        Cmd::Run(args) => {
            let opts = run::prepare(&data, args)?;
            serve(&data, opts)?;
        }
        Cmd::Healthcheck => run::healthcheck(&data)?,
        Cmd::User { cmd } => {
            let auth = mer_auth::Auth::new(open(&data)?);
            match cmd {
                UserCmd::Add { name, role, password_stdin } => {
                    let role = mer_auth::Role::parse(&role)?;
                    let (password, generated) = read_or_generate_password(password_stdin)?;
                    auth.create_user(&name, &password, role, "cli")?;
                    println!("user {name} created with role {}", role.as_str());
                    if generated {
                        println!("password (shown once): {password}");
                    }
                }
                UserCmd::List => {
                    for u in auth.users()? {
                        println!("{:<24} {:<9} {}", u.name, u.role, if u.disabled { "disabled" } else { "active" });
                    }
                }
                UserCmd::Passwd { name, password_stdin } => {
                    let (password, generated) = read_or_generate_password(password_stdin)?;
                    auth.set_password(&name, &password, "cli")?;
                    println!("password of {name} changed and their sessions ended");
                    if generated {
                        println!("password (shown once): {password}");
                    }
                }
                UserCmd::Role { name, role } => {
                    auth.update_user(&name, Some(mer_auth::Role::parse(&role)?), None, "cli")?;
                    println!("{name} is now {role}");
                }
                UserCmd::Disable { name } => {
                    auth.update_user(&name, None, Some(true), "cli")?;
                    println!("{name} disabled");
                }
                UserCmd::Enable { name } => {
                    auth.update_user(&name, None, Some(false), "cli")?;
                    println!("{name} enabled");
                }
            }
        }
        Cmd::Token { cmd } => {
            let auth = mer_auth::Auth::new(open(&data)?);
            match cmd {
                TokenCmd::Add { name, repo } => {
                    let secret = auth.create_token(&name, repo.as_deref(), "cli")?;
                    println!("token {name} created for {}", repo.as_deref().unwrap_or("every repository"));
                    println!("secret (shown once): {secret}");
                }
                TokenCmd::List => {
                    for t in auth.tokens()? {
                        println!(
                            "{:<24} {:<20} {}",
                            t.name,
                            t.repo.as_deref().unwrap_or("*"),
                            if t.revoked { "revoked" } else { "active" }
                        );
                    }
                }
                TokenCmd::Revoke { name } => {
                    auth.revoke_token(&name, "cli")?;
                    println!("token {name} revoked");
                }
            }
        }
        Cmd::Status => status(&open(&data)?.clone())?,
        Cmd::Wishlist { limit } => {
            let st = open(&data)?;
            let misses = st.meta().read(|t| t.miss_list(limit))?;
            if misses.is_empty() {
                println!("no misses recorded");
            }
            for m in misses {
                println!("{:>6}x  {}  {}", m.count, m.repo, m.path);
            }
        }
        Cmd::Gc { grace_hours } => {
            let r = open(&data)?.gc(grace_hours * 3_600_000)?;
            println!(
                "{} unreferenced blob(s), {} deleted, {} freed",
                r.orphaned,
                r.deleted,
                human(r.bytes_freed)
            );
        }
        Cmd::Compact { repo, keep_from } => {
            let n = open(&data)?.compact(&repo, keep_from, "cli")?;
            println!("{repo}: history before snapshot {keep_from} dropped ({n} old versions); run `mer gc` to free space");
        }
        Cmd::Fsck { deep } => {
            let r = open(&data)?.fsck(deep)?;
            println!(
                "{} blobs checked, {} missing, {} corrupt, {} without a database row",
                r.checked,
                r.missing.len(),
                r.corrupt.len(),
                r.unknown.len()
            );
            for d in r.missing.iter().chain(&r.corrupt) {
                println!("  damaged: {d}");
            }
            if !r.is_clean() {
                bail!("store is damaged");
            }
        }
        Cmd::Audit { limit } => {
            let st = open(&data)?;
            match st.meta().read(|t| t.audit_verify())? {
                Ok(n) => println!("audit chain intact: {n} entries"),
                Err(seq) => bail!("AUDIT LOG TAMPERED: chain breaks at entry {seq}"),
            }
            for row in st.meta().read(|t| t.audit_list(limit))?.iter().rev() {
                println!("{:>5}  {:<22} {:<18} {}", row.seq, row.actor, row.action, row.detail);
            }
        }
    }
    Ok(())
}
