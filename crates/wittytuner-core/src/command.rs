// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 WittyWilla and contributors

//! Custom command: the owner's own program writes MPEG-TS to standard output. It runs a program on the
//! server, so a web session alone cannot turn it on: the server must have been started with
//! `WMS_TUNER_COMMANDS=1` (the host passes that on as [`Env::allow_commands`]). No shell is involved; the
//! line is split into a program and its arguments.

use std::pin::Pin;
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::Instant;

use async_trait::async_trait;
use bytes::Bytes;
use futures_core::Stream as FStream;
use tokio::io::AsyncReadExt;
use tokio::process::Child;
use tokio_util::io::ReaderStream;

use crate::error::{Error, Result};
use crate::network::first_non_empty;
use crate::tuner::{ByteStream, Channel, Config, Driver, Env, Field, Info, ProgressFn, ScanOptions, Source, Stream, guarded, no_scan};

#[cfg(test)]
mod tests;

/// The drivers this module registers.
pub fn drivers() -> Vec<Driver> {
    vec![Driver::new(
        "command",
        "Custom command",
        "tested",
        "Your own program writes MPEG-TS to standard output: for hardware or services nothing else here covers.",
        vec![
            Field::new("command", "Command", "text")
                .required()
                .help("A program and its arguments. {number}, {name} and {id} become the channel's. No shell is used, so no pipes."),
            Field::new("channels", "Channels", "textarea").help("One per line: number, name, id. Empty means one channel."),
            Field::new("streams", "Streams at once", "number").default_value("1"),
        ],
        |c, e| {
            if !e.allow_commands {
                return Err(Error::msg("custom commands are off: start the server with WMS_TUNER_COMMANDS=1 to allow them"));
            }
            let args = split_command(c.opt("command"))?;
            if args.is_empty() {
                return Err(Error::msg("fill in the command"));
            }
            Ok(Box::new(Command { cfg: c, env: e, args }))
        },
    )]
}

/// Splits a line into arguments, with single and double quotes and nothing else special.
pub fn split_command(s: &str) -> Result<Vec<String>> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut inside = false;
    let mut quote: Option<char> = None;
    for c in s.chars() {
        match quote {
            Some(q) => {
                if c == q {
                    quote = None;
                } else {
                    cur.push(c);
                }
            }
            None => match c {
                '"' | '\'' => {
                    quote = Some(c);
                    inside = true;
                }
                ' ' | '\t' | '\n' | '\r' => {
                    if inside {
                        out.push(std::mem::take(&mut cur));
                        inside = false;
                    }
                }
                _ => {
                    cur.push(c);
                    inside = true;
                }
            },
        }
    }
    if quote.is_some() {
        return Err(Error::msg("a quote in the command is not closed"));
    }
    if inside {
        out.push(cur);
    }
    Ok(out)
}

/// A custom command tuner.
pub struct Command {
    cfg: Config,
    env: Env,
    args: Vec<String>,
}

#[async_trait]
impl Source for Command {
    fn info(&self) -> Info {
        Info {
            driver: "command".into(),
            name: self.cfg.name.clone(),
            detail: self.args[0].clone(),
            max_streams: self.cfg.opt("streams").parse().unwrap_or(0),
            ..Default::default()
        }
    }

    async fn channels(&self) -> Result<Vec<Channel>> {
        let text = self.cfg.opt("channels").trim();
        if text.is_empty() {
            return Ok(vec![Channel {
                id: "1".into(),
                number: "1".into(),
                name: first_non_empty(&[&self.cfg.name, "Custom"]).into(),
                ..Default::default()
            }]);
        }
        let mut out = Vec::new();
        for line in text.split('\n') {
            let line = line.trim();
            if line.is_empty() {
                continue;
            }
            let f: Vec<&str> = line.split(',').collect();
            if f.len() < 2 {
                return Err(Error::msg(format!("{line:?} should look like 5, News, news")));
            }
            let mut ch = Channel { number: f[0].trim().into(), name: f[1].trim().into(), ..Default::default() };
            ch.id = if f.len() > 2 { f[2].trim().into() } else { ch.number.clone() };
            out.push(ch);
        }
        Ok(out)
    }

