use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::Path;

use loi_core::AppleBoard;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use walkdir::WalkDir;

use crate::subsystems::{FirmwareSubsystem, classify_relative_path, linux_firmware_filename};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BundledBlob {
    pub subsystem: FirmwareSubsystem,
    pub source_relative: String,
    pub vendor_path: String,
    pub android_hal: String,
    pub bytes: u64,
    pub sha256: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FirmwareBundleManifest {
    pub schema: u32,
    pub board_id: String,
    pub product_type: String,
    pub private_only: bool,
    pub subsystem_counts: BTreeMap<String, usize>,
    pub blobs: Vec<BundledBlob>,
}

pub(crate) fn sha256_file(path: &Path) -> io::Result<(u64, String)> {
    let mut hasher = Sha256::new();
    let bytes = io::copy(&mut fs::File::open(path)?, &mut hasher)?;
    Ok((bytes, hex::encode(hasher.finalize())))
}

pub(crate) fn write_manifest(
    output: &Path,
    board: &AppleBoard,
    blobs: Vec<BundledBlob>,
) -> io::Result<FirmwareBundleManifest> {
    let mut subsystem_counts = BTreeMap::new();
    for blob in &blobs {
        let key = format!("{:?}", blob.subsystem).to_ascii_lowercase();
        *subsystem_counts.entry(key).or_insert(0) += 1;
    }
    let manifest = FirmwareBundleManifest {
        schema: 1,
        board_id: board.board_id.into(),
        product_type: board.product_type.into(),
        private_only: true,
        subsystem_counts,
        blobs,
    };
    let manifest_toml = toml::to_string_pretty(&manifest).map_err(io::Error::other)?;
    fs::write(output.join("firmware-manifest.toml"), manifest_toml)?;
    Ok(manifest)
}

/// Scans an IPSW extraction directory with `walkdir`, classifies hardware firmware blobs across
/// Apple A11 subsystems, maps Orchard-verified Linux firmware filenames (e.g.
/// `brcmfmac4357-pcie.apple,hercules*`), copies them into `<output_dir>/vendor/firmware/...`,
/// and writes `<output_dir>/firmware-manifest.toml`.
pub fn build_vendor_firmware_bundle(
    extracted_dir: &Path,
    board: &AppleBoard,
    output_dir: &Path,
) -> io::Result<FirmwareBundleManifest> {
    fs::create_dir_all(output_dir)?;

    let mut blobs = Vec::new();

    for entry in WalkDir::new(extracted_dir).sort_by_file_name() {
        let entry = entry.map_err(io::Error::other)?;
        if !entry.file_type().is_file() {
            continue;
        }
        let file = entry.path();
        let rel = file
            .strip_prefix(extracted_dir)
            .unwrap_or(file)
            .to_string_lossy()
            .replace('\\', "/");

        let Some(subsystem) = classify_relative_path(&rel) else {
            continue;
        };

        let raw_name = file
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| "blob.bin".into());
        let target_name = linux_firmware_filename(&raw_name);
        let vendor_rel = format!(
            "vendor/firmware/{}/{}",
            subsystem.vendor_subdir(),
            target_name
        );
        let dest = output_dir.join(&vendor_rel);
        if let Some(parent) = dest.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::copy(file, &dest)?;
        let (bytes, sha256) = sha256_file(&dest)?;

        blobs.push(BundledBlob {
            subsystem,
            source_relative: rel,
            vendor_path: format!("/{vendor_rel}"),
            android_hal: subsystem.android_hal_target().into(),
            bytes,
            sha256,
        });
    }

    write_manifest(output_dir, board, blobs)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn stages_extracted_ipsw_blobs_with_orchard_linux_names() {
        let base = tempdir().unwrap();
        let extracted = base.path().join("extracted");
        let output = base.path().join("bundle");

        fs::create_dir_all(
            extracted.join(
                "System/Library/DriverExtensions/com.apple.DriverKit-AppleBCMWLAN.dext/Firmware/C-4357__s-B1",
            ),
        )
        .unwrap();
        fs::create_dir_all(extracted.join("Firmware/AOP")).unwrap();
        fs::create_dir_all(extracted.join("usr/share/firmware/haptics")).unwrap();

        fs::write(
            extracted.join("System/Library/DriverExtensions/com.apple.DriverKit-AppleBCMWLAN.dext/Firmware/C-4357__s-B1/herculesk.trx"),
            b"wifi-blob",
        )
        .unwrap();
        fs::write(
            extracted.join("Firmware/AOP/aopfw-iphone10baop.im4p"),
            b"aop-blob",
        )
        .unwrap();
        fs::write(
            extracted.join("usr/share/firmware/haptics/taptic_d221.bin"),
            b"haptics-blob",
        )
        .unwrap();

        let board = AppleBoard::lookup("d221").unwrap();
        let manifest = build_vendor_firmware_bundle(&extracted, &board, &output).unwrap();

        assert_eq!(manifest.blobs.len(), 3);
        assert!(output.join("firmware-manifest.toml").is_file());
        assert!(
            output
                .join("vendor/firmware/brcm/brcmfmac4357-pcie.apple,herculesk.bin")
                .is_file()
        );
        assert!(
            output
                .join("vendor/firmware/apple/aopfw-iphone10baop.im4p")
                .is_file()
        );
        assert!(
            output
                .join("vendor/firmware/apple/haptics/taptic_d221.bin")
                .is_file()
        );
    }
}
