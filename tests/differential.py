#!/usr/bin/env python3
"""Compare the Rust config compiler with the original Python implementation.

    cargo build --release --example compile
    python3 tests/differential.py target/release/examples/compile [cases] [seed]
"""
import contextlib, copy, io, json, random, re, string, subprocess, sys, tempfile, uuid
from pathlib import Path

sys.path.insert(0, str(Path(__file__).parent / "oracle"))
import xboard_sync as old  # noqa: E402

R = random.Random()
ABSENT = object()
PEM = ("-----BEGIN CERTIFICATE-----\nMIIB\n-----END CERTIFICATE-----",
       "-----BEGIN PRIVATE KEY-----\nMIIE\n-----END PRIVATE KEY-----")


def some(d, key, *values, p=0.5):
    if R.random() < p:
        v = R.choice(values)
        if v is not ABSENT:
            d[R.choice(key) if isinstance(key, tuple) else key] = copy.deepcopy(v)


def maybe_json(v):
    return json.dumps(v, ensure_ascii=R.random() < .5) if R.random() < .2 else v


def word():
    return "".join(R.choices(string.ascii_lowercase, k=R.randint(1, 8)))


def users():
    out = []
    for n in range(R.randint(0 if R.random() < .05 else 1, 6)):
        u = {}
        # Unique: Xray refuses duplicates, so we drop them and Python did not.
        some(u, "id", n * 1000 + 7, str(n * 1000 + 7), None, p=.95)
        some(u, "uuid", str(uuid.UUID(int=R.getrandbits(128))), p=.95)
        some(u, "email", word() + str(R.random()) + "@x.中国", p=.2)
        some(u, ("password", "passwd"), word(), "", 'q"\\\t中', p=.2)
        some(u, "speed_limit", 0, None, 100)
        if "id" in u or "email" in u:
            out.append(u)
    if R.random() < .1:
        out.append(R.choice([None, 5, "x", []]))
    return R.choice([{"users": out}, {"users": out}, {"data": out}, {"data": {"users": out}}, out])


def network(cfg):
    net = R.choice(["tcp", "ws", "grpc", "httpupgrade", "xhttp", "h2", "http", "kcp", "mkcp", "TCP", "", None, "quic"])
    some(cfg, "network", net, p=.95)
    ns = {}
    some(ns, "path", "/", "/a?ed=2048", "", None)
    some(ns, ("host", "Host"), "h.example.com", ["a.com", "b.com"], "a.com, b.com", "", [])
    some(ns, "headers", {"Host": "hh.example.com"}, {"Host": ["x.com"]}, {}, None, '{"Host":"js.com"}')
    some(ns, ("serviceName", "service_name"), "grpc", "", None)
    some(ns, "header", {"type": "none"}, {"type": "http", "request": {"path": ["/"], "headers": {"Host": ["r.com"]}}}, None, {})
    some(ns, "mode", "auto", "stream-one", None)
    some(ns, "extra", {"xPaddingBytes": "100-1000"}, '{"a":1}', {}, None)
    some(ns, "seed", "abc")
    ns = maybe_json(R.choice([ns, ns, ns, None, [], ""]))
    if R.random() < .1:
        cfg.setdefault("protocol_settings", {})["network_settings"] = ns
    else:
        cfg[R.choice(["networkSettings", "network_settings"])] = ns


