#!/usr/bin/env bash
# Attack a running `mer serve` the way an unauthenticated client can, and
# check after each attack that the server still answers. These are the
# attacks that took release 1.4.0 down (see CHANGELOG.md, Security), and
# those found in review since. Attacks that hold every connection one
# address may have are checked from inside the container (--binary only),
# as another client would see the server.
#
#   scripts/attack.sh --binary PATH
#       Start a throwaway server in Docker from this mer binary (static, or
#       built for Debian 12), with a test repository and a self-signed
#       certificate, attack it, then remove it. The open-file limit is held
#       at 1024, the common default, so the connection cap is tested too.
#       Then, on a second pair of servers (plain and TLS) that let one
#       address hold enough connections, an integrity check: 96 clients at
#       once, more than the 32 reused chunk buffers, each on its own file
#       above 256 KiB (a public and a private repository), whole, by range,
#       slowly, cut off midway and kept alive, for several rounds; every
#       byte received must be the file's own.
#
#   scripts/attack.sh --binary PATH --integrity-only
#       Only that integrity check (and the servers it needs).
#
#   scripts/attack.sh --url http://HOST:PORT --pid PID [--tls-url https://HOST:PORT --tls-pid PID]
#       Attack a server that is already running. PID is its process id on
#       this machine (for memory and CPU readings). It must publish a
#       file of at least 256 MiB (--big, default /web/big.bin) and an HTML
#       file (--html, default /web/page.html).
#
# Needs python3 and curl here (and docker and openssl for --binary).
# Prints one line per check with its numbers; exits non-zero if any failed.
set -euo pipefail

URL="" TLS_URL="" PID="" TLS_PID="" BINARY="" BIG="/web/big.bin" HTML="/web/page.html" ONLY_INTEGRITY=""
usage() { sed -n '2,31p' "$0" | sed 's/^# \{0,1\}//'; exit "${1:-0}"; }
while [ $# -gt 0 ]; do
  case "$1" in
    --url) URL="${2:?}"; shift ;;
    --tls-url) TLS_URL="${2:?}"; shift ;;
    --pid) PID="${2:?}"; shift ;;
    --tls-pid) TLS_PID="${2:?}"; shift ;;
    --binary) BINARY="${2:?}"; shift ;;
    --big) BIG="${2:?}"; shift ;;
    --html) HTML="${2:?}"; shift ;;
    --integrity-only) ONLY_INTEGRITY=1 ;;
    -h|--help) usage 0 ;;
    *) echo "unknown argument: $1" >&2; usage 1 ;;
  esac
  shift
done
[ -n "$BINARY" ] || { [ -n "$URL" ] && [ -n "$PID" ] && [ -z "$ONLY_INTEGRITY" ]; } || usage 1

WORK="$(mktemp -d)"
NAME="mer-attack-$$"
cleanup() {
  if [ -n "$BINARY" ]; then
    docker rm -f "$NAME-plain" "$NAME-tls" "$NAME-int-plain" "$NAME-int-tls" >/dev/null 2>&1 || true
    docker volume rm "$NAME" >/dev/null 2>&1 || true
  fi
  rm -rf "$WORK"
}
trap cleanup EXIT

# ------------------------------------------------- throwaway server (--binary)
if [ -n "$BINARY" ]; then
  [ -x "$BINARY" ] || { echo "$BINARY is not an executable" >&2; exit 1; }
  cp "$BINARY" "$WORK/mer"
  openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:P-256 -nodes -days 1 -subj /CN=localhost \
    -addext subjectAltName=DNS:localhost -keyout "$WORK/key.pem" -out "$WORK/cert.pem" >/dev/null 2>&1
  chmod 644 "$WORK/key.pem"
  head -c 32 /dev/urandom | od -An -tx1 | tr -d ' \n' > "$WORK/password"
  # For the integrity check: files of their own random bytes, of sizes
  # that are not whole chunks (256 KiB), 80 public and 16 private.
  python3 -I -c '
