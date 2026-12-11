# Changelog

All notable changes to this project are recorded here. Versions follow [Semantic Versioning](https://semver.org).

## [Unreleased]

## [1.5.0] - 2026-12-11

### Security

Release 1.4.0 could be taken down by any client that can reach it, without signing in. All of these are fixed, and `scripts/attack.sh` repeats each attack against a server and checks that it stays up:

- A request stating a body of 2^40 bytes ended the process. Bodies are now capped: 64 KiB for the panel's API; elsewhere nothing takes a body, so up to 1 MiB is read and dropped, never kept (a thousand unfinished 1 MiB bodies would otherwise hold over a gigabyte); a larger stated length gets 413 without being read.
- About 500 idle connections exhausted the open-file limit and stopped the listener for good. Connections are capped (`--max-connections`, within the open-file limit, which is raised to its hard maximum); beyond the cap new ones wait, idle ones are closed after 20 seconds, or 2 seconds when the server is crowded (TLS handshakes after 10, or 2), and the listener never stops.
- One client address may hold a quarter of the connections (`--max-connections-per-client`; an IPv6 /64 counts as one address). Beyond that its own connection idle the longest is closed to make room, or the new one is refused. Without this, one client reading each download a little now and then held every slot, and no one else could connect.
- Eight downloads whose clients stopped reading blocked every other request. Files are now sent a chunk at a time without holding a thread; a download with no progress for 60 seconds is closed, and while the server is crowded also one slower than 16 KiB/s over 30 seconds.
- With TLS, a ClientHello followed by close_notify kept a core busy for good (RUSTSEC-2024-0336, in rustls 0.20).
- One header line of hundreds of MiB was read into memory. Headers are limited to 64 KiB and 100 lines, sent within 20 seconds.
- Failed sign-ins each hashed a password with a fresh 19 MiB buffer, and five failures from anyone locked a user out. Attempts are now limited per client address before any hashing, a lockout applies to one name from one address, a few hashes run at a time in buffers that are reused, and names over 64 characters or passwords over 1024 are refused unchecked (and do not bloat the audit log). When the tables of attempts and lockouts are full (10,000 entries), entries that hold nothing back any more are dropped first; before, any flood of addresses cleared every lockout.
- A mirrored HTML page opened in a browser ran its script with the panel's origin. Everything served from a repository now carries `Content-Security-Policy: sandbox allow-downloads` (file links on mirrored pages, such as pip's simple pages, still download when clicked).
- `/metrics` and the repository list at `/` named private repositories to anyone. They are now listed only for a signed-in user or a token that reads them. Asking for a private repository by name still answers 401 where an unknown one answers 404: docker, mvn and dnf send their token only after a 401.
- The limits per client address need the real client: behind a reverse proxy every client has the proxy's address, and a few wrong passwords would lock every user out. `--trusted-proxies` (`MER_TRUSTED_PROXIES`) names the proxies; the client is then taken from `X-Forwarded-For`, for the sign-in limits, the access log and the Traffic page. Bytes that are not text, written by the client before the address its proxy appends, do not hide that address. A port Docker publishes on loopback (the panel in `compose-vault.yml`) still shows every browser on that host as one address.
- Requests for ever new missing paths filled the disk with wishes. The wishlist now holds 20,000 at most, the oldest wishes asked for only once making room for new ones, then those not asked for in a day (so made-up paths asked for twice keep new wishes out for a day at most); one client address adds at most 100 new wishes per 5 seconds, and paths over 512 bytes are not wishes.
- A TLS key in SEC1 form (`EC PRIVATE KEY`) crashed `mer serve` at start. RSA, PKCS#8 and SEC1 keys are accepted.

### Upgrading

No database or bundle format change: the schema stays at version 5, and the collector and the vault can be upgraded in either order (a 1.4.0 vault imports bundles sealed by 1.5.0).

