//! Traffic accounting, online users and node status.
use crate::compile::Proto;
use crate::env::Env;
use crate::grpc::{Api, Online};
use crate::panel::{Failure, Panel};
use crate::sys::{self, Cpu};
use crate::{log, Result};
use serde_json::{json, Value};
use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::PathBuf;

type Uid = u64;
type Traffic = BTreeMap<Uid, [u64; 2]>;
type Ips = BTreeSet<String>;

#[derive(Default)]
struct Book {
    /// Counted but not yet accepted by the panel, per node.
    traffic: HashMap<String, Traffic>,
    window: Window,
    /// Last known addresses: node -> user -> (time, addresses).
    online: HashMap<String, HashMap<Uid, (u64, Ips)>>,
}

/// What was seen since the previous report.
#[derive(Default)]
struct Window {
    active: HashSet<(String, Uid)>,
    /// Addresses that opened a connection, from the access log.
    fresh: HashMap<(String, Uid), Ips>,
    /// Every address connected at the latest poll.
    current: HashMap<(String, Uid), Ips>,
}

pub struct Reporter {
    book: RefCell<Book>,
    cpu: RefCell<Cpu>,
    pending: PathBuf,
}

/// `node:user` as written into the config.
fn split(email: &str) -> Option<(String, Uid)> {
    let (node, uid) = email.split_once(':')?;
    Some((node.into(), uid.parse().ok()?))
}

/// User and client address of an access log line:
/// `2026/01/02 03:04:05.678901 from 1.2.3.4:56410 accepted tcp:x.com:443 [a >> b] email: 12:34`
fn parse_access(line: &str) -> Option<((String, Uid), &str)> {
    let user = split(line.rsplit_once(" email: ")?.1.split_whitespace().next()?)?;
    let from = line.split_once(" from ")?.1.split(' ').next()?;
    let from = from.trim_start_matches("tcp:").trim_start_matches("udp:");
    let ip = from.rsplit_once(':')?.0.trim_matches(['[', ']']);
    ip.parse::<std::net::IpAddr>().ok().map(|_| (user, ip))
}

fn add(to: &mut Traffic, from: Traffic) {
    for (uid, [up, down]) in from {
        let t = to.entry(uid).or_default();
        t[0] += up;
        t[1] += down;
    }
}

impl Book {
    fn count(&mut self, email: &str, up: u64, down: u64) {
        if let Some((node, uid)) = split(email) {
            add(self.traffic.entry(node.clone()).or_default(), Traffic::from([(uid, [up, down])]));
            self.window.active.insert((node, uid));
        }
    }

    fn see(&mut self, users: Vec<Online>) {
        self.window.current =
            users.into_iter().filter_map(|u| Some((split(&u.email)?, u.ips.into_iter().collect()))).collect();
    }

    /// Close the window and return the online users per node. A user is online
    /// after opening a connection or moving data, and stays so for `ttl`.
    /// Connections that are merely left open do not count.
    fn settle(&mut self, now: u64, ttl: u64) {
        let mut w = std::mem::take(&mut self.window);
        for key in w.active {
            if !w.fresh.contains_key(&key) {
                if let Some(ips) = w.current.remove(&key) {
                    w.fresh.insert(key, ips);
                } else if let Some(e) = self.online.get_mut(&key.0).and_then(|n| n.get_mut(&key.1)) {
                    e.0 = now;
                }
            }
        }
        for ((node, uid), ips) in w.fresh {
            self.online.entry(node).or_default().insert(uid, (now, ips));
        }
        for users in self.online.values_mut() {
            users.retain(|_, (at, _)| now.saturating_sub(*at) <= ttl);
        }
    }
}

fn payload(node: &str, proto: Proto, traffic: &Traffic, alive: &BTreeMap<Uid, &Ips>, status: &Value) -> Value {
    let id: Value = node.parse::<i64>().map_or_else(|_| node.into(), Value::from);
    let mut p = json!({"token": "", "node_id": id, "node_type": proto.name(), "status": status});
    // XBoard refreshes a user's online time from the traffic list.
    let mut t = traffic.clone();
    for uid in alive.keys() {
        t.entry(*uid).or_default();
    }
    if !t.is_empty() {
        p["traffic"] = json!(t);
    }
    if !alive.is_empty() {
        p["alive"] = json!(alive);
        p["online"] = json!(alive.iter().map(|(u, ips)| (u, ips.len())).collect::<BTreeMap<_, _>>());
    }
    p
}

