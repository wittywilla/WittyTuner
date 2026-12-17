// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 WittyWilla and contributors

//! A small HTTP server on 127.0.0.1 for the tests of the drivers: no real network is ever needed.

use std::collections::HashMap;
use std::convert::Infallible;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::Arc;

use bytes::Bytes;
use futures_util::{Stream, StreamExt};
use http_body_util::{BodyExt, Full, StreamBody, combinators::UnsyncBoxBody};
use hyper::body::Frame;
use hyper::service::service_fn;
use hyper_util::rt::TokioIo;
use tokio::net::TcpListener;
use tokio::task::JoinHandle;

/// A request, as far as the tests look at it.
#[derive(Debug, Clone)]
#[allow(dead_code)]
pub(crate) struct Req {
    pub method: String,
    pub path: String,
    pub query: HashMap<String, String>,
    pub headers: HashMap<String, String>,
}

/// What a response's body is.
pub(crate) enum RespBody {
    /// Sent whole.
    Bytes(Bytes),
    /// Sent as it comes; ends when the client goes (the stream is dropped).
    Stream(Pin<Box<dyn Stream<Item = std::io::Result<Bytes>> + Send>>),
    /// Never answers.
    Hang,
}

/// A response.
pub(crate) struct Resp {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: RespBody,
}

impl Resp {
    pub fn ok(body: impl Into<Bytes>) -> Self {
        Resp { status: 200, headers: vec![], body: RespBody::Bytes(body.into()) }
    }
    pub fn json(body: impl Into<Bytes>) -> Self {
        Resp { status: 200, headers: vec![("Content-Type".into(), "application/json".into())], body: RespBody::Bytes(body.into()) }
    }
    pub fn status(code: u16) -> Self {
        Resp { status: code, headers: vec![], body: RespBody::Bytes(Bytes::new()) }
    }
    pub fn with(mut self, k: &str, v: &str) -> Self {
        self.headers.push((k.into(), v.into()));
        self
    }
    pub fn hang() -> Self {
        Resp { status: 200, headers: vec![], body: RespBody::Hang }
    }
}

/// A running server; dropped, it stops listening.
pub(crate) struct TestServer {
    pub addr: SocketAddr,
    task: JoinHandle<()>,
}

impl Drop for TestServer {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl TestServer {
    /// Serves `handler` on a free port of 127.0.0.1.
    pub async fn start(handler: impl Fn(Req) -> Resp + Send + Sync + 'static) -> TestServer {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let handler = Arc::new(handler);
        let task = tokio::spawn(async move {
            loop {
                let Ok((sock, _)) = listener.accept().await else { return };
                let handler = handler.clone();
                tokio::spawn(async move {
                    let svc = service_fn(move |r: hyper::Request<hyper::body::Incoming>| {
                        let handler = handler.clone();
                        async move {
                            let query = r
                                .uri()
                                .query()
                                .map(|q| url::form_urlencoded::parse(q.as_bytes()).map(|(k, v)| (k.into_owned(), v.into_owned())).collect())
                                .unwrap_or_default();
                            let headers =
                                r.headers().iter().map(|(k, v)| (k.as_str().to_string(), v.to_str().unwrap_or("").to_string())).collect();
                            let req = Req { method: r.method().to_string(), path: r.uri().path().to_string(), query, headers };
                            let resp = handler(req);
                            let body: UnsyncBoxBody<Bytes, std::io::Error> = match resp.body {
                                RespBody::Bytes(b) => BodyExt::boxed_unsync(Full::new(b).map_err(|e: Infallible| match e {})),
                                RespBody::Stream(s) => BodyExt::boxed_unsync(StreamBody::new(s.map(|r| r.map(Frame::data)))),
                                RespBody::Hang => {
                                    std::future::pending::<()>().await;
                                    unreachable!()
                                }
                            };
                            let mut out = hyper::Response::builder().status(resp.status);
                            for (k, v) in resp.headers {
                                out = out.header(k, v);
                            }
                            Ok::<_, Infallible>(out.body(body).expect("response"))
                        }
                    });
                    let _ = hyper::server::conn::http1::Builder::new().serve_connection(TokioIo::new(sock), svc).await;
                });
            }
        });
        TestServer { addr, task }
    }

    /// `http://127.0.0.1:port`
    pub fn url(&self) -> String {
        format!("http://{}", self.addr)
    }
}