- **Installer**: run `install.sh` again with the new release. It keeps the keys, the trust file, the TLS certificate, the users and an existing `sync.sh`. On a collector whose bundle key or apt site key is missing although bundles were sealed or apt repositories exist, it stops instead of making a new key.
- **Image**: the default command is now `mer run` (it was `--help`). Containers started with a command of their own, such as `serve ...`, run as before. For `mer run`, set `MER_ROLE` and keep mounting the old `/keys` volume: when only they exist, `/keys/bundle.key` and `/keys/gnupg` are used as they are, so vaults and apt clients keep trusting the collector (or name them with `MER_BUNDLE_KEY` and `MER_APT_GNUPGHOME`). It never makes a new bundle key once bundles were sealed, nor a new apt site key once an apt repository exists: it stops, makes nothing and says what to mount (`MER_NEW_KEYS=true` makes new ones on purpose). Two different keys of one name in `/data/keys` and `/keys` stop the start.
- **Addresses with `mer run`**: packages on HTTPS port 8443 and the panel on 9443, with a self-signed certificate made in `/data/tls`; 1.4.0's guide served packages on 8080 and the panel on 8443 with `--admin-listen`, else on 8080 too. Point clients at `https://<host>:8443/<repo>/` and have them trust `/data/tls/cert.pem`, or keep the old addresses with `MER_LISTEN` and `MER_PANEL_LISTEN`, and your certificate in `MER_TLS_CERT` and `MER_TLS_KEY` or `MER_PLAIN_HTTP=true` for plain HTTP (the panel always has a listener of its own under `mer run`).
- **Health check**: the image now has one. A long-running container that runs neither `mer run` nor `mer serve` (such as `sleep infinity` for `docker exec`, or `mer import diode`) needs `--no-healthcheck`, or it is marked unhealthy.
- **Behind a reverse proxy**, name it with `--trusted-proxies`: otherwise all clients count as the proxy's one address, which may hold only a quarter of the connections.
- Garbage collection from the panel is for admins only (it was for operators).

The guide's "Upgrades" has the details.

### Added

