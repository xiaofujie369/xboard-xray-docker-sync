//! `xbr run`: keep Xray in step with the panel.
use crate::compile::{self, Node, Options, Proto, Runtime, User};
use crate::core::{Core, Launch};
use crate::env::Env;
use crate::grpc::Api;
use crate::panel::Panel;
use crate::report::Reporter;
use crate::sys::{self, Tuning};
use crate::{log, Result};
use bytes::Bytes;
use serde_json::{json, Value};
use std::cell::{Cell, RefCell};
use std::fs;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::Duration;
use tokio::signal::unix::{signal, SignalKind};
use tokio::sync::Notify;
use tokio::time::{interval, sleep, timeout, MissedTickBehavior};

/// Testing a config starts a second Xray, which tiny machines can not afford.
const TEST_MEMORY: u64 = 90 << 20;
const REJECT_FOR: u64 = 600;

pub fn state_path() -> PathBuf {
    std::env::var_os("XBR_STATE").map_or("/run/xbr.json".into(), PathBuf::from)
}

/// One configured node with the data last received for it.
struct Slot {
    id: String,
    proto: Proto,
    node: Option<Node>,
    users: Vec<User>,
}

struct Applied {
    skeleton: String,
    users: Vec<Vec<User>>,
}

struct Fetched {
    slot: usize,
    api: &'static str,
    etag: String,
}

#[derive(Default)]
struct Stats {
    restarts: Cell<u64>,
    hot_updates: Cell<u64>,
    sync: RefCell<(u64, String)>,
    report: RefCell<(u64, String)>,
    nodes: RefCell<Vec<(String, Proto, u16, usize)>>,
}

struct Sync {
    env: Env,
    panel: Panel,
    slots: Vec<Slot>,
    applied: Option<Applied>,
    /// Config Xray refused to run, and when.
    rejected: Option<(String, u64)>,
    launch: Launch,
    tuning: Tuning,
    core: Rc<Core>,
    reporter: Rc<Reporter>,
    stats: Rc<Stats>,
}

fn slots(env: &Env) -> Result<Vec<Slot>> {
    let nodes = env.nodes()?;
    Ok(nodes.into_iter().map(|(id, proto)| Slot { id, proto, node: None, users: vec![] }).collect())
}

fn options<'a>(env: &Env, cert_dir: &'a Path) -> Options<'a> {
    Options {
        cert_dir,
        panel_routes: env.flag("XRAY_ENABLE_PANEL_ROUTES", true),
        panel_dns: env.flag("XRAY_ENABLE_PANEL_DNS_ROUTES", true),
        panel_default_dns: env.flag("XRAY_ENABLE_PANEL_DEFAULT_DNS", false),
    }
}

fn build_skeleton(env: &Env, tuning: &Tuning, nodes: &[Node]) -> Result<String> {
    let error = env.log_dir().join("error.log");
    let rt = Runtime {
        error_log: &error.to_string_lossy(),
        access_log: None,
        buffer_kb: env.get("XRAY_BUFFER_KB").and_then(|v| v.parse().ok()).or(tuning.buffer_kb),
    };
    compile::skeleton(nodes, &rt)
}

fn backups(config: &Path) -> Vec<PathBuf> {
    let dir = config.with_file_name("backups");
    let mut all: Vec<_> = fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|f| f.file_name().to_string_lossy().starts_with("config.json."))
        .filter_map(|f| Some((f.metadata().ok()?.modified().ok()?, f.path())))
        .collect();
    all.sort();
    all.into_iter().rev().map(|(_, p)| p).collect()
}

fn backup(config: &Path, keep: usize) -> Option<PathBuf> {
    let data = fs::read(config).ok()?;
    let to = config.with_file_name("backups").join(format!("config.json.{}", sys::now()));
    fs::create_dir_all(to.parent()?).ok()?;
    sys::write_private(&to, &data).ok()?;
    for old in backups(config).iter().skip(keep.max(1)) {
        let _ = fs::remove_file(old);
    }
    Some(to)
}

