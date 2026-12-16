//! A tiny HTTP/1.1 server on 127.0.0.1 for tests: no real network, one answer per connection.

#![allow(dead_code)]

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::task::JoinHandle;

/// What was asked.
pub struct Req {
    /// The request target as sent: path and query, still escaped.
    pub target: String,
    /// Header names in lower case.
    pub headers: HashMap<String, String>,
}

impl Req {
    /// The path part of the target.
    pub fn path(&self) -> &str {
        self.target.split('?').next().unwrap_or("")
    }
    /// The query part of the target.
    pub fn query(&self) -> &str {
        self.target.split_once('?').map_or("", |(_, q)| q)
    }
    /// One decoded query value.
    pub fn param(&self, key: &str) -> Option<String> {
        url::form_urlencoded::parse(self.query().as_bytes()).find(|(k, _)| k == key).map(|(_, v)| v.into_owned())
    }
}

/// What to answer.
pub struct Resp {
    /// The status code.
    pub status: u16,
    /// The body.
    pub body: Vec<u8>,
    /// Extra headers.
    pub headers: Vec<(String, String)>,
}

impl Resp {
    /// A 200 with a text body.
    pub fn text(s: impl Into<String>) -> Resp {
        Resp { status: 200, body: s.into().into_bytes(), headers: Vec::new() }
    }
    /// A 200 with bytes.
    pub fn bytes(b: Vec<u8>) -> Resp {
        Resp { status: 200, body: b, headers: Vec::new() }
    }
    /// Only a status.
    pub fn status(code: u16) -> Resp {
        Resp { status: code, body: Vec::new(), headers: Vec::new() }
    }
}

/// A running server; it stops when dropped.
pub struct Server {
    /// Where it listens.
    pub addr: SocketAddr,
    task: JoinHandle<()>,
}

impl Server {
    /// `http://127.0.0.1:port`
    pub fn url(&self) -> String {
        format!("http://{}", self.addr)
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// Serves `handler` on a free local port.
pub async fn serve(handler: impl Fn(Req) -> Resp + Send + Sync + 'static) -> Server {
    let ln = TcpListener::bind("127.0.0.1:0").await.expect("a local port");
    let addr = ln.local_addr().expect("an address");
    let h = Arc::new(handler);
    let task = tokio::spawn(async move {
        loop {
            let Ok((mut c, _)) = ln.accept().await else { return };
            let h = h.clone();
            tokio::spawn(async move {
                let mut buf = Vec::new();
                let mut tmp = [0u8; 4096];
                while !buf.windows(4).any(|w| w == b"\r\n\r\n") {
                    match c.read(&mut tmp).await {
                        Ok(0) | Err(_) => return,
                        Ok(n) => buf.extend_from_slice(&tmp[..n]),
                    }
                }
                let text = String::from_utf8_lossy(&buf).into_owned();
                let mut lines = text.split("\r\n");
                let first = lines.next().unwrap_or("");
                let target = first.split(' ').nth(1).unwrap_or("/").to_string();
                let headers = lines
                    .take_while(|l| !l.is_empty())
                    .filter_map(|l| l.split_once(':'))
                    .map(|(k, v)| (k.trim().to_lowercase(), v.trim().to_string()))
                    .collect();
                let r = h(Req { target, headers });
                let mut head = format!("HTTP/1.1 {} X\r\nContent-Length: {}\r\nConnection: close\r\n", r.status, r.body.len());
                for (k, v) in &r.headers {
                    head.push_str(&format!("{k}: {v}\r\n"));
                }
                head.push_str("\r\n");
                let _ = c.write_all(head.as_bytes()).await;
                let _ = c.write_all(&r.body).await;
                let _ = c.shutdown().await;
            });
        }
    });
    Server { addr, task }
}

/// One 188-byte transport stream packet on `pid`, scrambled or not (the Go tests' `tsPacket`).
pub fn ts_packet(pid: u16, scrambled: bool) -> Vec<u8> {
    let mut p = vec![0x47u8; 188];
    p[1] = (pid >> 8) as u8;
    p[2] = pid as u8;
    p[3] = 0x10;
    if scrambled {
        p[3] |= 0x80;
    }
    p
}
