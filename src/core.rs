//! Runs Xray as a child process.
use crate::env::Env;
use crate::sys::{self, Tuning};
use crate::{log, Result};
use std::cell::Cell;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::rc::Rc;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::{Child, Command};
use tokio::task::JoinHandle;
use tokio::sync::{mpsc, oneshot};
use tokio::time::{sleep, timeout, Instant};

enum Ask {
    Restart(oneshot::Sender<Result<()>>),
    Stop(oneshot::Sender<()>),
}

pub struct Core {
    tx: mpsc::Sender<Ask>,
    pub pid: Rc<Cell<u32>>,
    pub started: Rc<Cell<u64>>,
}

/// Receives every access log line. Xray writes them to its stdout, which costs
/// no disk and, unlike polling, also shows connections that last milliseconds.
pub type OnAccess = Rc<dyn Fn(&str)>;

/// How to launch Xray on this machine.
#[derive(Clone)]
pub struct Launch {
    bin: PathBuf,
    config: PathBuf,
    boot_log: PathBuf,
    api_port: u16,
    memory_limit: Option<u64>,
    gogc: Option<u32>,
}

impl Launch {
    pub fn new(env: &Env, t: &Tuning) -> Launch {
        Launch {
            bin: env.bin().into(),
            config: env.config().into(),
            boot_log: env.log_dir().join("xray-start.log"),
            api_port: crate::compile::API_PORT,
            memory_limit: match env.number("XRAY_MEMORY_LIMIT_MB", 0) {
                0 => t.memory_limit,
                mb => Some(mb << 20),
            },
            gogc: match env.number("XRAY_GOGC", 0) {
                0 => t.gogc,
                n => Some(n as u32),
            },
        }
    }

    fn command(&self, config: &Path, drop_root: bool) -> Command {
        let mut c = Command::new(&self.bin);
        c.arg("run").arg("-config").arg(config);
        c.env("XRAY_LOCATION_ASSET", self.bin.parent().unwrap_or(Path::new("/")));
        if let Some(m) = self.memory_limit {
            c.env("GOMEMLIMIT", m.to_string());
        }
        if let Some(g) = self.gogc {
            c.env("GOGC", g.to_string());
        }
        c.stdin(Stdio::null()).kill_on_drop(true);
        unsafe {
            c.pre_exec(move || sys::sandbox(drop_root));
        }
        c
    }

    fn spawn(&self) -> Result<Child> {
        let run = |drop_root| {
            fs::write(&self.boot_log, "")?;
            let err = fs::OpenOptions::new().append(true).open(&self.boot_log)?;
            self.command(&self.config, drop_root).stdout(Stdio::piped()).stderr(err).spawn()
        };
        let child = match run(sys::is_root()) {
            // Old OpenVZ kernels lack ambient capabilities.
            Err(e) if sys::is_root() && self.bin.exists() => {
                log!("[xray] 无法以低权限运行（{e}），改用 root 运行");
                run(false)
            }
            r => r,
        };
        child.map_err(|e| format!("无法启动 {}: {e}", self.bin.display()))
    }

    /// `xray run -test` against a candidate config, as the user Xray will run as.
    pub async fn test(&self, config: &Path) -> Result<()> {
        let run = |drop_root| {
            let mut c = self.command(config, drop_root);
            c.arg("-test").stdout(Stdio::piped()).stderr(Stdio::piped());
            timeout(Duration::from_secs(60), async move { c.output().await })
        };
        let mut out = run(sys::is_root()).await;
        if matches!(out, Ok(Err(_))) && sys::is_root() {
            out = run(false).await;
        }
        let out = out
            .map_err(|_| "Xray 配置检测超时")?
            .map_err(|e| format!("无法运行 {}: {e}", self.bin.display()))?;
        if out.status.success() {
            return Ok(());
        }
        let text = [out.stdout, out.stderr].concat();
        Err(format!("Xray 配置检测失败: {}", tail(&String::from_utf8_lossy(&text))))
    }

    /// Pass access lines on; everything else Xray prints goes to the start log.
    fn listen(&self, child: &mut Child, on_access: OnAccess) -> JoinHandle<()> {
        let out = child.stdout.take().unwrap();
        let mut log = fs::OpenOptions::new().append(true).open(&self.boot_log).ok();
        tokio::task::spawn_local(async move {
            let mut out = BufReader::new(out);
            let mut line = vec![];
            while matches!(out.read_until(b'\n', &mut line).await, Ok(n) if n > 0) {
                let text = String::from_utf8_lossy(&line);
                if text.contains(" accepted ") || text.contains(" rejected ") {
                    on_access(&text);
                } else if let Some(f) = &mut log {
                    let _ = std::io::Write::write_all(f, &line);
                }
                line.clear();
            }
        })
    }

