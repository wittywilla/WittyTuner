// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 WittyWilla and contributors

//! A tiny HTTP/1.1 server on 127.0.0.1 for tests: no real network is ever needed.
#![allow(dead_code, missing_docs)]

use std::net::SocketAddr;
use std::sync::Arc;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::task::JoinHandle;

/// What was asked.
#[derive(Debug, Clone)]
pub struct Req {
    pub path: String,
    pub headers: Vec<(String, String)>,
}

impl Req {
    /// A header's value, "" when absent.
    pub fn header(&self, name: &str) -> String {
        self.headers.iter().find(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v.clone()).unwrap_or_default()
    }
}

/// What to answer.
#[derive(Debug, Clone)]
pub struct Resp {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
    /// Send the body, then say nothing more and keep the connection open.
    pub hang: bool,
}

impl Resp {
    pub fn ok(body: impl Into<Vec<u8>>) -> Resp {
        Resp { status: 200, headers: vec![], body: body.into(), hang: false }
    }
    pub fn status(status: u16) -> Resp {
        Resp { status, headers: vec![], body: vec![], hang: false }
    }
    pub fn typed(mut self, content_type: &str) -> Resp {
        self.headers.push(("Content-Type".into(), content_type.into()));
        self
    }
    pub fn hanging(mut self) -> Resp {
        self.hang = true;
        self
    }
    pub fn redirect(to: &str) -> Resp {
        Resp { status: 302, headers: vec![("Location".into(), to.into())], body: vec![], hang: false }
    }
}

pub struct Server {
    pub addr: SocketAddr,
    task: JoinHandle<()>,
}

impl Server {
    pub fn url(&self) -> String {
        format!("http://{}", self.addr)
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// Serves until dropped.
pub async fn serve(handler: impl Fn(&Req) -> Resp + Send + Sync + 'static) -> Server {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    let handler = Arc::new(handler);
    let task = tokio::spawn(async move {
        let mut conns = tokio::task::JoinSet::new();
        loop {
            let Ok((mut sock, _)) = listener.accept().await else { break };
            let handler = handler.clone();
            conns.spawn(async move {
                let mut buf = Vec::new();
                let mut chunk = [0u8; 2048];
                while !buf.windows(4).any(|w| w == b"\r\n\r\n") {
                    match sock.read(&mut chunk).await {
                        Ok(0) | Err(_) => return,
                        Ok(n) => buf.extend_from_slice(&chunk[..n]),
                    }
                }
                let text = String::from_utf8_lossy(&buf).to_string();
                let mut lines = text.split("\r\n");
                let path = lines.next().unwrap_or("").split(' ').nth(1).unwrap_or("/").to_string();
                let headers = lines
                    .take_while(|l| !l.is_empty())
                    .filter_map(|l| l.split_once(':'))
                    .map(|(k, v)| (k.trim().to_string(), v.trim().to_string()))
                    .collect();
                let r = handler(&Req { path, headers });
                let mut head = format!("HTTP/1.1 {} X\r\nConnection: close\r\n", r.status);
                for (k, v) in &r.headers {
                    head.push_str(&format!("{k}: {v}\r\n"));
                }
                if r.hang {
                    head.push_str(&format!("Content-Length: {}\r\n", r.body.len() + 1_000_000));
                } else {
                    head.push_str(&format!("Content-Length: {}\r\n", r.body.len()));
                }
                head.push_str("\r\n");
                if sock.write_all(head.as_bytes()).await.is_err() || sock.write_all(&r.body).await.is_err() {
                    return;
                }
                let _ = sock.flush().await;
                if r.hang {
                    std::future::pending::<()>().await;
                }
                let _ = sock.shutdown().await;
            });
        }
    });
    Server { addr, task }
}

/// A transport stream packet of this PID.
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

/// The same packet again.
pub fn ts_packets(pid: u16, scrambled: bool, n: usize) -> Vec<u8> {
    ts_packet(pid, scrambled).repeat(n)
}
