//! Copyright (c) 2026 ETHLias. Licensed under GPL-3.0-only (see LICENSE).
//!
//! BitScanRepair core library: hashing, manifests, mirrored pools,
//! hash check & repair, bit refresh and live monitoring.

/// Release version, from the VERSION file: "VYYYY-MM-DD-NN".
pub const VERSION: &str = env!("BSR_VERSION");

pub mod edition;
pub mod fsutil;
pub mod hashcache;
pub mod hashing;
pub mod icon;
pub mod jobs;
pub mod layout;
pub mod manifest;
pub mod pool;
pub mod registry;
pub mod smart;
pub mod watch;

/// Pro edition features (proprietary; see src/pro/LICENSE).
#[cfg(feature = "pro")]
pub mod pro;
