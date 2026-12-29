//! XBoard node definition -> Xray configuration.
//!
//! The mapping is a faithful port of the Python version and is checked against
//! it by `tests/differential.py`. Users are kept apart from the rest of the
//! config ("skeleton") so that user changes can be applied without a restart.
use crate::cert;
use crate::val::*;
use crate::Result;
use serde::Deserialize;
use serde_json::value::RawValue;
use serde_json::{json, Map, Value};
use std::collections::{HashMap, HashSet};
use std::io::Write;
use std::net::IpAddr;
use std::path::Path;

type Obj = Map<String, Value>;

pub const API_PORT: u16 = 10085;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Proto {
    Vless,
    Vmess,
    Trojan,
    Shadowsocks,
}

impl Proto {
    pub fn parse(s: &str) -> Result<Proto> {
        Ok(match s.trim().to_lowercase().as_str() {
            "vless" => Proto::Vless,
            "vmess" | "v2ray" => Proto::Vmess,
            "trojan" => Proto::Trojan,
            "shadowsocks" | "ss" | "shadow" | "shadowsocks2022" => Proto::Shadowsocks,
            t => return Err(format!("不支持的协议: {t}（支持 vless / vmess / trojan / shadowsocks）")),
        })
    }

    pub fn name(self) -> &'static str {
        match self {
            Proto::Vless => "vless",
            Proto::Vmess => "vmess",
            Proto::Trojan => "trojan",
            Proto::Shadowsocks => "shadowsocks",
        }
    }
}

#[derive(Clone, PartialEq, Eq, Debug)]
pub struct User {
    pub email: Box<str>,
    /// UUID or password.
    pub secret: Box<str>,
}

#[derive(Clone, Debug)]
pub struct Node {
    pub id: String,
    pub proto: Proto,
    pub tag: String,
    pub port: u16,
    /// VLESS flow or Shadowsocks method; shared by every user of the node.
    pub variant: String,
    inbound: Value,
    outbounds: Vec<Value>,
    rules: Vec<Value>,
    dns: Vec<Value>,
}

pub struct Options<'a> {
    pub cert_dir: &'a Path,
    pub panel_routes: bool,
    pub panel_dns: bool,
    pub panel_default_dns: bool,
}

// ---------------------------------------------------------------- users

#[derive(Deserialize)]
struct RawUser {
    #[serde(default)]
    id: Value,
    #[serde(default)]
    uuid: Value,
    #[serde(default)]
    user_uuid: Value,
    #[serde(default)]
    email: Value,
    #[serde(default)]
    user_id: Value,
    #[serde(default)]
    password: Value,
    #[serde(default)]
    passwd: Value,
}

fn first<'a>(vals: &[&'a Value]) -> &'a Value {
    vals.iter().copied().find(|v| filled(v)).unwrap_or(&NULL)
}

/// Same rule as Xray: 1-30 arbitrary bytes, or a hex UUID with optional dashes.
fn valid_uuid(s: &str) -> bool {
    match s.len() {
        1..=30 => true,
        32..=36 => {
            let mut rest = s.as_bytes();
            [8, 4, 4, 4, 12].into_iter().all(|n| {
                rest = rest.strip_prefix(b"-").unwrap_or(rest);
                let Some((group, tail)) = rest.split_at_checked(n) else { return false };
                rest = tail;
                group.iter().all(u8::is_ascii_hexdigit)
            })
        }
        _ => false,
    }
}

/// Decode the user list without building a JSON tree for it.
pub fn parse_users(body: &[u8], node_id: &str, proto: Proto) -> Result<Vec<User>> {
    #[derive(Deserialize)]
    struct Envelope<'a> {
        #[serde(borrow, default)]
        users: Option<&'a RawValue>,
        #[serde(borrow, default)]
        data: Option<&'a RawValue>,
    }
    type List<'a> = Vec<&'a RawValue>;
    fn list(raw: Option<&RawValue>) -> Option<List<'_>> {
        serde_json::from_str(raw?.get()).ok()
    }
    let bad = |e| format!("user 接口返回的不是有效 JSON: {e}");
    let rows: List = if body.trim_ascii_start().starts_with(b"{") {
        let e: Envelope = serde_json::from_slice(body).map_err(bad)?;
        let nested = || serde_json::from_str::<Envelope>(e.data?.get()).ok()?.users;
        list(e.users).or_else(|| list(e.data)).or_else(|| list(nested())).unwrap_or_default()
    } else {
        serde_json::from_slice(body).map_err(bad)?
    };

    let mut users: Vec<User> = Vec::with_capacity(rows.len());
    let mut seen = HashSet::with_capacity(rows.len());
    for row in rows {
        let Ok(u) = serde_json::from_str::<RawUser>(row.get()) else { continue };
        let secret = match proto {
            Proto::Vless | Proto::Vmess => first(&[&u.uuid, &u.id, &u.user_uuid]),
            _ => first(&[&u.password, &u.passwd, &u.uuid, &u.id]),
        };
        if !truthy(secret) {
            continue;
        }
        let secret = text(secret);
        // One malformed UUID would make Xray refuse the whole config.
        if matches!(proto, Proto::Vless | Proto::Vmess) && !valid_uuid(&secret) {
            continue;
        }
        let uid = match first(&[&u.id, &u.email, &u.user_id]) {
            Value::Null => format!("user-{}", users.len() + 1),
            v => text(v),
        };
        let email = format!("{node_id}:{uid}").into_boxed_str();
        if seen.insert(email.clone()) {
            users.push(User { email, secret: secret.into() });
        }
    }
    if users.is_empty() {
        return Err(format!("面板没有返回任何 {} 用户", proto.name()));
    }
    Ok(users)
}

