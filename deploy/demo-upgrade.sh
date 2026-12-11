#!/usr/bin/env bash
# Upgrading from the published release 1.4.0 to this tree, both ways an
# operator runs mer:
#
#   bash deploy/demo-upgrade.sh              # both parts; builds the image from this tree
#   bash deploy/demo-upgrade.sh install      # only A;  ... image: only B
#   MER_IMAGE=mer:dev bash deploy/demo-upgrade.sh     # an image built before (its mer is used for A too)
#   MER_HTTPS_PROXY=http://proxy:3128 bash deploy/demo-upgrade.sh   # collectors behind a proxy
#
# A. install.sh: a collector and a vault installed with release 1.4.0's own
#    installer, on two systemd machines. An apt repository (signed with the
#    site key) and a pypi repository are synced, sealed, exported, imported
#    and published; a stock apt-get and pip install from the vault. Then the
#    collector is upgraded with this tree's installer and binary, and seals
#    a bundle that the 1.4.0 vault imports; then the vault is upgraded too and
#    imports the next one. The bundle key, the apt site key, the trust file
#    and the vault's certificate stay the same, the old administrator still
#    signs in, and the apt client, which kept the site key it was given before
#    the upgrade, verifies and installs every new package.
# B. The container image: 1.4.0's image set up as its guide said (`sleep
#    infinity` plus `docker exec`, keys in a /keys volume, `mer serve`), then
#    this tree's image with its default `mer run` on the same volumes: the
#    same keys (none made anew), the same data, healthy, the old users sign in
#    to the panel, and a bundle sealed by the new collector is imported by the
#    new vault and installed by the same apt client.
set -euo pipefail
trap 'echo "STOPPED at line $LINENO: $BASH_COMMAND" >&2' ERR
export MSYS_NO_PATHCONV=1
cd "$(dirname "$0")/.."
PART="${1:-all}"
case "$PART" in all|install|image) ;; *) echo "usage: $0 [install|image]" >&2; exit 2 ;; esac

step() { printf '\n=== %s ===\n' "$*"; }
ok()   { printf '  OK: %s\n' "$*"; }
fail() { printf '  FAILED: %s\n' "$*"; exit 1; }
P="${MER_DEMO_PREFIX:-mer-upgrade-demo}"
OLD=v1.4.0
OLD_IMG=ghcr.io/binchitects/mirror-every-repo:1.4.0
IMG="${MER_IMAGE:-$P:dev}"
DEBIAN=http://deb.debian.org/debian
WORK="$(mktemp -d)"
cleanup() {
  docker rm -f $P-collector $P-vault $P-apt $P-pip $P-x \
    $P-oc $P-ov $P-nc $P-nv $P-b-apt $P-b-py >/dev/null 2>&1 || true
  docker network rm $P-net $P-bnet >/dev/null 2>&1 || true
  docker volume rm $P-c-data $P-c-keys $P-v-data $P-v-keys $P-media >/dev/null 2>&1 || true
  rm -rf "$WORK"
}
finish() {
  cleanup
  if [ -z "${MER_IMAGE:-}" ]; then docker image rm "$IMG" >/dev/null 2>&1 || true; fi
}
trap finish EXIT
cleanup; WORK="$(mktemp -d)"
# Proxy settings for whatever reaches the internet (collectors, installers).
PROXY=()
[ -n "${MER_HTTPS_PROXY:-}" ] && PROXY=(-e "HTTPS_PROXY=$MER_HTTPS_PROXY" -e "HTTP_PROXY=$MER_HTTPS_PROXY" -e "NO_PROXY=localhost,127.0.0.1")

