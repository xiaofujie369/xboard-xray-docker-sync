//! The few Xray gRPC calls we need, spoken directly over HTTP/2.
use crate::compile::{Node, Proto, User};
use crate::Result;
use bytes::{BufMut, Bytes, BytesMut};
use h2::client::SendRequest;
use std::time::Duration;

const STATS: &str = "xray.app.stats.command.StatsService";
const HANDLER: &str = "xray.app.proxyman.command.HandlerService";

// ---- protobuf

#[derive(Default)]
struct Msg(Vec<u8>);

impl Msg {
    fn varint(&mut self, mut v: u64) {
        while v >= 0x80 {
            self.0.push(v as u8 | 0x80);
            v >>= 7;
        }
        self.0.push(v as u8);
    }
    fn uint(mut self, field: u64, v: u64) -> Self {
        self.varint(field << 3);
        self.varint(v);
        self
    }
    fn bytes(mut self, field: u64, v: &[u8]) -> Self {
        self.varint(field << 3 | 2);
        self.varint(v.len() as u64);
        self.0.extend_from_slice(v);
        self
    }
    fn str(self, field: u64, v: &str) -> Self {
        self.bytes(field, v.as_bytes())
    }
    /// xray.common.serial.TypedMessage
    fn typed(self, field: u64, kind: &str, v: Msg) -> Self {
        self.bytes(field, &Msg::default().str(1, kind).bytes(2, &v.0).0)
    }
}

enum Field<'a> {
    Int(u64),
    Bytes(&'a [u8]),
}

struct Fields<'a>(&'a [u8]);

impl Fields<'_> {
    fn varint(&mut self) -> Option<u64> {
        let mut v = 0;
        for shift in (0..64).step_by(7) {
            let (&b, rest) = self.0.split_first()?;
            self.0 = rest;
            v |= ((b & 0x7f) as u64) << shift;
            if b < 0x80 {
                return Some(v);
            }
        }
        None
    }
}

impl<'a> Iterator for Fields<'a> {
    type Item = (u64, Field<'a>);
    fn next(&mut self) -> Option<Self::Item> {
        let key = self.varint()?;
        let len = match key & 7 {
            0 => return Some((key >> 3, Field::Int(self.varint()?))),
            1 => 8,
            2 => self.varint()? as usize,
            5 => 4,
            _ => return None,
        };
        let (v, rest) = self.0.split_at_checked(len)?;
        self.0 = rest;
        Some((key >> 3, Field::Bytes(v)))
    }
}

fn utf8(b: &[u8]) -> &str {
    std::str::from_utf8(b).unwrap_or("")
}

// ---- transport

pub struct Api {
    h2: SendRequest<Bytes>,
}

#[derive(Debug, PartialEq)]
pub struct Online {
    pub email: String,
    pub ips: Vec<String>,
}

impl Api {
    pub async fn connect(port: u16) -> Result<Api> {
        let tcp = tokio::net::TcpStream::connect(("127.0.0.1", port))
            .await
            .map_err(|e| format!("连接 Xray API 失败: {e}"))?;
        let _ = tcp.set_nodelay(true);
        let (h2, conn) = h2::client::Builder::new()
            .initial_window_size(1 << 20)
            .initial_connection_window_size(1 << 20)
            .handshake(tcp)
            .await
            .map_err(|e| format!("Xray API 握手失败: {e}"))?;
        tokio::task::spawn_local(async move {
            let _ = conn.await;
        });
        Ok(Api { h2 })
    }

    async fn call(&mut self, service: &str, method: &str, msg: Msg) -> Result<BytesMut> {
        tokio::time::timeout(Duration::from_secs(10), self.exchange(service, method, msg))
            .await
            .unwrap_or_else(|_| Err("超时".into()))
            .map_err(|e| format!("Xray API {method}: {e}"))
    }

    async fn exchange(&mut self, service: &str, method: &str, msg: Msg) -> Result<BytesMut> {
        let err = |e: h2::Error| e.to_string();
        let req = http::Request::post(format!("http://127.0.0.1/{service}/{method}"))
            .version(http::Version::HTTP_2)
            .header("content-type", "application/grpc")
            .header("te", "trailers")
            .body(())
            .unwrap();
        std::future::poll_fn(|cx| self.h2.poll_ready(cx)).await.map_err(err)?;
        let (resp, mut send) = self.h2.send_request(req, false).map_err(err)?;
        let mut frame = BytesMut::with_capacity(5 + msg.0.len());
        frame.put_u8(0);
        frame.put_u32(msg.0.len() as u32);
        frame.extend_from_slice(&msg.0);
        send.send_data(frame.freeze(), true).map_err(err)?;

        let resp = resp.await.map_err(err)?;
        // An error without a body arrives as headers only.
        let mut head = resp.headers().clone();
        let mut body = resp.into_body();
        let mut data = BytesMut::new();
        while let Some(chunk) = body.data().await {
            let chunk = chunk.map_err(err)?;
            let _ = body.flow_control().release_capacity(chunk.len());
            data.extend_from_slice(&chunk);
        }
        if let Some(t) = body.trailers().await.map_err(err)? {
            head.extend(t);
        }
        let get = |k: &str| head.get(k).and_then(|v| v.to_str().ok()).unwrap_or("").to_string();
        if get("grpc-status") != "0" {
            return Err(format!("status {} {}", get("grpc-status"), get("grpc-message")));
        }
        if data.len() < 5 {
            return Err("响应不完整".into());
        }
        Ok(data.split_off(5))
    }