impl Sync {
    /// Returns whether anything new arrived. Nothing is kept on failure.
    async fn fetch(&mut self) -> Result<(Vec<Fetched>, Vec<Node>, Vec<Vec<User>>)> {
        let cert_dir = self.env.config().with_file_name("certs");
        let opt = options(&self.env, &cert_dir);
        let (mut news, mut nodes, mut users) = (vec![], vec![], vec![]);
        for (i, s) in self.slots.iter().enumerate() {
            let mut get = async |api, have: bool| -> Result<Option<Bytes>> {
                let r = self.panel.fetch(api, &s.id, s.proto).await?;
                Ok(match r {
                    None if have => None,
                    None => return Err(format!("节点 {} {api}: 面板返回了意外的 304", s.id)),
                    Some((body, etag)) => {
                        news.push(Fetched { slot: i, api, etag });
                        Some(body)
                    }
                })
            };
            nodes.push(match (get("config", s.node.is_some()).await?, &s.node) {
                (None, Some(n)) => n.clone(),
                (body, _) => compile::compile_node(&s.id, s.proto, &body.unwrap_or_default(), &opt)
                    .map_err(|e| format!("节点 {}: {e}", s.id))?,
            });
            users.push(match get("user", !s.users.is_empty()).await? {
                None => s.users.clone(),
                Some(b) => compile::parse_users(&b, &s.id, s.proto).map_err(|e| format!("节点 {}: {e}", s.id))?,
            });
        }
        Ok((news, nodes, users))
    }

    async fn once(&mut self) -> Result<()> {
        let env = Env::load()?;
        if env != self.env {
            self.slots = slots(&env)?;
            self.panel = Panel::new(&env)?;
            self.env = env;
            self.rejected = None;
            log!("[sync] 已重新读取配置文件");
        }
        let fetched = self.fetch().await;
        self.panel.hang_up();
        let (news, nodes, users) = fetched?;
        if news.is_empty() && self.applied.is_some() {
            return Ok(());
        }

        let skeleton = build_skeleton(&self.env, &self.tuning, &nodes)?;
        let same = self.applied.as_ref().is_some_and(|a| a.skeleton == skeleton) && self.core.running();
        if !(same && self.hot(&skeleton, &nodes, &users).await) {
            self.replace(&skeleton, &nodes, &users).await?;
        }

        *self.stats.nodes.borrow_mut() =
            nodes.iter().zip(&users).map(|(n, u)| (n.id.clone(), n.proto, n.port, u.len())).collect();
        self.applied = Some(Applied { skeleton, users: users.clone() });
        for f in news {
            let s = &self.slots[f.slot];
            self.panel.accept(f.api, &s.id, s.proto, f.etag);
        }
        for (s, (n, u)) in self.slots.iter_mut().zip(nodes.into_iter().zip(users)) {
            (s.node, s.users) = (Some(n), u);
        }
        Ok(())
    }

    fn write(&self, path: &Path, skeleton: &str, nodes: &[Node], users: &[Vec<User>]) -> Result<()> {
        sys::save(path, |f| compile::render(f, skeleton, nodes, users))
            .map_err(|e| format!("无法写入 {}: {e}", path.display()))
    }