# The apt client: a stock Debian whose only source is the vault. It is given
# the site key once and never again; apt checks every Release against it.
apt_client() {  # apt_client <container> <network>
  docker run -d --name "$1" --network "$2" -v "$WORK/client:/c:ro" debian:bookworm-slim sleep infinity >/dev/null
  docker exec "$1" sh -c 'rm -f /etc/apt/sources.list /etc/apt/sources.list.d/* && mkdir -p /k && cp /c/site.asc /k/site.asc'
}
apt_point() {  # apt_point <container> <base url> <CA file, or - for none>
  docker exec "$1" sh -c "echo 'deb [signed-by=/k/site.asc] $2/debian bookworm main' > /etc/apt/sources.list
    if [ '$3' = - ]; then rm -f /etc/apt/apt.conf.d/99vault; else echo 'Acquire::https::CAInfo \"$3\";' > /etc/apt/apt.conf.d/99vault; fi"
}
# Fresh lists every time, so the Release the vault serves now is checked.
apt_install() {  # apt_install <container> <package>...
  local c=$1 log; shift
  log=$(docker exec "$c" sh -c 'rm -rf /var/lib/apt/lists/* && apt-get update 2>&1') || { echo "$log" | sed 's/^/  | /'; return 1; }
  case "$log" in *NO_PUBKEY*|*"not signed"*|*BADSIG*|*"Err:"*|*"W: GPG"*) echo "$log" | sed 's/^/  | /'; return 1 ;; esac
  docker exec "$c" sh -c "DEBIAN_FRONTEND=noninteractive apt-get install -y -q --reinstall $*" > "$WORK/apt.log" 2>&1 || { tail -15 "$WORK/apt.log" | sed 's/^/  | /'; return 1; }
}
fpr() { sed -n 's/^fpr:*\([0-9A-F]*\):.*/\1/p' | head -1; }
# The fingerprint of an armored public key, read by gpg in this tree's image.
asc_fpr() { docker run --rm -i --entrypoint gpg "$IMG" --homedir /tmp --show-keys --with-colons < "$1" 2>/dev/null | fpr; }

step "0. this tree's image and binary"
if [ -z "${MER_IMAGE:-}" ]; then docker build -q -t "$IMG" . >/dev/null; fi
docker create --name $P-x "$IMG" >/dev/null
docker cp -q $P-x:/usr/local/bin/mer "$WORK/mer"
docker rm $P-x >/dev/null
NEW_SHA=$(sha256sum "$WORK/mer" | cut -d' ' -f1)
ok "this tree: $(docker run --rm "$IMG" --version), binary sha256 ${NEW_SHA:0:16}"
mkdir -p "$WORK/client"
printf '%s\n' 'demo-upgrade old password 14' > "$WORK/client/old-password"
chmod 644 "$WORK/client/old-password"

# =====================================================================
if [ "$PART" != image ]; then
step "A1. two systemd machines; collector and vault installed with release $OLD's own installer"
curl -fsSL -o "$WORK/install-old.sh" "https://github.com/Binchitects/mirror-every-repo/releases/download/$OLD/install.sh"
cp deploy/install.sh "$WORK/install.sh"
docker network create $P-net >/dev/null
for m in collector vault; do
  docker run -d --name $P-$m --hostname $m --network $P-net --network-alias $m --privileged --cgroupns=host \
    -v /sys/fs/cgroup:/sys/fs/cgroup:rw -v "$WORK:/inst:ro" jrei/systemd-debian:12 >/dev/null
