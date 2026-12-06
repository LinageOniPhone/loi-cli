use std::collections::BTreeSet;
use std::fs;
use std::io;
use std::path::{Component, Path};
use std::process::{Command, ExitStatus};

use loi_core::AppleBoard;
use serde::Deserialize;
use thiserror::Error;

use crate::bundle::{BundledBlob, FirmwareBundleManifest, sha256_file, write_manifest};
use crate::subsystems::classify_relative_path;

#[derive(Debug, Error)]
pub enum OrchardFirmwareError {
    #[error("firmware I/O at {path}: {source}")]
    Io { path: String, source: io::Error },
    #[error("invalid Orchard firmware recipe: {0}")]
    Json(#[from] serde_json::Error),
    #[error("invalid Orchard firmware recipe: {0}")]
    Recipe(String),
    #[error("Orchard firmware build exited with {0}; check the Orchard command output")]
    Build(ExitStatus),
    #[error("firmware SHA-256 mismatch for {path}: expected {expected}, got {actual}")]
    Digest {
        path: String,
        expected: String,
        actual: String,
    },
}

#[derive(Deserialize)]
struct Recipe {
    schema: u32,
    device: String,
    ipsw: Restore,
    outputs: Vec<Output>,
}

#[derive(Deserialize)]
struct Restore {
    build: String,
    version: String,
}

#[derive(Deserialize)]
struct Output {
    destination: String,
    sha256: Option<String>,
    pending: Option<String>,
}

fn at(path: &Path) -> impl FnOnce(io::Error) -> OrchardFirmwareError + '_ {
    |source| OrchardFirmwareError::Io {
        path: path.display().to_string(),
        source,
    }
}

impl Recipe {
    fn validate(&self, board: &AppleBoard) -> Result<(), OrchardFirmwareError> {
        if self.schema != 2
            || self.device != board.product_type
            || self.ipsw.build != board.latest_verified_ipsw_build
            || self.ipsw.version != board.latest_verified_ipsw_version
        {
            return Err(OrchardFirmwareError::Recipe(format!(
                "expected schema 2, {} and iOS {} ({})",
                board.product_type,
                board.latest_verified_ipsw_version,
                board.latest_verified_ipsw_build
            )));
        }
        let mut paths = BTreeSet::new();
        for output in &self.outputs {
            let path = Path::new(&output.destination);
            let valid_path = output.destination.starts_with("lib/firmware/")
                && !output.destination.contains(['\\', '\0'])
                && output
                    .destination
                    .split('/')
                    .all(|part| !matches!(part, "" | "." | ".."))
                && path
                    .components()
                    .all(|part| matches!(part, Component::Normal(_)));
            let valid_digest = match (&output.sha256, &output.pending) {
                (Some(hash), None) => {
                    hash.len() == 64 && hash.bytes().all(|b| b.is_ascii_hexdigit())
                }
                (None, Some(reason)) => !reason.is_empty(),
                _ => false,
            };
            if !valid_path || !valid_digest || !paths.insert(path) {
                return Err(OrchardFirmwareError::Recipe(format!(
                    "expected a unique firmware path with a SHA-256 or pending reason: {}",
                    output.destination
                )));
            }
        }
        if !self.outputs.iter().any(|output| output.sha256.is_some()) {
            return Err(OrchardFirmwareError::Recipe("no pinned outputs".into()));
        }
        Ok(())
    }
}

/// The checkout's launcher: the `orchard` program on PATH, run with this checkout's recipes and board data.
const LAUNCHER: &str = "bin/orchard";

/// An `orchard` invocation that uses `checkout`'s recipes and board data
/// (firmware recipes, RAM payload builds, boot and device transport).
pub fn orchard_command(checkout: &Path) -> Command {
    let mut cmd = Command::new(checkout.join(LAUNCHER));
    cmd.env("ORCHARD_DATA", checkout);
    cmd
}

