use std::fs;
use std::path::PathBuf;

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use loi_core::{DiskSnapshot, PartitionPlan};
use serde::Serialize;

#[derive(Debug, Parser)]
#[command(
    name = "loi-agent",
    version,
    about = "Minimal RAM-recovery agent running on the iPhone X during LineageOS 24 installation"
)]
struct AgentCli {
    #[command(subcommand)]
    command: AgentCommand,
}

#[derive(Debug, Subcommand)]
enum AgentCommand {
    /// Emit machine-readable recovery identity and read-only storage state
    Status,
    /// Verify a host-computed partition plan against a current disk snapshot before any write
    VerifyPlan {
        #[arg(long)]
        plan: PathBuf,
        #[arg(long)]
        disk: PathBuf,
    },
}

#[derive(Debug, Serialize)]
struct AgentStatus {
    agent: &'static str,
    version: &'static str,
    protocol: u32,
    storage_mode: &'static str,
    arch: &'static str,
}

fn main() -> Result<()> {
    let cli = AgentCli::parse();
    match cli.command {
        AgentCommand::Status => {
            let status = AgentStatus {
                agent: "loi-agent",
                version: env!("CARGO_PKG_VERSION"),
                protocol: 1,
                storage_mode: "read-only-until-verified-plan",
                arch: std::env::consts::ARCH,
            };
            println!("{}", serde_json::to_string(&status)?);
        }
        AgentCommand::VerifyPlan { plan, disk } => {
            let plan_data: PartitionPlan = serde_json::from_str(
                &fs::read_to_string(&plan)
                    .with_context(|| format!("failed to read plan {}", plan.display()))?,
            )?;
            let disk_data: DiskSnapshot =
                serde_json::from_str(&fs::read_to_string(&disk).with_context(|| {
                    format!("failed to read disk snapshot {}", disk.display())
                })?)?;

            plan_data.verify_against(&disk_data)?;
            println!(
                "{}",
                serde_json::json!({
                    "event": "plan_verified",
                    "device": plan_data.device_path,
                    "partitions": plan_data.actions.len(),
                })
            );
        }
    }
    Ok(())
}