import os, random, sys
rng = random.Random(1)
for repo, n in (("web", 80), ("priv", 16)):
    os.makedirs(f"{sys.argv[1]}/{repo}")
    for i in range(n):
        size = 262144 + 4099 + rng.randrange(3 << 20)
        size += size % 262144 == 0
        with open(f"{sys.argv[1]}/{repo}/f{i:02}.bin", "wb") as f:
            f.write(os.urandom(size))' "$WORK/int"
  docker volume create "$NAME" >/dev/null
  RUN=(docker run --rm -v "$NAME:/data" -v "$WORK:/fx:ro" -e MER_DATA=/data debian:bookworm-slim)
  TOKEN="$("${RUN[@]}" sh -c '
    set -e
    mkdir -p /tmp/web
    head -c 300M /dev/zero > /tmp/web/big.bin
    echo "<script>fetch(\"/api/me\")</script>" > /tmp/web/page.html
    cp -r /fx/int/web /tmp/web/int
    /fx/mer init >/dev/null
    /fx/mer repo add web >/dev/null
    /fx/mer repo sync-dir web /tmp/web --publish >/dev/null
    /fx/mer repo add priv >/dev/null
    /fx/mer repo sync-dir priv /fx/int/priv --publish >/dev/null
    /fx/mer repo private priv on >/dev/null
    /fx/mer token add integrity --repo priv | sed -n "s/^secret (shown once): //p"
    /fx/mer user add admin --role admin --password-stdin < /fx/password >/dev/null')"
  [ -n "$TOKEN" ] || { echo "no token for the private repository" >&2; exit 1; }
  start() { # name, args...
    local n="$1"; shift
    docker run -d --name "$NAME-$n" --ulimit nofile=1024:1024 -p 127.0.0.1::8080 \
      -v "$NAME:/data" -v "$WORK:/fx:ro" -e MER_DATA=/data -e MER_ROLE=vault \
      --entrypoint /fx/mer debian:bookworm-slim serve --listen 0.0.0.0:8080 --quiet "$@" >/dev/null
  }
  up() { # plain and TLS URLs: wait until both answer
    for _ in $(seq 1 50); do curl -fs "$1/healthz" >/dev/null 2>&1 && curl -fsk "$2/healthz" >/dev/null 2>&1 && break; sleep 0.2; done
  }
  if [ -z "$ONLY_INTEGRITY" ]; then
    start plain
    start tls --tls-cert /fx/cert.pem --tls-key /fx/key.pem
    URL="http://$(docker port "$NAME-plain" 8080 | head -1)"
    TLS_URL="https://$(docker port "$NAME-tls" 8080 | head -1)"
    PID="$(docker inspect -f '{{.State.Pid}}' "$NAME-plain")"
    TLS_PID="$(docker inspect -f '{{.State.Pid}}' "$NAME-tls")"
    up "$URL" "$TLS_URL"
  fi
  # All clients come from one address here: let it hold them all.
  start int-plain --max-connections-per-client 200
  start int-tls --max-connections-per-client 200 --tls-cert /fx/cert.pem --tls-key /fx/key.pem
  INT_URL="http://$(docker port "$NAME-int-plain" 8080 | head -1)"
  INT_TLS_URL="https://$(docker port "$NAME-int-tls" 8080 | head -1)"
  up "$INT_URL" "$INT_TLS_URL"
fi

cat > "$WORK/attack.py" <<'EOF'
import json, os, socket, ssl, subprocess, sys, threading, time

url, tls_url, pid, tls_pid, big, html, inside = sys.argv[1:8]
INSIDE = inside.split()
def hostport(u):
    rest = u.split("://", 1)[1].rstrip("/")
    host, port = rest.rsplit(":", 1)
    return host.strip("[]"), int(port)
PLAIN = hostport(url)
TLS = hostport(tls_url) if tls_url else None
failed = []

def check(name, ok, numbers):
    print(f"{'ok  ' if ok else 'FAIL'} {name}: {numbers}", flush=True)
    if not ok:
        failed.append(name)

def rss_mb(p):
    for line in open(f"/proc/{p}/status"):
        if line.startswith("VmRSS:"):
            return int(line.split()[1]) / 1024
    return 0.0

def cpu_s(p):
    f = open(f"/proc/{p}/stat").read().rsplit(")", 1)[1].split()
    return (int(f[11]) + int(f[12])) / os.sysconf("SC_CLK_TCK")

def alive(p):
    return os.path.exists(f"/proc/{p}")

