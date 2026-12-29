//! Interactive management menu.
use crate::cert::write_if_changed;
use crate::daemon::{latest_backup, state_path};
use crate::env::{self, Env};
use crate::{sys, Result};
use serde_json::{json, Value};
use std::fs;
use std::io::{self, BufRead, Write};
use std::net::TcpStream;
use std::path::Path;
use std::process::Command;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio_rustls::rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use tokio_rustls::rustls::{self, pki_types, DigitallySignedStruct, SignatureScheme};

const REPO_RAW: &str = "https://raw.githubusercontent.com/xiaofujie369/xboard-xray-docker-sync/main";

const MENU: &str = "\
0. 修改面板配置
1. 安装/重装
2. 更新程序
3. 卸载

4. 启动服务
5. 停止服务
6. 重启服务
7. 查看状态
8. 查看日志

9. 立即同步面板配置
10. 查看当前节点配置
11. 检查 Xray 配置
12. 检查 TLS 证书
13. 测试节点端口
14. 放行节点端口
15. 查看完整 config.json
16. 备份当前配置
17. 恢复上一次配置

q. 退出";

fn ok(s: impl std::fmt::Display) {
    println!("[OK] {s}");
}

fn warn(s: impl std::fmt::Display) {
    println!("[WARN] {s}");
}

/// None at end of input.
fn ask(prompt: &str) -> Option<String> {
    print!("{prompt}");
    let _ = io::stdout().flush();
    let mut s = String::new();
    let n = io::stdin().lock().read_line(&mut s).unwrap_or(0);
    // Terminals can paste control bytes along with the text.
    (n > 0).then(|| s.chars().filter(|c| !c.is_control()).collect::<String>().trim().to_string())
}

fn ask_or(label: &str, old: &str) -> String {
    ask(&format!("{label} [{old}]: ")).filter(|s| !s.is_empty()).unwrap_or_else(|| old.into())
}

fn ask_hidden(prompt: &str) -> String {
    let echo = |on: bool| unsafe {
        let mut t: libc::termios = std::mem::zeroed();
        if libc::tcgetattr(0, &mut t) == 0 {
            if on { t.c_lflag |= libc::ECHO } else { t.c_lflag &= !libc::ECHO }
            libc::tcsetattr(0, libc::TCSANOW, &t);
        }
    };
    echo(false);
    let s = ask(prompt).unwrap_or_default();
    echo(true);
    println!();
    s
}

fn need_root() -> Result<()> {
    if sys::is_root() { Ok(()) } else { Err("请使用 root 运行".into()) }
}

fn systemd() -> bool {
    Path::new("/run/systemd/system").exists()
}

fn service(action: &str) -> bool {
    let (cmd, args) = if systemd() { ("systemctl", [action, "xbr"]) } else { ("rc-service", ["xbr", action]) };
    Command::new(cmd).args(args).status().is_ok_and(|s| s.success())
}

fn state() -> Option<Value> {
    let v: Value = serde_json::from_slice(&fs::read(state_path()).ok()?).ok()?;
    let pid = v["pid"].as_u64()?;
    Path::new(&format!("/proc/{pid}")).exists().then_some(v)
}

fn ago(t: u64) -> String {
    match (t, sys::now().saturating_sub(t)) {
        (0, _) => "从未".into(),
        (_, s @ 0..=119) => format!("{s} 秒前"),
        (_, s @ 120..=7199) => format!("{} 分钟前", s / 60),
        (_, s @ 7200..=172_799) => format!("{} 小时前", s / 3600),
        (_, s) => format!("{} 天前", s / 86400),
    }
}

pub fn status() -> Result<()> {
    let Some(s) = state() else {
        return Err("xbr 服务未运行（或刚启动，请稍等几秒）".into());
    };
    let n = |k: &str| s[k].as_u64().unwrap_or(0);
    let mb = |pid: u64| sys::rss(pid as u32) as f64 / 1048576.0;
    ok(format!("xbr {} 运行中，内存 {:.1} MB", s["version"].as_str().unwrap_or(""), mb(n("pid"))));
    match n("xray_pid") {
        0 => warn("Xray 未运行"),
        pid => ok(format!("Xray 运行中，内存 {:.1} MB，启动于{}", mb(pid), ago(n("xray_since")))),
    }
    for (label, key) in [("同步", "sync"), ("上报", "report")] {
        let (at, err) = (ago(n(&format!("{key}_ok"))), s[&format!("{key}_error")].as_str().unwrap_or(""));
        if err.is_empty() {
            ok(format!("{label}正常，上次成功: {at}"));
        } else {
            warn(format!("{label}失败，上次成功: {at}\n       {err}"));
        }
    }
    println!("     用户变更（未重启）{} 次，Xray 重新加载 {} 次", n("hot_updates"), n("restarts"));
    for node in s["nodes"].as_array().into_iter().flatten() {
        println!(
            "     节点 {}: {} 端口 {}，用户 {}，在线 {}",
            node["id"].as_str().unwrap_or(""),
            node["type"].as_str().unwrap_or(""),
            node["port"],
            node["users"],
            node["online"]
        );
    }
    let m = sys::memory();
    println!("     本机内存 {} / {} MB 已用", (m.total - m.available.min(m.total)) >> 20, m.total >> 20);
    Ok(())
}

