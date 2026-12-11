#!/usr/bin/env bash
# One image, two roles, end to end:
#
#   bash deploy/demo-image.sh                     # builds the image from this tree
#   MER_IMAGE=ghcr.io/binchitects/mirror-every-repo:1.5.0 bash deploy/demo-image.sh
#   MER_HTTPS_PROXY=http://proxy:3128 bash deploy/demo-image.sh   # collector behind a proxy
#
# 1. The same image starts as a collector (first administrator from a
#    password file) and as a vault (first administrator through the one-time
#    setup token printed to its log), each with `mer run`, a read-only root
#    file system, no capabilities and an unprivileged user.
# 2. Everything else goes through the two panels' API, as a browser would:
#    repository, source, sync, seal, export on the collector; import,
#    approve, publish on the vault.
# 3. A stock pip on a machine with no internet installs from the vault over
#    its self-signed certificate. docker stop ends both cleanly.
set -euo pipefail
trap 'echo "STOPPED at line $LINENO: $BASH_COMMAND" >&2' ERR
export MSYS_NO_PATHCONV=1
cd "$(dirname "$0")/.."

step() { printf '\n=== %s ===\n' "$*"; }
ok()   { printf '  OK: %s\n' "$*"; }
fail() { printf '  FAILED: %s\n' "$*"; exit 1; }
P=mer-image-demo
IMG="${MER_IMAGE:-$P:dev}"
WORK="$(mktemp -d)"
cleanup() {
  docker rm -f $P-collector $P-vault $P-admin $P-client >/dev/null 2>&1 || true
  docker network rm $P-net $P-gap >/dev/null 2>&1 || true
  docker volume rm $P-collector-data $P-vault-data $P-media >/dev/null 2>&1 || true
  rm -rf "$WORK"
}
trap cleanup EXIT
cleanup; WORK="$(mktemp -d)"

step "1. the image"
if [ -z "${MER_IMAGE:-}" ]; then
  docker build -q -t "$IMG" . >/dev/null
fi
docker run --rm "$IMG" --version | sed 's/^/  | /'
# The network with internet, and the air gap: no route out at all.
docker network create $P-net >/dev/null
docker network create --internal $P-gap >/dev/null
# The "removable disk", mounted in both.
docker volume create $P-media >/dev/null
printf '%s\n' 'demo admin password 42' > "$WORK/admin-password"
chmod 644 "$WORK/admin-password"
# Hardened as the compose examples are; health checked every 2 s instead of 30.
HARD=(--read-only --cap-drop ALL --security-opt no-new-privileges --health-interval 2s --health-start-period 60s)
healthy() {
  for _ in $(seq 1 60); do
    [ "$(docker inspect -f '{{.State.Health.Status}}' "$1")" = healthy ] && return 0
    sleep 1
  done
  docker logs "$1" | tail -20; return 1
}

step "2. the collector: mer run, MER_ROLE=collector, administrator from a password file"
PROXY=()
[ -n "${MER_HTTPS_PROXY:-}" ] && PROXY=(-e "HTTPS_PROXY=$MER_HTTPS_PROXY" -e "NO_PROXY=localhost,127.0.0.1")
docker run -d --name $P-collector --hostname collector --network $P-net "${HARD[@]}" "${PROXY[@]}" \
  -e MER_ROLE=collector -e MER_ADMIN_PASSWORD_FILE=/run/secrets/admin \
  -v "$WORK/admin-password:/run/secrets/admin:ro" -v $P-collector-data:/data -v $P-media:/media "$IMG" >/dev/null
healthy $P-collector && ok "the collector is healthy (mer healthcheck)" || fail "the collector did not become healthy"
docker logs $P-collector 2>&1 | grep -E '^(mer |created|bundle public key|files directory)' | sed 's/^/  | /'
PUB=$(docker logs $P-collector 2>&1 | sed -n 's/^bundle public key.*: \([0-9a-f]\{64\}\)$/\1/p' | head -1)
[ -n "$PUB" ] && ok "the collector printed its bundle public key" || fail "no bundle public key in the log"
docker exec $P-collector test -s /data/keys/site.asc && ok "the apt site key was made under /data" || fail "no apt site key"
[ "$(docker exec $P-collector id -u)" = 10001 ] && ok "runs as user 10001" || fail "not the mer user"
docker exec $P-collector sh -c 'touch /x' 2>/dev/null && fail "the root file system is writable" || ok "the root file system is read-only"
# By-hand commands through docker exec: temporary files and keys under /data.
docker exec $P-collector sh -c 'mktemp >/dev/null' && ok "docker exec has a writable TMPDIR" || fail "no writable TMPDIR for docker exec"
SEAL=$(docker exec $P-collector mer export seal 2>&1 || true)
[[ "$SEAL" == *"nothing changed"* ]] && ok "mer export seal finds the bundle key without --key" || fail "mer export seal without --key"
# (It exits 1, so its output is read first: under pipefail a pipe would fail.)
FLIP=$(docker run --rm --read-only -e MER_ROLE=vault -v $P-collector-data:/data "$IMG" 2>&1 || true)
case "$FLIP" in *"belongs to a collector"*) ok "the collector's data is refused as a vault's" ;; *) fail "the collector's data started as a vault" ;; esac

