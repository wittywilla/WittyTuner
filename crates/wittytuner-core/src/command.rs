// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 WittyWilla and contributors

//! TODO: port of command (stub).

use crate::tuner::{Driver, Env, Found};

/// The drivers this module registers.
pub fn drivers() -> Vec<Driver> {
    Vec::new()
}

/// Looks for devices of this kind.
pub async fn discover(_env: Env) -> Vec<Found> {
    Vec::new()
}