pub fn sync_now() -> Result<()> {
    need_root()?;
    let Some(before) = state() else { return Err("xbr 服务未运行".into()) };
    let stamp = |v: &Value| (v["sync_ok"].clone(), v["sync_error"].clone());
    std::thread::sleep(Duration::from_millis(1100)); // sync_ok has 1 s resolution
    unsafe { libc::kill(before["pid"].as_u64().unwrap_or(0) as i32, libc::SIGHUP) };
    let deadline = Instant::now() + Duration::from_secs(60);
    while Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(300));
        if let Some(now) = state().filter(|now| stamp(now) != stamp(&before)) {
            return match now["sync_error"].as_str() {
                Some("") => status(),
                e => Err(format!("同步失败: {}", e.unwrap_or(""))),
            };
        }
    }
    match before["sync_error"].as_str() {
        Some(e) if !e.is_empty() => Err(format!("同步失败: {e}")),
        _ => Err("等待同步结果超时，请查看日志".into()),
    }
}

pub fn service_logs() -> Result<()> {
    let r = if systemd() {
        Command::new("journalctl").args(["-u", "xbr", "-n", "120", "--no-pager"]).status()
    } else {
        Command::new("tail").args(["-n", "120", "/opt/xray/logs/xbr.log"]).status()
    };
    r.map(|_| ()).map_err(|e| e.to_string())
}

fn edit() -> Result<()> {
    let p = env::path();
    let text = fs::read_to_string(&p).unwrap_or_default();
    let old = Env::parse(&text);
    let mask = |t: &str| match t.len() {
        0 => "未设置".to_string(),
        _ => "已设置，直接回车保留".to_string(),
    };
    let url = ask_or("XBoard 面板地址", old.or("PANEL_URL", ""));
    let token = ask_hidden(&format!("XBoard 通讯密钥（{}）: ", mask(old.or("PANEL_TOKEN", ""))));
    let token = if token.is_empty() { old.or("PANEL_TOKEN", "").to_string() } else { token };
    let nodes = ask_or("节点列表，例如 3047:vless,8881:shadowsocks", old.or("NODES", "")).replace(' ', "");
    let every = ask_or("同步间隔秒数", old.or("SYNC_INTERVAL", "60"));
    let new = [("PANEL_URL", url), ("PANEL_TOKEN", token), ("NODES", nodes), ("SYNC_INTERVAL", every)];

    let probe: String = new.iter().map(|(k, v)| format!("{k}={v}\n")).collect();
    let probe = Env::parse(&probe);
    probe.nodes()?;
    crate::panel::Panel::new(&probe)?;

    // Keep every other setting and comment.
    let mut out: Vec<String> = text.lines().map(String::from).collect();
    for (k, v) in &new {
        let line = format!("{k}={v}");
        match out.iter_mut().find(|l| l.trim_start().starts_with(&format!("{k}="))) {
            Some(l) => *l = line,
            None => out.push(line),
        }
    }
    if let Some(dir) = p.parent() {
        let _ = fs::create_dir_all(dir);
    }
    write_if_changed(&p, (out.join("\n") + "\n").as_bytes())?;
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(&p, fs::Permissions::from_mode(0o600)).map_err(|e| e.to_string())?;
    ok(format!("已保存到 {}", p.display()));
    if service("restart") { ok("服务已重启") } else { warn("服务重启失败，请先安装") }
    Ok(())
}