def tls(cfg):
    ts = {}
    some(cfg, "tls", 0, 1, 2, "1", "2", None, "", True, {"server_name": "obj.com"}, p=.9)
    some(ts, ("server_name", "serverName", "sni"), "aws.amazon.com", "*.x.com", "", None, p=.8)
    some(ts, ("server_port", "serverPort"), "443", 8443, "", None)
    some(ts, ("private_key", "privateKey"), "cPriv8", "", PEM[1], p=.6)
    some(ts, ("short_id", "shortId", "short_ids"), "0a1b2c", "a1,b2, c3", ["a", "b"], "", None, '["x","y"]', 1234, p=.8)
    some(ts, ("min_client_ver", "minClientVer"), "1.8.0", "", p=.1)
    some(ts, ("mldsa65_seed", "mldsa65Seed"), "seed", p=.1)
    some(ts, ("max_time_diff", "maxTimeDiff"), 60000, "70000", 0, None, p=.1)
    some(ts, "limitFallbackUpload", {"afterBytes": 1}, {}, '{"bytesPerSec":5}', p=.1)
    some(ts, ("fingerprint", "client_fingerprint"), "Chrome", "edge", "Custom", "", None, p=.2)
    some(ts, "utls", {"enabled": True}, {"enabled": False, "fingerprint": "qq"}, {"enable": 1, "fp": "Safari"}, "firefox", {}, None, p=.3)
    some(ts, "alpn", ["h2", "http/1.1"], "h2,http/1.1", "h2", "", [], p=.4)
    some(ts, ("curve_preferences", "curvePreferences"), "X25519,P256", ["X25519MLKEM768"], p=.1)
    some(ts, ("reject_unknown_sni", "rejectUnknownSni"), True, "on", 0, "maybe", p=.2)
    some(ts, ("min_version", "minVersion"), "1.2", "1.3", None, p=.2)
    some(ts, ("cipher_suites", "cipherSuites"), "TLS_X", p=.1)
    some(ts, ("ech", "ech_settings"), {"enabled": True, "key": "k\\nk2", "config": "AF4A \nBB"},
         {"enabled": False, "key": "x"}, {"config": "-----BEGIN ECH CONFIGS-----\nAAA\nBBB\n-----END ECH CONFIGS-----"}, {}, None, p=.3)
    some(ts, ("ech_server_keys", "echServerKeys"), "topkey", p=.1)
    some(ts, "allow_insecure", True, False)
    ts = maybe_json(R.choice([ts] * 8 + [None, []]))
    if R.random() < .1:
        cfg.setdefault("protocol_settings", {})["tls_settings"] = ts
    else:
        cfg[R.choice(["tls_settings", "tlsSettings"])] = ts
    some(cfg, ("cert_config", "certConfig"),
         {"cert": PEM[0], "key": PEM[1], "cert_domain": "c.example.com"}, {"cert": PEM[0].replace("\n", "\\n"), "private_key": PEM[1]},
         {"cert": "junk", "key": "junk"}, {"cert": PEM[0]}, {"cert_mode": "none", "domain": "d.com"},
         {"cert_path": "/nonexistent/c.pem", "key_path": "/nonexistent/k.pem"},
         json.dumps({"certificate": PEM[0], "tls_key": PEM[1]}), {}, None, p=.4)
    some(cfg, "utls", {"enabled": True, "fingerprint": "ios"}, {"enabled": False}, "android", p=.1)
    some(cfg, "host", "node.example.com", p=.3)


def routes(cfg, tag):
    outs = [{"tag": R.choice(["relay", "a b/c", "中", " s "]), "protocol": "socks", "settings": {"servers": []}},
            {"tag": "relay2", "protocol": "freedom"}, {"tag": "", "protocol": "x"}, {"protocol": "x"}, 5]
    some(cfg, ("custom_outbounds", "customOutbounds", "outbounds"),
         maybe_json(R.sample(outs, R.randint(1, 5))), outs[0], [], None, "", "[bad", p=.5)
    rule = lambda: {k: v for k, v in {
        "type": R.choice(["field", "field", "field", "x", None]),
        "inboundTag": R.choice([ABSENT, [tag], tag, ["other"], [], "", None, json.dumps([tag])]),
        "outboundTag": R.choice(["relay", "relay2", "direct", "block", "missing", "", "node-7-relay"]),
        "domain": ["x.com"]}.items() if v is not ABSENT}
    some(cfg, ("custom_routes", "customRoutes"), maybe_json([rule() for _ in range(3)]), rule(), None, p=.5)
    match = ["*.google.com", ".x.com", "geosite:cn", "GeoIP:cn", "geoip:cn", "1.2.3.4", "10.0.0.0/8", "2001:db8::/32", "999.1.1.1",
             "1.2.3.4/33", "*", "0.0.0.0/0", "::/0", "# c", "//c", "; c", " ", "Regexp:^a", "full:a.b", "plain.com", "*.", "."]
    def panel():
        m = R.sample(match, R.randint(0, 5))
        r = {"id": 1, "match": R.choice([m, "\n".join(m), "\r\n".join(m), json.dumps(m), None])}
        some(r, "action", "block", "direct", "dns", "proxy", "Proxy ", "weird", "", None, p=.9)
        some(r, "action_value", "relay", "relay2", "DNS： 1.1.1.1，8.8.8.8", "dns: tls://a;9.9.9.9 1.1.1.1", "", None, "direct", "dnsx.com", p=.8)
        return r
    some(cfg, ("routes", "route_rules"), maybe_json([panel() for _ in range(4)]), panel(), [], None, p=.7)


