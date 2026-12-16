// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 WittyWilla and contributors

//! The one error type of the crate. Most of what goes wrong is shown to a person as words, so most errors
//! are messages; the few the host acts on (busy, encrypted) have their own variants.

use std::fmt;

/// What every fallible call here returns.
pub type Result<T> = std::result::Result<T, Error>;

/// What went wrong.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// Every tuner of the source is in use.
    #[error("all of this device's tuners are in use")]
    Busy,
    /// A channel was refused because it is encrypted or copy protected. It is never decrypted.
    #[error("{0}")]
    Encrypted(EncryptedError),
    /// The stream's guard saw a scrambled transport stream and stopped it.
    #[error("the stream is scrambled")]
    Scrambled,
    /// Anything else, as words for a person.
    #[error("{0}")]
    Msg(String),
    /// An I/O failure.
    #[error("{0}")]
    Io(#[from] std::io::Error),
}

impl Error {
    /// An error made of a message.
    pub fn msg(m: impl fmt::Display) -> Self {
        Error::Msg(m.to_string())
    }
}

impl From<String> for Error {
    fn from(s: String) -> Self {
        Error::Msg(s)
    }
}
impl From<&str> for Error {
    fn from(s: &str) -> Self {
        Error::Msg(s.to_string())
    }
}
impl From<reqwest::Error> for Error {
    fn from(e: reqwest::Error) -> Self {
        // The address is never part of the words: it can hold a login.
        Error::Msg(e.without_url().to_string())
    }
}

/// A channel was refused because it is encrypted or copy protected.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EncryptedError {
    /// The channel's name ("" = "This channel").
    pub channel: String,
    /// Why it is thought to be encrypted.
    pub why: String,
}

/// What every client shows for an encrypted channel, so that nobody takes it for a fault in their setup.
pub const ENCRYPTED_LABEL: &str = "Encrypted: can't be played here";
const ENCRYPTED_BECAUSE: &str = "The broadcaster protects this channel";
const ENCRYPTED_POLICY: &str = "WittyMediaServer does not decrypt or bypass protected broadcasts, so it can't be played or recorded. Nothing is wrong with your setup.";
/// The same in one line, for lists.
pub const ENCRYPTED_EXPLAIN: &str = "The broadcaster protects this channel. WittyMediaServer does not decrypt or bypass protected broadcasts, so it can't be played or recorded. Nothing is wrong with your setup.";

impl fmt::Display for EncryptedError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let name = if self.channel.is_empty() { "This channel" } else { &self.channel };
        write!(f, "{name}: {ENCRYPTED_LABEL}. {ENCRYPTED_BECAUSE} ({}). {ENCRYPTED_POLICY}", self.why)
    }
}

/// Whether `err` means a channel was refused for encryption.
pub fn is_encrypted(err: &Error) -> bool {
    matches!(err, Error::Encrypted(_) | Error::Scrambled)
}

/// Why a stream stopped by the guard was refused.
pub const SCRAMBLED_REASON: &str = "the signal itself is scrambled";

/// Turns a stream that a guard stopped into words for a person.
pub fn refusal_message(name: &str, err: Error) -> Error {
    match err {
        Error::Scrambled => Error::Encrypted(EncryptedError { channel: name.to_string(), why: SCRAMBLED_REASON.to_string() }),
        e => e,
    }
}