// ---------------------------------------------------------------- transport and TLS

fn put(dst: &mut Obj, key: &str, v: &Value) {
    if present(v) {
        dst.insert(key.into(), v.clone());
    }
}

/// A host name; some panels send a list, of which the first entry counts.
fn host_name(v: &Value) -> String {
    string_list(v).into_iter().find(|h| !h.is_empty()).unwrap_or_else(|| text(v))
}

fn is_off(v: &Value) -> bool {
    boolean(v) == Some(false)
}

fn fingerprint(srv: &Obj, server: &Value, ts: &Obj, tls: &Value) -> Option<String> {
    let norm = |v: &Value| {
        present(v).then(|| {
            let fp = text(v).trim().to_string();
            let low = fp.to_lowercase();
            const KNOWN: &[&str] = &[
                "chrome", "firefox", "safari", "ios", "android", "edge", "360", "qq", "random", "randomized", "unsafe",
            ];
            if KNOWN.contains(&low.as_str()) { low } else { fp }
        })
    };
    let mut utls = pick_path(
        srv,
        &["utls", "uTLS", "tls_utls", "tlsUTLS", "protocol_settings.utls", "protocolSettings.utls"],
    );
    if !present(&utls) {
        utls = pick(ts, &["utls", "uTLS"]).clone();
    }
    match unfold(&utls).as_ref() {
        Value::Object(u) => {
            let enabled = boolean(pick(u, &["enabled", "enable"]));
            if enabled == Some(false) {
                return None;
            }
            let fp = pick(u, &["fingerprint", "fp", "client_fingerprint", "clientFingerprint"]);
            if present(fp) {
                return norm(fp);
            }
            if enabled == Some(true) {
                return Some("chrome".into());
            }
        }
        v if present(v) => return norm(v),
        _ => {}
    }
    norm(&pick_deep(&[tls, server], &["fingerprint", "fp", "client_fingerprint", "tls_fingerprint"]))
}

fn ech_config_list(v: &Value) -> Option<String> {
    let t = cert::unescape(v)?;
    let squash = |s: &str| s.split_whitespace().collect::<String>();
    if let Some((_, rest)) = t.split_once("-----BEGIN ECH CONFIGS-----") {
        if let Some((body, _)) = rest.split_once("-----END ECH CONFIGS-----") {
            return Some(squash(body));
        }
    }
    Some(if t.starts_with("AF") || t.contains('\n') { squash(&t) } else { t })
}

fn tls_options(out: &mut Obj, srv: &Obj, server: &Value, ts: &Obj, tls: &Value) {
    if let Some(fp) = fingerprint(srv, server, ts, tls) {
        out.insert("fingerprint".into(), fp.into());
    }
    for (key, names) in [
        ("rejectUnknownSni", ["reject_unknown_sni", "rejectUnknownSni"]),
        ("disableSystemRoot", ["disable_system_root", "disableSystemRoot"]),
        ("enableSessionResumption", ["enable_session_resumption", "enableSessionResumption"]),
    ] {
        if boolean(pick(ts, &names)) == Some(true) {
            out.insert(key.into(), true.into());
        }
    }
    for (key, name) in [
        ("verifyPeerCertByName", "verify_peer_cert_by_name"),
        ("minVersion", "min_version"),
        ("maxVersion", "max_version"),
        ("cipherSuites", "cipher_suites"),
        ("pinnedPeerCertSha256", "pinned_peer_cert_sha256"),
        ("masterKeyLog", "master_key_log"),
    ] {
        put(out, key, pick(ts, &[name, key]));
    }
    for (key, names) in [("alpn", ["alpn", "ALPN"]), ("curvePreferences", ["curve_preferences", "curvePreferences"])] {
        let l = string_list(pick(ts, &names));
        if !l.is_empty() {
            out.insert(key.into(), l.into());
        }
    }

    let mut ech = object(pick(ts, &["ech", "ech_settings", "echSettings"]));
    if is_off(pick(&ech, &["enabled", "enable"])) {
        ech.clear();
    }
    let or_top = |inner: &[&str], outer: &[&str]| {
        let v = pick(&ech, inner);
        if present(v) { v.clone() } else { pick(ts, outer).clone() }
    };
    let key = or_top(&["key", "server_key", "serverKey", "echServerKeys"], &["ech_server_keys", "echServerKeys"]);
    if let Some(k) = cert::unescape(&key) {
        out.insert("echServerKeys".into(), k.into());
    }
    let list = or_top(&["config", "config_list", "configList", "echConfigList"], &["ech_config_list", "echConfigList"]);
    if let Some(c) = ech_config_list(&list).filter(|c| !c.is_empty()) {
        out.insert("echConfigList".into(), c.into());
    }
}

