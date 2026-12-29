#!/usr/bin/env python3
"""End to end test: fake panel, real Xray, real clients. Needs root, network admin
rights and nothing else listening, so run it in a container:

    python3 tests/integration.py <xbr binary> <dir with xray, geoip.dat, geosite.dat>
"""
import base64, hashlib, http.server, json, os, re, signal, socket, ssl, subprocess, sys, tempfile, threading, time, uuid
from pathlib import Path

XBR, XRAY_DIR = sys.argv[1], Path(sys.argv[2])
XRAY = str(XRAY_DIR / "xray")
TMP = Path(tempfile.mkdtemp())
TMP.chmod(0o755)
IP = "1.2.3.4"  # public looking, because private targets are blocked by the node
sh = lambda *a, **k: subprocess.run(a, check=True, capture_output=True, text=True, **k).stdout
FAILED = []


def check(name, cond, detail=""):
    print(("PASS " if cond else "FAIL ") + name + (f"  [{detail}]" if detail and not cond else ""), flush=True)
    if not cond:
        FAILED.append(name)


def until(f, secs=15):
    end = time.time() + secs
    while time.time() < end:
        try:
            if (v := f()):
                return v
        except Exception:
            pass
        time.sleep(0.1)
    return None


# ---------------------------------------------------------------- fake panel
class Panel:
    nodes = {}      # id -> config
    users = {}      # id -> users
    reports = []    # accepted v2 reports
    v1 = []
    mode = "ok"     # ok | 502 | hang | no-v2
    gets = notmod = 0

    @classmethod
    def total(cls, node, uid):
        t = [r["traffic"].get(str(uid), [0, 0]) for r in cls.reports if r["node_id"] == node and "traffic" in r]
        return sum(x[0] for x in t), sum(x[1] for x in t)


class Handler(http.server.BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, *a):
        pass

    def reply(self, code, body=b"", **h):
        self.send_response(code)
        for k, v in h.items():
            self.send_header(k.replace("_", "-"), v)
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def do_GET(self):
        if self.path.startswith("/blob/"):
            return self.reply(200, os.urandom(1024) * int(self.path[6:]))
        if self.path == "/slow":
            self.send_response(200)
            self.end_headers()
            try:
                while True:
                    self.wfile.write(b"x" * 1000)
                    self.wfile.flush()
                    time.sleep(0.1)
            except OSError:
                return
        Panel.gets += 1
        if Panel.mode == "502":
            return self.reply(502, b"<html>bad gateway</html>")
        q = dict(re.findall(r"[?&](\w+)=([^&]*)", self.path))
        if q.get("token") != "s3cret%2B":
            return self.reply(403, b'{"message":"bad token"}')
        data = Panel.nodes[int(q["node_id"])] if "/config?" in self.path else {"users": Panel.users[int(q["node_id"])]}
        body = json.dumps(data).encode()
        etag = 'W/"%s"' % hashlib.sha1(body).hexdigest()
        if self.headers.get("If-None-Match") == etag:
            Panel.notmod += 1
            return self.reply(304, ETag=etag)
        import gzip
        self.reply(200, gzip.compress(body), ETag=etag, Content_Encoding="gzip", Content_Type="application/json")

    def do_POST(self):
        body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        if Panel.mode == "502":
            return self.reply(502)
        if self.path == "/api/v2/server/report":
            if Panel.mode == "no-v2":
                return self.reply(404, b"{}")
            assert body["token"] == "s3cret+"
            Panel.reports.append(body)
            if Panel.mode == "hang":  # processed, but the answer never arrives
                self.close_connection = True
                return self.connection.shutdown(socket.SHUT_RDWR)
        else:
            Panel.v1.append((self.path.split("?")[0].rsplit("/", 1)[1], body))
        self.reply(200, b'{"data":true}')


class Server(http.server.ThreadingHTTPServer):
    daemon_threads = True
    request_queue_size = 256

    def handle_error(self, *a):
        pass


def serve(port, tls=None):
    s = Server(("0.0.0.0", port), Handler)
    if tls:
        s.socket = tls.wrap_socket(s.socket, server_side=True)
    threading.Thread(target=s.serve_forever, daemon=True).start()


# ---------------------------------------------------------------- environment
sh("ip", "addr", "add", f"{IP}/32", "dev", "lo")
with open("/etc/hosts", "a") as f:
    f.write("127.0.0.1 real.test\n")