- One image for both sides. `mer run` (the image's default command) starts a collector or a vault from `MER_ROLE` and other `MER_*` variables or flags, and makes what is missing under `/data`: the database; on the collector the bundle signing key and the apt site key, whose public parts it prints; on the vault the trust file, from `MER_TRUST_KEYS` or a mounted `MER_TRUST_FILE` (or it says how to add a key later); a self-signed TLS certificate unless one is given or `MER_PLAIN_HTTP` is set; the first administrator from `MER_ADMIN_PASSWORD_FILE`. Packages are served on port 8443 and the panel, with jobs, on 9443; jobs use `/media` when a volume is mounted there. There is no default password.
- Without a password file, `mer run` prints a one-time setup token. The panel's first-run screen asks for it to create the first administrator; it works once, only while no user exists, and guesses are limited per client address like sign-ins.
- `mer healthcheck`, used by the image's `HEALTHCHECK`: asks every listener `mer run` started for `/healthz`.
- `mer run` writes its role to `/data/role` and refuses to start the data as the other role later (data from before: sealed bundles mean a collector, imported ones a vault), so a typo in `MER_ROLE` cannot give a vault's data a signing key and a jobs panel.
- `mer run` warns when `MER_PUBLIC_URL` or `MER_TLS_NAMES` name a host its own certificate lacks (it is never made again by itself, since clients trust that file).
- `MER_*` variables set to nothing count as not set, so the Compose form `${VAR:-}` works for every one.
- The image sets `TMPDIR=/data/tmp`, so `docker exec <container> mer ...` works on a read-only root file system. `mer export seal` and `mer apt sync` (and `apt keygen`) find the keys in `<data>/keys` without options (or in `/keys`, where 1.4.0 kept them), or where `MER_BUNDLE_KEY` and `MER_APT_GNUPGHOME` say, as `mer run` does; in 1.4.0 they defaulted to `/keys/gnupg` and needed `--key`.
- As the first process of a container, `mer run` passes stop signals on to the server and reaps orphaned processes, so `docker stop` ends it cleanly with exit code 0. The image works with a read-only root file system and no capabilities (temporary files go under `/data/tmp`).
- `deploy/compose-collector.yml` and `deploy/compose-vault.yml`; `deploy/demo-image.sh` starts both roles from one built image, hardened, and runs the pipeline through both panels to a stock pip on a machine with no internet.
- `mer serve --site-role collector|vault` (or `MER_ROLE`): what this server is. The panel shows "Collector" or "Air-gapped vault" in its title and top bar, also on the sign-in page, and no longer has to guess. `install.sh` sets it for both roles.
- `mer serve --public-url`: the address package clients use. The web panel's client setup writes it into every line; without it the panel uses its own address when it shares the listener with the packages, and otherwise says that the address is a guess. `install.sh` sets it from `--public-url` or `--hostname`, and keeps it when run again.
- Client setup for a private repository has a field for a token, which is written into the lines (it stays in the page).
- Web panel, without a shell on the vault or collector:
  - Retry of repositories that wait for room or an earlier bundle (`mer import retry`), on the Transfers page and the Overview, as a job (operators). Raising or removing the size limit of a repository that waits for room retries by itself; on a server without jobs the panel says which command to run.
  - The Transfers page lists bundles partly received on the vault: segments arrived, segments still missing, when the last one came.
  - Sealed bundles are listed, newest first, with the repositories each carries, and written to disk from the list ("Write to disk") instead of by typing a number. Exports name the channel, so bundles of other channels can be written too.
  - "Free space…" (garbage collection) for admins, with a confirmation; a job where the server runs jobs.
  - Admins set the password of another local user ("Set password"); it ends that user's sessions.
  - Browse shows any snapshot, chosen in the dialog.
  - A vault that runs no jobs says how to import and retry on its command line and how to let the panel do it (`--admin-listen`), instead of the collector's command.

### Changed

- The HTTP server is now hyper on tokio, with TLS through rustls 0.23 (ring), replacing tiny_http and rustls 0.20. Request handlers are unchanged and synchronous. `TCP_NODELAY` is set, which removes a 40 ms wait per request on kept-alive connections. Download counters are written by a background thread instead of on a request.
- Files are sent from a few reused 256 KiB buffers instead of a new one per chunk. The static (musl) release binary had mapped a fresh buffer each time and taken a page fault per 4 KiB sent: with 8 clients on loopback it now sends about 15 GiB/s instead of 5, at 0.4 instead of 1.1 CPU seconds per GiB (the glibc build in the image is unchanged, about 20 GiB/s).
- `mer serve` stops cleanly on SIGTERM, SIGINT and SIGHUP: `docker stop` and `systemctl stop` finish within seconds (requests in progress get up to 3, on both listeners at once) instead of ending in SIGKILL, and the download counters are written.
- `--threads` now counts requests worked on at once, not connections; the default is 16 (was 8). New option `--max-connections` (default 1024).
- Requests other than GET and HEAD to a package path go to the format's handler, with the query string; none takes one yet, so they are refused as before, but after the repository is looked up and its token checked: 405 for a repository that exists and the client may read, otherwise 404 or 401 as for GET (`POST /v2/` gives a registry error in JSON). A body sent with them is read and dropped.
- Requests the server cannot read are answered by the HTTP layer: 400 for bad syntax (now also a raw backtick in the path, which got 404; raw UTF-8 paths and header values now work instead of dropping the connection) and 431 for headers over the limits. They reach no handler, so they are not in the access log; `mer_http_refused_requests_total` in `/metrics` counts them.
- Faster under load. Reads of the database use a pool of read-only connections, so package requests no longer queue behind each other, behind the web panel or behind writes. Requests for missing items (wishes) are counted in memory and written with the download counters, at most 5 seconds later (and on a clean stop), instead of one synchronous write each. Download counters are written early when 5,000 files wait (was 500). The Overview counts wishes instead of listing them, reuses its check of the audit chain until a row is added (the Audit log page always checks it in full), and the charts record sizes at most once a minute; the Overview and the charts no longer write anything. On a vault of 10,000 files on one machine: 13,500 to 155,700 requests per second at 32 connections; with 8 clients asking for missing files at the same time, 150 to 69,600 (missing files 148 to 66,700); with two clients polling the panel, 3,100 to 127,900, and the panel itself 152 to 610 calls per second.
- Garbage collection from the panel's API is for admins (it was for operators), is audited with the user's name, and keeps at least an hour of grace.
- Changing your own password through `users/<name>` is refused: it goes through "Change my password", which asks for the current one.
- Browsing a snapshot that does not exist answers 404 instead of an empty listing.
- The panel's session cookie is named after the port the browser uses (`mer_session_9443`), since browsers share cookies between the ports of one host: signing in to a collector's panel signed the browser out of a vault's panel on the same host. A cookie from before still works until it expires; signing out clears both.
- `install.sh` on a collector stops instead of making a new bundle key when the old one is missing but bundles were sealed, and likewise for the apt site key and apt repositories. The `sync.sh` it writes seals with `mer export seal` and no `--key`, so it finds the key under `--data`, wherever that is (an existing `sync.sh` is kept as it is).

### Fixed

- Client setup:
  - With `--admin-listen`, the lines pointed clients at the panel's address, which serves no packages.
  - apt always showed `bookworm main` and apk always `main` and `community`. They now show the suites and components, or the Alpine repositories, that the published snapshot holds.
  - Over HTTPS, the apt, apk and pip lines now start with how to trust the server's certificate (apt: `Acquire::https::CAInfo`; apk: appended to Alpine's CA bundle; pip: `--cert`), naming the file `mer run` made (`/data/tls/cert.pem`); before, a stock pip failed with CERTIFICATE_VERIFY_FAILED.
  - On a collector the lines say "this server", not "the vault".
  - Private repositories: the apt site key download had no token; the Maven password showed `&lt;token&gt;`; the Composer credentials were keyed by the host name without the port, which Composer does not match; the apk token was only in the `main` line.