done
sleep 3
C() { docker exec "${PROXY[@]}" $P-collector "$@"; }
V() { docker exec $P-vault "$@"; }
V systemctl is-system-running --wait >/dev/null 2>&1 || true
C bash /inst/install-old.sh collector --version $OLD > "$WORK/c-install.txt" 2>&1 || { cat "$WORK/c-install.txt"; fail "the $OLD collector installer failed"; }
[ "$(C /usr/local/lib/mer/mer --version)" = "mer 1.4.0" ] && ok "collector: mer 1.4.0 from the release" || fail "the collector is not 1.4.0"
OLD_SHA=$(C sha256sum /usr/local/lib/mer/mer | cut -d' ' -f1)
[ "$OLD_SHA" != "$NEW_SHA" ] || fail "the release binary is this tree's binary"
PUB=$(C mer key pub /var/lib/mer/keys/bundle.key)
BKEY_SHA=$(C sha256sum /var/lib/mer/keys/bundle.key | cut -d' ' -f1)
SITE_FPR=$(C runuser -u mer -- gpg --homedir /var/lib/mer/keys/gnupg --with-colons --list-secret-keys 2>/dev/null | fpr)
[ -n "$PUB" ] && [ -n "$SITE_FPR" ] && ok "bundle key $PUB, apt site key $SITE_FPR" || fail "no keys on the collector"
docker exec "${PROXY[@]}" $P-vault bash /inst/install-old.sh vault --version $OLD --trust "$PUB" --hostname vault > "$WORK/v-install.txt" 2>&1 || { cat "$WORK/v-install.txt"; fail "the $OLD vault installer failed"; }
[ "$(V /usr/local/lib/mer/mer --version)" = "mer 1.4.0" ] && ok "vault: mer 1.4.0 from the release, trusting the collector" || fail "the vault is not 1.4.0"
TRUST_SHA=$(V sha256sum /var/lib/mer/trust.txt | cut -d' ' -f1)
CERT_SHA=$(V sha256sum /etc/mer/tls/cert.pem | cut -d' ' -f1)
UNIT_OLD=$(V cat /etc/systemd/system/mer-vault.service)

# The panels' sign-in, with the administrator 1.4.0's installer made:
# prints the HTTP code of the sign-in, then what /api/setup says.
cat > "$WORK/login.sh" <<'EOF'
#!/bin/sh
J=$(mktemp)
code=$(curl -sk -c "$J" -o /dev/null -w '%{http_code}' -H 'Content-Type: application/json' \
  -d "{\"user\":\"admin\",\"password\":\"$(cat /etc/mer/admin-password)\"}" "$1/api/login")