fn transport(srv: &Obj) -> Obj {
    let network = pick(srv, &["network"]);
    let network = if truthy(network) { text(network).to_lowercase() } else { "tcp".into() };
    let raw_ns = pick_path(
        srv,
        &[
            "networkSettings",
            "network_settings",
            "protocol_settings.network_settings",
            "protocolSettings.network_settings",
        ],
    );
    let ns = object(&raw_ns);
    let host_of = |paths: &[&str]| pick_path(&ns, paths);
    let ws_path = || match pick(&ns, &["path"]) {
        Value::Null => "/".to_string(),
        v => text(v),
    };

    let mut s = Obj::new();
    s.insert("network".into(), network.clone().into());
    match network.as_str() {
        "ws" => {
            let mut w = Obj::new();
            w.insert("path".into(), ws_path().into());
            let host = host_of(&["headers.Host", "header.request.headers.Host", "host", "Host"]);
            if truthy(&host) {
                w.insert("headers".into(), json!({"Host": host_name(&host)}));
            }
            s.insert("wsSettings".into(), w.into());
        }
        "grpc" => {
            let name = pick(&ns, &["serviceName", "service_name"]);
            let name = if name.is_null() { String::new() } else { text(name) };
            s.insert("grpcSettings".into(), json!({"serviceName": name}));
        }
        "httpupgrade" => {
            let mut h = Obj::new();
            h.insert("path".into(), ws_path().into());
            let host = host_of(&["headers.Host", "host", "Host"]);
            if truthy(&host) {
                h.insert("host".into(), host_name(&host).into());
            }
            s.insert("httpupgradeSettings".into(), h.into());
        }
        "tcp" => {
            let header = object(pick(&ns, &["header"]));
            let kind = pick(&header, &["type"]);
            if !kind.is_null() && kind != "none" {
                s.insert("tcpSettings".into(), json!({"header": header}));
            }
        }
        "h2" | "http" => {
            s.insert("network".into(), "http".into());
            let mut h = Obj::new();
            put(&mut h, "path", pick(&ns, &["path"]));
            let hosts = string_list(pick(&ns, &["host", "Host"]));
            if !hosts.is_empty() {
                h.insert("host".into(), hosts.into());
            }
            if !h.is_empty() {
                s.insert("httpSettings".into(), h.into());
            }
        }
        "xhttp" => {
            let mut x = Obj::new();
            for key in ["path", "mode", "host"] {
                put(&mut x, key, pick(&ns, &[key]));
            }
            let headers = object(pick(&ns, &["headers"]));
            if !headers.is_empty() {
                x.insert("headers".into(), headers.into());
            }
            put(&mut x, "extra", &unfold(pick(&ns, &["extra"])));
            if !x.is_empty() {
                s.insert("xhttpSettings".into(), x.into());
            }
        }
        "kcp" | "mkcp" => {
            s.insert("network".into(), "kcp".into());
            if !ns.is_empty() {
                s.insert("kcpSettings".into(), ns.into());
            }
        }
        _ => {}
    }
    s
}

