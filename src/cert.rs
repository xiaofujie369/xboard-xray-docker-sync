//! Panel supplied TLS certificates.
use crate::sys;
use crate::val::*;
use crate::Result;
use serde_json::{json, Value};
use std::fs;
use std::path::{Path, PathBuf};

const CERT_KEYS: &[&str] = &[
    "cert", "crt", "certificate", "public_key", "public", "certificate_content", "cert_content", "tls_certificate",
];
const KEY_KEYS: &[&str] = &["key", "private", "private_key", "private_key_content", "key_content", "tls_key"];
const CERT_FILE_KEYS: &[&str] = &["cert_file", "certificate_file", "cert_path", "certificate_path"];
const KEY_FILE_KEYS: &[&str] = &["key_file", "private_key_file", "key_path", "private_key_path"];

/// Paths as seen inside the old Docker container.
const LEGACY_DIR: &str = "/etc/xray/";

pub fn safe_name(name: &str) -> String {
    let mut out = String::new();
    for c in name.trim().replace('*', "wildcard").chars() {
        let c = if c.is_ascii_alphanumeric() || "._-".contains(c) { c } else { '\0' };
        match c {
            '\0' if out.ends_with('\0') => {}
            '.' if out.ends_with('.') => {}
            c => out.push(c),
        }
    }
    let out = out.replace('\0', "_");
    let out = out.trim_matches(|c| "._-".contains(c));
    if out.is_empty() {
        "node-unknown".into()
    } else {
        out[..out.len().min(128)].into()
    }
}

pub fn unescape(v: &Value) -> Option<String> {
    if v.is_null() {
        return None;
    }
    let t = text(v);
    let t = t
        .trim()
        .replace("\\r\\n", "\n")
        .replace("\\n", "\n")
        .replace("\r\n", "\n")
        .replace('\r', "\n");
    let t = t.trim();
    (!t.is_empty()).then(|| t.to_string())
}

fn is_cert(t: &str) -> bool {
    t.contains("-----BEGIN CERTIFICATE-----") && t.contains("-----END CERTIFICATE-----")
}

fn is_key(t: &str) -> bool {
    let has = |edge: &str| {
        t.match_indices(edge).any(|(i, _)| {
            t[i + edge.len()..].split_once("PRIVATE KEY-----").is_some_and(|(kind, _)| {
                kind.chars().all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == ' ')
            })
        })
    };
    has("-----BEGIN ") && has("-----END ")
}

pub fn write_if_changed(path: &Path, data: &[u8]) -> Result<bool> {
    let changed = fs::read(path).ok().as_deref() != Some(data);
    if changed {
        sys::write_private(path, data)?;
    }
    Ok(changed)
}

/// Resolve the certificate of a TLS inbound, installing it below `dir` when the
/// panel supplies the content. Sources are tried in the order: files named by
/// the panel, PEM content from the panel, a certificate installed earlier, and
/// certificates left behind by xboard-node. Xray re-reads changed files itself.
pub fn resolve(server: &Value, tls: &Value, server_name: &str, dir: &Path) -> Result<Option<Value>> {
    let srv = object(server);
    let cfg = pick(&srv, &["cert_config", "certConfig"]);
    let sources = [cfg, tls, server];
    let node_id = pick(&srv, &["id", "node_id", "nodeId", "NodeID", "server_id", "serverId"]);

    let name = if server_name.is_empty() {
        let id = if truthy(node_id) { text(node_id) } else { "unknown".into() };
        safe_name(&format!("node-{id}"))
    } else {
        safe_name(server_name)
    };
    let (crt, key) = (dir.join(format!("{name}.crt")), dir.join(format!("{name}.key")));
    let pair = || json!({"certificateFile": crt.to_string_lossy(), "keyFile": key.to_string_lossy()});
    let install = |c: &[u8], k: &[u8]| -> Result<Option<Value>> {
        fs::create_dir_all(dir).map_err(|e| format!("无法创建 {}: {e}", dir.display()))?;
        if write_if_changed(&crt, c)? | write_if_changed(&key, k)? {
            crate::log!("[sync] 证书已更新: {name}");
        }
        Ok(Some(pair()))
    };

    let (cf, kf) = (pick_deep(&sources, CERT_FILE_KEYS), pick_deep(&sources, KEY_FILE_KEYS));
    if truthy(&cf) && truthy(&kf) {
        let host = |p: &Value| {
            let p = PathBuf::from(text(p));
            match p.strip_prefix(LEGACY_DIR) {
                Ok(rest) if !p.exists() => dir.parent().unwrap_or(dir).join(rest),
                _ => p,
            }
        };
        let (cf, kf) = (host(&cf), host(&kf));
        if let (Ok(c), Ok(k)) = (fs::read(&cf), fs::read(&kf)) {
            return install(&c, &k);
        }
        crate::log!("[sync] 面板指定的证书文件不存在: {}", cf.display());
        return Ok(Some(json!({"certificateFile": cf.to_string_lossy(), "keyFile": kf.to_string_lossy()})));
    }

    let pem = |keys| unescape(&pick_deep(&sources, keys)).map(|t| t + "\n");
    match (pem(CERT_KEYS), pem(KEY_KEYS)) {
        (Some(c), Some(k)) if is_cert(&c) && is_key(&k) => return install(c.as_bytes(), k.as_bytes()),
        (None, None) => {}
        _ => crate::log!("[sync] 面板下发的证书内容不完整: {name}"),
    }

    if crt.exists() && key.exists() {
        return Ok(Some(pair()));
    }

    let mut found = vec![];
    for inst in fs::read_dir("/etc/xboard-node/instances").into_iter().flatten().flatten() {
        for node in fs::read_dir(inst.path()).into_iter().flatten().flatten() {
            let n = node.file_name().to_string_lossy().into_owned();
            if n.starts_with("node-") {
                let own = truthy(node_id) && n == format!("node-{}", text(node_id));
                found.push((!own, node.path().join("certs")));
            }
        }
    }
    found.sort();
    for (_, d) in found {
        if let (Ok(c), Ok(k)) = (fs::read(d.join("cert.pem")), fs::read(d.join("key.pem"))) {
            return install(&c, &k);
        }
    }

    crate::log!("[sync] 节点启用了 TLS，但没有可用证书: {name}");
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_cannot_escape_the_directory() {
        assert_eq!(safe_name("../../etc/passwd"), "etc_passwd");
        assert_eq!(safe_name("*.example.com"), "wildcard.example.com");
        assert_eq!(safe_name("///"), "node-unknown");
        assert_eq!(safe_name(".."), "node-unknown");
    }

    #[test]
    fn recognises_pem() {
        assert!(is_key("-----BEGIN EC PRIVATE KEY-----\nx\n-----END EC PRIVATE KEY-----"));
        assert!(!is_key("-----BEGIN PUBLIC KEY-----\nx\n-----END PUBLIC KEY-----"));
    }
}