    async fn scan(&self, _o: ScanOptions, progress: ProgressFn<'_>) -> Result<Vec<Channel>> {
        no_scan(self, progress).await
    }

    async fn open(&self, ch: &Channel) -> Result<Stream> {
        if !self.env.allow_commands {
            return Err(Error::msg("custom commands are off"));
        }
        let args: Vec<String> =
            self.args[1..].iter().map(|a| a.replace("{number}", &ch.number).replace("{name}", &ch.name).replace("{id}", &ch.id)).collect();
        let mut cmd = self.env.programs.command(&self.args[0], &args);
        cmd.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).kill_on_drop(true);
        let mut child = cmd.spawn().map_err(|e| Error::msg(format!("the command could not start: {e}")))?;
        let stdout = child.stdout.take().ok_or_else(|| Error::msg("the command has no output"))?;
        let tail = Arc::new(Mutex::new(Vec::<u8>::new()));
        if let Some(mut err) = child.stderr.take() {
            let tail = tail.clone();
            tokio::spawn(async move {
                let mut buf = [0u8; 4096];
                while let Ok(n) = err.read(&mut buf).await {
                    if n == 0 {
                        break;
                    }
                    let mut t = tail.lock().unwrap_or_else(|p| p.into_inner());
                    t.extend_from_slice(&buf[..n]);
                    // The end of what it prints is kept, whatever it prints.
                    if t.len() > STDERR_KEEP * 2 {
                        let cut = t.len() - STDERR_KEEP;
                        t.drain(..cut);
                    }
                }
            });
        }
        let reader: ByteStream = Box::pin(ProcStream {
            inner: ReaderStream::with_capacity(stdout, 188 * 348),
            child: Some(child),
            what: "tuner command",
            stderr: tail,
            started: Instant::now(),
            ended: false,
        });
        Ok(guarded(reader))
    }
}

const STDERR_KEEP: usize = 8 << 10;

/// The output of a process, as a stream. Dropping it stops the process and says how it ended if that
/// wasn't this.
struct ProcStream {
    inner: ReaderStream<tokio::process::ChildStdout>,
    child: Option<Child>,
    what: &'static str,
    stderr: Arc<Mutex<Vec<u8>>>,
    started: Instant,
    /// What it was writing ran out before anyone dropped it.
    ended: bool,
}

impl FStream for ProcStream {
    type Item = std::io::Result<Bytes>;
    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let p = Pin::new(&mut self.inner).poll_next(cx);
        if matches!(p, Poll::Ready(None) | Poll::Ready(Some(Err(_)))) {
            self.ended = true;
        }
        p
    }
}

impl Drop for ProcStream {
    fn drop(&mut self) {
        let Some(mut child) = self.child.take() else { return };
        let (what, ran, ended) = (self.what, self.started.elapsed(), self.ended);
        let stderr = {
            let t = self.stderr.lock().unwrap_or_else(|p| p.into_inner());
            let tail = &t[t.len().saturating_sub(STDERR_KEEP)..];
            String::from_utf8_lossy(tail).trim().to_string()
        };
        let _ = child.start_kill();
        // Reaped in the background: no zombie, and nobody waits.
        if let Ok(rt) = tokio::runtime::Handle::try_current() {
            rt.spawn(async move {
                let st = child.wait().await;
                let failed = ended && !matches!(&st, Ok(s) if s.success());
                if failed {
                    tracing::warn!(topic = "tuner", process = what, status = ?st, stderr = %stderr, ran_ms = ran.as_millis() as u64, "process ended");
                } else {
                    tracing::debug!(topic = "tuner", process = what, status = ?st, stderr = %stderr, ran_ms = ran.as_millis() as u64, "process ended");
                }
            });
        }
    }
}
