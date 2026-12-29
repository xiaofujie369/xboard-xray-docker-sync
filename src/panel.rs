//! XBoard HTTP client: one keep-alive connection per cycle, gzip, ETag.
use crate::compile::Proto;
use crate::env::Env;
use crate::Result;
use bytes::Bytes;
use http::{header, Method, Request, Uri};
use http_body_util::{BodyExt, Full, Limited};
use hyper::client::conn::http1::SendRequest;
use hyper_util::rt::TokioIo;
use serde_json::Value;
use std::collections::HashMap;
use std::io::Read;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;
use tokio::net::TcpStream;
use tokio::time::{sleep, timeout};
use tokio_rustls::rustls::{crypto::CryptoProvider, pki_types::ServerName, ClientConfig, RootCertStore};

const REQUEST_TIMEOUT: Duration = Duration::from_secs(25);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(12);
const MAX_BODY: usize = 32 << 20;

#[derive(Debug)]
pub enum Failure {
    /// The panel certainly did not process the request.
    NotDelivered(String),
    /// The request went out but the outcome is unknown.
    Unknown(String),
    Status(u16, String),
}

impl std::fmt::Display for Failure {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        match self {
            Failure::NotDelivered(e) | Failure::Unknown(e) => f.write_str(e),
            Failure::Status(c, e) => write!(f, "HTTP {c}: {e}"),
        }
    }
}

/// rustls prefers aws-lc for its post-quantum key exchange; ring is a fraction
/// of the size and still fully supported.
#[allow(deprecated)]
pub fn crypto() -> Arc<CryptoProvider> {
    tokio_rustls::rustls::crypto::ring::default_provider().into()
}

struct Cached {
    etag: String,
    body: Bytes,
}

pub struct Panel {
    base: String,
    token: String,
    tls: Arc<ClientConfig>,
    conn: Option<(String, SendRequest<Full<Bytes>>)>,
    etags: HashMap<String, String>,
}

struct Reply {
    status: u16,
    etag: Option<String>,
    location: Option<String>,
    body: Bytes,
}