    /// Spawn and wait until the API answers.
    async fn start(&self, on_access: &OnAccess) -> Result<Child> {
        let mut child = self.spawn()?;
        let reader = self.listen(&mut child, on_access.clone());
        let deadline = Instant::now() + Duration::from_secs(30);
        let mut answered = false;
        loop {
            if let Ok(Some(status)) = child.try_wait() {
                let _ = timeout(Duration::from_secs(2), reader).await;
                let out = fs::read_to_string(&self.boot_log).unwrap_or_default();
                return Err(format!("Xray 启动后退出（{status}）: {}", tail(&out)));
            }
            if answered {
                return Ok(child);
            }
            if tokio::net::TcpStream::connect(("127.0.0.1", self.api_port)).await.is_ok() {
                // If another process owns the port, ours is about to exit.
                answered = true;
                sleep(Duration::from_millis(300)).await;
                continue;
            }
            if Instant::now() > deadline {
                stop(&mut child).await;
                return Err("Xray 启动超时".into());
            }
            sleep(Duration::from_millis(50)).await;
        }
    }
}

fn tail(s: &str) -> String {
    let l: Vec<&str> = s.lines().map(str::trim).filter(|l| !l.is_empty() && !l.contains("[Warning]")).collect();
    l[l.len().saturating_sub(3)..].join(" | ")
}

async fn stop(child: &mut Child) {
    if let Some(pid) = child.id() {
        unsafe { libc::kill(pid as i32, libc::SIGTERM) };
        if timeout(Duration::from_secs(5), child.wait()).await.is_err() {
            let _ = child.kill().await;
        }
    }
}

impl Core {
    pub fn new(launch: Launch, on_access: OnAccess) -> Core {
        let (tx, mut rx) = mpsc::channel::<Ask>(1);
        let pid = Rc::new(Cell::new(0));
        let started = Rc::new(Cell::new(0));
        let (p, s) = (pid.clone(), started.clone());
        tokio::task::spawn_local(async move {
            let mut child: Option<Child> = None;
            // Set while Xray should be running but is not.
            let mut retry: Option<Instant> = None;
            let mut backoff = Duration::from_secs(1);
            loop {
                let mark = |c: &Option<Child>| {
                    p.set(c.as_ref().and_then(Child::id).unwrap_or(0));
                    s.set(sys::now());
                };
                tokio::select! {
                    ask = rx.recv() => {
                        if let Some(c) = &mut child {
                            stop(c).await;
                        }
                        child = None;
                        retry = None;
                        mark(&child);
                        match ask {
                            Some(Ask::Restart(done)) => {
                                let r = launch.start(&on_access).await;
                                let r = r.map(|c| child = Some(c));
                                mark(&child);
                                backoff = Duration::from_secs(1);
                                let _ = done.send(r);
                            }
                            Some(Ask::Stop(done)) => { let _ = done.send(()); }
                            None => return,
                        }
                    }
                    status = async { child.as_mut().unwrap().wait().await }, if child.is_some() => {
                        child = None;
                        if sys::now().saturating_sub(s.get()) > 300 {
                            backoff = Duration::from_secs(1);
                        }
                        mark(&child);
                        let why = status.map_or_else(|e| e.to_string(), |s| s.to_string());
                        log!("[xray] 意外退出（{why}），{} 秒后重启", backoff.as_secs());
                        retry = Some(Instant::now() + backoff);
                        backoff = (backoff * 2).min(Duration::from_secs(60));
                    }
                    _ = async { tokio::time::sleep_until(retry.unwrap()).await }, if retry.is_some() => {
                        retry = None;
                        match launch.start(&on_access).await {
                            Ok(c) => {
                                child = Some(c);
                                log!("[xray] 已恢复运行");
                            }
                            Err(e) => {
                                log!("[xray] {e}");
                                retry = Some(Instant::now() + backoff);
                                backoff = (backoff * 2).min(Duration::from_secs(60));
                            }
                        }
                        mark(&child);
                    }
                }
            }
        });
        Core { tx, pid, started }
    }

    pub fn running(&self) -> bool {
        self.pid.get() != 0
    }

    pub async fn restart(&self) -> Result<()> {
        let (tx, rx) = oneshot::channel();
        let _ = self.tx.send(Ask::Restart(tx)).await;
        rx.await.unwrap_or_else(|_| Err("Xray 管理任务已退出".into()))
    }

    pub async fn stop(&self) {
        let (tx, rx) = oneshot::channel();
        let _ = self.tx.send(Ask::Stop(tx)).await;
        let _ = rx.await;
    }
}
