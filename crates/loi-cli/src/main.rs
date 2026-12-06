mod build;
mod lineage;

use std::fs;
use std::path::PathBuf;

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use loi_boot::{BootTransportConfig, execute_stages, plan_recovery_boot, plan_tethered_launch};
use loi_core::{
    AppleBoard, DiskSnapshot, M1n1BootEntry, PartitionPlanRequest, inspect_gsi,
    plan_android_layout, render_boot_cfg, supported_boards,
};
use loi_ipsw::{IpswRunner, build_vendor_firmware_bundle, parse_im4p, prepare_orchard_firmware};

#[derive(Debug, Parser)]
#[command(
    name = "loi",
    version,
    about = "LinageOniPhone CLI: boot and install LineageOS 24 / Android 17 GSIs on iPhone X (Apple A11)"
)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Debug, Subcommand)]
enum Commands {
    /// Build kernel, firmware and vendor trees for a loi-workspace checkout, in parallel
    Build {
        /// loi-workspace root (default: nearest loi-workspace.toml above the current directory)
        #[arg(long)]
        workspace: Option<PathBuf>,
        /// Boards to build (default: [build].boards in loi-workspace.toml)
        #[arg(long = "board")]
        boards: Vec<String>,
        /// Steps to run (default: all)
        #[arg(long = "only", value_enum)]
        steps: Vec<build::Step>,
        /// Parallel make jobs for the kernel (default: all CPUs)
        #[arg(long, short)]
        jobs: Option<usize>,
        /// Android init_boot.img (or bare ramdisk) with first-stage init; defaults to
        /// the LineageOS build's ramdisk.img. Match it to the GSI's Android version.
        #[arg(long)]
        generic_ramdisk: Option<PathBuf>,
        /// Boot this GSI (raw, sparse, .xz, .zst or .zip) instead of LineageOS's system
        #[arg(long)]
        gsi: Option<PathBuf>,
    },
    /// Show supported iPhone X variants and hardware subsystem bridge status
    Devices {
        /// Optional board filter (d22, d221, iPhone10,3, iPhone10,6)
        #[arg(long)]
        board: Option<String>,
        /// Output as JSON
        #[arg(long)]
        json: bool,
    },
    /// Download and extract iPhone X IPSW firmware/DTB/KEXTs via blacktop/ipsw
    Ipsw {
        #[command(subcommand)]
        action: IpswCommands,
    },
    /// Inspect and verify a LineageOS 24 / Android 17 ARM64 GSI image
    Gsi {
        #[command(subcommand)]
        action: GsiCommands,
    },
    /// Compute an Orchard-compatible APFS-safe GPT partition plan from a disk snapshot JSON
    Plan {
        #[arg(long)]
        disk_json: PathBuf,
        #[arg(long, default_value_t = 1024)]
        boot_mib: u64,
        #[arg(long, default_value_t = 1024)]
        vendor_mib: u64,
        #[arg(long, default_value_t = 4096)]
        system_mib: u64,
        #[arg(long, default_value_t = 6)]
        min_userdata_gib: u64,
    },
    /// Generate an Orchard BLS Type #1 boot entry (/loader/entries/*.conf) for m1n1
    BootEntry {
        #[arg(long, default_value = "d221")]
        board: String,
        #[arg(long, default_value = "4d6c1a2b-1111-2222-3333-444455556666")]
        partuuid: String,
        #[arg(long, default_value = "6.18.2-loi-a11")]
        kernel_version: String,
    },
    /// Boot RAM recovery over USB DFU to install LineageOS 24 + vendor + private IPSW firmware
    Install {
        #[arg(long, default_value = "d221")]
        board: String,
        #[arg(long, default_value = "pongo.bin")]
        pongo: PathBuf,
        #[arg(long, default_value = "recovery-t8015.bin")]
        recovery: PathBuf,
        #[arg(long)]
        gsi: PathBuf,
        #[arg(long)]
        firmware_bundle: Option<PathBuf>,
        #[arg(long)]
        dry_run: bool,
    },
    /// Tethered cold boot: checkm8 -> PongoOS -> Orchard m1n1 (autoboot=1) -> LineageOS 24
    Launch {
        #[arg(long, default_value = "d221")]
        board: String,
        #[arg(long, default_value = "pongo.bin")]
        pongo: PathBuf,
        #[arg(long, default_value = "m1n1.bin")]
        m1n1: PathBuf,
        #[arg(long)]
        dry_run: bool,
    },
}