fn stream(srv: &Obj, server: &Value, opt: &Options) -> Result<Value> {
    let mut s = transport(srv);
    let tls = pick_path(
        srv,
        &[
            "tls_settings",
            "tlsSettings",
            "tls",
            "protocol_settings.tls_settings",
            "protocolSettings.tls_settings",
            "protocol_settings.tls",
            "protocolSettings.tls",
        ],
    );
    let ts = object(&tls);
    let tls = Value::Object(ts.clone());
    // 0 = none, 1 = TLS, 2 = Reality
    let mode = integer(pick(srv, &["tls"])).unwrap_or(0);

    let private_key = pick(&ts, &["private_key", "privateKey"]);
    let mut name = pick(&ts, &["server_name", "serverName", "sni"]).clone();
    if !truthy(&name) {
        name = pick_deep(
            &[pick(srv, &["cert_config", "certConfig"]), server],
            &["server_name", "sni", "cert_domain", "domain", "host"],
        );
    }
    let is_pem = private_key.as_str().is_some_and(|k| k.contains("BEGIN"));

    if mode == 2 || (truthy(private_key) && !is_pem && mode != 1) {
        let short = pick(&ts, &["short_id", "shortId", "short_ids", "shortIds"]);
        for (missing, field) in [
            (!truthy(&name), "server_name"),
            (!truthy(private_key), "private_key"),
            (short.is_null(), "short_id"),
        ] {
            if missing {
                return Err(format!("Reality 缺少 tls_settings.{field}"));
            }
        }
        let port = match pick(&ts, &["server_port", "serverPort"]) {
            Value::Null => "443".into(),
            v => text(v),
        };
        let short_ids: Vec<String> = match unfold(short).as_ref() {
            Value::Array(a) => a.iter().map(text).collect(),
            Value::String(x) if x.contains(',') => {
                x.split(',').map(|x| x.trim().to_string()).filter(|x| !x.is_empty()).collect()
            }
            v => vec![text(v)],
        };
        let name = host_name(&name);
        let mut r = Obj::new();
        r.insert("show".into(), false.into());
        r.insert("dest".into(), format!("{name}:{port}").into());
        r.insert("xver".into(), 0.into());
        r.insert("serverNames".into(), json!([name]));
        r.insert("privateKey".into(), text(private_key).into());
        r.insert("shortIds".into(), short_ids.into());
        for (key, alt) in [
            ("minClientVer", "min_client_ver"),
            ("maxClientVer", "max_client_ver"),
            ("mldsa65Seed", "mldsa65_seed"),
        ] {
            put(&mut r, key, pick(&ts, &[alt, key]));
        }
        let diff = pick(&ts, &["max_time_diff", "maxTimeDiff"]);
        if present(diff) {
            let diff = integer(diff).ok_or("max_time_diff 不是数字")?;
            r.insert("maxTimeDiff".into(), diff.into());
        }
        for key in ["limitFallbackUpload", "limitFallbackDownload"] {
            put(&mut r, key, &object(pick(&ts, &[key])).into());
        }
        s.insert("security".into(), "reality".into());
        s.insert("realitySettings".into(), r.into());
    } else if mode == 1 {
        let name = if truthy(&name) { host_name(&name) } else { String::new() };
        let mut t = Obj::new();
        t.insert("serverName".into(), name.clone().into());
        tls_options(&mut t, srv, server, &ts, &tls);
        if let Some(pair) = cert::resolve(server, &tls, &name, opt.cert_dir)? {
            t.insert("certificates".into(), json!([pair]));
        }
        s.insert("security".into(), "tls".into());
        s.insert("tlsSettings".into(), t.into());
    } else {
        s.insert("security".into(), "none".into());
    }
    Ok(s.into())
}

// ---------------------------------------------------------------- routes

fn tag_part(s: &str) -> String {
    let mut out = String::new();
    for c in s.trim().chars() {
        if c.is_ascii_alphanumeric() || "_.-".contains(c) {
            out.push(c);
        } else if !out.ends_with('\0') {
            out.push('\0');
        }
    }
    let out = out.replace('\0', "-");
    match out.trim_matches('-') {
        "" => "node".into(),
        t => t.into(),
    }
}

/// Outbound tags are per node: two nodes may both define `relay`.
struct Tags(HashMap<String, String>);

impl Tags {
    fn resolve(&self, tag: &str) -> Option<String> {
        if let Some(t) = self.0.get(tag) {
            return Some(t.clone());
        }
        let known = tag == "direct" || tag == "block" || self.0.values().any(|v| v == tag);
        known.then(|| tag.to_string())
    }
}

fn custom_outbounds(srv: &Obj, node_id: &str) -> (Vec<Value>, Tags) {
    let mut out = vec![];
    let mut tags = HashMap::new();
    let has = |o: &Value, k: &str| o.get(k).is_some_and(truthy);
    let list = ["custom_outbounds", "customOutbounds", "outbounds"]
        .iter()
        .map(|k| {
            let mut l = items(srv.get(*k).unwrap_or(&NULL));
            l.retain(|o| has(o, "tag") && has(o, "protocol"));
            l
        })
        .find(|l| !l.is_empty())
        .unwrap_or_default();
    for mut o in list {
        let old = text(&o["tag"]).trim().to_string();
        if old.is_empty() {
            continue;
        }
        let new = format!("node-{}-{}", tag_part(node_id), tag_part(&old));
        o["tag"] = new.clone().into();
        out.push(o);
        tags.insert(old, new);
    }
    (out, Tags(tags))
}

