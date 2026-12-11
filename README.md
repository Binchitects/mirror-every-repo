# mirror-every-repo

[![CI](https://github.com/Binchitects/mirror-every-repo/actions/workflows/ci.yml/badge.svg)](https://github.com/Binchitects/mirror-every-repo/actions/workflows/ci.yml)
[![Release](https://img.shields.io/github/v/release/Binchitects/mirror-every-repo)](https://github.com/Binchitects/mirror-every-repo/releases)
[![License: AGPL-3.0](https://img.shields.io/badge/license-AGPL--3.0-blue)](LICENSE)

**Package repositories for networks that have no internet.**

`mirror-every-repo` keeps apt, RPM (yum/dnf), Alpine (apk), PyPI, npm, RubyGems, Composer, NuGet, Maven, Cargo, Go module, Helm chart and container image repositories available inside an air-gapped network. A collector on the internet side mirrors what you ask for, with its dependencies. Signed bundles carry only what changed across the gap, on removable media or through a one-way data diode. A vault on the inside checks every byte, holds new content in quarantine until someone approves it, and serves it to stock `apt-get`, `dnf`, `apk`, `pip`, `npm`, `gem`, `bundle`, `composer`, `dotnet`, `mvn`, `cargo`, `go`, `helm` and `docker` clients.

It is one binary, `mer`, written in Rust, shipped as a container image.

```mermaid
flowchart LR
  subgraph out [Internet side]
    U[Debian, PyPI, npm,<br/>NuGet, crates.io, Go,<br/>Helm, Docker Hub] --> C[collector]
  end
  C -- "signed delta bundle" --> M[(USB, disk, DVD)]
  C -- "one-way UDP<br/>with error correction" --> D{{data diode}}
  subgraph in [Air-gapped side]
    M --> V[vault]
    D --> V
    V --> G[quarantine, review,<br/>approve, publish]
    G --> K[apt-get, pip, npm,<br/>dotnet, docker]
  end
  K -. "what was asked for<br/>and missing" .-> W[wishlist]
```

## Why this exists

General repository managers assume both sides can talk to each other. An air gap breaks that assumption, and the hard parts are exactly the ones they leave to you:

- **The collector never hears back.** It keeps its own ledger of what it has shipped and computes the next delta without any answer from the inside. That is what makes a hardware data diode usable.
- **Transfers are incremental and resumable.** A bundle holds only content the vault does not have. The volumes of a bundle can be inserted in any order; a bad sector costs one segment, not the bundle; a half-received bundle survives a restart.
- **Nothing is served on arrival.** Imported content is a sealed, immutable snapshot that waits for approval. Publishing and rolling back are a single pointer move, so clients never see a half-updated repository.
- **You mirror what you need, not the world.** Name the packages; dependencies are followed the way each ecosystem's own client would resolve them. Requests for things the vault does not have are collected on a wishlist.

## What it does

| | |
|---|---|
| **Formats** | apt (Debian, Ubuntu), RPM (RHEL, Rocky, AlmaLinux, Fedora), Alpine (apk), PyPI, npm, RubyGems, Composer (PHP), NuGet (.NET), Maven (Java, Kotlin, Scala), Cargo (Rust), Go modules, Helm charts, container images (OCI and Docker), plain files |
| **Transfer** | Removable media volumes sized to the medium; one-way UDP with RaptorQ error correction for data diodes |
| **Integrity** | Ed25519-signed bundles with k-of-n signers, a Merkle proof per segment, SHA-256 content addressing, upstream hashes and signatures checked before anything enters a snapshot |
| **Control** | Quarantine with review of what would change, approve or reject, atomic publish, instant rollback, hash-chained audit log |
| **Access** | Web panel users with roles, client tokens for private repositories, TLS |
| **Space** | One content-addressed store shared by all formats (a base layer or package is kept once), per-repository quotas, retention, garbage collection |
| **Visibility** | Web panel, download statistics per repository, file and client, Prometheus metrics, wishlist |

Stock clients are tested end to end on machines that can reach only the vault: `apt-get install`, `pip install`, `npm install`, `dotnet restore` with build and run, and `docker pull` with run.

## Quick start

You need Docker. This runs both sides on one machine to show the whole loop.

```bash
git clone https://github.com/Binchitects/mirror-every-repo.git
cd mirror-every-repo
bash deploy/demo-apt.sh
```

The script starts a collector, a vault on a network with no route out, and a stock Debian client that can reach only the vault. It mirrors `hello` from Debian, carries it across as removable media, installs it with `apt-get`, sends a second bundle through the one-way link, and checks every step. `deploy/demo-formats.sh` does the same for pip, npm, dotnet, mvn, cargo, go, helm, dnf and docker, and `deploy/demo-install.sh` installs a collector and a vault with the installer and runs everything through the web panel.

## Install

One command per machine, as root, on any systemd Linux (Debian, Ubuntu, RHEL, Rocky, AlmaLinux, Fedora, SUSE):

```bash
# on the internet side
curl -fsSL https://github.com/Binchitects/mirror-every-repo/releases/latest/download/install.sh | bash -s -- collector
# inside the air gap (copy install.sh and the release archive across; see below)
bash install.sh vault --binary ./mer --trust <collector public key>
```

The installer verifies the download against its checksum, installs what it needs, creates a `mer` service user, generates the keys (collector) or a TLS certificate and the first administrator (vault), sets up a hardened systemd service, and prints what to do next. Run it again to upgrade; `--uninstall` removes it. The binary is static and runs on any x86-64 Linux. For machines without internet access, download `install.sh` and `mer-<version>-linux-x86_64.tar.gz` from the [release](https://github.com/Binchitects/mirror-every-repo/releases), carry them across, extract the archive and pass `--binary`.

The container image is the other way to run it:

```bash
docker pull ghcr.io/binchitects/mirror-every-repo:1.5.0
```

One image serves both sides. Its default command, `mer run`, starts a collector or a vault as `MER_ROLE` says and makes what is missing in the `/data` volume on the first start: the database, the collector's signing keys (it prints the public key), the vault's trust file from `MER_TRUST_KEYS`, and a self-signed TLS certificate. It serves packages on port 8443 and the web panel on 9443. There is no default password: give the first administrator's in `MER_ADMIN_PASSWORD_FILE`, or enter the one-time setup token from `docker logs` in the panel. The [guide](docs/GUIDE.md#with-the-container-image) has the `docker run` lines, and `deploy/compose-collector.yml` and `deploy/compose-vault.yml` are the same for Docker Compose.

To build from source, see [Development](#development).

## How you use it

A minimal real deployment is two hosts, a collector and a vault. The installer and `mer run` do the one-time pairing below for you; by hand it goes like this.

**Once, to pair the two sides**

```text
collector$ mer init
collector$ mer key gen /data/keys/bundle.key      # prints the public key
vault$     mer init
vault$     mer key trust /data/trust.txt <public key>
vault$     mer user add admin --role admin        # prints a generated password once
vault$     mer serve --tls-cert /data/keys/tls.crt --tls-key /data/keys/tls.key
```

**On the collector, whenever you want to update the inside**

```text
mer repo add debian --format apt
mer apt keygen                                    # site key that clients will trust
mer apt sync debian --upstream http://deb.debian.org/debian --suite bookworm \
    --package nginx --package postgresql-15

mer repo add rocky --format rpm
mer rpm sync rocky --keyring RPM-GPG-KEY-Rocky-9 -p nginx \
    --upstream https://dl.rockylinux.org/pub/rocky/9/BaseOS/x86_64/os/ \
    --upstream https://dl.rockylinux.org/pub/rocky/9/AppStream/x86_64/os/

mer repo add pypi --format pypi
mer pypi sync pypi --python 3.12 -r requests -r "django>=4.2,<5"

mer repo add npm --format npm
mer npm sync npm -p express -p "@types/node@20"

mer repo add nuget --format nuget
mer nuget sync nuget --framework net8.0 -p Serilog.Sinks.Console -p Newtonsoft.Json@13.0.3

mer repo add maven --format maven
mer maven sync maven --from-m2 ~/.m2/repository -a com.google.guava:guava:33.3.1-jre

mer repo add cargo --format cargo
mer cargo sync cargo -c 'serde@1:derive' -c tokio@1 --lockfile Cargo.lock

mer repo add go --format go
mer go sync go -m github.com/spf13/cobra@v1.8.1 --gosum go.sum

mer repo add helm --format helm
mer helm sync helm --upstream https://charts.jetstack.io -c cert-manager

mer repo add hub --format oci
mer oci sync hub -i library/alpine:3.20 -i library/nginx:1.27

mer export seal                                   # one bundle for everything that changed
mer export media --seq 1 --out /mnt/usb           # or: mer export diode --seq 1 --to vault:9000 ...
```

**On the vault**

```text
mer import media /mnt/usb                         # or: mer import diode --link-key /data/keys/link.key
```

Then open the web panel at `https://vault:8080/ui/`, review what each new snapshot would change, approve it and publish it. The same is available as `mer approve`, `mer publish` and `mer rollback`. With `mer serve --jobs`, the panel also runs the rest: syncs and exports on the collector, imports on the vault (see the [guide](docs/GUIDE.md#run-it-from-the-web-panel)).

**On client machines inside the air gap**

```text
# apt: /etc/apt/sources.list.d/vault.list
deb [signed-by=/etc/apt/keyrings/site.asc] https://vault:8080/debian bookworm main

# dnf: /etc/yum.repos.d/vault.repo with baseurl=https://vault:8080/rocky/ and gpgcheck=1
pip install --index-url https://vault:8080/pypi/simple/ requests
npm install --registry https://vault:8080/npm/ express
dotnet nuget add source https://vault:8080/nuget/v3/index.json --name vault
docker pull vault:8080/hub/library/alpine:3.20
# mvn: ~/.m2/settings.xml with a mirror of * to https://vault:8080/maven/
# cargo: .cargo/config.toml replaces crates.io with sparse+https://vault:8080/cargo/
go env -w GOPROXY=https://vault:8080/go/ GOSUMDB=off GOTOOLCHAIN=local
helm repo add vault https://vault:8080/helm/
```

The panel shows these lines for each repository, with your vault's address filled in, under "Client setup".

The full walkthrough, including the data diode, access control, retention and troubleshooting, is in the [operator guide](docs/GUIDE.md).

## Where trust comes from

The vault trusts one thing: the collector's bundle signing key. Every segment of a bundle is verified against that signature before it is stored, whatever route it took.

What the collector trusts upstream depends on the format:

| Format | Trusted | Verified |
|---|---|---|
| apt | The archive signing key | Signature on the release file; every index and package against the signed hashes |
| RPM | The distribution key, through `repomd.xml.asc` (or TLS when no key is given) | Every metadata file against `repomd.xml`, every package against its SHA-256; clients check package signatures |
| Composer | The TLS connections to the repository and to where it keeps archives (GitHub) | Nothing upstream for most packages: packagist states no checksum for GitHub archives. The vault's metadata states the SHA-1 of what it serves, which Composer checks |
| RubyGems | The TLS connection to the gem source | Every `.gem` against the SHA-256 in the compact index |
| Alpine | Alpine's keys, through the signature on `APKINDEX.tar.gz` (or TLS when no keys are given) | Every package against the signed index: its size, the SHA-1 of its control section, the SHA-256 of its contents; clients check the same index with their own keys |
| PyPI | TLS to the index | Every file against the SHA-256 the index states |
| npm | TLS to the registry | Every tarball against the registry integrity hash |
| NuGet | TLS to the feed | Every package against the SHA-512 in the feed catalog |
| Go | TLS to the proxy and to the checksum database (or a given `go.sum`) | Every module zip and `go.mod` against its `h1:` hash |
| Maven | TLS to the repository | Every file against the strongest checksum the repository serves (SHA-512, SHA-256 or SHA-1) |
| Helm | TLS to the chart repository | Every chart against the SHA-256 digest in its `index.yaml` |
| Cargo | TLS to the index | Every `.crate` against the SHA-256 in the index (and in `Cargo.lock`, when one is given) |
| Containers | TLS for tag to digest | Every manifest, config and layer against its digest |

Only apt has an upstream signature that is checked. PyPI attestations, npm registry signatures, NuGet package signatures and container image signatures are not verified yet.

## Scope and limits

This is a 1.0 of a focused tool, not a replacement for every feature of a general repository manager. The main limits:

- Clients can read, not publish. There is no upload path from inside the air gap.
- Sign-in is local users and LDAP directories (OpenLDAP, Active Directory, FreeIPA), with three roles. There is no OIDC or SAML yet.
- Dependency selection follows each ecosystem's rules but is not a full solver. What cannot be satisfied is reported and left out.
- Mirroring, sealing and importing are command-line operations. The web panel reviews, decides and reports.
- The wishlist is shown on the vault. Carrying it back to the collector is a manual step.
- The server is tuned for tens of clients, not thousands.

The complete list, including what is deliberately simpler than the long-term design, is in [docs/STATUS.md](docs/STATUS.md).

## Documentation

| | |
|---|---|
| [Operator guide](docs/GUIDE.md) | Installing, pairing, mirroring each format, both transports, the panel, access control, maintenance, troubleshooting |
| [Status and limits](docs/STATUS.md) | Exactly what is built, what is simplified, what is missing |
| [Architecture](docs/ARCHITECTURE.md) | The long-term target design. It describes more than is built today |
| [Changelog](CHANGELOG.md) | What each release contains |
| [Security policy](SECURITY.md) | How to report a vulnerability |
| [Licensing](LICENSING.md) | AGPL terms in short, and commercial licensing |

## Development

No local Rust toolchain is needed, only Docker.

```bash
bash scripts/dcargo.sh test --workspace
```

```bash
bash scripts/dcargo.sh clippy --workspace --all-targets -- -D warnings
```

```bash
bash deploy/demo.sh
```

The code is a Cargo workspace of small crates (`crates/`), built with Rust 1.99. Version logic for each ecosystem is tested against truth tables generated from that ecosystem's reference implementation (`dpkg`, Python's `packaging`, npm's `semver`, `NuGet.Versioning`); the generators are next to the tables in `crates/*/tests/`. Cargo requirements are matched with the `semver` crate, the library Cargo itself uses. Go version ordering and `h1:` hashes are checked against `golang.org/x/mod` and the `go` command, RPM versions against `rpm`, Alpine versions and dependency choices against `apk`, gem versions and requirements against RubyGems, Composer versions and constraints against `composer/semver`, Maven versions against Maven's `ComparableVersion`.

Every push to `main` runs lint, the test suite and an end-to-end demo. Pushing a tag `vX.Y.Z` builds and publishes the container image, the binary and the GitHub Release.

## License

Copyright (C) 2026 Binchitects.

`mirror-every-repo` is free software under the [GNU Affero General Public License, version 3](LICENSE). You may use, modify and redistribute it under those terms. If you offer a modified version to users over a network, the AGPL requires you to make your modified source available to them.

**Commercial licensing.** If the AGPL does not fit your use, for example embedding this in a product you do not want to release under the AGPL, a commercial license is available. See [LICENSING.md](LICENSING.md) for how to get in touch.