/// Installation lives in install.sh, so there is one implementation of it.
fn script(action: &str) -> Result<()> {
    let base = std::env::var("XBR_RAW").unwrap_or_else(|_| REPO_RAW.into());
    let url = format!("{base}/install.sh");
    let get = "if command -v curl >/dev/null; then curl -fsSL \"$1\"; else wget -qO- \"$1\"; fi";
    let run = format!("f=$(mktemp) && {{ {get}; }} >\"$f\" && sh \"$f\" \"$2\"; r=$?; rm -f \"$f\"; exit $r");
    let s = Command::new("sh").args(["-c", &run, "xbr", &url, action]).status().map_err(|e| e.to_string())?;
    if s.success() { Ok(()) } else { Err("操作未完成".into()) }
}

fn config() -> Result<(Env, Value)> {
    let env = Env::load()?;
    let raw = fs::read(env.config()).map_err(|e| format!("无法读取 {}: {e}", env.config().display()))?;
    let v = serde_json::from_slice(&raw).map_err(|e| format!("config.json 不是有效 JSON: {e}"))?;
    Ok((env, v))
}

fn inbounds(cfg: &Value) -> impl Iterator<Item = &Value> {
    cfg["inbounds"].as_array().into_iter().flatten().filter(|i| i["tag"] != "api")
}

fn show_nodes() -> Result<()> {
    let (_, cfg) = config()?;
    for i in inbounds(&cfg) {
        let (set, s) = (&i["settings"], &i["streamSettings"]);
        let (tls, reality) = (&s["tlsSettings"], &s["realitySettings"]);
        let name = if tls.is_null() { &reality["serverNames"][0] } else { &tls["serverName"] };
        let v = json!({
            "tag": i["tag"], "listen": i["listen"], "port": i["port"], "protocol": i["protocol"],
            "method": set["method"], "decryption": set["decryption"], "flow": set["clients"][0]["flow"],
            "network": s["network"], "security": s["security"], "serverName": name, "realityDest": reality["dest"],
            "fingerprint": tls["fingerprint"], "ech": !tls["echServerKeys"].is_null(),
            "certificates": tls["certificates"], "clients": set["clients"].as_array().map_or(0, Vec::len),
        });
        let v: Value = v.as_object().unwrap().iter().filter(|(_, v)| !v.is_null()).map(|(k, v)| (k.clone(), v.clone())).collect();
        println!("{}", serde_json::to_string_pretty(&v).unwrap());
    }
    Ok(())
}

fn test_config() -> Result<()> {
    let (env, _) = config()?;
    ok("JSON 格式正常");
    let bin = env.bin();
    let s = Command::new(bin)
        .args(["run", "-test", "-config"])
        .arg(env.config())
        .env("XRAY_LOCATION_ASSET", bin.parent().unwrap_or(Path::new("/")))
        .status()
        .map_err(|e| format!("无法运行 {}: {e}", bin.display()))?;
    if s.success() { ok("Xray 配置测试通过") } else { warn("Xray 配置测试未通过") }
    Ok(())
}

// ---- certificates

/// (tag, content, rest)
fn der(b: &[u8]) -> Option<(u8, &[u8], &[u8])> {
    let (&tag, b) = b.split_first()?;
    let (&l, mut b) = b.split_first()?;
    let mut len = l as usize;
    if l & 0x80 != 0 {
        let (n, rest) = b.split_at_checked((l & 0x7f) as usize)?;
        if n.len() > 4 {
            return None;
        }
        len = n.iter().fold(0, |a, x| a << 8 | *x as usize);
        b = rest;
    }
    let (v, rest) = b.split_at_checked(len)?;
    Some((tag, v, rest))
}

/// "subject, issuer, validity" of a DER certificate.
fn describe(cert: &[u8]) -> Option<String> {
    let mut b = der(der(cert)?.1)?.1;
    let mut fields = vec![];
    while let Some((tag, v, rest)) = der(b) {
        if tag != 0xa0 {
            fields.push(v);
        }
        b = rest;
    }
    // serial, signature, issuer, validity, subject
    let name = |f: &[u8]| {
        let cn = [6, 3, 0x55, 4, 3];
        let at = f.windows(5).position(|w| w == cn);
        at.and_then(|i| der(&f[i + 5..])).map_or("-".into(), |(_, v, _)| String::from_utf8_lossy(v).into_owned())
    };
    let date = |(tag, v): (u8, &[u8])| {
        let s = String::from_utf8_lossy(v);
        let s = if tag == 0x17 { format!("20{s}") } else { s.into_owned() };
        Some(format!("{}-{}-{}", s.get(..4)?, s.get(4..6)?, s.get(6..8)?))
    };
    let (t0, from, rest) = der(fields.get(3)?)?;
    let (t1, to, _) = der(rest)?;
    Some(format!("{}（签发者 {}，{} 至 {}）", name(fields.get(4)?), name(fields[2]), date((t0, from))?, date((t1, to))?))
}

