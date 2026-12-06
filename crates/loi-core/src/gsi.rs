use std::fs::File;
use std::io::{self, Read};
use std::path::Path;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use thiserror::Error;

pub const ANDROID_SPARSE_MAGIC: u32 = 0xED26_FF3A;
pub const EROFS_SUPER_MAGIC_V1: u32 = 0xE0F5_E1E2;
pub const EXT_SUPER_MAGIC: u16 = 0xEF53;
const XZ_MAGIC: [u8; 6] = [0xFD, b'7', b'z', b'X', b'Z', 0x00];
const ZSTD_MAGIC: [u8; 4] = [0x28, 0xB5, 0x2F, 0xFD];
const ZIP_MAGIC: [u8; 4] = [b'P', b'K', 0x03, 0x04];

#[derive(Debug, Error)]
pub enum GsiError {
    #[error("I/O error reading GSI image: {0}")]
    Io(#[from] io::Error),
    #[error("GSI image is empty")]
    EmptyImage,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum GsiFormat {
    AndroidSparse,
    RawErofs,
    RawExt4,
    CompressedXz,
    CompressedZstd,
    /// Zip archive (e.g. Google's GSI downloads) holding `system.img`.
    Zip,
    UnknownRaw,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SparseHeader {
    pub major_version: u16,
    pub minor_version: u16,
    pub block_size: u32,
    pub total_blocks: u32,
    pub total_chunks: u32,
    pub expanded_bytes: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GsiReport {
    pub path: String,
    pub file_bytes: u64,
    pub sha256: String,
    pub format: GsiFormat,
    pub sparse_header: Option<SparseHeader>,
    pub estimated_raw_bytes: Option<u64>,
    pub lineage_24_notes: Vec<String>,
}

pub fn parse_sparse_header(buf: &[u8]) -> Option<SparseHeader> {
    if buf.len() < 28 {
        return None;
    }
    let magic = u32::from_le_bytes(buf[0..4].try_into().ok()?);
    if magic != ANDROID_SPARSE_MAGIC {
        return None;
    }
    let major_version = u16::from_le_bytes(buf[4..6].try_into().ok()?);
    let minor_version = u16::from_le_bytes(buf[6..8].try_into().ok()?);
    let block_size = u32::from_le_bytes(buf[12..16].try_into().ok()?);
    let total_blocks = u32::from_le_bytes(buf[16..20].try_into().ok()?);
    let total_chunks = u32::from_le_bytes(buf[20..24].try_into().ok()?);
    let expanded_bytes = u64::from(block_size).checked_mul(u64::from(total_blocks))?;
    Some(SparseHeader {
        major_version,
        minor_version,
        block_size,
        total_blocks,
        total_chunks,
        expanded_bytes,
    })
}

pub fn detect_format(header: &[u8]) -> (GsiFormat, Option<SparseHeader>) {
    if let Some(sparse) = parse_sparse_header(header) {
        return (GsiFormat::AndroidSparse, Some(sparse));
    }
    if header.len() >= XZ_MAGIC.len() && header[..XZ_MAGIC.len()] == XZ_MAGIC {
        return (GsiFormat::CompressedXz, None);
    }
    if header.starts_with(&ZSTD_MAGIC) {
        return (GsiFormat::CompressedZstd, None);
    }
    if header.starts_with(&ZIP_MAGIC) {
        return (GsiFormat::Zip, None);
    }
    if header.len() >= 1028 {
        let erofs_magic =
            u32::from_le_bytes([header[1024], header[1025], header[1026], header[1027]]);
        if erofs_magic == EROFS_SUPER_MAGIC_V1 {
            return (GsiFormat::RawErofs, None);
        }
    }
    if header.len() >= 1082 {
        let ext_magic = u16::from_le_bytes([header[1080], header[1081]]);
        if ext_magic == EXT_SUPER_MAGIC {
            return (GsiFormat::RawExt4, None);
        }
    }
    (GsiFormat::UnknownRaw, None)
}

pub fn inspect_gsi(path: &Path) -> Result<GsiReport, GsiError> {
    let mut file = File::open(path)?;
    let metadata = file.metadata()?;
    let file_bytes = metadata.len();
    if file_bytes == 0 {
        return Err(GsiError::EmptyImage);
    }

    let mut header = vec![0u8; 4096.min(file_bytes as usize)];
    file.read_exact(&mut header)?;

    let mut hasher = Sha256::new();
    hasher.update(&header);
    let mut buf = vec![0u8; 1024 * 1024];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    let sha256 = hex::encode(hasher.finalize());

    let (format, sparse_header) = detect_format(&header);
    let estimated_raw_bytes = match (&format, &sparse_header) {
        (GsiFormat::AndroidSparse, Some(hdr)) => Some(hdr.expanded_bytes),
        (GsiFormat::RawErofs | GsiFormat::RawExt4 | GsiFormat::UnknownRaw, _) => Some(file_bytes),
        (GsiFormat::AndroidSparse, None)
        | (GsiFormat::CompressedXz | GsiFormat::CompressedZstd | GsiFormat::Zip, _) => None,
    };

    let mut notes = Vec::new();
    match format {
        GsiFormat::AndroidSparse => {
            notes.push("Android sparse image detected; loi will unsparse while streaming to the system partition.".into());
        }
        GsiFormat::RawErofs => {
            notes.push("EROFS filesystem detected (standard for LineageOS 24 / Android 17 GSIs); requires CONFIG_EROFS_FS=y in loi-kernel-apple.".into());
        }
        GsiFormat::RawExt4 => {
            notes.push("Raw ext4 system image detected; directly writable to the Android system partition.".into());
        }
        GsiFormat::CompressedXz | GsiFormat::CompressedZstd | GsiFormat::Zip => {
            notes.push(
                "Compressed GSI detected; `loi build --gsi` unpacks it to a raw system image."
                    .into(),
            );
        }
        GsiFormat::UnknownRaw => {
            notes.push("Unrecognized filesystem header; verify this is an ARM64 AB/system-as-root LineageOS 24 GSI.".into());
        }
    }
    notes.push("The Apple A11 kernel uses 16 KiB pages, so only Android 15+ arm64 GSIs can boot; the GSI's Android version must be at least the vendor image's (LineageOS 24 = Android 17).".into());

    Ok(GsiReport {
        path: path.display().to_string(),
        file_bytes,
        sha256,
        format,
        sparse_header,
        estimated_raw_bytes,
        lineage_24_notes: notes,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_android_sparse_header() {
        let mut hdr = vec![0u8; 64];
        hdr[0..4].copy_from_slice(&ANDROID_SPARSE_MAGIC.to_le_bytes());
        hdr[4..6].copy_from_slice(&1u16.to_le_bytes());
        hdr[6..8].copy_from_slice(&0u16.to_le_bytes());
        hdr[12..16].copy_from_slice(&4096u32.to_le_bytes());
        hdr[16..20].copy_from_slice(&1024u32.to_le_bytes());
        hdr[20..24].copy_from_slice(&8u32.to_le_bytes());

        let (fmt, parsed) = detect_format(&hdr);
        assert_eq!(fmt, GsiFormat::AndroidSparse);
        let parsed = parsed.unwrap();
        assert_eq!(parsed.expanded_bytes, 4 * 1024 * 1024);
        assert_eq!(parsed.total_chunks, 8);
    }

    #[test]
    fn detects_erofs_and_ext4() {
        let mut erofs = vec![0u8; 2048];
        erofs[1024..1028].copy_from_slice(&EROFS_SUPER_MAGIC_V1.to_le_bytes());
        assert_eq!(detect_format(&erofs).0, GsiFormat::RawErofs);

        let mut ext4 = vec![0u8; 2048];
        ext4[1080..1082].copy_from_slice(&EXT_SUPER_MAGIC.to_le_bytes());
        assert_eq!(detect_format(&ext4).0, GsiFormat::RawExt4);
    }
}