fn encode(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || b"-._~".contains(&b) {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// Short, single line error detail without the token.
fn excerpt(body: &[u8], token: &str) -> String {
    let t = String::from_utf8_lossy(body);
    let msg = serde_json::from_str::<Value>(&t).ok().and_then(|v| Some(v.get("message")?.as_str()?.to_string()));
    let t = msg.unwrap_or_else(|| t.split_whitespace().collect::<Vec<_>>().join(" "));
    t.replace(token, "***").chars().take(200).collect()
}

/// Race the resolved addresses, 250 ms apart. Small VPSes often have a broken
/// IPv6 or IPv4 route.
async fn dial(host: &str, port: u16) -> Result<TcpStream> {
    let found = tokio::net::lookup_host((host, port)).await.map_err(|e| format!("解析 {host} 失败: {e}"))?;
    let (v4, v6): (Vec<SocketAddr>, Vec<SocketAddr>) = found.partition(SocketAddr::is_ipv4);
    let mut order = vec![];
    for i in 0..v4.len().max(v6.len()).min(4) {
        order.extend(v4.get(i));
        order.extend(v6.get(i));
    }
    let mut tries = tokio::task::JoinSet::new();
    for (i, addr) in order.into_iter().copied().enumerate() {
        tries.spawn(async move {
            sleep(Duration::from_millis(250 * i as u64)).await;
            TcpStream::connect(addr).await
        });
    }
    let mut last = format!("{host} 没有可用地址");
    while let Some(r) = tries.join_next().await {
        match r {
            Ok(Ok(s)) => return Ok(s),
            Ok(Err(e)) => last = format!("连接 {host}:{port} 失败: {e}"),
            Err(_) => {}
        }
    }
    Err(last)
}

impl Panel {
    pub fn new(env: &Env) -> Result<Panel> {
        let base = env.need("PANEL_URL")?.trim_end_matches('/').to_string();
        let uri: Uri = base.parse().map_err(|_| format!("PANEL_URL 无效: {base}"))?;
        if !matches!(uri.scheme_str(), Some("http" | "https")) || uri.host().is_none() {
            return Err(format!("PANEL_URL 必须以 http:// 或 https:// 开头: {base}"));
        }
        let roots = RootCertStore { roots: webpki_roots::TLS_SERVER_ROOTS.into() };
        let tls = ClientConfig::builder_with_provider(crypto())
            .with_safe_default_protocol_versions()
            .map_err(|e| e.to_string())?
            .with_root_certificates(roots)
            .with_no_client_auth();
        Ok(Panel { base, token: env.need("PANEL_TOKEN")?.into(), tls: tls.into(), conn: None, etags: HashMap::new() })
    }

    /// Close the connection at the end of a cycle.
    pub fn hang_up(&mut self) {
        self.conn = None;
    }

    /// Make the next fetch unconditional.
    pub fn forget(&mut self) {
        self.etags.clear();
    }

    async fn open(&mut self, uri: &Uri) -> Result<()> {
        let host = uri.host().unwrap_or("").trim_matches(['[', ']']);
        let https = uri.scheme_str() == Some("https");
        let port = uri.port_u16().unwrap_or(if https { 443 } else { 80 });
        let key = format!("{https}{host}:{port}");
        if let Some((k, c)) = &mut self.conn {
            if *k == key && !c.is_closed() && c.ready().await.is_ok() {
                return Ok(());
            }
        }
        self.conn = None;
        let tcp = dial(host, port).await?;
        let _ = tcp.set_nodelay(true);
        macro_rules! handshake {
            ($io:expr) => {{
                let (tx, conn) = hyper::client::conn::http1::handshake(TokioIo::new($io)).await.map_err(|e| e.to_string())?;
                tokio::task::spawn_local(async move {
                    let _ = conn.await;
                });
                tx
            }};
        }
        let tx = if https {
            let name = ServerName::try_from(host.to_string()).map_err(|e| e.to_string())?;
            let tls = tokio_rustls::TlsConnector::from(self.tls.clone());
            handshake!(tls.connect(name, tcp).await.map_err(|e| format!("TLS 握手失败: {e}"))?)
        } else {
            handshake!(tcp)
        };
        self.conn = Some((key, tx));
        Ok(())
    }

    async fn send(&mut self, method: Method, uri: &Uri, etag: Option<&str>, body: Bytes) -> std::result::Result<Reply, Failure> {
        timeout(CONNECT_TIMEOUT, self.open(uri))
            .await
            .unwrap_or_else(|_| Err("连接面板超时".into()))
            .map_err(Failure::NotDelivered)?;
        let host = uri.authority().map_or("", |a| a.as_str());
        let mut req = Request::builder()
            .method(method.clone())
            .uri(uri.path_and_query().map_or("/", |p| p.as_str()))
            .header(header::HOST, host)
            .header(header::USER_AGENT, concat!("xbr/", env!("CARGO_PKG_VERSION")))
            .header(header::REFERER, format!("{}/", self.base))
            .header(header::ACCEPT, "application/json")
            .header(header::ACCEPT_ENCODING, "gzip");
        if method == Method::POST {
            req = req.header(header::CONTENT_TYPE, "application/json");
        }
        if let Some(tag) = etag {
            req = req.header(header::IF_NONE_MATCH, tag);
        }
        let req = req.body(Full::new(body)).map_err(|e| Failure::NotDelivered(e.to_string()))?;
        let tx = &mut self.conn.as_mut().unwrap().1;
        let work = async {
            let resp = tx.send_request(req).await.map_err(|e| {
                let text = format!("请求面板失败: {e}");
                if e.is_canceled() { Failure::NotDelivered(text) } else { Failure::Unknown(text) }
            })?;
            let get = |k| resp.headers().get(k).and_then(|v: &http::HeaderValue| v.to_str().ok()).map(String::from);
            let (status, etag, location) = (resp.status().as_u16(), get(header::ETAG), get(header::LOCATION));
            let gzip = get(header::CONTENT_ENCODING).is_some_and(|e| e.eq_ignore_ascii_case("gzip"));
            let unknown = |e: String| Failure::Unknown(format!("读取面板响应失败: {e}"));
            let mut body = Limited::new(resp.into_body(), MAX_BODY).collect().await.map_err(|e| unknown(e.to_string()))?.to_bytes();
            if gzip {
                let mut plain = Vec::new();
                flate2::read::MultiGzDecoder::new(&body[..])
                    .take(MAX_BODY as u64)
                    .read_to_end(&mut plain)
                    .map_err(|e| unknown(e.to_string()))?;
                body = plain.into();
            }
            Ok(Reply { status, etag, location, body })
        };
        let r = timeout(REQUEST_TIMEOUT, work).await.unwrap_or_else(|_| Err(Failure::Unknown("等待面板响应超时".into())));
        if r.is_err() {
            self.conn = None;
        }
        r
    }

    fn url(&self, api: &str, node: &str, proto: Proto) -> String {
        format!(
            "{}/api/v1/server/UniProxy/{api}?node_id={}&node_type={}&token={}",
            self.base,
            encode(node),
            proto.name(),
            encode(&self.token)
        )
    }

    async fn get(&mut self, url: &str) -> std::result::Result<Option<Cached>, Failure> {
        let etag = self.etags.get(url).cloned();
        let mut target = url.to_string();
        for _ in 0..4 {
            let uri: Uri = target.parse().map_err(|_| Failure::NotDelivered("面板地址无效".into()))?;
            let r = self.send(Method::GET, &uri, etag.as_deref(), Bytes::new()).await?;
            match (r.status, r.location) {
                (304, _) => return Ok(None),
                (301 | 302 | 307 | 308, Some(to)) => {
                    target = if to.starts_with('/') {
                        format!("{}://{}{to}", uri.scheme_str().unwrap(), uri.authority().unwrap())
                    } else {
                        to
                    }
                }
                (200..=299, _) => return Ok(Some(Cached { etag: r.etag.unwrap_or_default(), body: r.body })),
                (code, _) => return Err(Failure::Status(code, excerpt(&r.body, &self.token))),
            }
        }
        Err(Failure::NotDelivered("面板重定向次数过多".into()))
    }

    /// `Ok(None)` when the panel reports no change since the last `accept`.
    /// The returned tag must be handed to `accept` once the data is in use.
    pub async fn fetch(&mut self, api: &str, node: &str, proto: Proto) -> Result<Option<(Bytes, String)>> {
        let url = self.url(api, node, proto);
        let mut tries = 0;
        loop {
            tries += 1;
            match self.get(&url).await {
                Ok(None) => return Ok(None),
                Ok(Some(c)) => return Ok(Some((c.body, c.etag))),
                // Wrong token or node: retrying only trips rate limits.
                Err(e @ Failure::Status(400..=499, _)) => return Err(format!("节点 {node} {api}: {e}")),
                Err(e) if tries == 3 => return Err(format!("节点 {node} {api}: {e}")),
                Err(_) => sleep(Duration::from_secs(2)).await,
            }
        }
    }

    pub fn accept(&mut self, api: &str, node: &str, proto: Proto, etag: String) {
        let url = self.url(api, node, proto);
        if etag.is_empty() {
            self.etags.remove(&url);
        } else {
            self.etags.insert(url, etag);
        }
    }

    async fn post(&mut self, url: &str, body: &Value) -> std::result::Result<(), Failure> {
        let uri: Uri = url.parse().map_err(|_| Failure::NotDelivered("面板地址无效".into()))?;
        let r = self.send(Method::POST, &uri, None, body.to_string().into()).await?;
        match r.status {
            200..=299 => Ok(()),
            s @ 300..=399 => {
                let to = r.location.unwrap_or_default().replace(&self.token, "***");
                Err(Failure::Status(s, format!("面板要求跳转，请把 PANEL_URL 改成最终地址: {to}")))
            }
            s => Err(Failure::Status(s, excerpt(&r.body, &self.token))),
        }
    }

    pub async fn report_v2(&mut self, body: &mut Value) -> std::result::Result<(), Failure> {
        body["token"] = self.token.clone().into();
        self.post(&format!("{}/api/v2/server/report", self.base), body).await
    }

    pub async fn report_v1(&mut self, api: &str, node: &str, proto: Proto, body: &Value) -> std::result::Result<(), Failure> {
        self.post(&self.url(api, node, proto), body).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn errors_never_contain_the_token() {
        assert_eq!(excerpt(b"<a>\n  bad s3cret </a>", "s3cret"), "<a> bad *** </a>");
        assert_eq!(excerpt(br#"{"message":"Invalid token"}"#, "x"), "Invalid token");
        assert_eq!(encode("a b&c+中"), "a%20b%26c%2B%E4%B8%AD");
    }

    #[test]
    fn rejects_bad_urls() {
        for url in ["example.com", "ftp://x", ""] {
            assert!(Panel::new(&Env::parse(&format!("PANEL_URL={url}\nPANEL_TOKEN=t"))).is_err(), "{url}");
        }
    }
}