fn describe_pem(path: &str) -> Result<String> {
    use pki_types::pem::PemObject;
    let raw = fs::read(path).map_err(|e| format!("无法读取 {path}: {e}"))?;
    let c = pki_types::CertificateDer::from_pem_slice(&raw).map_err(|_| format!("{path} 不是有效证书"))?;
    describe(&c).ok_or_else(|| format!("无法解析 {path}"))
}

#[derive(Debug)]
struct Trust(Arc<rustls::crypto::CryptoProvider>);

/// Only used to look at the certificate our own node presents.
impl ServerCertVerifier for Trust {
    fn verify_server_cert(
        &self,
        _: &pki_types::CertificateDer,
        _: &[pki_types::CertificateDer],
        _: &pki_types::ServerName,
        _: &[u8],
        _: pki_types::UnixTime,
    ) -> std::result::Result<ServerCertVerified, rustls::Error> {
        Ok(ServerCertVerified::assertion())
    }
    fn verify_tls12_signature(
        &self,
        _: &[u8],
        _: &pki_types::CertificateDer,
        _: &DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, rustls::Error> {
        Ok(HandshakeSignatureValid::assertion())
    }
    fn verify_tls13_signature(
        &self,
        _: &[u8],
        _: &pki_types::CertificateDer,
        _: &DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, rustls::Error> {
        Ok(HandshakeSignatureValid::assertion())
    }
    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.0.signature_verification_algorithms.supported_schemes()
    }
}

fn dial(port: u64) -> Result<TcpStream> {
    let s = TcpStream::connect_timeout(&([127, 0, 0, 1], port as u16).into(), Duration::from_secs(3))
        .map_err(|e| format!("端口 {port} 无法连接: {e}"))?;
    let _ = s.set_read_timeout(Some(Duration::from_secs(5)));
    let _ = s.set_write_timeout(Some(Duration::from_secs(5)));
    Ok(s)
}

fn served_cert(port: u64, sni: &str) -> Result<String> {
    let provider = crate::panel::crypto();
    let mut cfg = rustls::ClientConfig::builder_with_provider(provider.clone())
        .with_safe_default_protocol_versions()
        .map_err(|e| e.to_string())?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(Trust(provider)))
        .with_no_client_auth();
    cfg.enable_sni = true;
    let name = pki_types::ServerName::try_from(sni.to_string()).map_err(|e| e.to_string())?;
    let mut conn = rustls::ClientConnection::new(Arc::new(cfg), name).map_err(|e| e.to_string())?;
    let mut tcp = dial(port)?;
    while conn.is_handshaking() {
        conn.complete_io(&mut tcp).map_err(|e| format!("TLS 握手失败: {e}"))?;
    }
    let c = conn.peer_certificates().and_then(|c| c.first()).ok_or("没有收到证书")?;
    describe(c).ok_or_else(|| "无法解析证书".into())
}

fn show(r: Result<String>) {
    match r {
        Ok(s) => ok(s),
        Err(e) => warn(e),
    }
}

fn certs() -> Result<()> {
    let (_, cfg) = config()?;
    let mut any = false;
    for i in inbounds(&cfg).filter(|i| i["streamSettings"]["security"] == "tls") {
        any = true;
        let tls = &i["streamSettings"]["tlsSettings"];
        let sni = tls["serverName"].as_str().unwrap_or("");
        println!("{}  SNI: {sni}", i["tag"].as_str().unwrap_or(""));
        match tls["certificates"][0]["certificateFile"].as_str() {
            Some(p) => show(describe_pem(p).map(|c| format!("证书文件: {c}"))),
            None => warn("没有配置证书"),
        }
        show(served_cert(i["port"].as_u64().unwrap_or(0), sni).map(|c| format!("实际返回: {c}")));
    }
    if !any {
        println!("当前没有使用 TLS 证书的节点（Reality 和 Shadowsocks 不需要证书）");
    }
    Ok(())
}

fn ports() -> Result<()> {
    let (_, cfg) = config()?;
    for i in inbounds(&cfg) {
        show(dial(i["port"].as_u64().unwrap_or(0)).map(|_| format!("{} 正在监听", i["tag"].as_str().unwrap_or(""))));
    }
    println!("     以上只检查本机监听；NAT 机器还要在商家后台映射对应端口");
    Ok(())
}

