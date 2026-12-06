//! What `loi install` (host) and `loi-agent` (RAM recovery on the phone) say to
//! each other. The host runs agent subcommands with `orchard exec` and copies
//! files with `orchard push`; each subcommand prints one JSON line, typed here
//! so both sides agree on it.

use serde::{Deserialize, Serialize};

/// Agent protocol version; the host refuses an agent that reports another one.
pub const PROTOCOL: u32 = 2;
/// Directory in the recovery's RAM where the host pushes plans, chunks and boot files.
pub const STAGING_DIR: &str = "/run/loi";
/// Image bytes per pushed chunk: well inside the phone's RAM, large enough that
/// per-push overhead stays small.
pub const CHUNK_BYTES: u64 = 32 * 1024 * 1024;
/// Zeroed head of a new userdata partition. Android's fs_mgr formats a
/// `formattable` partition only when its start reads as wiped.
pub const USERDATA_WIPE_BYTES: u64 = 4 * 1024 * 1024;
/// Every write offset and length (except an image's tail) is a multiple of this.
pub const WRITE_ALIGN: u64 = 4096;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Status {
    pub agent: String,
    pub version: String,
    pub protocol: u32,
    pub arch: String,
    pub disk: Option<String>,
}

/// A partition `apply` created, as the kernel now shows it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CreatedPartition {
    pub label: String,
    pub node: String,
    pub partuuid: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Applied {
    pub partitions: Vec<CreatedPartition>,
}

/// Answer to `write` and `zero`: the range now on the partition, read back.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Written {
    pub label: String,
    pub offset: u64,
    pub bytes: u64,
    /// SHA-256 of the bytes read back from the partition.
    pub sha256: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BootFiles {
    pub node: String,
    pub files: Vec<String>,
    /// `default` line now in /loader/loader.conf, if the host asked for one.
    pub default: Option<String>,
}
