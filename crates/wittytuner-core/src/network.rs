// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 WittyWilla and contributors

//! TODO: port of network (stub).

use crate::error::{Error, Result};
use crate::tuner::{Driver, Env, Found};

/// The drivers this module registers.
pub fn drivers() -> Vec<Driver> {
    Vec::new()
}

/// Looks for devices of this kind.
pub async fn discover(_env: Env) -> Vec<Found> {
    Vec::new()
}

/// Turns what someone typed into `http://host[:port]` (or https).
pub fn device_base(addr: &str) -> Result<String> {
    let mut addr = addr.trim().trim_end_matches('/').to_string();
    if addr.is_empty() {
        return Err(Error::msg("fill in the device's address"));
    }
    if !addr.contains("://") {
        addr = format!("http://{addr}");
    }
    match url::Url::parse(&addr) {
        Ok(u) if u.host_str().is_some() && matches!(u.scheme(), "http" | "https") => {
            let host = u.host_str().unwrap_or_default();
            let port = u.port().map(|p| format!(":{p}")).unwrap_or_default();
            Ok(format!("{}://{host}{port}", u.scheme()))
        }
        _ => Err(Error::msg("that is not a device address")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn device_base_cases() {
        for (i, want) in
            [("192.168.1.5", "http://192.168.1.5"), ("http://box:5004/", "http://box:5004"), ("https://x.test/a/b", "https://x.test")]
        {
            assert_eq!(device_base(i).unwrap(), want, "{i}");
        }
        assert!(device_base("ftp://x").is_err());
        assert!(device_base("").is_err());
    }
}