def request(raw, addr=PLAIN, timeout=10):
    """Send raw bytes; return (status, seconds). Status 0: no answer."""
    t = time.time()
    try:
        s = socket.create_connection(addr, timeout=timeout)
        s.sendall(raw)
        data = b""
        while b"\r\n" not in data:
            c = s.recv(4096)
            if not c:
                break
            data += c
        s.close()
        parts = data.split(b" ", 2)
        return (int(parts[1]) if len(parts) > 1 and parts[1].isdigit() else 0), time.time() - t
    except OSError:
        return 0, time.time() - t

def get(path, extra=""):
    return request(f"GET {path} HTTP/1.1\r\nHost: x\r\n{extra}Connection: close\r\n\r\n".encode())

def healthz():
    return get("/healthz")

# 1. A body far beyond memory, declared on a path that never reads one.
status, _ = request(b"GET /healthz HTTP/1.1\r\nHost: x\r\nContent-Length: 1099511627776\r\n\r\n")
after, t = healthz()
check("Content-Length 2^40", status == 413 and after == 200 and alive(pid), f"answer {status}, then /healthz {after} in {t*1000:.0f} ms")

# 2. 600 idle connections: more than fit under a 1024 open-file limit.
socks = []
for i in range(600):
    try:
        socks.append(socket.create_connection(PLAIN, timeout=5))
    except OSError:
        break
time.sleep(1)
during, t = request(b"GET /healthz HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n", timeout=20)
closed = 0
for s in socks:
    s.setblocking(False)
    try:
        if s.recv(1) == b"":
            closed += 1
    except BlockingIOError:
        pass
    except OSError:
        closed += 1
    s.close()
after, _ = healthz()
check("600 idle connections", during == 200 and after == 200, f"opened {len(socks)}, /healthz during them {during} in {t:.1f} s, server had closed {closed} idle ones, after {after}")

# 3. Downloads whose clients stop reading.
def stalled(n):
    out = []
    for _ in range(n):
        s = socket.socket()
        s.setsockopt(socket.SOL_SOCKET, socket.SO_RCVBUF, 4096)
        s.connect(PLAIN)
        s.sendall(f"GET {big} HTTP/1.1\r\nHost: x\r\n\r\n".encode())
        out.append(s)
    return out
# (Fewer than one address may hold: more are attack 9.)
for n in (8, 48):
    socks = stalled(n)
    time.sleep(2)
    h, t1 = healthz()
    p, t2 = get(html)
    check(f"{n} stalled downloads", h == 200 and p == 200 and t1 < 2 and t2 < 2, f"/healthz {h} in {t1*1000:.0f} ms, a package file {p} in {t2*1000:.0f} ms")
    for s in socks:
        s.close()

# 4. TLS: ClientHello, then close_notify in the middle of the handshake (RUSTSEC-2024-0336).
if TLS:
    ctx = ssl.SSLContext(ssl.PROTOCOL_TLS_CLIENT)
    ctx.check_hostname = False
    ctx.verify_mode = ssl.CERT_NONE
    socks = []
    for _ in range(20):
        inc, out = ssl.MemoryBIO(), ssl.MemoryBIO()
        obj = ctx.wrap_bio(inc, out, server_hostname="localhost")
        try:
            obj.do_handshake()
        except ssl.SSLWantReadError:
            pass
        s = socket.create_connection(TLS, timeout=5)
        s.sendall(out.read() + bytes([0x15, 0x03, 0x03, 0x00, 0x02, 0x01, 0x00]))
        socks.append(s)
    time.sleep(1)
    for s in socks:
        s.close()
    c0 = cpu_s(tls_pid)
    time.sleep(5)
    used = cpu_s(tls_pid) - c0
    try:
        t = time.time()
        with ctx.wrap_socket(socket.create_connection(TLS, timeout=5), server_hostname="localhost") as s:
            s.sendall(b"GET /healthz HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n")
            ok = s.recv(64).startswith(b"HTTP/1.1 200")
        t = time.time() - t
    except OSError:
        ok, t = False, 0
    check("TLS ClientHello + close_notify x20", used < 0.5 and ok, f"CPU over the next 5 s: {used:.2f} s; HTTPS /healthz {'200' if ok else 'failed'} in {t*1000:.0f} ms")