fn firewall() -> Result<()> {
    let (_, cfg) = config()?;
    let ufw = |args: &[&str]| Command::new("ufw").args(args).status();
    if ufw(&["status"]).is_err() {
        return Err("没有安装 ufw，请在系统防火墙或商家后台放行端口".into());
    }
    for i in inbounds(&cfg) {
        let _ = ufw(&["allow", &format!("{}/tcp", i["port"])]);
        if i["protocol"] == "shadowsocks" {
            let _ = ufw(&["allow", &format!("{}/udp", i["port"])]);
        }
    }
    Ok(())
}

fn backup() -> Result<()> {
    let env = Env::load()?;
    let dir = env.config().with_file_name("backups");
    fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    // Not named config.json.*, so automatic pruning leaves it alone.
    let to = dir.join(format!("manual-{}.json", sys::now()));
    let data = fs::read(env.config()).map_err(|e| e.to_string())?;
    sys::write_private(&to, &data)?;
    ok(format!("已备份到 {}", to.display()));
    Ok(())
}

fn restore() -> Result<()> {
    let env = Env::load()?;
    let from = latest_backup(&env).ok_or("没有找到可恢复的备份")?;
    println!("将恢复: {}", from.display());
    println!("注意：下次同步时会重新采用面板上的配置");
    if ask("确认恢复并重启? [y/N]: ").is_some_and(|a| a.eq_ignore_ascii_case("y")) {
        let data = fs::read(&from).map_err(|e| e.to_string())?;
        sys::write_private(env.config(), &data)?;
        if service("restart") { ok("已恢复并重启") } else { warn("服务重启失败") }
    }
    Ok(())
}

fn logs() -> Result<()> {
    println!("1. 服务日志（同步、上报）\n2. Xray 启动日志\n3. Xray error.log");
    let tail = |f: &str| {
        let env = Env::load()?;
        let t = String::from_utf8_lossy(&fs::read(env.log_dir().join(f)).unwrap_or_default()).into_owned();
        let l: Vec<&str> = t.lines().collect();
        println!("{}", l[l.len().saturating_sub(120)..].join("\n"));
        Ok(())
    };
    match ask("选择 [1-3]: ").as_deref() {
        Some("2") => tail("xray-start.log"),
        Some("3") => tail("error.log"),
        _ => service_logs(),
    }
}

fn act(action: &str, done: &str) -> Result<()> {
    if service(action) {
        ok(done);
        Ok(())
    } else {
        Err("操作失败，请查看日志".into())
    }
}

pub fn main() -> Result<()> {
    need_root()?;
    loop {
        print!("\x1b[2J\x1b[H");
        println!("========================================");
        println!(" XBoard Xray 节点管理  v{}", env!("CARGO_PKG_VERSION"));
        println!("========================================\n");
        let env = Env::load().unwrap_or_default();
        println!("面板: {}\n节点: {}", env.or("PANEL_URL", "未设置"), env.or("NODES", "未设置"));
        let running = state().map(|s| s["xray_pid"].as_u64() != Some(0));
        println!("状态: {}\n", match running {
            Some(true) => "运行中",
            Some(false) => "服务运行中，但 Xray 未启动",
            None => "未运行",
        });
        println!("{MENU}\n");
        let Some(choice) = ask("请输入选择 [0-17/q]: ") else { return Ok(()) };
        let r = match choice.as_str() {
            "0" => edit(),
            "1" => script("install"),
            "2" => {
                script("update")?;
                // This process is the old version.
                return Ok(());
            }
            "3" => {
                script("uninstall")?;
                return Ok(());
            }
            "4" => act("start", "已启动"),
            "5" => act("stop", "已停止"),
            "6" => act("restart", "已重启"),
            "7" => status(),
            "8" => logs(),
            "9" => sync_now(),
            "10" => show_nodes(),
            "11" => test_config(),
            "12" => certs(),
            "13" => ports(),
            "14" => firewall(),
            "15" => config().map(|(_, v)| println!("{}", serde_json::to_string_pretty(&v).unwrap())),
            "16" => backup(),
            "17" => restore(),
            "q" | "Q" => return Ok(()),
            _ => Err("无效选择".into()),
        };
        if let Err(e) = r {
            println!("[ERROR] {e}");
        }
        if ask("\n按 Enter 返回菜单...").is_none() {
            return Ok(());
        }
    }
}
