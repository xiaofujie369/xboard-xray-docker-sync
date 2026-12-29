//! /opt/xray-sync/.env, compatible with the Python version.
use crate::compile::Proto;
use crate::Result;
use std::collections::HashMap;
use std::path::{Path, PathBuf};

pub fn path() -> PathBuf {
    std::env::var_os("XBR_ENV").map_or("/opt/xray-sync/.env".into(), PathBuf::from)
}

#[derive(Clone, Default, PartialEq)]
pub struct Env(HashMap<String, String>);

impl Env {
    pub fn load() -> Result<Env> {
        let p = path();
        let raw = std::fs::read(&p).map_err(|e| format!("无法读取配置文件 {}: {e}", p.display()))?;
        let text = String::from_utf8(raw)
            .map_err(|_| format!("配置文件 {} 含有非 UTF-8 字符，请运行 xbr 重新填写", p.display()))?;
        Ok(Env::parse(&text))
    }

    pub fn parse(text: &str) -> Env {
        let pairs = text.lines().map(str::trim).filter(|l| !l.starts_with('#')).filter_map(|l| {
            let (k, v) = l.split_once('=')?;
            Some((k.trim().into(), v.trim().trim_matches('"').trim_matches('\'').into()))
        });
        Env(pairs.collect())
    }

    /// Empty values count as unset.
    pub fn get(&self, key: &str) -> Option<&str> {
        self.0.get(key).map(String::as_str).filter(|v| !v.is_empty())
    }

    pub fn or<'a>(&'a self, key: &str, default: &'a str) -> &'a str {
        self.get(key).unwrap_or(default)
    }

    pub fn flag(&self, key: &str, default: bool) -> bool {
        self.get(key).and_then(|v| crate::val::boolean(&v.into())).unwrap_or(default)
    }

    pub fn number(&self, key: &str, default: u64) -> u64 {
        self.get(key).and_then(|v| v.parse().ok()).unwrap_or(default)
    }

    pub fn need(&self, key: &str) -> Result<&str> {
        self.get(key).ok_or_else(|| format!("{} 缺少 {key}", path().display()))
    }

    pub fn nodes(&self) -> Result<Vec<(String, Proto)>> {
        let Some(list) = self.get("NODES") else {
            return Ok(vec![(self.need("NODE_ID")?.into(), Proto::parse(self.or("NODE_TYPE", "vless"))?)]);
        };
        let mut out: Vec<(String, Proto)> = vec![];
        for item in list.split(',').map(str::trim).filter(|i| !i.is_empty()) {
            let (id, proto) = item
                .split_once(':')
                .map(|(i, p)| (i.trim(), p.trim()))
                .filter(|(i, p)| !i.is_empty() && !p.is_empty())
                .ok_or_else(|| format!("NODES 格式错误: {item}，正确格式是 节点ID:协议"))?;
            if out.iter().any(|(o, _)| o == id) {
                return Err(format!("NODES 里节点 {id} 重复"));
            }
            out.push((id.into(), Proto::parse(proto)?));
        }
        if out.is_empty() {
            return Err("NODES 不能为空，正确格式是 节点ID:协议".into());
        }
        Ok(out)
    }

    pub fn config(&self) -> &Path {
        Path::new(self.or("XRAY_CONFIG", "/opt/xray/config/config.json"))
    }

    pub fn log_dir(&self) -> &Path {
        Path::new(self.or("XRAY_LOG_DIR", "/opt/xray/logs"))
    }

    pub fn bin(&self) -> &Path {
        Path::new(self.or("XRAY_BIN", "/opt/xray/bin/xray"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nodes() {
        let n = |s: &str| Env::parse(s).nodes();
        assert_eq!(
            n("NODES= 1:vless, 2:ss ,3:v2ray").unwrap(),
            [("1".into(), Proto::Vless), ("2".into(), Proto::Shadowsocks), ("3".into(), Proto::Vmess)]
        );
        assert_eq!(n("# c\nNODE_ID=\"9\"\nNODE_TYPE=trojan").unwrap(), [("9".into(), Proto::Trojan)]);
        for bad in ["NODES=1", "NODES=1:", "NODES=:vless", "NODES=,", "NODES=1:hysteria2", "NODES=1:vless,1:ss", ""] {
            assert!(n(bad).is_err(), "{bad}");
        }
    }
}