# 5. One header line of 300 MiB.
r0 = rss_mb(pid)
s = socket.create_connection(PLAIN, timeout=10)
sent = 0
try:
    s.sendall(b"GET /healthz HTTP/1.1\r\nHost: x\r\nX-A: ")
    chunk = b"a" * (1 << 20)
    for i in range(300):
        s.sendall(chunk)
        sent += 1
except OSError:
    pass
answer = b""
try:
    answer = s.recv(64)
except OSError:
    pass
s.close()
r1 = rss_mb(pid)
after, _ = healthz()
status = answer.split(b" ")[1].decode() if answer.count(b" ") else "closed"
check("300 MiB header line", after == 200 and r1 - r0 < 50, f"server stopped it after {sent} MiB (answer {status}); RSS {r0:.0f} -> {r1:.0f} MB")

# 6. 400 failed sign-ins with made-up names, 8 at a time.
r0 = rss_mb(pid)
codes = {}
lock = threading.Lock()
def bad_logins(k):
    for i in range(50):
        body = json.dumps({"user": f"x{k}-{i}" + "y" * 60, "password": "wrong password " * 4}).encode()
        st, _ = request(b"POST /api/login HTTP/1.1\r\nHost: x\r\nContent-Type: application/json\r\nContent-Length: "
                        + str(len(body)).encode() + b"\r\nConnection: close\r\n\r\n" + body)
        with lock:
            codes[st] = codes.get(st, 0) + 1
threads = [threading.Thread(target=bad_logins, args=(k,)) for k in range(8)]
t = time.time()
[th.start() for th in threads]
[th.join() for th in threads]
t = time.time() - t
r1 = rss_mb(pid)
after, _ = healthz()
check("400 failed sign-ins", after == 200 and r1 - r0 < 150, f"answers {dict(sorted(codes.items()))} in {t:.1f} s; RSS {r0:.0f} -> {r1:.0f} MB")

# 7. A mirrored HTML page must not run script on the panel's origin.
s = socket.create_connection(PLAIN, timeout=5)
s.sendall(f"GET {html} HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n".encode())
head = b""
while b"\r\n\r\n" not in head:
    c = s.recv(4096)
    if not c:
        break
    head += c
s.close()
csp = [l.split(b":", 1)[1].strip().decode() for l in head.split(b"\r\n") if l.lower().startswith(b"content-security-policy:")]
check("HTML from a repository", csp == ["sandbox allow-downloads"], f"Content-Security-Policy: {csp[0] if csp else 'none'}")

def probe_inside(container, scheme):
    """/healthz from inside the container: another client's view. (ok, s)"""
    t = time.time()
    r = subprocess.run(["docker", "exec", container, "sh", "-c",
                        f"mkdir -p /tmp/hc && echo '{scheme} 127.0.0.1:8080' > /tmp/hc/listeners && /fx/mer --data /tmp/hc healthcheck"],
                       capture_output=True, timeout=60)
    return r.returncode == 0, time.time() - t

def du_mb(container):
    r = subprocess.run(["docker", "exec", container, "sh", "-c", "cat /data/meta.db* | wc -c"], capture_output=True, text=True, timeout=60)
    return int(r.stdout.strip() or 0) / 1e6