echo "$code $(curl -sk -b "$J" "$1/api/setup")"
rm -f "$J"
EOF
login() { docker exec $P-$1 sh /inst/login.sh "$2"; }
R=$(login collector http://127.0.0.1:8081); [ "${R%% *}" = 200 ] && ok "admin signs in to the 1.4.0 collector panel" || fail "collector sign-in: $R"
R=$(login vault https://127.0.0.1:8443); [ "${R%% *}" = 200 ] && ok "admin signs in to the 1.4.0 vault panel" || fail "vault sign-in: $R"

# Carry bundle <n> across on a "disk" and import it with auto-publish.
carry() {  # carry <seq>
  C mer export media --seq "$1" --out "/var/lib/mer/files/b$1" >/dev/null
  docker cp -q "$P-collector:/var/lib/mer/files/b$1" "$WORK/b$1"
  docker cp -q "$WORK/b$1" "$P-vault:/var/lib/mer/files/b$1"
  V chown -R mer:mer "/var/lib/mer/files/b$1"
  V mer import media "/var/lib/mer/files/b$1" --auto-publish > "$WORK/import-$1.txt" 2>&1 || { cat "$WORK/import-$1.txt"; return 1; }
}

step "A2. 1.4.0: apt and pypi repositories, sync, seal, export, import, publish"
# As 1.4.0's sync.sh is written: the key and the GnuPG home named.
C mer repo add debian --format apt >/dev/null
C mer apt sync debian --upstream $DEBIAN --suite bookworm --package hello --gnupghome /var/lib/mer/keys/gnupg > "$WORK/sync.txt" 2>&1 || { tail "$WORK/sync.txt"; fail "apt sync"; }
C mer repo add pypi --format pypi >/dev/null
C mer pypi sync pypi --python 3.12 -r requests > "$WORK/sync.txt" 2>&1 || { tail "$WORK/sync.txt"; fail "pypi sync"; }
C mer export seal --key /var/lib/mer/keys/bundle.key | tail -1 | sed 's/^/  | /'
carry 1 && ok "bundle 1 (sealed by 1.4.0) imported and published on the 1.4.0 vault" || fail "import of bundle 1"
V curl -fsk https://127.0.0.1:8443/debian/keys/site.asc > "$WORK/client/site.asc"
docker cp -q $P-vault:/etc/mer/tls/cert.pem "$WORK/client/vault.pem"
[ "$(asc_fpr "$WORK/client/site.asc")" = "$SITE_FPR" ] && ok "the vault serves the collector's site key, keys/site.asc" || fail "the served site.asc is not the collector's key"
apt_client $P-apt $P-net
apt_point $P-apt https://vault:8443 /c/vault.pem
apt_install $P-apt hello && [ "$(docker exec $P-apt hello)" = "Hello, world!" ] && ok "a stock apt-get trusting the 1.4.0 site key installed hello" || fail "apt install of hello"
docker run -d --name $P-pip --network $P-net -v "$WORK/client:/c:ro" python:3.12-slim sleep infinity >/dev/null
pip_get() { docker exec $P-pip sh -c "rm -rf /tmp/d && pip download -q --disable-pip-version-check --no-deps --cert /c/vault.pem --index-url https://vault:8443/pypi/simple/ -d /tmp/d $1"; }
pip_get requests && ok "a stock pip downloads requests from the 1.4.0 vault" || fail "pip from the 1.4.0 vault"

step "A3. upgrade the collector with this tree's installer and binary"
C bash /inst/install.sh collector --binary /inst/mer > "$WORK/c-upgrade.txt" 2>&1 || { cat "$WORK/c-upgrade.txt"; fail "the collector upgrade failed"; }
[ "$(C sha256sum /usr/local/lib/mer/mer | cut -d' ' -f1)" = "$NEW_SHA" ] && ok "the collector runs this tree's binary" || fail "the collector binary was not replaced"
for u in mer-panel.service mer-sync.timer; do [ "$(C systemctl is-active $u)" = active ] && ok "$u is active" || fail "$u is not active"; done
[ "$(C mer key pub /var/lib/mer/keys/bundle.key)" = "$PUB" ] && [ "$(C sha256sum /var/lib/mer/keys/bundle.key | cut -d' ' -f1)" = "$BKEY_SHA" ] \
  && ok "the bundle key is unchanged ($PUB)" || fail "the bundle key changed"
[ "$(C runuser -u mer -- gpg --homedir /var/lib/mer/keys/gnupg --with-colons --list-secret-keys 2>/dev/null | fpr)" = "$SITE_FPR" ] \
  && ok "the apt site key is unchanged ($SITE_FPR)" || fail "the apt site key changed"
R=$(login collector http://127.0.0.1:8081)
case "$R" in 200*'"role":"collector"'*) ok "the old admin signs in to the upgraded collector panel, which says it is the collector" ;; *) fail "collector sign-in after the upgrade: $R" ;; esac
R=$(C mer repo list); case "$R" in *debian*pypi*|*pypi*debian*) ok "the repositories are still there" ;; *) fail "repositories: $R" ;; esac

step "A4. mixed: a bundle sealed by the upgraded collector, imported by the 1.4.0 vault"
# The same commands as before the upgrade (an existing sync.sh keeps working).
C mer apt sync debian --upstream $DEBIAN --suite bookworm --package hello --package jq --gnupghome /var/lib/mer/keys/gnupg > "$WORK/sync.txt" 2>&1 || { tail "$WORK/sync.txt"; fail "apt sync after the upgrade"; }
C mer pypi sync pypi --python 3.12 -r requests -r six > "$WORK/sync.txt" 2>&1 || { tail "$WORK/sync.txt"; fail "pypi sync after the upgrade"; }
C mer export seal --key /var/lib/mer/keys/bundle.key | tail -1 | sed 's/^/  | /'
[ "$(V sha256sum /usr/local/lib/mer/mer | cut -d' ' -f1)" = "$OLD_SHA" ] || fail "the vault is not 1.4.0 any more"
carry 2 && ok "bundle 2 (sealed by this tree) imported and published on the 1.4.0 vault" || fail "the 1.4.0 vault refused a bundle from the upgraded collector"
apt_install $P-apt jq && docker exec $P-apt sh -c 'echo "{\"a\":1}" | jq -e .a' >/dev/null \
  && ok "apt, still trusting the old site key, verified the new Release and installed jq" || fail "apt after the collector upgrade"