- Web panel:
  - Reviewing a snapshot that changes files but no packages showed `[object HTMLDivElement]` instead of the files.
  - A negative or zero size limit removed the limit; it is now refused. Saving the settings without touching the limit leaves it as it was.
  - A schedule with no repository ticked was saved as "every repository".
  - A value the server refused closed the dialog and lost what was typed; the dialog now stays open with the message.
  - While a job runs, refreshing the Jobs page no longer empties the export and import fields or takes the focus away.
  - Jobs can be opened with the keyboard.
  - Browse listed versions in path order and called the ones left out "older".
  - A job left marked running (its end could not be written, for example on a full disk) made every schedule skip its repository until a restart; after a crash, a schedule could skip one run before the runner tidied up. The runner writes the end again before the next job, a cancel ends such a job, and jobs left from a crash are tidied before the schedules start.
  - The Jobs page follows the server's role: a collector does not offer the import from disk, a vault not the sources, syncs and schedules.
  - The Overview's request count says it includes the panel; spacing under tables and next to "Publish without review"; a favicon, so browsers do not ask for `/favicon.ico` and get 404.

## [1.4.0] - 2026-11-27

### Formats

- **Composer** (PHP): packages mirrored from packagist.org with what they require, for the PHP inside the air gap, or exactly what a `composer.lock` names. The vault serves metadata of exactly what is mirrored, pointing at its own archives with the SHA-1 Composer checks. Stock `composer require` and `composer update` use the vault; packages that are not mirrored land on the wishlist. `mer composer sync`.
- **RubyGems**: gems mirrored from rubygems.org with their dependencies, for the Ruby and platforms inside the air gap, or exactly what a `Gemfile.lock` names; every `.gem` checked against the SHA-256 in the compact index. Stock `gem install` and `bundle install` use the vault, precompiled builds (nokogiri) included. Gems that are not mirrored land on the wishlist. `mer gem sync`.
- **Alpine (apk)**: packages mirrored from Alpine's main and community repositories with what they need, through names, `so:`, `cmd:` and `pc:` capabilities, apk's provider choice and install-if. Each `APKINDEX.tar.gz` is checked against Alpine's keys and served unchanged, so stock clients use the keys they have; every package is checked against it. A package that is not mirrored lands on the wishlist. `--packages-from` takes `apk info` output, so `apk upgrade` works from the vault. `mer apk sync`.