if INSIDE:
    plain_c, tls_c = INSIDE
    # 8. Requests for ever new missing files fill the wishlist, and the disk.
    d0 = du_mb(plain_c)
    sent = [0]
    def flood(seconds):
        s = socket.create_connection(PLAIN, timeout=10)
        s.setblocking(True)
        end = time.time() + seconds
        def drain():
            try:
                while s.recv(1 << 16):
                    pass
            except OSError:
                pass
        threading.Thread(target=drain, daemon=True).start()
        while time.time() < end:
            batch = b"".join(f"GET /web/{os.urandom(240).hex()} HTTP/1.1\r\nHost: x\r\n\r\n".encode() for _ in range(50))
            try:
                s.sendall(batch)
            except OSError:
                break
            sent[0] += 50
        s.close()
    threads = [threading.Thread(target=flood, args=(12,)) for _ in range(8)]
    [th.start() for th in threads]
    [th.join() for th in threads]
    time.sleep(6)  # one more write of the buffered wishes
    d1 = du_mb(plain_c)
    check("wish flood", d1 - d0 < 20 and alive(pid), f"{sent[0]} requests for new missing paths; database {d0:.1f} -> {d1:.1f} MB")

    # 9. Downloads read a little now and then, from one address, more than
    # it may hold: others are still served.
    socks = []
    for _ in range(300):
        try:
            s = socket.socket()
            s.setsockopt(socket.SOL_SOCKET, socket.SO_RCVBUF, 2048)
            s.settimeout(5)
            s.connect(PLAIN)
            s.sendall(f"GET {big} HTTP/1.1\r\nHost: x\r\n\r\n".encode())
            socks.append(s)
        except OSError:
            pass
    time.sleep(2)
    for s in socks:
        try:
            s.setblocking(False)
            s.recv(1024)
        except OSError:
            pass
    ok, t = probe_inside(plain_c, "http")
    check("300 slow downloads from one address", ok and t < 3, f"held {len(socks)}; /healthz from another client {'ok' if ok else 'FAILED'} in {t:.1f} s")
    for s in socks:
        s.close()

    # 10. TLS connections that never start their handshake.
    socks = []
    for _ in range(300):
        try:
            socks.append(socket.create_connection(TLS, timeout=5))
        except OSError:
            pass
    time.sleep(1)
    ok, t = probe_inside(tls_c, "https")
    check("300 silent TLS connections", ok and t < 3, f"opened {len(socks)}; HTTPS /healthz from another client {'ok' if ok else 'FAILED'} in {t:.1f} s")
    for s in socks:
        s.close()

    # 11. Request bodies of almost 1 MiB that are never finished, on a path
    # that takes no body.
    r0 = rss_mb(pid)
    socks = []
    for _ in range(40):
        try:
            s = socket.create_connection(PLAIN, timeout=5)
            s.sendall(b"POST /web/x HTTP/1.1\r\nHost: x\r\nContent-Length: 1048576\r\n\r\n" + b"a" * 1_000_000)
            socks.append(s)
        except OSError:
            pass
    time.sleep(2)
    r1 = rss_mb(pid)
    for s in socks:
        s.close()
    after, _ = healthz()
    check("40 unfinished 1 MB bodies", after == 200 and r1 - r0 < 20, f"sent {len(socks)}; RSS {r0:.0f} -> {r1:.0f} MB")

check("still running", alive(pid) and (not tls_pid or alive(tls_pid)), f"RSS now {rss_mb(pid):.0f} MB")
sys.exit(1 if failed else 0)
EOF

INSIDE=""
[ -n "$BINARY" ] && INSIDE="$NAME-plain $NAME-tls"
if [ -z "$ONLY_INTEGRITY" ]; then
  python3 -I "$WORK/attack.py" "$URL" "$TLS_URL" "$PID" "$TLS_PID" "$BIG" "$HTML" "$INSIDE" || FAILED=1
fi

# 12. Integrity: chunk buffers are reused, and a reuse bug would hand one
# client's bytes (a private repository's too) to another. 96 clients at
# once, more than the 32 buffers kept, each on a file of its own, read in
# different ways; every byte that arrives is compared with the file.
cat > "$WORK/integrity.py" <<'EOF'
import hashlib, os, random, socket, ssl, struct, sys, threading, time

url, tls_url, cafile, root, token = sys.argv[1:6]
ROUNDS, CHUNK = 4, 256 * 1024
def hostport(u):
    host, port = u.split("://", 1)[1].rstrip("/").rsplit(":", 1)
    return host.strip("[]"), int(port)
CTX = ssl.create_default_context(cafile=cafile)  # the certificate as copied, checked
FILES = []
for repo in ("web", "priv"):
    for name in sorted(os.listdir(f"{root}/{repo}")):
        data = open(f"{root}/{repo}/{name}", "rb").read()
        path = f"/web/int/{name}" if repo == "web" else f"/priv/{name}"
        FILES.append({"path": path, "data": data, "private": repo == "priv"})
failed = []

def check(name, ok, numbers):
    print(f"{'ok  ' if ok else 'FAIL'} {name}: {numbers}", flush=True)
    if not ok:
        failed.append(name)