    /// Read and reset per user counters: (email, uplink, downlink) deltas.
    pub async fn take_traffic(&mut self, mut each: impl FnMut(&str, u64, u64)) -> Result<()> {
        let body = self.call(STATS, "QueryStats", Msg::default().str(1, "user>>>").uint(2, 1)).await?;
        for (_, stat) in Fields(&body) {
            let Field::Bytes(stat) = stat else { continue };
            let (mut name, mut value) = ("", 0);
            for f in Fields(stat) {
                match f {
                    (1, Field::Bytes(b)) => name = utf8(b),
                    (2, Field::Int(v)) => value = v,
                    _ => {}
                }
            }
            if value == 0 || value > i64::MAX as u64 {
                continue;
            }
            let Some((email, dir)) = name.strip_prefix("user>>>").and_then(|n| n.split_once(">>>traffic>>>")) else {
                continue;
            };
            match dir {
                "uplink" => each(email, value, 0),
                "downlink" => each(email, 0, value),
                _ => {}
            }
        }
        Ok(())
    }

    /// Users with open connections.
    pub async fn online(&mut self) -> Result<Vec<Online>> {
        let body = self.call(STATS, "GetUsersStats", Msg::default()).await?;
        Ok(parse_online(&body))
    }

    async fn alter(&mut self, tag: &str, op: &str, v: Msg) -> Result<()> {
        let msg = Msg::default().str(1, tag).typed(2, &format!("xray.app.proxyman.command.{op}"), v);
        self.call(HANDLER, "AlterInbound", msg).await.map(|_| ())
    }

    pub async fn remove_user(&mut self, tag: &str, email: &str) -> Result<()> {
        self.alter(tag, "RemoveUserOperation", Msg::default().str(1, email)).await
    }

    pub async fn add_user(&mut self, node: &Node, user: &User) -> Result<()> {
        let account = Msg::default().str(1, &user.secret);
        let (kind, account) = match node.proto {
            Proto::Vless if node.variant.is_empty() => ("vless", account),
            Proto::Vless => ("vless", account.str(2, &node.variant)),
            Proto::Vmess => ("vmess", account),
            Proto::Trojan => ("trojan", account),
            Proto::Shadowsocks if node.variant.starts_with("2022-") => ("shadowsocks_2022", account),
            Proto::Shadowsocks => {
                let cipher = ss_cipher(&node.variant).ok_or("未知的 Shadowsocks 加密方式")?;
                ("shadowsocks", account.uint(2, cipher))
            }
        };
        let u = Msg::default().str(2, &user.email).typed(3, &format!("xray.proxy.{kind}.Account"), account);
        self.alter(&node.tag, "AddUserOperation", Msg::default().bytes(1, &u.0)).await
    }

    pub async fn user_count(&mut self, tag: &str) -> Result<usize> {
        let body = self.call(HANDLER, "GetInboundUsersCount", Msg::default().str(1, tag)).await?;
        let n = Fields(&body).find_map(|f| match f {
            (1, Field::Int(n)) => Some(n as usize),
            _ => None,
        });
        Ok(n.unwrap_or(0))
    }
}

fn parse_online(body: &[u8]) -> Vec<Online> {
    let mut out = vec![];
    for (_, user) in Fields(body) {
        let Field::Bytes(user) = user else { continue };
        let mut o = Online { email: String::new(), ips: vec![] };
        for f in Fields(user) {
            match f {
                (1, Field::Bytes(b)) => o.email = utf8(b).into(),
                (2, Field::Bytes(entry)) => {
                    for f in Fields(entry) {
                        if let (1, Field::Bytes(b)) = f {
                            // Xray prints IPv6 as [::1]
                            o.ips.push(utf8(b).trim_matches(['[', ']']).into());
                        }
                    }
                }
                _ => {}
            }
        }
        out.push(o);
    }
    out
}

fn ss_cipher(method: &str) -> Option<u64> {
    Some(match method.to_lowercase().as_str() {
        "aes-128-gcm" | "aead_aes_128_gcm" => 5,
        "aes-256-gcm" | "aead_aes_256_gcm" => 6,
        "chacha20-poly1305" | "aead_chacha20_poly1305" | "chacha20-ietf-poly1305" => 7,
        "xchacha20-poly1305" | "aead_xchacha20_poly1305" | "xchacha20-ietf-poly1305" => 8,
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn protobuf_round_trip() {
        let ip = Msg::default().str(1, "[2001:db8::1]").uint(2, 1_798_000_000);
        let user = Msg::default().str(1, "3:7").bytes(2, &ip.0);
        let body = Msg::default().bytes(1, &user.0);
        let want = Online { email: "3:7".into(), ips: vec!["2001:db8::1".into()] };
        assert_eq!(parse_online(&body.0), [want]);
    }

    #[test]
    fn truncated_input_is_not_a_panic() {
        let body = Msg::default().str(1, "hello").0;
        for n in 0..body.len() {
            assert_eq!(Fields(&body[..n]).count(), 0);
        }
    }
}