cert = sh(XRAY, "tls", "cert", "-domain=real.test", "-name=real.test", "-json=true")
cert = {k: "\n".join(v).replace("RSA PRIVATE", "PRIVATE") for k, v in json.loads(cert).items()}
(TMP / "c.crt").write_text(cert["certificate"])
(TMP / "c.key").write_text(cert["key"])
ctx = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
ctx.load_cert_chain(TMP / "c.crt", TMP / "c.key")
ctx.set_alpn_protocols(["h2", "http/1.1"])
serve(8000)
serve(8443, ctx)
keys = re.findall(r":\s*(\S+)", sh(XRAY, "x25519"))

uid = lambda n: str(uuid.UUID(int=n + (1 << 120)))
b64 = lambda n: base64.b64encode(bytes([n]) * 16).decode()
TLS = {"tls": 1, "tls_settings": {"server_name": "real.test"}, "cert_config": {"cert": cert["certificate"], "key": cert["key"]}}
Panel.nodes = {
    1: {"protocol": "vless", "server_port": 443, "network": "tcp", "tls": 2, "flow": "xtls-rprx-vision", "tls_settings": {
        "server_name": "real.test", "server_port": "8443", "private_key": keys[0], "short_id": "0a1b2c"}},
    2: {"protocol": "vless", "server_port": 2002, "network": "ws", "tls": 0, "networkSettings": {"path": "/ws"}},
    3: {"protocol": "vmess", "server_port": 2003, "network": "tcp", "tls": 0},
    4: {"protocol": "trojan", "server_port": 2004, "network": "tcp", **TLS},
    5: {"protocol": "shadowsocks", "server_port": 2005, "cipher": "aes-128-gcm"},
    6: {"protocol": "shadowsocks", "server_port": 2006, "cipher": "2022-blake3-aes-128-gcm", "server_key": b64(9)},
}
KIND = {k: v["protocol"] for k, v in Panel.nodes.items()}
user = lambda node, n: {"id": n, "uuid": b64(n) if node == 6 else uid(n)}
Panel.users = {k: [user(k, 1), user(k, 2)] for k in Panel.nodes}

(TMP / "bin").mkdir()
for f in ["xray", "geoip.dat", "geosite.dat"]:
    (TMP / "bin" / f).symlink_to(XRAY_DIR / f)
ENV = f"""PANEL_URL=http://127.0.0.1:8000/
PANEL_TOKEN=s3cret+
XRAY_CONFIG={TMP}/conf/config.json
XRAY_BIN={TMP}/bin/xray
XRAY_LOG_DIR={TMP}/logs
SYNC_INTERVAL=3600
REPORT_INTERVAL=1
NODES={",".join(f"{k}:{v}" for k, v in KIND.items())}
"""
(TMP / ".env").write_text(ENV)
os.environ.update(XBR_ENV=str(TMP / ".env"), XBR_STATE=str(TMP / "state.json"))
log = open(TMP / "xbr.log", "w")
state = lambda: json.loads((TMP / "state.json").read_text())
start = lambda: subprocess.Popen([XBR, "run"], stdout=log, stderr=log)
cfg = lambda: json.loads((TMP / "conf/config.json").read_text())


def client(node, n, socks):
    """Start an Xray client for one user, return the process."""
    port, u = Panel.nodes[node]["server_port"], user(node, n)["uuid"]
    kind, c = KIND[node], Panel.nodes[node]
    server = {"address": IP, "port": port}
    if kind in ("vless", "vmess"):
        acc = {"id": u, "encryption": "none", "flow": c.get("flow", "")} if kind == "vless" else {"id": u, "security": "auto"}
        settings = {"vnext": [{**server, "users": [acc]}]}
    elif kind == "trojan":
        settings = {"servers": [{**server, "password": u}]}
    else:
        settings = {"servers": [{**server, "method": c["cipher"], "password": f"{c['server_key']}:{u}" if node == 6 else u}]}
    stream = {"network": c.get("network", "tcp")}
    if node == 1:
        stream |= {"security": "reality", "realitySettings": {"serverName": "real.test", "fingerprint": "chrome", "publicKey": keys[1], "shortId": "0a1b2c"}}
    if node == 2:
        stream |= {"wsSettings": {"path": "/ws"}}
    if node == 4:
        pin = hashlib.sha256(ssl.PEM_cert_to_DER_cert(cert["certificate"])).hexdigest()
        stream |= {"security": "tls", "tlsSettings": {"serverName": "real.test", "pinnedPeerCertSha256": pin}}
    conf = {"log": {"loglevel": "warning"}, "inbounds": [{"port": socks, "listen": "127.0.0.1", "protocol": "socks"}],
            "outbounds": [{"protocol": kind, "settings": settings, "streamSettings": stream}]}
    p = TMP / f"client-{socks}.json"
    p.write_text(json.dumps(conf))
    proc = subprocess.Popen([XRAY, "run", "-c", str(p)], stdout=open(TMP / f"client-{socks}.log", "w"), stderr=subprocess.STDOUT)
    until(lambda: socket.create_connection(("127.0.0.1", socks), 1))
    return proc