class Conn:
    def __init__(self, addr, tls, rcvbuf=None):
        s = socket.socket(socket.AF_INET6 if ":" in addr[0] else socket.AF_INET)
        if rcvbuf:
            s.setsockopt(socket.SOL_SOCKET, socket.SO_RCVBUF, rcvbuf)
        s.settimeout(60)
        s.connect(addr)
        self.s = CTX.wrap_socket(s, server_hostname="localhost") if tls else s
        self.buf = b""

    def send(self, path, auth=None, rng=None):
        extra = (f"Authorization: Bearer {auth}\r\n" if auth else "") + (f"Range: {rng}\r\n" if rng else "")
        self.s.sendall(f"GET {path} HTTP/1.1\r\nHost: localhost\r\n{extra}\r\n".encode())

    def head(self):
        while b"\r\n\r\n" not in self.buf:
            c = self.s.recv(1 << 16)
            if not c:
                raise EOFError("closed before the headers")
            self.buf += c
        head, self.buf = self.buf.split(b"\r\n\r\n", 1)
        lines = head.decode("latin-1").split("\r\n")
        fields = dict((k.strip().lower(), v.strip()) for k, v in (l.split(":", 1) for l in lines[1:]))
        return int(lines[0].split()[1]), fields

    def body(self, n, step=1 << 16, pause=0.0):
        """Up to n bytes of the body, `step` at a time; fewer if the server closes."""
        out = bytearray()
        while len(out) < n:
            if self.buf:
                c, self.buf = self.buf[:n - len(out)], self.buf[n - len(out):]
            else:
                c = self.s.recv(min(step, n - len(out)))
                if not c:
                    break
                if pause:
                    time.sleep(pause)
            out += c
        return bytes(out)

    def reset(self):
        """Close abruptly (RST), as a client that dies midway."""
        self.s.setsockopt(socket.SOL_SOCKET, socket.SO_LINGER, struct.pack("ii", 1, 0))
        self.s.close()

def where(got, want, start):
    """Where `got` first differs from `want`, and whose bytes are there."""
    i = next((k for k in range(min(len(got), len(want))) if got[k] != want[k]), min(len(got), len(want)))
    sample = got[i:i + 64]
    owner = "a length mismatch"
    if len(sample) >= 16:
        owner = next((f["path"] for f in FILES if sample in f["data"]), "bytes from no file")
    return f"at byte {start + i}: {owner}"

