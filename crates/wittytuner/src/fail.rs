// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 WittyWilla and contributors

//! What goes wrong, as the module says it: a few kinds the server acts on, and words for the rest. Nothing
//! here ever holds an address, a path or a login.

use regex::Regex;
use std::sync::LazyLock;
use witty::Problem;
use wittytuner_core::{Error, error::is_encrypted};

static ADDR: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)([a-z][a-z0-9+.\-]*://\S+|\b\d{1,3}(\.\d{1,3}){3}(:\d+)?\b|\[[0-9a-f:]+\](:\d+)?|(/[\w.\-]+){2,}|[A-Za-z]:\\\S+)")
        .expect("fixed")
});

/// Words with every address and path taken out.
pub fn public_text(s: &str) -> String {
    ADDR.replace_all(s, "(address)").trim().to_string()
}

/// Why something failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Fail {
    /// No such tuner, channel or source.
    NotFound,
    /// Every tuner of the source is in use.
    Busy,
    /// Encrypted, with the reason.
    Encrypted(String),
    /// Not in the channel's archive.
    NoArchive,
    /// Nothing answered.
    Unreachable,
    /// Refused, with words for the person.
    Bad(String),
    /// The module is stopping.
    Stopping,
}

/// What a connection that failed says about itself, if it did.
pub fn looks_unreachable(text: &str) -> bool {
    let t = text.to_ascii_lowercase();
    [
        "error sending request",
        "connection refused",
        "connection reset",
        "timed out",
        "dns error",
        "no route",
        "unreachable",
        "tcp connect",
        "operation timed out",
    ]
    .iter()
    .any(|k| t.contains(k))
}

impl Fail {
    /// Words for a person.
    pub fn bad(s: impl AsRef<str>) -> Self {
        Fail::Bad(public_text(s.as_ref()))
    }

    /// A driver's error.
    pub fn of(e: &Error) -> Self {
        match e {
            Error::Busy => Fail::Busy,
            Error::Encrypted(x) => Fail::Encrypted(x.why.clone()),
            Error::Scrambled => Fail::Encrypted(wittytuner_core::error::SCRAMBLED_REASON.into()),
            _ if is_encrypted(e) => Fail::Encrypted(String::new()),
            e if looks_unreachable(&e.to_string()) => Fail::Unreachable,
            e => Fail::bad(e.to_string()),
        }
    }

    /// The words a person reads.
    pub fn words(&self) -> String {
        match self {
            Fail::NotFound => "not found".into(),
            Fail::Busy => "every tuner of this device is in use".into(),
            Fail::Encrypted(why) if why.is_empty() => wittytuner_core::error::ENCRYPTED_EXPLAIN.into(),
            // The whole explanation, so nobody takes it for a fault in their setup.
            Fail::Encrypted(why) => format!(
                "{}. The broadcaster protects this channel ({}). WittyMediaServer does not decrypt or bypass protected broadcasts, so it can't be played or recorded. Nothing is wrong with your setup.",
                wittytuner_core::error::ENCRYPTED_LABEL,
                public_text(why)
            ),
            Fail::NoArchive => "that isn't in this channel's archive".into(),
            Fail::Unreachable => "the stream could not be reached".into(),
            Fail::Bad(s) => s.clone(),
            Fail::Stopping => "the module is stopping".into(),
        }
    }

    /// The problem an answer carries. The code is the one the contract names.
    pub fn problem(&self) -> Problem {
        let (status, code, title) = match self {
            Fail::NotFound => (404, "not-found", "Not found"),
            Fail::Busy => (503, "busy", "Every tuner is in use"),
            Fail::Encrypted(_) => (403, "encrypted", "Encrypted: can't be played here"),
            Fail::NoArchive => (404, "no-archive", "Not in the archive"),
            Fail::Unreachable => (502, "unreachable", "It could not be reached"),
            Fail::Bad(_) => (400, "bad-request", "That didn't work"),
            Fail::Stopping => (503, "stopping", "The module is stopping"),
        };
        Problem::new(status, code, title, self.words())
    }
}

impl From<Fail> for Problem {
    fn from(f: Fail) -> Self {
        f.problem()
    }
}

impl From<std::io::Error> for Fail {
    fn from(e: std::io::Error) -> Self {
        Fail::bad(e.to_string())
    }
}
