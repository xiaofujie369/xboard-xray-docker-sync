//! Host facts and privileged bits.
use crate::Result;
use serde_json::{json, Value};
use std::fs;
use std::io;
use std::path::Path;

/// Same unprivileged uid the official Xray image uses.
pub const XRAY_UID: u32 = 65532;

pub fn is_root() -> bool {
    unsafe { libc::geteuid() == 0 }
}

/// Atomically write a file only root and Xray can read.
pub fn write_private(path: &Path, data: &[u8]) -> Result<()> {
    save(path, |f| io::Write::write_all(f, data)).map_err(|e| format!("无法写入 {}: {e}", path.display()))
}

pub fn save(path: &Path, fill: impl FnOnce(&mut io::BufWriter<fs::File>) -> io::Result<()>) -> io::Result<()> {
    use std::os::unix::fs::OpenOptionsExt;
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(".tmp");
    let tmp = path.with_file_name(name);
    let _ = fs::remove_file(&tmp);
    let file = fs::OpenOptions::new().write(true).create_new(true).mode(0o640).open(&tmp)?;
    let mut w = io::BufWriter::new(file);
    fill(&mut w)?;
    let file = w.into_inner()?;
    if is_root() {
        std::os::unix::fs::fchown(&file, Some(0), Some(XRAY_UID))?;
    }
    file.sync_all()?;
    fs::rename(&tmp, path)
}

/// Runs in the forked child: die with the parent, drop root, and keep only the
/// right to bind low ports. Only async-signal-safe calls are allowed here.
pub fn sandbox(drop_root: bool) -> io::Result<()> {
    fn check(r: libc::c_int) -> io::Result<()> {
        if r == 0 { Ok(()) } else { Err(io::Error::last_os_error()) }
    }
    #[repr(C)]
    struct Header {
        version: u32,
        pid: i32,
    }
    #[repr(C)]
    #[derive(Clone, Copy)]
    struct Caps {
        effective: u32,
        permitted: u32,
        inheritable: u32,
    }
    const NET_BIND: u32 = 10;
    unsafe {
        // Best effort: containers often forbid raising the hard limit.
        let want = libc::rlimit { rlim_cur: 1 << 20, rlim_max: 1 << 20 };
        libc::setrlimit(libc::RLIMIT_NOFILE, &want);
        if drop_root {
            check(libc::prctl(libc::PR_SET_KEEPCAPS, 1, 0, 0, 0))?;
            check(libc::setgroups(0, std::ptr::null()))?;
            check(libc::setgid(XRAY_UID))?;
            check(libc::setuid(XRAY_UID))?;
            let header = Header { version: 0x2008_0522, pid: 0 };
            let bit = 1 << NET_BIND;
            let none = Caps { effective: 0, permitted: 0, inheritable: 0 };
            let caps = [Caps { effective: bit, permitted: bit, inheritable: bit }, none];
            check(libc::syscall(libc::SYS_capset, &header, caps.as_ptr()) as i32)?;
            check(libc::prctl(libc::PR_CAP_AMBIENT, libc::PR_CAP_AMBIENT_RAISE, NET_BIND, 0, 0))?;
        }
        // Changing credentials clears this, so it goes last.
        check(libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM, 0, 0, 0))
    }
}

pub struct Memory {
    pub total: u64,
    pub available: u64,
    pub swap_total: u64,
    pub swap_used: u64,
}