fn custom_rules(srv: &Obj, inbound: &str, tags: &Tags) -> Vec<Value> {
    let mut out = vec![];
    for key in ["custom_routes", "customRoutes"] {
        for mut r in items(srv.get(key).unwrap_or(&NULL)) {
            let Some(o) = r.as_object_mut() else { continue };
            if o.get("type").is_none_or(|t| t != "field") {
                continue;
            }
            if let Some(only) = o.get("inboundTag") {
                let only: Vec<String> = match unfold(only).as_ref() {
                    Value::Array(a) => a.iter().map(|x| text(x).trim().to_string()).collect(),
                    v if filled(v) => vec![text(v).trim().to_string()],
                    _ => vec![],
                };
                if !only.iter().any(|t| t == inbound) {
                    continue;
                }
            }
            let Some(tag) = o.get("outboundTag").and_then(Value::as_str).and_then(|t| tags.resolve(t)) else {
                continue;
            };
            o.insert("inboundTag".into(), json!([inbound]));
            o.insert("outboundTag".into(), tag.into());
            out.push(r);
        }
    }
    out
}

enum Match {
    Skip,
    Any,
    Ip(String),
    Domain(String),
}

fn matcher(item: &str) -> Match {
    if item.starts_with(['#', ';']) || item.starts_with("//") {
        return Match::Skip;
    }
    // Panel wide "match everything" rules would override the whole node.
    if ["*", "*.*", "0.0.0.0/0", "::/0"].contains(&item) {
        return Match::Any;
    }
    let is_net = || {
        let (ip, len) = item.split_once('/').unwrap_or((item, "0"));
        let max = match ip.parse::<IpAddr>() {
            Ok(IpAddr::V4(_)) => 32,
            Ok(IpAddr::V6(_)) => 128,
            Err(_) => return false,
        };
        len.bytes().all(|b| b.is_ascii_digit()) && len.parse::<u16>().is_ok_and(|l| l <= max)
    };
    if item.starts_with("geoip:") || is_net() {
        return Match::Ip(item.into());
    }
    let low = item.to_lowercase();
    if ["geosite:", "regexp:", "domain:", "full:", "keyword:"].iter().any(|p| low.starts_with(p)) {
        return Match::Domain(item.into());
    }
    let d = item.strip_prefix("*.").unwrap_or(item);
    match d.strip_prefix('.').unwrap_or(d) {
        "" => Match::Skip,
        d => Match::Domain(format!("domain:{d}")),
    }
}

fn dns_servers(v: &Value) -> Vec<String> {
    if !filled(v) {
        return vec![];
    }
    let t = text(v);
    let t = t.trim();
    let mut list = t;
    if t.get(..3).is_some_and(|p| p.eq_ignore_ascii_case("dns")) {
        if let Some(rest) = t[3..].trim_start().strip_prefix([':', '：']) {
            list = rest;
        }
    }
    list.split(|c: char| ",，;".contains(c) || c.is_whitespace())
        .filter(|s| !s.is_empty())
        .map(String::from)
        .collect()
}

fn panel_rules(srv: &Obj, inbound: &str, tags: &Tags, opt: &Options) -> (Vec<Value>, Vec<Value>) {
    let (mut rules, mut dns) = (vec![], vec![]);
    let routes = ["routes", "route_rules", "routeRules"]
        .iter()
        .flat_map(|k| items(srv.get(*k).unwrap_or(&NULL)));
    for r in routes {
        let Some(r) = r.as_object() else { continue };
        let (mut domains, mut ips, mut any) = (vec![], vec![], false);
        for item in lines(r.get("match").unwrap_or(&NULL)) {
            match matcher(&item) {
                Match::Skip => {}
                Match::Any => any = true,
                Match::Ip(s) => ips.push(s),
                Match::Domain(s) => domains.push(s),
            }
        }
        let value = r.get("action_value").unwrap_or(&NULL);
        let action = r.get("action").map_or("block".into(), |a| text(a).trim().to_lowercase());
        let outbound = match action.as_str() {
            "dns" => {
                if opt.panel_dns {
                    for address in dns_servers(value) {
                        if !domains.is_empty() {
                            dns.push(json!({"address": address, "domains": domains}));
                        } else if any && opt.panel_default_dns {
                            dns.push(address.into());
                        }
                    }
                }
                continue;
            }
            "direct" => "direct".to_string(),
            "proxy" => match filled(value).then(|| tags.resolve(text(value).trim())).flatten() {
                Some(t) => t,
                None => continue,
            },
            _ => "block".to_string(),
        };
        for (kind, list) in [("domain", domains), ("ip", ips)] {
            if !list.is_empty() {
                rules.push(json!({"type": "field", kind: list, "outboundTag": outbound, "inboundTag": [inbound]}));
            }
        }
    }
    (rules, dns)
}