pip_get six && ok "pip downloads six, new in bundle 2" || fail "pip download of six"

step "A5. upgrade the vault with this tree's installer and binary"
V bash /inst/install.sh vault --binary /inst/mer --hostname vault > "$WORK/v-upgrade.txt" 2>&1 || { cat "$WORK/v-upgrade.txt"; fail "the vault upgrade failed"; }
[ "$(V sha256sum /usr/local/lib/mer/mer | cut -d' ' -f1)" = "$NEW_SHA" ] && ok "the vault runs this tree's binary" || fail "the vault binary was not replaced"
[ "$(V systemctl is-active mer-vault)" = active ] && ok "mer-vault is active" || fail "mer-vault is not active"
[ "$(V sha256sum /var/lib/mer/trust.txt | cut -d' ' -f1)" = "$TRUST_SHA" ] && ok "the trust file is unchanged" || fail "the trust file changed"
[ "$(V sha256sum /etc/mer/tls/cert.pem | cut -d' ' -f1)" = "$CERT_SHA" ] && ok "the TLS certificate is unchanged (clients keep trusting it)" || fail "the TLS certificate changed"
echo "  the service unit, 1.4.0 (<) and now (>):"
{ echo "$UNIT_OLD" | diff - <(V cat /etc/systemd/system/mer-vault.service) || true; } | sed -n 's/^\([<>]\) /  | \1 /p'
R=$(login vault https://127.0.0.1:8443)
case "$R" in 200*'"role":"vault"'*) ok "the old admin signs in to the upgraded vault panel, which says it is the vault" ;; *) fail "vault sign-in after the upgrade: $R" ;; esac
apt_install $P-apt hello jq && ok "apt re-verifies and reinstalls what 1.4.0 imported" || fail "apt from the upgraded vault"
pip_get requests && ok "pip downloads requests from the upgraded vault" || fail "pip from the upgraded vault"

step "A6. a bundle sealed after the upgrade, imported by the upgraded vault"
# This time without naming the keys: they are found in <data>/keys.
C mer apt sync debian --upstream $DEBIAN --suite bookworm --package hello --package jq --package tree > "$WORK/sync.txt" 2>&1 || { tail "$WORK/sync.txt"; fail "apt sync without --gnupghome"; }
C mer pypi sync pypi --python 3.12 -r requests -r six -r toml > "$WORK/sync.txt" 2>&1 || { tail "$WORK/sync.txt"; fail "pypi sync"; }
C mer export seal | tail -1 | sed 's/^/  | /'
carry 3 && ok "bundle 3 imported and published on the upgraded vault" || fail "the upgraded vault refused bundle 3"
apt_install $P-apt tree && docker exec $P-apt tree --version >/dev/null \
  && ok "apt, with the site key from before the upgrade, installed tree" || fail "apt install of tree"
pip_get toml && ok "pip downloads toml, new in bundle 3" || fail "pip download of toml"
[ "$(C runuser -u mer -- gpg --homedir /var/lib/mer/keys/gnupg --with-colons --list-secret-keys 2>/dev/null | fpr)" = "$SITE_FPR" ] \
  && [ "$(C mer key pub /var/lib/mer/keys/bundle.key)" = "$PUB" ] && ok "still the same bundle and site keys" || fail "a key changed"
docker rm -f $P-collector $P-vault $P-apt $P-pip >/dev/null; docker network rm $P-net >/dev/null
ok "A passed: install.sh upgrades from $OLD keep keys, data, users and clients"
fi