#[derive(Debug, Subcommand)]
enum IpswCommands {
    /// Download the latest IPSW for iPhone X via blacktop/ipsw
    Fetch {
        #[arg(long, default_value = "d221")]
        board: String,
        #[arg(long, default_value = "./out/ipsw")]
        output: PathBuf,
        #[arg(long, default_value = "ipsw")]
        ipsw_bin: String,
        #[arg(long)]
        dry_run: bool,
    },
    /// Extract DeviceTree, kernelcache, Firmware/, and rootfs DMG from an IPSW
    Extract {
        #[arg(long)]
        ipsw: PathBuf,
        #[arg(long, default_value = "d221")]
        board: String,
        #[arg(long, default_value = "./out/extracted")]
        output: PathBuf,
        #[arg(long, default_value = "ipsw")]
        ipsw_bin: String,
        #[arg(long)]
        dry_run: bool,
    },
    /// Collect candidate IPSW blobs for driver research
    Bundle {
        #[arg(long)]
        extracted: PathBuf,
        #[arg(long, default_value = "d221")]
        board: String,
        #[arg(long, default_value = "./out/firmware-bundle")]
        output: PathBuf,
    },
    /// Build and verify board firmware with the Orchard peripheral recipe
    Prepare {
        #[arg(long, default_value = "d221")]
        board: String,
        /// OrchardLinux/orchard checkout containing the board recipe and launcher
        #[arg(long)]
        orchard: PathBuf,
        /// Existing Orchard fw build output root for offline staging
        #[arg(long)]
        prepared: Option<PathBuf>,
        /// New directory for the private vendor bundle
        #[arg(long, default_value = "./out/firmware-bundle")]
        output: PathBuf,
    },
    /// Unwrap an Apple IM4P container (e.g. D221_Multitouch.im4p, aopfw-iphone10baop.im4p) into its raw payload
    UnwrapIm4p {
        input: PathBuf,
        #[arg(long)]
        output: PathBuf,
    },
    /// List Apple KEXT bundle IDs inside an extracted kernelcache via blacktop/ipsw
    Kexts {
        #[arg(long)]
        kernelcache: PathBuf,
        #[arg(long, default_value = "ipsw")]
        ipsw_bin: String,
        #[arg(long)]
        dry_run: bool,
    },
}