fn merge_dns(entries: impl Iterator<Item = Value>) -> Vec<Value> {
    let mut by_address: Vec<(String, Vec<String>)> = vec![];
    let mut plain: Vec<String> = vec![];
    for e in entries {
        if let Value::String(s) = e {
            if !plain.contains(&s) {
                plain.push(s);
            }
            continue;
        }
        let address = text(&e["address"]);
        let i = by_address.iter().position(|(a, _)| *a == address).unwrap_or_else(|| {
            by_address.push((address, vec![]));
            by_address.len() - 1
        });
        for d in lines(&e["domains"]) {
            if !by_address[i].1.contains(&d) {
                by_address[i].1.push(d);
            }
        }
    }
    let scoped = by_address.into_iter().map(|(address, domains)| json!({"address": address, "domains": domains}));
    scoped.chain(plain.into_iter().map(Value::String)).collect()
}

// ---------------------------------------------------------------- nodes

pub fn compile_node(id: &str, proto: Proto, config: &[u8], opt: &Options) -> Result<Node> {
    let resp: Value =
        serde_json::from_slice(config).map_err(|e| format!("config 接口返回的不是有效 JSON: {e}"))?;
    let server = match resp {
        Value::Object(mut m) => match m.get_mut("data") {
            Some(d @ Value::Object(_)) => d.take(),
            _ => Value::Object(m),
        },
        _ => return Err("config 接口返回的不是 JSON 对象".into()),
    };
    let srv = server.as_object().unwrap();

    let declared = pick(srv, &["protocol"]);
    let declared = if declared.is_null() { proto.name().into() } else { text(declared).to_lowercase() };
    if Proto::parse(&declared) != Ok(proto) {
        return Err(format!("NODES 写的是 {}，面板返回的协议是 {declared}", proto.name()));
    }

    let port = pick(srv, &["server_port", "port", "listen_port"]);
    let port = match port {
        Value::Null if proto == Proto::Shadowsocks => 8388,
        Value::Null => 443,
        v => integer(v).and_then(|p| u16::try_from(p).ok()).filter(|p| *p > 0).ok_or(format!("端口无效: {v}"))?,
    };
    let listen = pick(srv, &["listen_ip", "listen"]);
    let listen = if listen.is_null() { "0.0.0.0".into() } else { text(listen) };
    let tag = format!("{}-{port}", proto.name());

    let mut settings = Obj::new();
    let mut variant = String::new();
    match proto {
        Proto::Vless => {
            let flow = pick_deep(&[&server], &["flow", "flow_control"]);
            if present(&flow) {
                let flow = text(&flow).trim().to_string();
                if !["none", "null", "false", "off"].contains(&flow.to_lowercase().as_str()) {
                    variant = flow;
                }
            }
            settings.insert("clients".into(), Value::Null);
            settings.insert("decryption".into(), vless_decryption(srv).into());
        }
        Proto::Shadowsocks => {
            let method = pick(srv, &["cipher", "method", "server_method"]);
            variant = if method.is_null() { "aes-128-gcm".into() } else { text(method) };
            settings.insert("method".into(), variant.clone().into());
            settings.insert("clients".into(), Value::Null);
            settings.insert("network".into(), "tcp,udp".into());
            if variant.starts_with("2022-") {
                let key = pick(srv, &["server_key", "password", "passwd"]);
                if !truthy(key) {
                    return Err("Shadowsocks 2022 缺少 server_key".into());
                }
                settings.insert("password".into(), text(key).into());
            }
        }
        _ => {
            settings.insert("clients".into(), Value::Null);
        }
    }

    let mut inbound = Obj::new();
    inbound.insert("tag".into(), tag.clone().into());
    inbound.insert("listen".into(), listen.into());
    inbound.insert("port".into(), port.into());
    inbound.insert("protocol".into(), proto.name().into());
    inbound.insert("settings".into(), settings.into());
    if proto != Proto::Shadowsocks {
        inbound.insert("streamSettings".into(), stream(srv, &server, opt)?);
    }
    inbound.insert("sniffing".into(), json!({"enabled": true, "destOverride": ["http", "tls", "quic"]}));

    let (outbounds, tags) = custom_outbounds(srv, id);
    let mut rules = custom_rules(srv, &tag, &tags);
    let mut dns = vec![];
    if opt.panel_routes {
        let (r, d) = panel_rules(srv, &tag, &tags, opt);
        rules.extend(r);
        dns = d;
    }
    Ok(Node { id: id.into(), proto, tag, port, variant, inbound: inbound.into(), outbounds, rules, dns })
}