step "3. the vault: mer run, MER_ROLE=vault, trusting the collector, on a network with no way out"
docker run -d --name $P-vault --hostname vault --network $P-gap "${HARD[@]}" \
  -e MER_ROLE=vault -e MER_PUBLIC_URL=https://vault:8443 -e MER_TRUST_KEYS="$PUB" \
  -v $P-vault-data:/data -v $P-media:/media "$IMG" >/dev/null
healthy $P-vault && ok "the vault is healthy" || fail "the vault did not become healthy"
docker logs $P-vault 2>&1 | grep -E '^(mer |trusting|created a self|  SHA-256|files directory)' | sed 's/^/  | /'
TOKEN=$(docker logs $P-vault 2>&1 | sed -n 's/^  setup token: \([0-9a-f]*\)$/\1/p' | tail -1)
[ -n "$TOKEN" ] && ok "the vault printed a one-time setup token" || fail "no setup token in the vault's log"
[ "$(docker network inspect -f '{{.Internal}}' $P-gap)" = true ] && ok "the vault's network is internal (no internet)"

# The panel API, as the browser uses it: a session cookie, and the CSRF token on every change.
cat > "$WORK/api.py" <<'EOF'
import json, ssl, sys, time, urllib.request, urllib.error
# api.py <base> <ca> <state> login <user> <password-file> | setup <token> <user> <password-file>
#        | get <path> | post <path> <json> | wait <job>
base, ca, state_file, cmd, *rest = sys.argv[1:]
ctx = ssl.create_default_context(cafile=ca)
try:
    state = json.load(open(state_file))
except OSError:
    state = {}
def call(path, body=None):
    req = urllib.request.Request(base + "/api/" + path, method="POST" if body is not None else "GET")
    if "cookie" in state: req.add_header("Cookie", state["cookie"])
    if body is not None:
        req.add_header("Content-Type", "application/json")
        if "csrf" in state: req.add_header("X-CSRF-Token", state["csrf"])
        req.data = json.dumps(body).encode()
    try:
        with urllib.request.urlopen(req, context=ctx, timeout=60) as r:
            return r.status, r.headers.get("Set-Cookie"), r.read().decode()
    except urllib.error.HTTPError as e:
        return e.code, None, e.read().decode()
def signed_in(status, cookie, text):
    if status == 200:
        state["cookie"] = cookie.split(";")[0]; state["csrf"] = json.loads(text)["csrf"]
        json.dump(state, open(state_file, "w"))
    print(status, text)
if cmd == "login":
    signed_in(*call("login", {"user": rest[0], "password": open(rest[1]).read().strip()}))
elif cmd == "setup":
    signed_in(*call("setup", {"token": rest[0], "user": rest[1], "password": open(rest[2]).read().strip()}))
elif cmd == "get":
    print(call(rest[0])[2])
elif cmd == "post":
    s, _, text = call(rest[0], json.loads(rest[1])); print(s, text)
elif cmd == "wait":
    for _ in range(900):
        st = json.loads(call("jobs/" + rest[0])[2]).get("state")
        if st not in ("queued", "running"): print(st); break
        time.sleep(1)
    else: print("timeout")