    /// Apply user changes to the running Xray. `false` asks for a restart.
    async fn hot(&self, skeleton: &str, nodes: &[Node], users: &[Vec<User>]) -> bool {
        let old = &self.applied.as_ref().unwrap().users;
        let apply = async {
            let mut api: Option<Api> = None;
            for ((n, old), new) in nodes.iter().zip(old).zip(users) {
                let (gone, added) = compile::diff(old, new);
                if gone.is_empty() && added.is_empty() {
                    continue;
                }
                if api.is_none() {
                    api = Some(Api::connect(compile::API_PORT).await?);
                }
                let api = api.as_mut().unwrap();
                for email in &gone {
                    api.remove_user(&n.tag, email).await?;
                }
                for u in &added {
                    api.add_user(n, u).await?;
                }
                let have = api.user_count(&n.tag).await?;
                if have != new.len() {
                    return Err(format!("用户数不一致: Xray {have}，面板 {}", new.len()));
                }
                self.stats.hot_updates.set(self.stats.hot_updates.get() + 1);
                log!("[sync] 节点 {}: 新增 {} 移除 {}，共 {have} 个用户（未重启）", n.id, added.len(), gone.len());
            }
            Ok(api.is_some())
        };
        match apply.await {
            Ok(changed) => {
                // The file is what Xray starts from after a crash or reboot.
                if changed {
                    if let Err(e) = self.write(self.env.config(), skeleton, nodes, users) {
                        log!("[sync] {e}");
                    }
                }
                true
            }
            Err(e) => {
                log!("[sync] 在线更新用户失败，改为重启 Xray: {e}");
                false
            }
        }
    }

    async fn replace(&mut self, skeleton: &str, nodes: &[Node], users: &[Vec<User>]) -> Result<()> {
        if let Some((bad, at)) = &self.rejected {
            if bad == skeleton && sys::now().saturating_sub(*at) < REJECT_FOR {
                return Err("面板配置仍无法使用，继续运行旧配置".into());
            }
        }
        let config = self.env.config().to_path_buf();
        let next = config.with_file_name(".config.next.json");
        self.write(&next, skeleton, nodes, users)?;
        if self.core.running() && fs::read(&next).ok() == fs::read(&config).ok() {
            let _ = fs::remove_file(&next);
            log!("[sync] 配置与面板一致");
            return Ok(());
        }

        if self.env.flag("XRAY_PRESTART_TEST", true) && sys::memory().available > TEST_MEMORY {
            if let Err(e) = self.launch.test(&next).await {
                let _ = fs::remove_file(&next);
                self.rejected = Some((skeleton.into(), sys::now()));
                return Err(e);
            }
        }
        if self.core.running() {
            let _ = self.reporter.collect().await;
        }
        let old = backup(&config, self.env.number("XRAY_CONFIG_BACKUPS", 3) as usize);
        fs::rename(&next, &config).map_err(|e| format!("无法替换 {}: {e}", config.display()))?;
        self.stats.restarts.set(self.stats.restarts.get() + 1);
        if let Err(e) = self.core.restart().await {
            self.rejected = Some((skeleton.into(), sys::now()));
            let Some(old) = old else { return Err(e) };
            fs::copy(old, &config).map_err(|e| e.to_string())?;
            let back = match self.core.restart().await {
                Ok(()) => "已恢复旧配置".to_string(),
                Err(e) => format!("旧配置也无法启动: {e}"),
            };
            return Err(format!("{e}；{back}"));
        }
        self.rejected = None;
        for (n, u) in nodes.iter().zip(users) {
            log!("[sync] 节点 {} 已上线: {} 端口 {}，{} 个用户", n.id, n.proto.name(), n.port, u.len());
        }
        Ok(())
    }

    /// Before the panel answers, serve from the last config written by us.
    async fn boot(&self) {
        let config = self.env.config();
        let ours = fs::read(config)
            .ok()
            .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
            .is_some_and(|c| c["log"]["error"] == *self.env.log_dir().join("error.log").to_string_lossy());
        if ours {
            match self.core.restart().await {
                Ok(()) => log!("[xray] 已用本地配置启动"),
                Err(e) => log!("[xray] 本地配置无法启动，等待面板下发: {e}"),
            }
        }
    }
}

