pub mod ramdisk;

use std::path::Path;
use std::process::Command;

use loi_core::AppleBoard;
use serde::{Deserialize, Serialize};
use thiserror::Error;

/// USB Ethernet addresses matching OrchardLinux recovery & installed system.
pub const DEVICE_USB_IP: &str = "172.16.42.1";
pub const HOST_USB_IP: &str = "172.16.42.2";

/// PongoOS USB identifiers (matching Project Sandcastle `loader/load-linux.c` and checkra1n/palera1n).
pub const PONGO_USB_VID: u16 = 0x05AC;
pub const PONGO_USB_PID: u16 = 0x4141;
pub const PONGO_BULK_EP_OUT: u8 = 0x02;
pub const PONGO_CMD_FDT: &str = "fdt\n";
pub const PONGO_CMD_BOOTL: &str = "bootl\n";

/// OrchardLinux/m1n1 CDC-ACM USB proxy identifiers & boot manager opcodes (`docs/boot-contract.md`).
pub const M1N1_PROXY_USB_VID: u16 = 0x1209;
pub const M1N1_PROXY_USB_PID: u16 = 0x316D;
pub const M1N1_OP_MAIN_STORAGE_INIT: u32 = 0x0F08;
pub const M1N1_OP_MAIN_STORAGE_SHUTDOWN: u32 = 0x0F09;
pub const M1N1_OP_BOOT_ENTRIES: u32 = 0x1500;
pub const M1N1_OP_BOOT_ENTRIES_FREE: u32 = 0x1501;
pub const M1N1_OP_BOOT_START: u32 = 0x1502;
pub const M1N1_AUTOBOOT_VAR: &str = "autoboot=1";

#[derive(Debug, Error)]
pub enum BootError {
    #[error("required boot host tool '{0}' not found in PATH")]
    ToolNotFound(String),
    #[error("boot step '{stage}' failed with exit code {status}")]
    StageFailed { stage: String, status: i32 },
    #[error("I/O error during boot stage '{stage}': {source}")]
    Io {
        stage: String,
        #[source]
        source: std::io::Error,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BootStage {
    pub stage: String,
    pub program: String,
    pub args: Vec<String>,
    pub description: String,
}

impl BootStage {
    pub fn command_line(&self) -> String {
        let mut out = vec![self.program.clone()];
        out.extend(self.args.iter().cloned());
        out.join(" ")
    }
}

#[derive(Debug, Clone)]
pub struct BootTransportConfig {
    pub palera1n_bin: String,
    pub m1n1_loader_bin: String,
    pub ssh_bin: String,
    pub dry_run: bool,
}

impl Default for BootTransportConfig {
    fn default() -> Self {
        Self {
            palera1n_bin: "palera1n".into(),
            m1n1_loader_bin: "python3".into(),
            ssh_bin: "ssh".into(),
            dry_run: false,
        }
    }
}

fn dfu_pongo_stage(cfg: &BootTransportConfig, board: &AppleBoard, pongo_bin: &Path) -> BootStage {
    BootStage {
        stage: "dfu-checkm8-pongo".into(),
        program: cfg.palera1n_bin.clone(),
        args: vec![
            "--pongo-shell".into(),
            "--override-pongo".into(),
            pongo_bin.display().to_string(),
        ],
        description: format!(
            "Exploit DFU (CPID:{:04X} BDID:{:02X}) via checkm8 and enter PongoOS ({:04x}:{:04x}) on {}",
            board.cpid, board.bdid, PONGO_USB_VID, PONGO_USB_PID, board.marketing_name
        ),
    }
}

/// Plans the tethered `checkm8 -> PongoOS -> m1n1 (autoboot=1)` chain compatible with Orchard's
/// BLS boot contract (`XBOOTLDR` `/loader/entries/*.conf` and `/loader/loader.conf`).
pub fn plan_tethered_launch(
    cfg: &BootTransportConfig,
    board: &AppleBoard,
    pongo_bin: &Path,
    m1n1_bin: &Path,
) -> Vec<BootStage> {
    vec![
        dfu_pongo_stage(cfg, board, pongo_bin),
        BootStage {
            stage: "pongo-chainload-m1n1".into(),
            program: cfg.m1n1_loader_bin.clone(),
            args: vec![
                "-m".into(),
                "m1n1.proxyclient.tools.chainload".into(),
                m1n1_bin.display().to_string(),
            ],
            description: format!(
                "Chainload Orchard m1n1 ({M1N1_AUTOBOOT_VAR}) — reads XBOOTLDR /loader/entries and boots {} (proxy {:04x}:{:04x})",
                board.dtb_name, M1N1_PROXY_USB_VID, M1N1_PROXY_USB_PID
            ),
        },
    ]
}

/// Plans RAM-only Linux recovery boot + USB SSH session for safe installation.
pub fn plan_recovery_boot(
    cfg: &BootTransportConfig,
    board: &AppleBoard,
    pongo_bin: &Path,
    recovery_bin: &Path,
) -> Vec<BootStage> {
    vec![
        dfu_pongo_stage(cfg, board, pongo_bin),
        BootStage {
            stage: "pongo-boot-recovery-ram".into(),
            program: cfg.m1n1_loader_bin.clone(),
            args: vec![
                "-m".into(),
                "m1n1.proxyclient.tools.linux".into(),
                recovery_bin.display().to_string(),
            ],
            description:
                "Boot RAM-only recovery kernel + loi-agent (internal NVMe stays read-only)".into(),
        },
        BootStage {
            stage: "usb-ssh-verify".into(),
            program: cfg.ssh_bin.clone(),
            args: vec![
                "-o".into(),
                "BatchMode=yes".into(),
                "-o".into(),
                "ConnectTimeout=10".into(),
                format!("root@{DEVICE_USB_IP}"),
                "loi-agent status".into(),
            ],
            description: format!(
                "Connect over USB Ethernet ({HOST_USB_IP} -> {DEVICE_USB_IP}) and verify loi-agent"
            ),
        },
    ]
}

pub fn execute_stages(cfg: &BootTransportConfig, stages: &[BootStage]) -> Result<(), BootError> {
    if cfg.dry_run {
        return Ok(());
    }
    for stage in stages {
        let status = Command::new(&stage.program)
            .args(&stage.args)
            .status()
            .map_err(|source| {
                if source.kind() == std::io::ErrorKind::NotFound {
                    BootError::ToolNotFound(stage.program.clone())
                } else {
                    BootError::Io {
                        stage: stage.stage.clone(),
                        source,
                    }
                }
            })?;
        if !status.success() {
            return Err(BootError::StageFailed {
                stage: stage.stage.clone(),
                status: status.code().unwrap_or(-1),
            });
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plans_launch_and_recovery_chains() {
        let board = AppleBoard::lookup("d22").unwrap();
        let cfg = BootTransportConfig {
            dry_run: true,
            ..Default::default()
        };
        let launch =
            plan_tethered_launch(&cfg, &board, Path::new("pongo.bin"), Path::new("m1n1.bin"));
        assert_eq!(launch.len(), 2);
        assert!(launch[0].description.contains("8015"));
        assert!(launch[1].description.contains(M1N1_AUTOBOOT_VAR));
        assert!(execute_stages(&cfg, &launch).is_ok());

        let rec = plan_recovery_boot(
            &cfg,
            &board,
            Path::new("pongo.bin"),
            Path::new("recovery.bin"),
        );
        assert_eq!(rec.len(), 3);
        assert!(rec[2].command_line().contains(DEVICE_USB_IP));
    }
}
