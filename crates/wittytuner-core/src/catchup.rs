// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 WittyWilla and contributors

//! TODO: port of catchup (stub).

use std::collections::HashMap;

/// TEMPORARY (F2): replaced by the real catch-up port; keeps the same signature.
pub fn m3u_catchup(_attrs: &HashMap<String, String>, _header: &HashMap<String, String>) -> (String, i64, String) {
    (String::new(), 0, String::new())
}

/// TEMPORARY (F2): replaced by the real catch-up port; keeps the same signature.
pub fn archive_url(_ch: &crate::tuner::Channel, _now: jiff::Timestamp) -> crate::error::Result<String> {
    Err(crate::error::Error::msg("catch-up is not ported yet"))
}