# =====================================================================
if [ "$PART" != install ]; then
step "B1. release 1.4.0's image, set up as its guide said: /data and /keys volumes"
docker pull -q $OLD_IMG >/dev/null
[ "$(docker run --rm $OLD_IMG --version)" = "mer 1.4.0" ] || fail "$OLD_IMG is not 1.4.0"
ok "pulled $OLD_IMG ($(docker image inspect -f '{{index .RepoDigests 0}}' $OLD_IMG | cut -d@ -f2 | cut -c1-19))"
docker network create $P-bnet >/dev/null
for v in c-data c-keys v-data v-keys media; do docker volume create $P-$v >/dev/null; done
docker run -d --name $P-oc --hostname collector --network $P-bnet "${PROXY[@]}" \
  -v $P-c-data:/data -v $P-c-keys:/keys -v $P-media:/media --entrypoint sleep $OLD_IMG infinity >/dev/null
OC() { docker exec -i $P-oc mer "$@"; }
OC init >/dev/null
BPUB=$(OC key gen /keys/bundle.key)
OC apt keygen >/dev/null
BSITE=$(docker exec $P-oc gpg --homedir /keys/gnupg --with-colons --list-secret-keys 2>/dev/null | fpr)
OC user add admin --role admin --password-stdin < "$WORK/client/old-password" >/dev/null
OC repo add debian --format apt >/dev/null
OC apt sync debian --upstream $DEBIAN --suite bookworm --package hello > "$WORK/sync.txt" 2>&1 || { tail "$WORK/sync.txt"; fail "apt sync"; }
OC repo add pypi --format pypi >/dev/null
OC pypi sync pypi --python 3.12 -r requests > "$WORK/sync.txt" 2>&1 || { tail "$WORK/sync.txt"; fail "pypi sync"; }
OC export seal --key /keys/bundle.key | tail -1 | sed 's/^/  | /'
OC export media --seq 1 --out /media/b1 >/dev/null
[ -n "$BPUB" ] && [ -n "$BSITE" ] || fail "no keys on the 1.4.0 collector"
ok "1.4.0 collector: bundle key $BPUB, site key $BSITE, bundle 1 sealed and exported"
# The vault: set up by hand in throw-away containers, then `mer serve`.
OV() { docker run --rm -i -v $P-v-data:/data -v $P-v-keys:/keys -v $P-media:/media $OLD_IMG "$@"; }
OV init >/dev/null
OV key trust /data/trust.txt "$BPUB" >/dev/null
OV user add admin --role admin --password-stdin < "$WORK/client/old-password" >/dev/null
OV import media /media/b1 --auto-publish > "$WORK/import.txt" 2>&1 || { cat "$WORK/import.txt"; fail "1.4.0 import"; }
docker run -d --name $P-ov --hostname vault --network $P-bnet --network-alias vault \
  -v $P-v-data:/data -v $P-v-keys:/keys -v $P-media:/media $OLD_IMG serve --listen 0.0.0.0:8080 --quiet >/dev/null
BTRUST=$(docker run --rm -v $P-v-data:/data --entrypoint sha256sum $OLD_IMG /data/trust.txt | cut -d' ' -f1)

# The panel's sign-in, from a machine next to them.
cat > "$WORK/client/b.py" <<'EOF'
import json, ssl, sys, urllib.request, urllib.error
# b.py login <base> <CA file, or -> <user> <password-file>: the sign-in's status, then /api/setup
cmd, url, ca, user, pwfile = sys.argv[1:]
ctx = ssl.create_default_context(cafile=ca) if ca != "-" else None
req = urllib.request.Request(url + "/api/login", method="POST", headers={"Content-Type": "application/json"},
    data=json.dumps({"user": user, "password": open(pwfile).read().strip()}).encode())
try:
    with urllib.request.urlopen(req, context=ctx, timeout=30) as r:
        cookie = r.headers.get("Set-Cookie").split(";")[0]; r.read()