### Serving

- Every file is sent with `Repr-Digest` (its SHA-256), which clients can check what they assemble against.

### Upgrading

No database or bundle format change: the vault and the collector can be upgraded in either order.

## [1.3.0] - 2026-11-26

### Web panel

- **Dashboards**: the Overview and Traffic pages chart downloads, data sent, requests for missing items and storage used over 24 hours, 7 days, 30 days or a year, with a hover readout, keyboard access and a table view. Values are kept per hour in the database.
- **Content age**: each repository shows how old its published content is, and can be given an age limit (panel setting or `mer repo stale`) after which it is reported as out of date.
- **Browse and search** a repository's contents as packages with their versions, or as files.
- **Review by package**: the review of a snapshot lists packages added, updated and removed before the files.
- **Wishlist actions**: each item says what to add on the collector, in the words of the Jobs tab's source form and the sync command (`--requirement=django`, `--crate=rand`, `--artifact=g:a:v`, ...). The list downloads as text; operators can dismiss items or clear it.
- **Schedules** in the Jobs tab: sync chosen repositories (or every one with a source) daily at a UTC time on chosen days, or every few hours, then seal a bundle of what changed. Runs that came due while the server was down happen once when it is back; a sync still waiting is not queued twice; "Run now" runs a schedule straight away. Scheduled jobs are audited as `schedule <n>`.
- **LDAP sign-in**: people sign in to the panel with their directory account (OpenLDAP, Active Directory, FreeIPA), and groups decide their role. Local users are checked first and keep working when the directory is down. Settings go in `/etc/mer/ldap.env` with the installer, or are `mer serve --ldap-*` options; `--ldap-ca-file` trusts a company CA for the directory only.

### Upgrading

The database schema moves to version 5 on first start. The binary is about 1.3 MB larger, from the LDAP client.

## [1.2.0] - 2026-11-26

### Formats

- **Helm charts**: charts mirrored from a chart repository at their newest stable or an exact version, each checked against the digest in the upstream `index.yaml`. Stock `helm` adds the vault as a repository, pulls and installs from it. `mer helm sync`.

- **RPM** (yum and dnf): packages mirrored from one or more repositories (BaseOS and AppStream together) with what they require, through provides, files and rich dependencies. `repomd.xml` is checked against the distribution key, everything else against it; stock `dnf` installs from the vault with package signatures checked. `mer rpm sync`.

- **Maven**: exactly what a local repository holds after a build on a connected machine (plugins included), or artifacts with their dependencies through POM resolution (parents, properties, dependency management, BOMs, scopes, exclusions, ranges, relocations). Files are checked against the strongest upstream checksum; stock `mvn` builds against the vault as a mirror. `mer maven sync`.

### Web panel

- A **Jobs** tab, with `mer serve --jobs`: create repositories, edit each one's source (the same options as `mer <format> sync`, checked by the server), sync, seal, write a bundle to disk, and import from disk on the vault. Jobs run `mer` itself, one at a time, with live logs and cancel. File paths are confined to the `--files` directory. Admins edit sources, operators run jobs, and both are audited. Jobs are refused when the panel shares a public listener with package clients.
- The database moves to schema 3 (sync sources and jobs). It is upgraded in place on first start; older versions of `mer` cannot open it afterwards.

### Installation and releases

- `install.sh`: one command installs a vault or a collector as a hardened systemd service, with keys, a TLS certificate and the first administrator, and prints the next steps. It upgrades in place and uninstalls. It is attached to every release.
- Release binaries are static (musl): they run on any x86-64 Linux, RHEL 8 and 9 and Ubuntu 20.04 included.
- `scripts/release.sh` builds, checks and publishes a release from a tag on any machine with Docker.