/// Use the selected Orchard checkout's recipe and verify each installed output.
/// Pass an existing Orchard `fw build` output root to stage offline.
pub fn prepare_orchard_firmware(
    checkout: &Path,
    board: &AppleBoard,
    output: &Path,
    prepared: Option<&Path>,
) -> Result<FirmwareBundleManifest, OrchardFirmwareError> {
    let checkout = checkout.canonicalize().map_err(at(checkout))?;
    let recipe_file = checkout
        .join("devices")
        .join(board.board_id)
        .join("firmware.json");
    let recipe: Recipe =
        serde_json::from_slice(&fs::read(&recipe_file).map_err(at(&recipe_file))?)?;
    recipe.validate(board)?;

    if output.symlink_metadata().is_ok() {
        return Err(at(output)(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "choose a new bundle directory",
        )));
    }
    let parent = output
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    fs::create_dir_all(parent).map_err(at(parent))?;
    let work = tempfile::Builder::new()
        .prefix(".loi-firmware-")
        .tempdir_in(parent)
        .map_err(at(parent))?;
    let built = work.path().join("orchard");
    let source = match prepared {
        Some(path) => path.canonicalize().map_err(at(path))?,
        None => {
            fs::create_dir(&built).map_err(at(&built))?;
            let built = built.canonicalize().map_err(at(&built))?;
            let launcher = checkout.join(LAUNCHER);
            let result = orchard_command(&checkout)
                .args([
                    "fw",
                    "build",
                    board.board_id,
                    "--type",
                    "peripheral",
                    "--out",
                ])
                .arg(&built)
                .status()
                .map_err(at(&launcher))?;
            if !result.success() {
                return Err(OrchardFirmwareError::Build(result));
            }
            built
        }
    };

    let stage = work.path().join("bundle");
    let mut blobs = Vec::new();
    for entry in &recipe.outputs {
        let Some(expected) = entry.sha256.as_deref() else {
            continue;
        };
        let input = source.join(&entry.destination);
        let resolved = input.canonicalize().map_err(at(&input))?;
        if !resolved.starts_with(&source) || !resolved.is_file() {
            return Err(at(&input)(io::Error::new(
                io::ErrorKind::InvalidData,
                "firmware must be a file inside the Orchard output",
            )));
        }
        let relative = entry
            .destination
            .strip_prefix("lib/")
            .expect("validated firmware path");
        let vendor_path = format!("vendor/{relative}");
        let target = stage.join(&vendor_path);
        let target_dir = target.parent().expect("firmware files have a parent");
        fs::create_dir_all(target_dir).map_err(at(target_dir))?;
        fs::copy(&resolved, &target).map_err(at(&target))?;
        let (bytes, actual) = sha256_file(&target).map_err(at(&target))?;
        if !expected.eq_ignore_ascii_case(&actual) {
            return Err(OrchardFirmwareError::Digest {
                path: entry.destination.clone(),
                expected: expected.into(),
                actual,
            });
        }
        let subsystem = classify_relative_path(relative).ok_or_else(|| {
            OrchardFirmwareError::Recipe(format!("unknown firmware subsystem for {relative}"))
        })?;
        blobs.push(BundledBlob {
            subsystem,
            source_relative: entry.destination.clone(),
            vendor_path: format!("/{vendor_path}"),
            android_hal: subsystem.android_hal_target().into(),
            bytes,
            sha256: actual,
        });
    }
    let manifest = write_manifest(&stage, board, blobs).map_err(at(&stage))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&stage, fs::Permissions::from_mode(0o700)).map_err(at(&stage))?;
    }
    fs::rename(&stage, output).map_err(at(output))?;
    Ok(manifest)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn stages_verified_recipe_and_rejects_tampered_output_without_publishing() {
        let work = tempfile::tempdir().unwrap();
        let root = work.path();
        let board = AppleBoard::lookup("d221").unwrap();
        let recipe_dir = root.join("devices/d221");
        let built = root.join("built");
        let destination = "lib/firmware/brcm/BCM.apple,d221-USI.hcd";
        let source = built.join(destination);
        fs::create_dir_all(source.parent().unwrap()).unwrap();
        fs::create_dir_all(&recipe_dir).unwrap();
        fs::write(&source, b"test patchram").unwrap();
        let (_, sha256) = sha256_file(&source).unwrap();
        fs::write(
            recipe_dir.join("firmware.json"),
            json!({
                "schema": 2,
                "device": board.product_type,
                "ipsw": {"build": board.latest_verified_ipsw_build, "version": board.latest_verified_ipsw_version},
                "outputs": [
                    {"destination": destination, "sha256": sha256},
                    {"destination": "lib/firmware/apple/pending.bin", "pending": "unmeasured"}
                ]
            }).to_string(),
        ).unwrap();
        let output = root.join("bundle");
        let manifest = prepare_orchard_firmware(root, &board, &output, Some(&built)).unwrap();
        assert_eq!(manifest.blobs.len(), 1);
        assert_eq!(manifest.blobs[0].sha256, sha256);
        assert_eq!(
            fs::read(output.join("vendor/firmware/brcm/BCM.apple,d221-USI.hcd")).unwrap(),
            b"test patchram"
        );
        fs::write(source, b"unexpected bytes").unwrap();
        let failed = root.join("failed");
        assert!(matches!(
            prepare_orchard_firmware(root, &board, &failed, Some(&built)),
            Err(OrchardFirmwareError::Digest { .. })
        ));
        assert!(!failed.exists());
    }
}