/// Log a failure once, not on every cycle.
fn note(slot: &RefCell<(u64, String)>, what: &str, r: Result<()>) {
    let mut s = slot.borrow_mut();
    let text = r.err().unwrap_or_default();
    if text != s.1 {
        if text.is_empty() {
            log!("[{what}] 已恢复正常");
        } else {
            log!("[{what}] {text}");
        }
    }
    if text.is_empty() {
        s.0 = sys::now();
    }
    s.1 = text;
}

fn publish(stats: &Stats, core: &Core, reporter: &Reporter) {
    let nodes: Vec<Value> = stats
        .nodes
        .borrow()
        .iter()
        .map(|(id, p, port, users)| {
            json!({"id": id, "type": p.name(), "port": port, "users": users, "online": reporter.online(id)})
        })
        .collect();
    let (sync, report) = (stats.sync.borrow(), stats.report.borrow());
    let v = json!({
        "version": env!("CARGO_PKG_VERSION"),
        "pid": std::process::id(),
        "xray_pid": core.pid.get(),
        "xray_since": core.started.get(),
        "sync_ok": sync.0, "sync_error": sync.1,
        "report_ok": report.0, "report_error": report.1,
        "restarts": stats.restarts.get(), "hot_updates": stats.hot_updates.get(),
        "nodes": nodes,
    });
    let path = state_path();
    let tmp = path.with_extension("tmp");
    let _ = fs::write(&tmp, v.to_string()).and_then(|_| fs::rename(&tmp, &path));
}

pub fn run() -> Result<()> {
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().map_err(|e| e.to_string())?;
    tokio::task::LocalSet::new().block_on(&rt, serve())
}

async fn serve() -> Result<()> {
    let env = Env::load()?;
    let tuning = sys::tuning(sys::memory().total);
    for d in [env.log_dir(), env.config().parent().unwrap_or(Path::new("/"))] {
        fs::create_dir_all(d).map_err(|e| format!("无法创建 {}: {e}", d.display()))?;
    }
    if sys::is_root() {
        let _ = std::os::unix::fs::chown(env.log_dir(), Some(sys::XRAY_UID), Some(sys::XRAY_UID));
        for f in ["error.log", "access.log"] {
            let _ = std::os::unix::fs::chown(env.log_dir().join(f), Some(sys::XRAY_UID), Some(sys::XRAY_UID));
        }
    }
    let period = env.number("REPORT_INTERVAL", 60);
    let launch = Launch::new(&env, &tuning);
    let reporter = Rc::new(Reporter::new());
    let seen = reporter.clone();
    let keep = env.flag("XRAY_ACCESS_LOG_ENABLED", false).then(|| env.log_dir().join("access.log"));
    let keep = keep.and_then(|p| fs::OpenOptions::new().create(true).append(true).open(p).ok()).map(RefCell::new);
    let on_access = move |line: &str| {
        seen.saw(line);
        if let Some(f) = &keep {
            let _ = std::io::Write::write_all(&mut *f.borrow_mut(), line.as_bytes());
        }
    };
    let core = Rc::new(Core::new(launch.clone(), Rc::new(on_access)));
    let stats = Rc::new(Stats::default());
    let mut sync = Sync {
        panel: Panel::new(&env)?,
        slots: slots(&env)?,
        env,
        applied: None,
        rejected: None,
        launch,
        tuning,
        core: core.clone(),
        reporter: reporter.clone(),
        stats: stats.clone(),
    };
    let sig = |k| signal(k).map_err(|e| e.to_string());
    let (mut term, mut int, mut hup) =
        (sig(SignalKind::terminate())?, sig(SignalKind::interrupt())?, sig(SignalKind::hangup())?);
    log!("[xbr] {} 启动", env!("CARGO_PKG_VERSION"));

    let wake = Rc::new(Notify::new());
    let (w, c, r, s) = (wake.clone(), core.clone(), reporter.clone(), stats.clone());
    tokio::task::spawn_local(async move {
        sync.boot().await;
        loop {
            let result = sync.once().await;
            note(&s.sync, "sync", result);
            publish(&s, &c, &r);
            let every = Duration::from_secs(sync.env.number("SYNC_INTERVAL", 60).max(10));
            tokio::select! {
                _ = sleep(every) => {}
                _ = w.notified() => {}
            }
        }
    });

    let (c, r, s) = (core.clone(), reporter.clone(), stats.clone());
    tokio::task::spawn_local(async move {
        let poll = Duration::from_secs(period.clamp(1, 15));
        let mut tick = interval(poll);
        tick.set_missed_tick_behavior(MissedTickBehavior::Delay);
        let mut last = tokio::time::Instant::now();
        let mut link: Option<(Env, Panel)> = None;
        loop {
            tick.tick().await;
            if !c.running() {
                continue;
            }
            let collected = r.collect().await;
            let Ok(env) = Env::load() else { continue };
            for f in ["access.log", "error.log", "xbr.log"] {
                sys::trim_log(&env.log_dir().join(f), env.number("XRAY_LOG_MAX_MB", 5) << 20);
            }
            if last.elapsed() + poll / 2 < Duration::from_secs(period) {
                continue;
            }
            last = tokio::time::Instant::now();
            // Without a working Xray the node should show as offline.
            let result = match collected {
                Ok(()) => report(env, &r, &mut link).await,
                Err(e) => Err(e),
            };
            note(&s.report, "report", result);
            publish(&s, &c, &r);
        }
    });

    loop {
        tokio::select! {
            _ = hup.recv() => wake.notify_one(),
            _ = term.recv() => break,
            _ = int.recv() => break,
        }
    }
    log!("[xbr] 正在停止");
    if core.running() && reporter.collect().await.is_ok() {
        if let Ok(env) = Env::load() {
            let _ = timeout(Duration::from_secs(8), report(env, &reporter, &mut None)).await;
        }
    }
    reporter.save();
    core.stop().await;
    let _ = fs::remove_file(state_path());
    Ok(())
}

