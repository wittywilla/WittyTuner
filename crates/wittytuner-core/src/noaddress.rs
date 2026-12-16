// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 WittyWilla and contributors

//! Errors without the address they quote: a stream's address can hold a login, and an error can reach
//! whoever tried to tune, and the log.

use std::error::Error as StdError;
use std::sync::LazyLock;

use regex::Regex;

use crate::error::Error;

static FOR_URL: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\s*for url \([^)]*\)").expect("a fixed pattern"));
static ADDRESS: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)[a-z][a-z0-9+.\-]*://[^\s)\]]*").expect("a fixed pattern"));

/// `text` with every address in it (anything like `scheme://...`) taken out.
pub fn scrub(text: &str) -> String {
    ADDRESS.replace_all(text, "").trim().to_string()
}

/// What an HTTP client's error says, without the address it quotes: the chain of causes, one after the other.
pub fn reqwest_text(e: &reqwest::Error) -> String {
    let mut out = scrub(&FOR_URL.replace_all(&e.to_string(), ""));
    let mut cause: Option<&(dyn StdError + 'static)> = StdError::source(e);
    while let Some(c) = cause {
        let t = scrub(&c.to_string());
        if !t.is_empty() && !out.contains(&t) {
            out.push_str(": ");
            out.push_str(&t);
        }
        cause = c.source();
    }
    out
}

/// An HTTP client's error as an [`Error`], without the address it quotes.
pub fn reqwest_error(e: &reqwest::Error) -> Error {
    Error::Msg(reqwest_text(e))
}

/// An error without the address it quotes.
pub fn without_address(err: Error) -> Error {
    match err {
        Error::Msg(m) => Error::Msg(scrub(&m)),
        Error::Io(e) => Error::Msg(scrub(&e.to_string())),
        e => e,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn addresses_are_taken_out() {
        let e = without_address(Error::msg("dial http://user:SECRET@127.0.0.1:1/live/U/P/1.ts?key=K: refused"));
        let m = e.to_string();
        for w in ["SECRET", "/live/", "key=K", "127.0.0.1"] {
            assert!(!m.contains(w), "{w} in {m}");
        }
        assert!(m.contains("refused"));
    }
}
