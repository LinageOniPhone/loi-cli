use std::path::{Path, PathBuf};
use std::process::Command;

use loi_core::AppleBoard;
use serde::{Deserialize, Serialize};
use thiserror::Error;

#[derive(Debug, Error)]
pub enum IpswError {
    #[error(
        "blacktop/ipsw binary '{0}' not found in PATH. Install it from https://github.com/blacktop/ipsw (e.g. `brew install blacktop/tap/ipsw` or `go install github.com/blacktop/ipsw/cmd/ipsw@latest`)"
    )]
    BinaryNotFound(String),
    #[error("ipsw command failed (status {status}): {cmd}")]
    CommandFailed { cmd: String, status: i32 },
    #[error("I/O error invoking ipsw: {0}")]
    Io(#[from] std::io::Error),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IpswCommandSpec {
    pub program: String,
    pub args: Vec<String>,
    pub purpose: String,
}

impl IpswCommandSpec {
    pub fn render(&self) -> String {
        let mut parts = Vec::with_capacity(self.args.len() + 1);
        parts.push(self.program.clone());
        parts.extend(self.args.iter().cloned());
        parts.join(" ")
    }
}

#[derive(Debug, Clone)]
pub struct IpswRunner {
    pub binary: String,
    pub dry_run: bool,
}

impl Default for IpswRunner {
    fn default() -> Self {
        Self {
            binary: "ipsw".into(),
            dry_run: false,
        }
    }
}

impl IpswRunner {
    pub fn new(binary: impl Into<String>, dry_run: bool) -> Self {
        Self {
            binary: binary.into(),
            dry_run,
        }
    }

    pub fn plan_fetch_latest(&self, board: &AppleBoard, output_dir: &Path) -> IpswCommandSpec {
        IpswCommandSpec {
            program: self.binary.clone(),
            args: vec![
                "download".into(),
                "ipsw".into(),
                "--device".into(),
                board.product_type.into(),
                "--latest".into(),
                "--confirm".into(),
                "--output".into(),
                output_dir.display().to_string(),
            ],
            purpose: format!(
                "Download latest signed/archived IPSW for {} ({})",
                board.marketing_name, board.product_type
            ),
        }
    }

    pub fn plan_extract_all(
        &self,
        ipsw_path: &Path,
        board: &AppleBoard,
        output_dir: &Path,
    ) -> Vec<IpswCommandSpec> {
        let ipsw_str = ipsw_path.display().to_string();
        let out_str = output_dir.display().to_string();
        let dt_dir = output_dir.join("devicetree").display().to_string();
        let kcache_dir = output_dir.join("kernelcache").display().to_string();
        let dmg_dir = output_dir.join("rootfs-dmg").display().to_string();
        let fw_dir = output_dir.join("firmware").display().to_string();

        vec![
            IpswCommandSpec {
                program: self.binary.clone(),
                args: vec![
                    "extract".into(),
                    "--dt".into(),
                    "--output".into(),
                    dt_dir,
                    ipsw_str.clone(),
                ],
                purpose: format!(
                    "Extract {} DeviceTree ({}) for hardware register & OPP mapping",
                    board.board_id, board.devicetree_im4p
                ),
            },
            IpswCommandSpec {
                program: self.binary.clone(),
                args: vec![
                    "extract".into(),
                    "--kcache".into(),
                    "--output".into(),
                    kcache_dir,
                    ipsw_str.clone(),
                ],
                purpose: "Extract decrypted/decompressed kernelcache for KEXT symbol & GPU/ISP analysis".into(),
            },
            IpswCommandSpec {
                program: self.binary.clone(),
                args: vec![
                    "extract".into(),
                    "--pattern".into(),
                    "Firmware/".into(),
                    "--output".into(),
                    fw_dir,
                    ipsw_str.clone(),
                ],
                purpose: "Extract Firmware/ payloads (baseband/GNSS, ANS2, AOP, ISP, AVE, Z2 touch, Calliope)".into(),
            },
            IpswCommandSpec {
                program: self.binary.clone(),
                args: vec![
                    "extract".into(),
                    "--dmg".into(),
                    "fs".into(),
                    "--output".into(),
                    dmg_dir,
                    ipsw_str,
                ],
                purpose: format!(
                    "Extract rootfs DMG to harvest /usr/share/firmware (Wi-Fi, Bluetooth, Audio, Haptics) into {out_str}"
                ),
            },
        ]
    }

    pub fn plan_kext_dump(&self, kernelcache: &Path) -> IpswCommandSpec {
        IpswCommandSpec {
            program: self.binary.clone(),
            args: vec![
                "kernel".into(),
                "kexts".into(),
                kernelcache.display().to_string(),
            ],
            purpose: "List Apple A11 KEXT bundle IDs (AGX/G10 GPU, H10ISP, Audio, Haptics, Baseband) for HAL bridge porting".into(),
        }
    }

    pub fn execute(&self, spec: &IpswCommandSpec) -> Result<Option<PathBuf>, IpswError> {
        if self.dry_run {
            return Ok(None);
        }
        let resolved = which::which(&spec.program)
            .map_err(|_| IpswError::BinaryNotFound(spec.program.clone()))?;
        let status = Command::new(resolved).args(&spec.args).status()?;
        if !status.success() {
            return Err(IpswError::CommandFailed {
                cmd: spec.render(),
                status: status.code().unwrap_or(-1),
            });
        }
        Ok(None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_blacktop_ipsw_download_and_extract_commands() {
        let board = AppleBoard::lookup("d221").unwrap();
        let runner = IpswRunner::new("ipsw", true);

        let fetch = runner.plan_fetch_latest(&board, Path::new("/tmp/ipsw"));
        assert_eq!(fetch.program, "ipsw");
        assert!(fetch.args.contains(&"iPhone10,6".to_string()));
        assert!(fetch.args.contains(&"--latest".to_string()));

        let steps = runner.plan_extract_all(
            Path::new("/tmp/ipsw/iPhone10,6.ipsw"),
            &board,
            Path::new("/tmp/out"),
        );
        assert_eq!(steps.len(), 4);
        assert!(steps[0].args.contains(&"--dt".to_string()));
        assert!(steps[1].args.contains(&"--kcache".to_string()));
        assert!(steps[3].args.contains(&"--dmg".to_string()));
    }
}