def client(addr, tls, f, mode, rnd, barrier, results):
    """One client: its requests on one connection, each checked. It waits
    at the barrier once it is inside its first body, so all are sending at once."""
    data, size = f["data"], len(f["data"])
    auth = token if f["private"] else None
    arrived = [False]
    def arrive():
        if not arrived[0]:
            arrived[0] = True
            try:
                barrier.wait(120)
            except threading.BrokenBarrierError:
                pass
    def record(kind, ok, detail=""):
        results.append((kind, f["private"], ok, f"{f['path']} ({mode}, {'TLS' if tls else 'plain'}): {detail}"))
    if mode == "keepalive":
        a = rnd.randrange(1, size // 3)
        plan = [("whole", None), ("range", f"bytes={a}-"), ("range", f"bytes=-{rnd.randrange(CHUNK + 1, size)}"), ("whole", None)]
    elif mode == "range":
        a = rnd.randrange(1, size - CHUNK - 4096)
        b = rnd.randrange(a + CHUNK + 1, size - 1)
        plan = [("range", f"bytes={a}-{b}")]
    else:
        plan = [(mode, None)]
    try:
        c = Conn(addr, tls, rcvbuf=8192 if mode == "slow" else None)
        for kind, rng in plan:
            c.send(f["path"], auth, rng)
            status, h = c.head()
            length = int(h.get("content-length", -1))
            if rng:
                spec = rng.split("=", 1)[1]
                lo, hi = spec.split("-")
                start = size - int(hi) if not lo else int(lo)
                end = size - 1 if not lo or not hi else int(hi)
                if status != 206 or h.get("content-range") != f"bytes {start}-{end}/{size}" or length != end - start + 1:
                    record(kind, False, f"answer {status} {h.get('content-range')} length {length}, wanted bytes {start}-{end}/{size}")
                    return
            else:
                start, end = 0, size - 1
                if status != 200 or length != size:
                    record(kind, False, f"answer {status} length {length}, wanted 200 and {size}")
                    return
            want = data[start:end + 1]
            got = c.body(min(1 << 16, len(want)))
            arrive()
            if kind == "drop":
                got += c.body(rnd.randrange(CHUNK + 1, size) - len(got))
                c.reset()
                ok = got == want[:len(got)] and len(got) > CHUNK
                record("drop", ok, f"{len(got)} bytes" if ok else where(got, want, start))
                return
            got += c.body(len(want) - len(got), step=4096 if kind == "slow" else 1 << 16, pause=0.002 if kind == "slow" else 0)
            ok = len(got) == len(want) and hashlib.sha256(got).digest() == hashlib.sha256(want).digest()
            record(kind, ok, "" if ok else where(got, want, start))
            if not ok:
                return
        c.s.close()
    except (OSError, EOFError, ValueError, IndexError) as e:
        record(plan[0][0], False, f"{type(e).__name__}: {e}")
    finally:
        arrive()

def no_token(addr, tls, f):
    """A private file without the token (or with a wrong one) gives none of its bytes."""
    out = []
    for auth in (None, "0" * 64):
        try:
            c = Conn(addr, tls)
            c.send(f["path"], auth)
            status, h = c.head()
            body = c.body(min(int(h.get("content-length", 0)), 1 << 20))
            c.s.close()
            out.append(status in (401, 403, 404) and f["data"][:64] not in body and f["data"][-64:] not in body)
        except (OSError, EOFError) as e:
            out.append(False)
    return all(out)

MODES = ["whole", "range", "slow", "drop", "keepalive"]
for label, u, tls in (("plain", url, False), ("TLS", tls_url, True)):
    addr = hostport(u)
    t = time.time()
    results = []
    sealed = True
    for rnd_no in range(ROUNDS):
        rnd = random.Random(f"{label}{rnd_no}")
        files = FILES[:]
        rnd.shuffle(files)
        barrier = threading.Barrier(len(files))
        threads = [threading.Thread(target=client, args=(addr, tls, f, MODES[(i + rnd_no) % len(MODES)], random.Random(f"{label}{rnd_no}{i}"), barrier, results))
                   for i, f in enumerate(files)]
        [th.start() for th in threads]
        [th.join() for th in threads]
        sealed = sealed and no_token(addr, tls, files[[f["private"] for f in files].index(True)])
    bad = [r for r in results if not r[2]]
    count = lambda pred: sum(1 for r in results if r[2] and pred(r))
    counts = {m: count(lambda r, m=m: r[0] == m) for m in ("whole", "range", "slow", "drop")}
    private = count(lambda r: r[1])
    enough = all(v >= ROUNDS * 10 for v in counts.values()) and private >= ROUNDS * 16
    mb = sum(len(f["data"]) for f in FILES) * ROUNDS / 1e6
    check(f"integrity, {len(FILES)} clients at once x {ROUNDS} rounds ({label})", not bad and enough and sealed,
          f"{len(results)} transfers checked ({', '.join(f'{k} {v}' for k, v in counts.items())}; private {private}) "
          f"over ~{mb:.0f} MB in {time.time() - t:.0f} s; failures {len(bad)}; private file without a token: {'refused' if sealed else 'SERVED'}")
    for r in bad[:10]:
        print(f"     {r[3]}", flush=True)
sys.exit(1 if failed else 0)
EOF
if [ -n "$BINARY" ]; then
  python3 -I "$WORK/integrity.py" "$INT_URL" "$INT_TLS_URL" "$WORK/cert.pem" "$WORK/int" "$TOKEN" || FAILED=1
fi

if [ -n "$BINARY" ] && [ -z "$ONLY_INTEGRITY" ]; then
  # SIGTERM: a clean stop, quickly (docker stop sends SIGTERM, then SIGKILL after 10 s).
  t0=$(date +%s.%N)
  docker stop "$NAME-plain" >/dev/null
  t1=$(date +%s.%N)
  code="$(docker inspect -f '{{.State.ExitCode}}' "$NAME-plain")"
  secs="$(python3 -c "print(round($t1 - $t0, 1))")"
  if [ "$code" = 0 ] && docker logs "$NAME-plain" 2>&1 | grep -q "SIGTERM: stopping"; then
    echo "ok   SIGTERM: stopped cleanly in $secs s (exit $code)"
  else
    echo "FAIL SIGTERM: exit $code after $secs s"; FAILED=1
  fi
fi
exit "${FAILED:-0}"