EOF
docker cp -q $P-collector:/data/tls/cert.pem "$WORK/collector.pem"
docker cp -q $P-vault:/data/tls/cert.pem "$WORK/vault.pem"
# One machine next to the collector for its panel; one inside the gap for the
# vault's panel and as a package client.
docker run -d --name $P-admin --network $P-net -v "$WORK:/work" python:3.12-slim sleep infinity >/dev/null
docker run -d --name $P-client --network $P-gap -v "$WORK:/work" python:3.12-slim sleep infinity >/dev/null
CAPI() { docker exec $P-admin python /work/api.py https://collector:9443 /work/collector.pem /work/c.json "$@"; }
VAPI() { docker exec $P-client python /work/api.py https://vault:9443 /work/vault.pem /work/v.json "$@"; }
job_of() { sed -n 's/.*"job":\([0-9]*\).*/\1/p'; }

step "4. collector panel: sign in, repository, source, sync, seal, export"
CAPI login admin /work/admin-password | grep -q '^200' && ok "signed in to the collector's panel over its self-signed certificate" || fail "collector sign-in failed"
CAPI get setup | grep -q '"role":"collector"' && ok "the panel says it is the collector"
CAPI post repos '{"name":"pypi","format":"pypi"}' | grep -q '^200' || fail "repository not created"
CAPI post repos/pypi/source '{"spec":{"requirement":["requests"],"python":["3.12"]}}' | grep -q '^200' && ok "repository and source saved"
J=$(CAPI post repos/pypi/sync '{}' | job_of); [ "$(CAPI wait "$J")" = succeeded ] && ok "sync job $J succeeded" || { CAPI get "jobs/$J" | tail -c 1500; fail "sync failed"; }
J=$(CAPI post bundles/seal '{}' | job_of); [ "$(CAPI wait "$J")" = succeeded ] && ok "seal job $J succeeded" || fail "seal failed"
J=$(CAPI post bundles/export '{"seq":1,"out":"bundle-1"}' | job_of); [ "$(CAPI wait "$J")" = succeeded ] && ok "export job $J wrote /media/bundle-1" || fail "export failed"

step "5. vault panel: first administrator with the setup token, import, approve, publish"
VAPI get setup | grep -q '"setup_token":true' && ok "the vault's panel offers the first-run screen"
VAPI setup 0123456789abcdef0123456789abcdef admin /work/admin-password | grep -q '^400' && ok "a wrong setup token is refused"
VAPI setup "$TOKEN" admin /work/admin-password | grep -q '^200' && ok "the setup token created the administrator and signed in" || fail "setup failed"
VAPI setup "$TOKEN" eve /work/admin-password | grep -q '^403' && ok "the token does not work twice"
VAPI get setup | grep -q '"role":"vault"' && ok "the panel says it is the vault"
J=$(VAPI post bundles/import '{"dir":"bundle-1"}' | job_of); [ "$(VAPI wait "$J")" = succeeded ] && ok "import job $J succeeded" || { VAPI get "jobs/$J" | tail -c 1500; fail "import failed"; }
VAPI post repos/pypi/snapshots/1/approve '{}' | grep -q '^200' && VAPI post repos/pypi/snapshots/1/publish '{}' | grep -q '^200' && ok "snapshot 1 approved and published"
for f in app.js app.css; do
  a=$(docker exec $P-admin python -c "import ssl,urllib.request,hashlib;print(hashlib.sha256(urllib.request.urlopen('https://collector:9443/ui/$f',context=ssl.create_default_context(cafile='/work/collector.pem')).read()).hexdigest())")
  b=$(docker exec $P-client python -c "import ssl,urllib.request,hashlib;print(hashlib.sha256(urllib.request.urlopen('https://vault:9443/ui/$f',context=ssl.create_default_context(cafile='/work/vault.pem')).read()).hexdigest())")
  [ "$a" = "$b" ] || fail "the two panels serve different $f"
done
ok "both panels are the same UI (same files)"

step "6. a stock pip in the air gap installs from the vault, trusting its certificate"
docker exec $P-client python -c 'import urllib.request; urllib.request.urlopen("https://pypi.org/simple/", timeout=5)' >/dev/null 2>&1 && fail "the client reaches the internet" || ok "the client has no internet"
docker exec $P-client sh -c 'pip install -q --disable-pip-version-check --root-user-action=ignore --cert /work/vault.pem --index-url https://vault:8443/pypi/simple/ requests' 2>&1 | tail -2 | sed 's/^/  | /'
OUT=$(docker exec $P-client python -c 'import requests; print(requests.__version__)')
[ -n "$OUT" ] && ok "requests $OUT installed from the vault" || fail "pip install failed"
docker exec $P-client python -c "import ssl,urllib.request;urllib.request.urlopen('https://vault:8443/ui/',context=ssl.create_default_context(cafile='/work/vault.pem'))" 2>/dev/null && fail "the panel is on the package port" || ok "the panel is not on the package port"

step "7. docker stop ends cleanly; a restart keeps everything"
for c in vault collector; do
  t0=$(date +%s)
  docker stop -t 10 $P-$c >/dev/null
  code=$(docker inspect -f '{{.State.ExitCode}}' $P-$c); secs=$(( $(date +%s) - t0 ))
  [ "$code" = 0 ] && [ "$secs" -le 5 ] && ok "$c stopped with exit code 0 in ${secs}s" || fail "$c: exit code $code after ${secs}s"
done
docker logs $P-vault 2>&1 | grep -q '^SIGTERM: stopping' && ok "the server itself got SIGTERM (passed on by the first process)"
docker start $P-vault >/dev/null
healthy $P-vault && ok "the vault is healthy again after a restart"
docker logs $P-vault 2>&1 | grep -c '^  setup token:' | grep -qx 1 && ok "no new setup token once an administrator exists"
docker exec $P-client sh -c 'pip download -q --no-deps --cert /work/vault.pem --index-url https://vault:8443/pypi/simple/ -d /tmp/x requests' && ok "the vault still serves"

step "DONE: all checks passed"