except urllib.error.HTTPError as e:
    print(e.code, e.read().decode()); sys.exit(0)
with urllib.request.urlopen(urllib.request.Request(url + "/api/setup", headers={"Cookie": cookie}), context=ctx, timeout=30) as r:
    print(200, r.read().decode().replace("\n", " "))
EOF
docker run -d --name $P-b-py --network $P-bnet -v "$WORK/client:/c:ro" python:3.12-slim sleep infinity >/dev/null
PY() { docker exec $P-b-py python /c/b.py "$@"; }
R=""
for _ in $(seq 1 30); do R=$(PY login http://vault:8080 - admin /c/old-password 2>&1 || true); case "$R" in 200*) break ;; esac; sleep 0.5; done
case "$R" in 200*) ok "admin signs in to the 1.4.0 vault's panel" ;; *) fail "1.4.0 vault sign-in: $R" ;; esac
WHEEL=$(docker exec $P-b-py sh -c 'pip download -q --no-deps --disable-pip-version-check --trusted-host vault --index-url http://vault:8080/pypi/simple/ -d /tmp/w requests && ls /tmp/w')
WHEEL_SHA=$(docker exec $P-b-py sha256sum "/tmp/w/$WHEEL" | cut -d' ' -f1)
ok "pip downloads $WHEEL from the 1.4.0 vault"
docker exec $P-b-py python -c 'import urllib.request;print(urllib.request.urlopen("http://vault:8080/debian/keys/site.asc").read().decode(),end="")' > "$WORK/client/site.asc"
[ "$(asc_fpr "$WORK/client/site.asc")" = "$BSITE" ] && ok "the vault serves the collector's site key" || fail "the served site.asc is not the collector's"
apt_client $P-b-apt $P-bnet
apt_point $P-b-apt http://vault:8080 -
apt_install $P-b-apt hello && ok "a stock apt-get trusting that key installed hello from the 1.4.0 vault" || fail "apt from the 1.4.0 vault"

step "B2. this tree's image, mer run, on the collector's volumes"
docker rm -f $P-oc >/dev/null
HARD=(--read-only --cap-drop ALL --security-opt no-new-privileges --health-interval 2s --health-start-period 60s)
healthy() {
  for _ in $(seq 1 60); do
    [ "$(docker inspect -f '{{.State.Health.Status}}' "$1")" = healthy ] && return 0
    sleep 1
  done
  docker logs "$1" 2>&1 | tail -20; return 1
}
# Only the role: no key, trust or password named, so nothing can hide a lost one.
docker run -d --name $P-nc --hostname collector --network $P-bnet --network-alias collector "${HARD[@]}" "${PROXY[@]}" \
  -e MER_ROLE=collector -v $P-c-data:/data -v $P-c-keys:/keys -v $P-media:/media "$IMG" >/dev/null
healthy $P-nc && ok "the collector is healthy" || fail "the upgraded collector did not become healthy"
LOG=$(docker logs $P-nc 2>&1)
echo "$LOG" | grep -E '^(mer |bundle|apt|created|TLS)' | sed 's/^/  | /'
case "$LOG" in *"created the bundle signing key"*|*"created the apt site key"*|*"setup token"*) fail "mer run made a new key or offers setup" ;; esac
[ "$(echo "$LOG" | sed -n 's/^bundle public key.*: \([0-9a-f]\{64\}\)$/\1/p' | tail -1)" = "$BPUB" ] && ok "it signs with the 1.4.0 bundle key from /keys" || fail "the bundle public key changed"
docker exec $P-nc test -e /data/keys/bundle.key && fail "a second bundle key was made in /data/keys" || ok "no second bundle key under /data/keys"
docker cp -q $P-nc:/data/keys/site.asc "$WORK/nc-site.asc"
[ "$(asc_fpr "$WORK/nc-site.asc")" = "$BSITE" ] && ok "its site.asc is the 1.4.0 site key" || fail "the apt site key changed"
[ "$(docker exec $P-nc cat /data/role)" = collector ] && ok "/data/role says collector" || fail "/data/role"
docker cp -q $P-nc:/data/tls/cert.pem "$WORK/client/collector.pem"
R=$(PY login https://collector:9443 /c/collector.pem admin /c/old-password)
case "$R" in 200*'"role":"collector"'*) ok "the 1.4.0 admin signs in to the new collector's panel" ;; *) fail "collector panel sign-in with the old user: $R" ;; esac
docker exec "${PROXY[@]}" $P-nc mer apt sync debian --upstream $DEBIAN --suite bookworm --package hello --package jq > "$WORK/sync.txt" 2>&1 || { tail "$WORK/sync.txt"; fail "apt sync in the new image"; }
docker exec $P-nc mer export seal | tail -1 | sed 's/^/  | /'
docker exec $P-nc mer export media --seq 2 --out /media/b2 >/dev/null
ok "bundle 2 synced, sealed and exported without naming a key"