#[derive(Debug, Subcommand)]
enum GsiCommands {
    /// Inspect GSI format (Android Sparse / EROFS / ext4 / XZ / Zstd), size, and SHA-256
    Inspect {
        image: PathBuf,
        #[arg(long)]
        json: bool,
    },
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    match cli.command {
        Commands::Build {
            workspace,
            boards,
            steps,
            jobs,
            generic_ramdisk,
            gsi,
        } => build::run(build::BuildRequest {
            workspace,
            boards,
            steps,
            jobs,
            generic_ramdisk,
            gsi,
        })?,
        Commands::Devices { board, json } => {
            let boards = match board {
                Some(query) => vec![AppleBoard::lookup(&query)?],
                None => supported_boards(),
            };
            if json {
                println!("{}", serde_json::to_string_pretty(&boards)?);
            } else {
                for b in &boards {
                    println!(
                        "{} ({}) — {} | SoC: {} (CPID:{:04X} BDID:{:02X}) | IPSW {} ({}) | DTB: {}",
                        b.board_id,
                        b.product_type,
                        b.marketing_name,
                        b.soc,
                        b.cpid,
                        b.bdid,
                        b.latest_verified_ipsw_version,
                        b.latest_verified_ipsw_build,
                        b.dtb_name
                    );
                    for sub in b.subsystems() {
                        println!(
                            "  - {:<14} [{:?}] Driver: {} | HAL: {}",
                            sub.name, sub.state, sub.linux_driver, sub.android_hal
                        );
                    }
                }
            }
        }
        Commands::Ipsw { action } => match action {
            IpswCommands::Prepare {
                board,
                orchard,
                prepared,
                output,
            } => {
                let board = AppleBoard::lookup(&board)?;
                let manifest =
                    prepare_orchard_firmware(&orchard, &board, &output, prepared.as_deref())?;
                println!(
                    "Verified {} firmware files for {} ({}) in {}",
                    manifest.blobs.len(),
                    manifest.board_id,
                    manifest.product_type,
                    output.display()
                );
            }
            IpswCommands::Fetch {
                board,
                output,
                ipsw_bin,
                dry_run,
            } => {
                let b = AppleBoard::lookup(&board)?;
                let runner = IpswRunner::new(ipsw_bin, dry_run);
                let spec = runner.plan_fetch_latest(&b, &output);
                println!("[ipsw] {}", spec.purpose);
                println!("$ {}", spec.render());
                if !dry_run {
                    fs::create_dir_all(&output)?;
                }
                runner.execute(&spec)?;
            }
            IpswCommands::Extract {
                ipsw,
                board,
                output,
                ipsw_bin,
                dry_run,
            } => {
                let b = AppleBoard::lookup(&board)?;
                let runner = IpswRunner::new(ipsw_bin, dry_run);
                let steps = runner.plan_extract_all(&ipsw, &b, &output);
                for step in &steps {
                    println!("[ipsw] {}", step.purpose);
                    println!("$ {}", step.render());
                    runner.execute(step)?;
                }
            }
            IpswCommands::Bundle {
                extracted,
                board,
                output,
            } => {
                let b = AppleBoard::lookup(&board)?;
                let manifest =
                    build_vendor_firmware_bundle(&extracted, &b, &output).with_context(|| {
                        format!("failed to bundle firmware from {}", extracted.display())
                    })?;
                println!(
                    "Staged {} private firmware blobs for {} ({}) into {}",
                    manifest.blobs.len(),
                    manifest.board_id,
                    manifest.product_type,
                    output.display()
                );
                for (sub, count) in &manifest.subsystem_counts {
                    println!("  - {sub}: {count} file(s)");
                }
            }
            IpswCommands::UnwrapIm4p { input, output } => {
                let data = fs::read(&input)
                    .with_context(|| format!("failed to read IM4P {}", input.display()))?;
                let parsed = parse_im4p(&data)?;
                if let Some(parent) = output.parent()
                    && !parent.as_os_str().is_empty()
                {
                    fs::create_dir_all(parent)?;
                }
                fs::write(&output, parsed.payload)?;
                println!(
                    "Unwrapped IM4P '{}' ({}) -> {} ({} bytes)",
                    parsed.fourcc,
                    parsed.description,
                    output.display(),
                    parsed.payload.len()
                );
            }
            IpswCommands::Kexts {
                kernelcache,
                ipsw_bin,
                dry_run,
            } => {
                let runner = IpswRunner::new(ipsw_bin, dry_run);
                let spec = runner.plan_kext_dump(&kernelcache);
                println!("[ipsw] {}", spec.purpose);
                println!("$ {}", spec.render());
                runner.execute(&spec)?;
            }
        },
        Commands::Gsi { action } => match action {
            GsiCommands::Inspect { image, json } => {
                let report = inspect_gsi(&image)
                    .with_context(|| format!("failed to inspect GSI {}", image.display()))?;
                if json {
                    println!("{}", serde_json::to_string_pretty(&report)?);
                } else {
                    println!("Image:   {}", report.path);
                    println!("Format:  {:?}", report.format);
                    println!("Size:    {} bytes", report.file_bytes);
                    if let Some(raw) = report.estimated_raw_bytes {
                        println!("Raw:     {} bytes", raw);
                    }
                    println!("SHA-256: {}", report.sha256);
                    for note in &report.lineage_24_notes {
                        println!("Note:    {note}");
                    }
                }
            }
        },
        Commands::Plan {
            disk_json,
            boot_mib,
            vendor_mib,
            system_mib,
            min_userdata_gib,
        } => {
            let content = fs::read_to_string(&disk_json)
                .with_context(|| format!("unable to read {}", disk_json.display()))?;
            let disk: DiskSnapshot = serde_json::from_str(&content)?;
            let req = PartitionPlanRequest {
                boot_mib,
                vendor_mib,
                system_mib,
                min_userdata_gib,
            };
            let plan = plan_android_layout(&disk, &req)?;
            println!("{}", serde_json::to_string_pretty(&plan)?);
        }
        Commands::BootEntry {
            board,
            partuuid,
            kernel_version,
        } => {
            let b = AppleBoard::lookup(&board)?;
            let entry = M1n1BootEntry::default_lineage_24(
                b.board_id,
                b.dtb_name,
                &partuuid,
                &kernel_version,
            );
            println!("# Path on XBOOTLDR: {}", entry.entry_filename());
            println!(
                "# /loader/loader.conf: {}",
                entry.loader_conf_default().trim()
            );
            print!("{}", render_boot_cfg(&entry));
        }
        Commands::Install {
            board,
            pongo,
            recovery,
            gsi,
            firmware_bundle,
            dry_run,
        } => {
            let b = AppleBoard::lookup(&board)?;
            if !dry_run {
                let report = inspect_gsi(&gsi)?;
                println!(
                    "Verified GSI ({:?}, sha256={})",
                    report.format, report.sha256
                );
            } else {
                println!("[dry-run] Would inspect GSI: {}", gsi.display());
            }
            if let Some(fw) = firmware_bundle {
                println!("Private IPSW firmware bundle: {}", fw.display());
            } else {
                println!(
                    "Warning: no --firmware-bundle supplied. Use `loi ipsw prepare` for the board's Orchard firmware."
                );
            }
            let cfg = BootTransportConfig {
                dry_run,
                ..Default::default()
            };
            let stages = plan_recovery_boot(&cfg, &b, &pongo, &recovery);
            for stage in &stages {
                println!("[{}] {}", stage.stage, stage.description);
                println!("$ {}", stage.command_line());
            }
            execute_stages(&cfg, &stages)?;
        }
        Commands::Launch {
            board,
            pongo,
            m1n1,
            dry_run,
        } => {
            let b = AppleBoard::lookup(&board)?;
            let cfg = BootTransportConfig {
                dry_run,
                ..Default::default()
            };
            let stages = plan_tethered_launch(&cfg, &b, &pongo, &m1n1);
            for stage in &stages {
                println!("[{}] {}", stage.stage, stage.description);
                println!("$ {}", stage.command_line());
            }
            execute_stages(&cfg, &stages)?;
        }
    }
    Ok(())
}