pub fn memory() -> Memory {
    let info = fs::read_to_string("/proc/meminfo").unwrap_or_default();
    let get = |key: &str| {
        info.lines()
            .find_map(|l| l.strip_prefix(key)?.strip_prefix(':')?.split_whitespace().next()?.parse::<u64>().ok())
            .map(|kb| kb * 1024)
    };
    let swap_total = get("SwapTotal").unwrap_or(0);
    let mut m = Memory {
        total: get("MemTotal").unwrap_or(0),
        available: get("MemAvailable").or(get("MemFree")).unwrap_or(0),
        swap_total,
        swap_used: swap_total.saturating_sub(get("SwapFree").unwrap_or(0)),
    };
    // Containers without lxcfs see the host's meminfo.
    let num = |p: &str| fs::read_to_string(p).ok()?.trim().parse::<u64>().ok();
    let v2 = "/sys/fs/cgroup/memory";
    let limits = [
        (num(&format!("{v2}.max")), num(&format!("{v2}.current")), format!("{v2}.stat")),
        (
            num(&format!("{v2}/memory.limit_in_bytes")),
            num(&format!("{v2}/memory.usage_in_bytes")),
            format!("{v2}/memory.stat"),
        ),
    ];
    for (max, used, stat) in limits {
        if let (Some(max), Some(used)) = (max, used) {
            if max < m.total {
                let cache = fs::read_to_string(stat).unwrap_or_default();
                let cache = cache
                    .lines()
                    .find_map(|l| l.strip_prefix("inactive_file ").or(l.strip_prefix("total_inactive_file ")))
                    .and_then(|v| v.parse::<u64>().ok())
                    .unwrap_or(0);
                m.total = max;
                m.available = m.available.min(max.saturating_sub(used.saturating_sub(cache)));
            }
        }
    }
    m
}

fn cpu_ticks() -> Option<(u64, u64)> {
    let stat = fs::read_to_string("/proc/stat").ok()?;
    let v: Vec<u64> = stat.lines().next()?.strip_prefix("cpu ")?.split_whitespace().map(|x| x.parse().unwrap_or(0)).collect();
    Some((v.iter().sum(), v.get(3)? + v.get(4).unwrap_or(&0)))
}

/// CPU usage since the previous call.
#[derive(Default)]
pub struct Cpu(Option<(u64, u64)>);

impl Cpu {
    pub fn percent(&mut self) -> f64 {
        let now = cpu_ticks();
        let used = match (self.0, now) {
            (Some((t0, i0)), Some((t1, i1))) if t1 > t0 => {
                1.0 - i1.saturating_sub(i0) as f64 / (t1 - t0) as f64
            }
            _ => 0.0,
        };
        self.0 = now;
        (used.clamp(0.0, 1.0) * 10000.0).round() / 100.0
    }
}

fn disk() -> (u64, u64) {
    unsafe {
        let mut s: libc::statvfs = std::mem::zeroed();
        if libc::statvfs(c"/".as_ptr(), &mut s) != 0 {
            return (0, 0);
        }
        let unit = s.f_frsize as u64;
        (s.f_blocks as u64 * unit, (s.f_blocks as u64 - s.f_bfree as u64) * unit)
    }
}

/// The `status` object XBoard shows for a node.
pub fn status(cpu: &mut Cpu) -> Value {
    let m = memory();
    let (total, used) = disk();
    json!({
        "cpu": cpu.percent(),
        "mem": {"total": m.total, "used": m.total.saturating_sub(m.available)},
        "swap": {"total": m.swap_total, "used": m.swap_used},
        "disk": {"total": total, "used": used},
    })
}

pub fn rss(pid: u32) -> u64 {
    let s = fs::read_to_string(format!("/proc/{pid}/status")).unwrap_or_default();
    s.lines()
        .find_map(|l| l.strip_prefix("VmRSS:")?.split_whitespace().next()?.parse::<u64>().ok())
        .unwrap_or(0)
        * 1024
}

/// Keep a log below `max` bytes. Writers append, so truncating is safe.
pub fn trim_log(path: &Path, max: u64) {
    if fs::metadata(path).is_ok_and(|m| m.len() > max) {
        if let Ok(f) = fs::OpenOptions::new().write(true).open(path) {
            let _ = f.set_len(0);
        }
    }
}

pub fn now() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

/// Xray settings derived from the size of the machine.
#[derive(Debug, PartialEq)]
pub struct Tuning {
    pub memory_limit: Option<u64>,
    pub gogc: Option<u32>,
    pub buffer_kb: Option<u32>,
}

pub fn tuning(total: u64) -> Tuning {
    let mb = total >> 20;
    let (gogc, buffer) = match mb {
        0..=160 => (40, 16),
        161..=300 => (50, 32),
        301..=600 => (75, 64),
        _ => return Tuning { memory_limit: None, gogc: None, buffer_kb: None },
    };
    Tuning { memory_limit: Some(total / 2), gogc: Some(gogc), buffer_kb: Some(buffer) }
}