fn vless_decryption(srv: &Obj) -> String {
    let enc = object(&pick_path(
        srv,
        &[
            "encryption",
            "vless_encryption",
            "vlessEncryption",
            "protocol_settings.encryption",
            "protocolSettings.encryption",
        ],
    ));
    if is_off(pick(&enc, &["enabled", "enable"])) {
        return "none".into();
    }
    let mut d = pick_path(
        srv,
        &[
            "decryption",
            "vless_decryption",
            "vlessDecryption",
            "protocol_settings.decryption",
            "protocolSettings.decryption",
        ],
    );
    if !present(&d) {
        d = pick(&enc, &["decryption", "server_decryption", "serverDecryption"]).clone();
    }
    if present(&d) { text(&d).trim().into() } else { "none".into() }
}

// ---------------------------------------------------------------- whole config

pub struct Runtime<'a> {
    pub error_log: &'a str,
    /// None sends the access log to stdout.
    pub access_log: Option<&'a str>,
    /// Per connection buffer in KiB; None keeps Xray's default.
    pub buffer_kb: Option<u32>,
}

/// Stands in for `settings.clients` inside a skeleton until `render`.
const SLOT: &str = "\u{0}clients\u{0}";

/// Everything but the users. Equal skeletons mean Xray needs no restart.
pub fn skeleton(nodes: &[Node], rt: &Runtime) -> Result<String> {
    for (i, n) in nodes.iter().enumerate() {
        if n.port == API_PORT {
            return Err(format!("节点 {} 的端口 {API_PORT} 已被 Xray 本地 API 占用", n.id));
        }
        if let Some(o) = nodes[..i].iter().find(|o| o.port == n.port) {
            return Err(format!("端口冲突：节点 {} 和 {} 都使用 {}", o.id, n.id, n.port));
        }
    }
    let mut level = json!({"statsUserUplink": true, "statsUserDownlink": true, "statsUserOnline": true});
    if let Some(kb) = rt.buffer_kb {
        level["bufferSize"] = kb.into();
    }
    let mut inbounds = vec![json!({
        "tag": "api", "listen": "127.0.0.1", "port": API_PORT,
        "protocol": "dokodemo-door", "settings": {"address": "127.0.0.1"}
    })];
    for n in nodes {
        let mut i = n.inbound.clone();
        i["settings"]["clients"] = SLOT.into();
        inbounds.push(i);
    }
    let mut outbounds = vec![
        json!({"tag": "direct", "protocol": "freedom", "settings": {}}),
        json!({"tag": "block", "protocol": "blackhole", "settings": {}}),
    ];
    for o in nodes.iter().flat_map(|n| &n.outbounds) {
        if outbounds.iter().all(|x| x["tag"] != o["tag"]) {
            outbounds.push(o.clone());
        }
    }
    let mut rules = vec![
        json!({"type": "field", "inboundTag": ["api"], "outboundTag": "api"}),
        json!({"type": "field", "ip": ["geoip:private"], "outboundTag": "block"}),
        json!({"type": "field", "protocol": ["bittorrent"], "outboundTag": "block"}),
    ];
    rules.extend(nodes.iter().flat_map(|n| n.rules.clone()));
    let dns = merge_dns(nodes.iter().flat_map(|n| n.dns.clone()).chain([json!("1.1.1.1"), json!("8.8.8.8")]));

    let cfg = json!({
        "log": {"access": rt.access_log.unwrap_or(""), "error": rt.error_log, "loglevel": "warning"},
        "api": {"tag": "api", "services": ["StatsService", "HandlerService"]},
        "stats": {},
        "policy": {"levels": {"0": level}},
        "dns": {"servers": dns, "queryStrategy": "UseIPv4"},
        "inbounds": inbounds,
        "outbounds": outbounds,
        "routing": {"domainStrategy": "AsIs", "rules": rules}
    });
    Ok(serde_json::to_string_pretty(&cfg).unwrap())
}

fn write_client(out: &mut impl Write, n: &Node, u: &User) -> std::io::Result<()> {
    let q = |s: &str| serde_json::to_string(s).unwrap();
    let (email, secret) = (q(&u.email), q(&u.secret));
    let nl = "\n            ";
    write!(out, "\n          {{{nl}")?;
    match n.proto {
        Proto::Vless => {
            write!(out, "\"id\": {secret},{nl}\"email\": {email}")?;
            if !n.variant.is_empty() {
                write!(out, ",{nl}\"flow\": {}", q(&n.variant))?;
            }
        }
        Proto::Vmess => {
            write!(out, "\"id\": {secret},{nl}\"email\": {email},{nl}\"alterId\": 0,{nl}\"security\": \"auto\"")?
        }
        Proto::Trojan => write!(out, "\"password\": {secret},{nl}\"email\": {email}")?,
        Proto::Shadowsocks => {
            write!(out, "\"email\": {email},{nl}\"password\": {secret}")?;
            if !n.variant.starts_with("2022-") {
                write!(out, ",{nl}\"method\": {}", q(&n.variant))?;
            }
        }
    }
    write!(out, "\n          }}")
}