step "B3. this tree's image, mer run, on the vault's volumes"
docker rm -f $P-ov >/dev/null
docker run -d --name $P-nv --hostname vault --network $P-bnet --network-alias vault "${HARD[@]}" \
  -e MER_ROLE=vault -e MER_PUBLIC_URL=https://vault:8443 -v $P-v-data:/data -v $P-v-keys:/keys -v $P-media:/media "$IMG" >/dev/null
healthy $P-nv && ok "the vault is healthy" || fail "the upgraded vault did not become healthy"
LOG=$(docker logs $P-nv 2>&1)
echo "$LOG" | grep -E '^(mer |trusting|TLS|created)' | sed 's/^/  | /'
case "$LOG" in *"setup token"*) fail "the vault offers a setup token although users exist" ;; esac
[ "$(docker exec $P-nv sha256sum /data/trust.txt | cut -d' ' -f1)" = "$BTRUST" ] && ok "the trust file is unchanged" || fail "the trust file changed"
[ "$(docker exec $P-nv cat /data/role)" = vault ] && ok "/data/role says vault" || fail "/data/role"
docker cp -q $P-nv:/data/tls/cert.pem "$WORK/client/vault-b.pem"
R=$(PY login https://vault:9443 /c/vault-b.pem admin /c/old-password)
case "$R" in 200*'"role":"vault"'*) ok "the 1.4.0 admin signs in to the new vault's panel" ;; *) fail "vault panel sign-in with the old user: $R" ;; esac
[ "$(docker exec $P-b-py sh -c "rm -rf /tmp/w && pip download -q --no-deps --disable-pip-version-check --cert /c/vault-b.pem --index-url https://vault:8443/pypi/simple/ -d /tmp/w requests && sha256sum /tmp/w/$WHEEL" | cut -d' ' -f1)" = "$WHEEL_SHA" ] \
  && ok "pip gets the same $WHEEL from the new vault" || fail "the new vault does not serve the old data"
apt_point $P-b-apt https://vault:8443 /c/vault-b.pem
apt_install $P-b-apt hello && ok "apt, with the same site key, reinstalls hello from the new vault" || fail "apt from the new vault"
docker exec $P-nv mer import media /media/b2 --auto-publish > "$WORK/import.txt" 2>&1 || { cat "$WORK/import.txt"; fail "the new vault refused bundle 2 from the new collector"; }
ok "bundle 2 imported and published by the new vault"
apt_install $P-b-apt jq && ok "apt verified the new Release with the 1.4.0 site key and installed jq" || fail "apt install of jq"
for c in nc nv; do docker stop -t 10 $P-$c >/dev/null; [ "$(docker inspect -f '{{.State.ExitCode}}' $P-$c)" = 0 ] || fail "$c did not stop cleanly"; done
ok "B passed: the image upgrade from 1.4.0 keeps keys, data and users"
fi

step "DONE: all checks passed"
