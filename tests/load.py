#!/usr/bin/env python3
"""Load for a memory limited node; see tests/load.sh."""
import http.server, json, os, re, socket, ssl, subprocess, sys, threading, time, uuid
from pathlib import Path

XRAY, SHARE = sys.argv[1], Path(sys.argv[2])
CONNS, USERS, IP = 300, 1000, "1.2.3.4"
sh = lambda *a: subprocess.run(a, check=True, capture_output=True, text=True).stdout
CHUNK = os.urandom(1 << 16)


class H(http.server.BaseHTTPRequestHandler):
    def log_message(self, *a): pass

    def do_GET(self):
        self.send_response(200)
        if self.path.startswith("/blob/"):
            self.end_headers()
            for _ in range(int(self.path[6:]) * 16):
                self.wfile.write(CHUNK)
            return
        body = json.dumps(CONFIG if "/config?" in self.path else {"users": users}).encode()
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def do_POST(self):
        self.rfile.read(int(self.headers["Content-Length"]))
        self.send_response(200)
        self.send_header("Content-Length", "2")
        self.end_headers()
        self.wfile.write(b"{}")


class S(http.server.ThreadingHTTPServer):
    daemon_threads = True
    request_queue_size = 1024
    def handle_error(self, *a): pass


def serve(port, ctx=None):
    s = S(("0.0.0.0", port), H)
    if ctx:
        s.socket = ctx.wrap_socket(s.socket, server_side=True)
    threading.Thread(target=s.serve_forever, daemon=True).start()


sh("ip", "addr", "add", IP + "/32", "dev", "lo")
open("/etc/hosts", "a").write("127.0.0.1 real.test\n")
cert = {k: "\n".join(v).replace("RSA PRIVATE", "PRIVATE") for k, v in
        json.loads(sh(XRAY, "tls", "cert", "-domain=real.test", "-json=true")).items()}
Path("/tmp/c").write_text(cert["certificate"] + "\n" + cert["key"])
ctx = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
ctx.load_cert_chain("/tmp/c")
keys = re.findall(r":\s*(\S+)", sh(XRAY, "x25519"))
users = [{"id": n, "uuid": str(uuid.UUID(int=n + (1 << 120)))} for n in range(1, USERS + 1)]
CONFIG = {"protocol": "vless", "server_port": 443, "network": "tcp", "tls": 2, "flow": "xtls-rprx-vision", "tls_settings": {
    "server_name": "real.test", "server_port": "8443", "private_key": keys[0], "short_id": "aa"}}
serve(8000), serve(8443, ctx)
out = {"address": IP, "port": 443, "users": [{"id": users[4]["uuid"], "encryption": "none", "flow": "xtls-rprx-vision"}]}
Path("/tmp/client.json").write_text(json.dumps({
    "log": {"loglevel": "none"}, "inbounds": [{"port": 3000, "listen": "127.0.0.1", "protocol": "socks"}],
    "outbounds": [{"protocol": "vless", "settings": {"vnext": [out]}, "streamSettings": {
        "network": "tcp", "security": "reality",
        "realitySettings": {"serverName": "real.test", "fingerprint": "chrome", "publicKey": keys[1], "shortId": "aa"}}}]}))
subprocess.Popen([XRAY, "run", "-c", "/tmp/client.json"], stdout=subprocess.DEVNULL)
(SHARE / "ready").touch()
CURL = ["curl", "-s", "-x", "socks5h://127.0.0.1:3000", "-o", "/dev/null", "-w", "%{size_download} %{speed_download}\n"]
end = time.time() + 40
probe = CURL + ["-m", "6", f"http://{IP}:8000/blob/1"]
while not subprocess.run(probe, capture_output=True, text=True).stdout.startswith("1048576"):
    assert time.time() < end, "node never came up"
    time.sleep(0.5)
speed = sorted(float(sh(*CURL, "-m", "20", f"http://{IP}:8000/blob/400").split()[1]) for _ in range(3))[1]
print(f"single stream: {speed * 8 / 1e9:.2f} Gbit/s", flush=True)
# Clients on slow links are what fills the buffers.
t = time.time()
ps = [subprocess.Popen(CURL + ["-m", "25", "--limit-rate", "150k", f"http://{IP}:8000/blob/2"], stdout=subprocess.PIPE, text=True)
      for _ in range(CONNS)]
ok = sum(p.communicate()[0].startswith("2097152") for p in ps)
print(f"{CONNS} slow downloads: {ok} complete in {time.time() - t:.0f}s", flush=True)
os._exit(ok != CONNS)