/// Stream the full config, filling each node's users into its slot.
pub fn render(out: &mut impl Write, skeleton: &str, nodes: &[Node], users: &[Vec<User>]) -> std::io::Result<()> {
    let slot = serde_json::to_string(SLOT).unwrap();
    let mut rest = skeleton;
    for (n, list) in nodes.iter().zip(users) {
        let (head, tail) = rest.split_once(&slot).expect("one slot per node");
        out.write_all(head.as_bytes())?;
        out.write_all(b"[")?;
        for (i, u) in list.iter().enumerate() {
            if i > 0 {
                out.write_all(b",")?;
            }
            write_client(out, n, u)?;
        }
        out.write_all(b"\n        ]")?;
        rest = tail;
    }
    out.write_all(rest.as_bytes())
}

/// (removed emails, added users); a changed secret counts as both.
pub fn diff<'a>(old: &'a [User], new: &'a [User]) -> (Vec<&'a str>, Vec<&'a User>) {
    let before: HashMap<&str, &str> = old.iter().map(|u| (&*u.email, &*u.secret)).collect();
    let after: HashMap<&str, &str> = new.iter().map(|u| (&*u.email, &*u.secret)).collect();
    let gone = old.iter().filter(|u| after.get(&*u.email) != Some(&&*u.secret)).map(|u| &*u.email).collect();
    let added = new.iter().filter(|u| before.get(&*u.email) != Some(&&*u.secret)).collect();
    (gone, added)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn u(email: &str, secret: &str) -> User {
        User { email: email.into(), secret: secret.into() }
    }

    #[test]
    fn user_envelopes() {
        for body in [
            r#"{"users":[{"id":7,"uuid":"a"}]}"#,
            r#"{"data":[{"id":7,"uuid":"a"}]}"#,
            r#"{"data":{"users":[{"id":7,"uuid":"a"}]}}"#,
            r#"[{"id":7,"uuid":"a"}, 5, null]"#,
        ] {
            assert_eq!(parse_users(body.as_bytes(), "3", Proto::Vless).unwrap(), [u("3:7", "a")], "{body}");
        }
        assert!(parse_users(br#"{"users":[]}"#, "3", Proto::Vless).is_err());
        assert!(parse_users(b"<html>", "3", Proto::Vless).is_err());
    }

    #[test]
    fn malformed_uuids_are_dropped() {
        for ok in ["a", "66ad4540-b58c-4ad2-9926-ea63445a9b57", "66ad4540b58c4ad29926ea63445a9b57"] {
            assert!(valid_uuid(ok), "{ok}");
        }
        for bad in ["", "66ad4540-b58c-4ad2-9926-ea63445a9b5", "zzad4540-b58c-4ad2-9926-ea63445a9b57"] {
            assert!(!valid_uuid(bad), "{bad}");
        }
    }

    #[test]
    fn duplicate_users_are_dropped() {
        let body = br#"{"users":[{"id":7,"uuid":"a"},{"id":7,"uuid":"b"}]}"#;
        assert_eq!(parse_users(body, "3", Proto::Vless).unwrap().len(), 1);
    }

    #[test]
    fn diff_handles_changed_secrets() {
        let (old, new) = ([u("1", "a"), u("2", "b"), u("3", "c")], [u("2", "b"), u("3", "x"), u("4", "d")]);
        let (gone, added) = diff(&old, &new);
        assert_eq!(gone, ["1", "3"]);
        assert_eq!(added, [&new[1], &new[2]]);
    }

    #[test]
    fn rejects_port_clash_and_protocol_mismatch() {
        let opt = Options {
            cert_dir: Path::new("/nonexistent"), panel_routes: true, panel_dns: true, panel_default_dns: false,
        };
        let n = |id| compile_node(id, Proto::Vless, br#"{"server_port":443}"#, &opt).unwrap();
        let rt = Runtime { error_log: "e", access_log: None, buffer_kb: None };
        assert!(skeleton(&[n("1"), n("2")], &rt).is_err());
        assert!(skeleton(&[n("1")], &rt).is_ok());
        assert!(compile_node("1", Proto::Trojan, br#"{"protocol":"vless"}"#, &opt).is_err());
        assert!(compile_node("1", Proto::Vless, br#"{"server_port":"70000"}"#, &opt).is_err());
    }
}
