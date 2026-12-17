// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 WittyWilla and contributors

//! The one TLS provider: `ring`, so the program builds on Windows with no C toolchain.

use std::sync::Once;

/// Makes `ring` the process's TLS provider. Safe to call as often as wanted; every HTTP client of this crate calls it first.
pub fn install() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        // Another provider already installed by the program is fine: it keeps its own.
        #[allow(deprecated)]
        let provider = rustls::crypto::ring::default_provider();
        let _ = provider.install_default();
    });
}