/// Whether traffic must be sent again. When the outcome is unknown it is
/// dropped: users must never be billed twice.
fn retry(e: &Failure) -> bool {
    match e {
        Failure::NotDelivered(_) => true,
        Failure::Unknown(_) => false,
        Failure::Status(code, _) => !matches!(code, 504 | 524),
    }
}

impl Reporter {
    pub fn new() -> Reporter {
        let pending = crate::env::path().with_file_name("pending.json");
        let traffic = std::fs::read(&pending).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default();
        let mut cpu = Cpu::default();
        cpu.percent();
        Reporter { book: Book { traffic, ..Default::default() }.into(), cpu: cpu.into(), pending }
    }

    pub fn saw(&self, access_line: &str) {
        if let Some((key, ip)) = parse_access(access_line) {
            let mut b = self.book.borrow_mut();
            let ips = b.window.fresh.entry(key).or_default();
            if !ips.contains(ip) {
                ips.insert(ip.into());
            }
        }
    }

    /// Move Xray's counters into the book. Must run before Xray is stopped.
    pub async fn collect(&self) -> Result<()> {
        let mut api = Api::connect(crate::compile::API_PORT).await?;
        api.take_traffic(|email, up, down| self.book.borrow_mut().count(email, up, down)).await?;
        let users = api.online().await?;
        self.book.borrow_mut().see(users);
        Ok(())
    }

    pub fn online(&self, node: &str) -> usize {
        self.book.borrow().online.get(node).map_or(0, HashMap::len)
    }

    pub async fn report(&self, env: &Env, panel: &mut Panel, nodes: &[(String, Proto)]) -> Result<()> {
        self.book.borrow_mut().settle(sys::now(), env.number("REPORT_ONLINE_TTL", 180));
        let status = sys::status(&mut self.cpu.borrow_mut());
        let mut errors = vec![];
        for (id, proto) in nodes {
            let (traffic, online) = {
                let mut b = self.book.borrow_mut();
                (b.traffic.remove(id).unwrap_or_default(), b.online.get(id).cloned().unwrap_or_default())
            };
            let alive = online.iter().map(|(u, (_, ips))| (*u, ips)).collect();
            if let Err(e) = self.send(env, panel, id, *proto, &traffic, &alive, &status).await {
                if retry(&e) {
                    add(self.book.borrow_mut().traffic.entry(id.clone()).or_default(), traffic);
                } else if !traffic.is_empty() {
                    log!("[report] 节点 {id}: 无法确认面板是否已收到流量，为避免重复计费不再重发");
                }
                errors.push(format!("节点 {id} 上报失败: {e}"));
            }
        }
        panel.hang_up();
        self.save();
        if errors.is_empty() { Ok(()) } else { Err(errors.join("；")) }
    }

    #[allow(clippy::too_many_arguments)]
    async fn send(
        &self,
        env: &Env,
        panel: &mut Panel,
        id: &str,
        proto: Proto,
        traffic: &Traffic,
        alive: &BTreeMap<Uid, &Ips>,
        status: &Value,
    ) -> std::result::Result<(), Failure> {
        if env.flag("REPORT_USE_V2_REPORT", true) {
            let mut p = payload(id, proto, traffic, alive, status);
            if env.flag("REPORT_KERNEL_STATUS", true) {
                p["metrics"] = json!({"kernel_status": true});
            }
            match panel.report_v2(&mut p).await {
                // Panels without the v2 endpoint.
                Err(Failure::Status(400..=499, _)) if env.flag("REPORT_V2_FALLBACK", true) => {}
                r => return r,
            }
        }
        let p = payload(id, proto, traffic, alive, status);
        if let Some(t) = p.get("traffic") {
            panel.report_v1("push", id, proto, t).await?;
        }
        // Traffic is in; failures below must not cause it to be sent again.
        let rest = async {
            if let Some(a) = p.get("alive") {
                panel.report_v1("alive", id, proto, a).await?;
            }
            panel.report_v1("status", id, proto, status).await
        };
        rest.await.map_err(|e| Failure::Unknown(e.to_string()))
    }