/// `link` keeps the panel client, and with it the TLS session, between reports.
async fn report(env: Env, reporter: &Reporter, link: &mut Option<(Env, Panel)>) -> Result<()> {
    if link.as_ref().is_none_or(|(e, _)| *e != env) {
        let panel = Panel::new(&env)?;
        *link = Some((env, panel));
    }
    let (env, panel) = link.as_mut().unwrap();
    reporter.report(env, panel, &env.nodes()?).await
}

/// `xbr check`: fetch and compile without touching anything that is running.
pub fn check() -> Result<()> {
    let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().map_err(|e| e.to_string())?;
    tokio::task::LocalSet::new().block_on(&rt, async {
        let env = Env::load()?;
        let mut panel = Panel::new(&env)?;
        let tmp = std::env::temp_dir().join(format!("xbr-check-{}", std::process::id()));
        let certs = tmp.join("certs");
        let r = async {
            let (mut nodes, mut users) = (vec![], vec![]);
            for (id, proto) in env.nodes()? {
                let none = || format!("节点 {id}: 面板没有返回数据");
                let (c, _) = panel.fetch("config", &id, proto).await?.ok_or_else(none)?;
                let (u, _) = panel.fetch("user", &id, proto).await?.ok_or_else(none)?;
                let n = compile::compile_node(&id, proto, &c, &options(&env, &certs)).map_err(|e| format!("节点 {id}: {e}"))?;
                let u = compile::parse_users(&u, &id, proto).map_err(|e| format!("节点 {id}: {e}"))?;
                println!("[OK] 节点 {id}: {} 端口 {}，{} 个用户", proto.name(), n.port, u.len());
                nodes.push(n);
                users.push(u);
            }
            build_skeleton(&env, &sys::tuning(sys::memory().total), &nodes).map(|_| ())
        }
        .await;
        let _ = fs::remove_dir_all(&tmp);
        r
    })
}

pub fn latest_backup(env: &Env) -> Option<PathBuf> {
    backups(env.config()).into_iter().next()
}