def node(i):
    kind = R.choice(["vless", "vless", "vmess", "trojan", "shadowsocks"])
    cfg = {}
    some(cfg, "protocol", kind, kind, kind, kind.upper(), "", None, "hysteria2" if R.random() < .1 else kind, p=.9)
    port = 1000 + i * 100 + R.randint(0, 99)
    some(cfg, ("server_port", "port"), port, str(port), p=.97)
    some(cfg, ("listen_ip", "listen"), "0.0.0.0", "::", "", None)
    some(cfg, ("id", "node_id"), i, p=.2)
    if kind == "vless":
        some(cfg, "flow", "xtls-rprx-vision", "", None, "none", " NULL ", p=.7)
        some(cfg, "decryption", None, "none", "mlkem768x25519plus.native.600s.k", p=.4)
        some(cfg, "encryption", {"enabled": True, "decryption": "dd"}, {"enabled": False, "decryption": "dd"}, {"server_decryption": "sd"}, None, p=.3)
        some(cfg, "protocol_settings", {"flow": "deep-flow"}, {"encryption": {"enabled": 1, "decryption": "pd"}}, p=.1)
    if kind == "shadowsocks":
        some(cfg, ("cipher", "method"), "aes-128-gcm", "chacha20-ietf-poly1305", "2022-blake3-aes-128-gcm", "", None, p=.9)
        some(cfg, "server_key", "c2VydmVy", "", None, p=.7)
        some(cfg, "obfs", None)
    else:
        network(cfg)
        tls(cfg)
    routes(cfg, f"{kind}-{port}")
    cfg = R.choice([cfg, {"data": cfg}])
    return {"id": str(R.choice([i + 1, 7])) if i == 0 else str(100 + i), "type": kind, "config": cfg, "user": users()}


def oracle(case, certs):
    old.HOST_CERT_DIR = old.CONTAINER_CERT_DIR = certs
    parts = {"inbound": [], "custom_outbounds": [], "custom_routes": [], "custom_dns_servers": []}
    for n in case["nodes"]:
        old.get_json = lambda url, n=n: copy.deepcopy(n["user" if "/user?" in url else "config"])
        got = old.fetch_node("http://x", "t", n["id"], n["type"], True, True, case["default_dns"])
        parts["inbound"].append(got.pop("inbound"))
        for k, v in got.items():
            parts[k].extend(v)
    cfg = old.build_xray_config(*parts.values())
    old.validate_xray_config(cfg)
    # Intended differences.
    cfg["api"]["services"].append("HandlerService")
    cfg["policy"] = {"levels": {"0": {**cfg["policy"]["levels"]["0"], "statsUserOnline": True}}}
    for i in cfg["inbounds"]:
        up = i.get("streamSettings", {}).get("httpupgradeSettings", {})
        if "host" in up:
            up["host"] = one_host(up["host"])
    return json.dumps(cfg, ensure_ascii=False, indent=2)


def one_host(v):
    """Python wrote several host names as "['a.com', 'b.com']" or "a.com, b.com"
    into fields that take exactly one; we use the first."""
    v = v[0] if isinstance(v, list) and v else v
    return re.split(r"[,\]]", v)[0].strip("['") if isinstance(v, str) else v


find = old.pick_from_configs
old.pick_from_configs = lambda c, keys, default=None: (
    one_host(find(c, keys, default)) if keys is old.SERVER_NAME_KEYS else find(c, keys, default))


def main():
    binary, count = sys.argv[1], int(sys.argv[2]) if len(sys.argv) > 2 else 20000
    seed = int(sys.argv[3]) if len(sys.argv) > 3 else 1
    R.seed(seed)
    tmp = tempfile.TemporaryDirectory()
    cases, want = [], []
    for i in range(count):
        # Same length keeps the path rewrite below trivial.
        a, b = f"{tmp.name}/a{i:07}/certs", f"{tmp.name}/b{i:07}/certs"
        case = {"nodes": [node(k) for k in range(R.choice([1, 1, 1, 2, 3]))], "default_dns": R.random() < .3, "cert_dir": b}
        case = json.loads(json.dumps(case))
        with contextlib.redirect_stdout(io.StringIO()):
            try:
                want.append(oracle(case, a).replace(a, b))
            except (RuntimeError, ValueError, TypeError) as e:
                want.append(e)
        cases.append(case)
    # stdout also carries log lines; results are the JSON objects.
    p = subprocess.run([binary], input="\n".join(map(json.dumps, cases)), capture_output=True, text=True, check=True)
    got = [json.loads(l) for l in p.stdout.splitlines() if l.startswith("{")]
    assert len(got) == count, (len(got), count)
    bad = 0
    for case, w, g in zip(cases, want, got):
        same = "error" in g if isinstance(w, Exception) else g.get("text") == w
        if not same:
            bad += 1
            if bad <= 3:
                import difflib
                print("CASE", json.dumps(case, ensure_ascii=False))
                print("\n".join(difflib.unified_diff((w if isinstance(w, str) else repr(w)).splitlines(),
                                                     (g.get("text") or repr(g)).splitlines(), "python", "rust", lineterm="", n=2)))
    ok = sum(isinstance(w, str) for w in want)
    print(f"seed {seed}: {count} cases, {ok} valid configs, {count - ok} rejected by both, {bad} mismatches")
    sys.exit(bad > 0)


main()