    /// Unreported traffic survives restarts.
    pub fn save(&self) {
        let mut b = self.book.borrow_mut();
        b.traffic.retain(|_, t| !t.is_empty());
        if b.traffic.is_empty() {
            let _ = std::fs::remove_file(&self.pending);
        } else if let Err(e) = sys::write_private(&self.pending, json!(b.traffic).to_string().as_bytes()) {
            log!("[report] {e}");
        }
    }
}

impl Default for Reporter {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn open(email: &str, ip: &str) -> Online {
        Online { email: email.into(), ips: vec![ip.into()] }
    }

    fn who(b: &Book) -> Vec<(Uid, Vec<&str>)> {
        let mut v: Vec<_> = b.online.get("3").into_iter().flatten().map(|(u, (_, i))| (*u, i.iter().map(|s| &**s).collect())).collect();
        v.sort();
        v
    }

    #[test]
    fn access_lines() {
        let p = |from: &str, email: &str| {
            let l = format!("2026/01/02 03:04:05.678901 from {from} accepted tcp:a.com:443 [vless-8443 >> direct]{email}\n");
            parse_access(&l).map(|((n, u), ip)| (n, u, ip.to_string()))
        };
        let want = |ip: &str| Some(("12".to_string(), 34, ip.to_string()));
        assert_eq!(p("203.0.113.7:56410", " email: 12:34"), want("203.0.113.7"));
        assert_eq!(p("tcp:1.2.3.4:5", " email: 12:34"), want("1.2.3.4"));
        assert_eq!(p("[2001:db8::1]:5", " email: 12:34"), want("2001:db8::1"));
        assert_eq!(p("1.2.3.4:5", ""), None);
        assert_eq!(p("1.2.3.4:5", " email: selftest"), None);
        assert_eq!(p("DefaultUser", " email: 12:34"), None);
    }

    #[test]
    fn online_users() {
        let r = Reporter { book: Book::default().into(), cpu: Cpu::default().into(), pending: PathBuf::new() };
        r.saw("x from 9.9.9.9:1 accepted tcp:a:1 [i >> o] email: 3:1");
        let mut b = r.book.into_inner();
        // 1 connected just now, 2 has an idle connection, 3 an old busy one.
        b.see(vec![open("3:2", "b"), open("3:3", "c"), open("junk", "d")]);
        b.count("3:3", 5, 6);
        b.count("3:4", 1, 0); // moved data, address unknown
        b.settle(160, 180);
        assert_eq!(who(&b), [(1, vec!["9.9.9.9"]), (3, vec!["c"])]);
        assert_eq!(b.traffic["3"], Traffic::from([(3, [5, 6]), (4, [1, 0])]));
        // 1 roams to another address, 3 moved data on a connection closed since.
        b.window.fresh.insert(("3".into(), 1), Ips::from(["8.8.8.8".to_string()]));
        b.count("3:3", 1, 1);
        b.settle(220, 180);
        assert_eq!(who(&b), [(1, vec!["8.8.8.8"]), (3, vec!["c"])]);
        b.settle(400, 180);
        assert_eq!(who(&b).len(), 2);
        b.settle(401, 180);
        assert!(who(&b).is_empty());
    }

    #[test]
    fn payload_shape() {
        let ips = Ips::from(["1.1.1.1".to_string(), "2.2.2.2".to_string()]);
        let p = payload("12", Proto::Vless, &Traffic::from([(7, [1, 2])]), &BTreeMap::from([(8, &ips)]), &json!({"cpu": 1}));
        assert_eq!(
            p,
            json!({
                "token": "", "node_id": 12, "node_type": "vless", "status": {"cpu": 1},
                "traffic": {"7": [1, 2], "8": [0, 0]},
                "alive": {"8": ["1.1.1.1", "2.2.2.2"]}, "online": {"8": 2}
            })
        );
        let quiet = payload("x", Proto::Trojan, &Traffic::new(), &BTreeMap::new(), &json!({}));
        assert_eq!(quiet, json!({"token": "", "node_id": "x", "node_type": "trojan", "status": {}}));
    }

    #[test]
    fn unknown_outcomes_are_not_resent() {
        assert!(retry(&Failure::NotDelivered(String::new())));
        assert!(retry(&Failure::Status(502, String::new())));
        assert!(!retry(&Failure::Status(524, String::new())));
        assert!(!retry(&Failure::Unknown(String::new())));
    }
}