def get(socks, path="/blob/1024", secs=5):
    r = subprocess.run(["curl", "-s", "-m", str(secs), "-x", f"socks5h://127.0.0.1:{socks}", "-o", "/dev/null",
                        "-w", "%{size_download}", f"http://{IP}:8000{path}"], capture_output=True, text=True)
    return int(r.stdout or 0)


def warm(socks):
    """Reality probes its target after a start and stalls clients until done."""
    t = time.time()
    r = until(lambda: get(socks, "/blob/1") == 1024, 30)
    print(f"     reality ready after {time.time() - t:.1f}s", flush=True)
    return r


def sync():
    before = Panel.gets
    os.kill(xbr.pid, signal.SIGHUP)
    until(lambda: Panel.gets >= before + 2 * len(Panel.nodes), 10)
    time.sleep(0.6)


MB = 1 << 20
try:
    # ------------------------------------------------------------ start
    r = subprocess.run([XBR, "check"], capture_output=True, text=True)
    check("check lists every node", r.returncode == 0 and r.stdout.count("[OK]") == 6, r.stdout + r.stderr)
    xbr = start()
    check("comes up", until(lambda: len(state()["nodes"]) == 6, 30))
    xpid = state()["xray_pid"]
    status = Path(f"/proc/{xpid}/status").read_text()
    check("xray runs unprivileged", re.search(r"^Uid:\s+65532\s+65532", status, re.M))
    check("xray only keeps the low port capability", re.search(r"^CapEff:\s+0*400$", status, re.M), status)
    check("config is not world readable", (TMP / "conf/config.json").stat().st_mode & 0o7 == 0)
    clients = [client(n, 1, 3000 + n) for n in KIND]
    warm(3001)
    for n, kind in KIND.items():
        check(f"node {n} {kind} carries traffic", get(3000 + n) == MB, open(TMP / f"client-{3000 + n}.log").read()[-400:])
    for n in KIND:
        up, down = until(lambda: (t := Panel.total(n, 1))[1] >= MB and t) or (0, 0)
        check(f"node {n} traffic is billed once", MB <= down < MB * 1.05 and 0 < up < MB / 10, (up, down))
    last = [r for r in Panel.reports if r["node_id"] == 1 and "alive" in r]
    check("online address is reported", last and last[-1]["alive"] == {"1": [IP]} and last[-1]["online"] == {"1": 1})
    check("status is reported", last and last[-1]["status"]["mem"]["total"] > 0 and last[-1]["metrics"] == {"kernel_status": True})
    probe = client(5, 2, 3905)
    seen = lambda: sum("2" in r.get("alive", {}) for r in Panel.reports if r["node_id"] == 5)
    check("a momentary connection counts as online", get(3905, "/blob/1") == 1024 and until(seen))
    probe.kill()
    sync()
    check("unchanged data costs no download", Panel.notmod >= 12, Panel.notmod)

    # ------------------------------------------------------------ hot updates
    slow = {n: subprocess.Popen(["curl", "-sN", "-x", f"socks5h://127.0.0.1:{3000 + n}", "-o", str(TMP / f"slow{n}"),
                                 f"http://{IP}:8000/slow"]) for n in KIND}
    time.sleep(1)
    for n in KIND:
        Panel.users[n] = [user(n, 1), user(n, 3)]  # 2 leaves, 3 joins
    sync()
    s = state()
    check("user change does not restart xray", s["xray_pid"] == xpid and s["restarts"] == 1 and s["hot_updates"] == 6, s)
    late = [client(n, 3, 4000 + n) for n in KIND] + [client(n, 2, 5000 + n) for n in KIND]
    for n, kind in KIND.items():
        check(f"node {n} {kind} new user works", get(4000 + n) == MB)
    got = {}
    ts = [threading.Thread(target=lambda n=n: got.update({n: get(5000 + n, secs=3)})) for n in KIND]
    [t.start() for t in ts], [t.join() for t in ts]
    check("removed users are refused", set(got.values()) == {0}, got)
    sizes = {n: (TMP / f"slow{n}").stat().st_size for n in KIND}
    time.sleep(0.7)
    check("running connections survive", all((TMP / f"slow{n}").stat().st_size > sizes[n] for n in KIND))
    ids = lambda: [c["email"] for c in cfg()["inbounds"][1]["settings"]["clients"]]
    check("config on disk follows", ids() == ["1:1", "1:3"], ids())

    # ------------------------------------------------------------ panel trouble
    until(lambda: Panel.total(2, 3)[1] >= MB)
    [p.kill() for p in slow.values()]
    Panel.mode = "502"
    before = Panel.total(2, 3)[1]
    check("traffic flows while the panel is down", get(4002) == MB)
    check("undelivered traffic is kept on disk", until(lambda: json.loads((TMP / "pending.json").read_text())["2"]["3"][1] >= MB))
    check("failure is visible", until(lambda: "502" in state()["report_error"]))
    Panel.mode = "ok"
    delta = until(lambda: (d := Panel.total(2, 3)[1] - before) >= MB and d) or 0
    check("and delivered exactly once", MB <= delta < MB * 1.05, delta)
    check("pending file is cleared", until(lambda: not (TMP / "pending.json").exists()))
    Panel.mode = "hang"
    before = Panel.total(2, 3)[1]
    get(4002)
    until(lambda: Panel.total(2, 3)[1] - before >= MB)
    Panel.mode = "ok"
    time.sleep(2.5)
    delta = Panel.total(2, 3)[1] - before
    check("lost answers never bill twice", MB <= delta < MB * 1.05, delta)
    Panel.mode = "no-v2"
    get(4002)
    check("falls back to the v1 endpoints", until(lambda: any(k == "push" and b.get("3", [0, 0])[1] >= MB for k, b in Panel.v1)
                                                  and {k for k, _ in Panel.v1} == {"push", "alive", "status"}))
    Panel.mode = "ok"

    # ------------------------------------------------------------ config changes and faults
    good = dict(Panel.nodes[2])
    Panel.nodes[2] = {**good, "decryption": "rubbish"}
    sync()
    s = state()
    check("a broken config is refused", s["xray_pid"] == xpid and "decryption" in s["sync_error"], s["sync_error"])
    check("and the old one keeps running", get(4002) == MB)
    Panel.nodes[2] = {**good, "server_port": 2222}
    sync()
    s = until(lambda: (s := state())["sync_error"] == "" and s["restarts"] == 2 and s)
    check("port change is applied", s and s["nodes"][1]["port"] == 2222 and s["xray_pid"] != xpid, state())
    late.append(client(2, 3, 4102))
    check("new port works", get(4102) == MB)

    # An occupied port passes the config test but not the start.
    busy = socket.create_server(("0.0.0.0", 2333))
    Panel.nodes[2] = {**good, "server_port": 2333}
    sync()
    check("failed start rolls back", until(lambda: "已恢复旧配置" in state()["sync_error"]), state()["sync_error"])
    check("rollback serves", get(4102) == MB)
    busy.close()
    Panel.nodes[2] = {**good, "server_port": 2222}
    sync()
    check("recovers", until(lambda: state()["sync_error"] == ""), state()["sync_error"])

    pid = state()["xray_pid"]
    os.kill(pid, signal.SIGKILL)
    check("crashed xray is restarted", until(lambda: "已恢复运行" in (TMP / "xbr.log").read_text()))
    check("with current users", get(4102) == MB and warm(4001) and get(4001) == MB)

    # ------------------------------------------------------------ shutdown and boot
    until(lambda: state()["xray_pid"])
    pid = state()["xray_pid"]
    before = Panel.total(2, 3)[1]
    get(4102)
    xbr.send_signal(signal.SIGTERM)
    check("stops cleanly", xbr.wait(15) == 0 and not Path(f"/proc/{pid}").exists())
    delta = Panel.total(2, 3)[1] - before
    check("last traffic is reported on stop", MB <= delta < MB * 1.05, delta)
    Panel.mode = "502"
    xbr = start()
    check("boots from disk without the panel", until(lambda: get(4102) == MB, 20))
    Panel.mode = "ok"
    pid = until(lambda: int(sh("pgrep", "-P", str(xbr.pid), "xray")))
    until(lambda: state()["sync_error"], 20)
    sync()
    check("adopts the running config", until(lambda: state()["sync_error"] == "" and len(state()["nodes"]) == 6) and state()["xray_pid"] == pid, state())
    xbr.kill()
    xbr.wait()
    check("xray never outlives xbr", until(lambda: not Path(f"/proc/{pid}").exists() or "Z (zombie)" in Path(f"/proc/{pid}/status").read_text(), 5))
    text = (TMP / "xbr.log").read_text()
    check("token never logged", "s3cret" not in text and "s3cret" not in (TMP / "conf/config.json").read_text())
finally:
    print("---- xbr log\n" + (TMP / "xbr.log").read_text()[-5000:])
print(f"{len(FAILED)} failed: {FAILED}" if FAILED else "all passed")
sys.stdout.flush()
os._exit(bool(FAILED))