### Collector

- Requests that fail in transit, or that the server turns away for now (429, 502, 503, 504), are retried three times with growing waits; and a download that breaks off or stalls (less than 16 KiB in 30 seconds) picks up where it stopped with a `Range` request, or skips what it already has when the server ignores ranges. Every format's content checks still apply.
- Fixed: a sync could hang forever when an upstream (or a proxy) stopped answering on a reused connection, because the HTTP library drops a connection's timeouts when it reuses it. Every request now uses a fresh connection with its timeouts.

- Proxies: the collector honours `HTTPS_PROXY`, `HTTP_PROXY` and `NO_PROXY`, and says when it uses one.
- `mer apt sync --allow-host` for mirrors that redirect downloads to another host.

- Redirects from upstreams are now held to the host allowlist. Before, the HTTP library followed them to any host. Each hop is checked; a redirect to a host that is not allowed fails with its name and the `--allow-host` to add, https-to-http redirects are refused, and credentials are not sent on to another host. The blob hosts of Docker Hub, quay.io and ghcr.io, and GitHub's release asset hosts, are allowed by default. An apt upstream follows redirects within its own host only.

## [1.1.0] - 2026-11-26

### Formats

- **Cargo** (Rust): crates mirrored from a sparse index (crates.io by default) with their dependencies, optional dependencies followed only when a feature turns them on, or exactly the versions a `Cargo.lock` names. Every `.crate` is checked against the index checksum. Stock `cargo` builds against the vault with source replacement. `mer cargo sync`.
- **Go modules**: modules mirrored from a module proxy (proxy.golang.org by default) with what minimal version selection can choose, or exactly what a `go.sum` lists. Every zip and `go.mod` is checked against its `h1:` hash from sum.golang.org or the `go.sum`. Stock `go` tidies and builds against the vault as `GOPROXY`. `mer go sync`.

### Vault

- Go clients probing package path prefixes (`github.com/owner`) are not recorded on the wishlist.
- Client tokens are also accepted on their own in the `Authorization` header, which is how Cargo sends them.

## [1.0.0] - 2026-11-12

First release.

### Formats

- **apt** (Debian, Ubuntu): upstream archive signature verified, packages and dependencies selected, a site-signed repository of the subset generated.
- **PyPI**: version, specifier and marker rules as in Python's `packaging`; wheels selected for the configured Python versions and platform.
- **npm**: range resolution as in npm's `semver`, several versions of a package side by side, platform-specific optional packages filtered.
- **NuGet** (.NET): lowest-applicable version resolution and dependency groups per target framework, as `dotnet restore` does it.
- **Container images** (OCI, Docker): chosen platforms of multi-platform images with their attestations; pull side of the registry API.
- **Plain files**: any directory tree.

### Transfer across the gap

- Signed delta bundles computed without any feedback from the air-gapped side.
- Removable media: volumes sized to the medium, readable in any order, resumable, tolerant of damaged sectors.
- Data diode: one-way UDP with RaptorQ error correction and repeat passes, packets authenticated with a link key.
- A lost or late bundle holds back only the repositories it affects; everything catches up when it arrives.

### Vault

- Content-addressed store shared by all formats; immutable snapshots; quarantine, approve or reject, atomic publish, rollback.
- HTTP and HTTPS serving to stock `apt-get`, `pip`, `npm`, `dotnet` and container clients, with resume and conditional requests.
- Web panel: overview, review of what a snapshot would change, approve, publish, roll back, transfers, wishlist, traffic, audit log, users, tokens, client setup lines.
- Access control: users with viewer, operator and admin roles; client tokens for private repositories.
- Quotas, retention, garbage collection, integrity check, hash-chained audit log, Prometheus metrics.

### Known limits

- Upstream signatures are verified for apt only.
- Clients cannot publish to the vault.
- Sign-in is local users only.
- See [docs/STATUS.md](docs/STATUS.md) for the complete list.
