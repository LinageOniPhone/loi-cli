mod build;
mod clean;
mod console;
mod install;
mod lineage;

use std::fs;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use loi_core::boot_entry::apply_a11_cma_default;
use loi_core::{
    AppleBoard, DiskSnapshot, M1n1BootEntry, PartitionPlanRequest, inspect_gsi,
    plan_android_layout, render_boot_cfg, supported_boards,
};
use loi_ipsw::{
    IpswRunner, build_vendor_firmware_bundle, orchard_command, parse_im4p, prepare_orchard_firmware,
};

#[derive(Debug, Parser)]
#[command(
    name = "loi",
    version,
    about = "LinageOniPhone CLI: build, install and boot LineageOS 24 (or an Android GSI) on iPhone X (Apple A11)"
)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Debug, Subcommand)]
enum Commands {
    /// Build kernel, firmware, vendor, recovery, LineageOS, images and boot files, in parallel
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
        /// Run as a systemd user service (loi-build) that outlives this terminal,
        /// logging to out/logs/build.log; follow it with journalctl or the log
        #[arg(long)]
        detach: bool,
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
        #[command(flatten)]
        layout: Layout,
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
    /// Install a `loi build` onto the phone: boot the loi recovery (orchard run),
    /// partition free space, write vendor + system, add the boot entry
    Install {
        /// d22 (iPhone10,3) or d221 (iPhone10,6)
        #[arg(long)]
        board: String,
        /// loi-workspace root (default: nearest loi-workspace.toml above the current directory)
        #[arg(long)]
        workspace: Option<PathBuf>,
        #[command(flatten)]
        layout: Layout,
        /// Simulate against a disk snapshot JSON (`loi-agent inspect` output) and print every command
        #[arg(long, value_name = "DISK_JSON")]
        dry_run: Option<PathBuf>,
        /// The loi recovery is already running on the phone
        #[arg(long)]
        no_boot: bool,
        /// Only update the existing `loi_vendor` partition (keeps APFS, system, userdata, and GPT untouched)
        #[arg(long)]
        update_vendor: bool,
        /// Only update the existing `loi_system` partition (keeps APFS, vendor, userdata, and GPT untouched; can be combined with --update-vendor)
        #[arg(long)]
        update_system: bool,
        /// Pass `--busy-cpu` to orchard when booting recovery
        #[arg(long)]
        busy_cpu: bool,
        /// Don't ask before writing the partition table
        #[arg(long)]
        yes: bool,
    },
    /// Free disk space: remove build outputs that `loi build` makes again
    Clean {
        /// loi-workspace root (default: nearest loi-workspace.toml above the current directory)
        #[arg(long)]
        workspace: Option<PathBuf>,
        /// What to remove (default: kernel-obj, cargo, temp)
        #[arg(value_enum)]
        targets: Vec<clean::Target>,
        /// Everything except the LineageOS sources (name lineage-source to remove those too)
        #[arg(long)]
        all: bool,
        /// Show what would be removed and its size
        #[arg(long, short = 'n')]
        dry_run: bool,
    },
    /// Start the installed system from DFU mode.
    ///
    /// By default, boots the installed kernel, initrd, DTB and exact PARTUUID
    /// cmdline from `install-record.json` in a single PongoOS -> m1n1 -> Linux
    /// upload (`orchard run --kernel ... --no-wait`), bypassing m1n1's USB
    /// uartproxy (which can fail USB SET_CONFIGURATION on A11/iPhone X) and
    /// avoiding `orchard launch`'s recovery-mode retry loop. Pass `--proxy` to
    /// use `orchard launch` via m1n1's BLS menu instead.
    Launch {
        /// loi-workspace root, for its orchard checkout and out/<board>/boot
        #[arg(long)]
        workspace: Option<PathBuf>,
        /// Target board (e.g. d221, d22); auto-detected from out/*/install-record.json if omitted
        #[arg(long)]
        board: Option<String>,
        /// Start exactly this boot entry instead of loader.conf's default (implies --proxy)
        #[arg(long)]
        entry: Option<String>,
        /// Use `orchard launch` (m1n1 USB uartproxy + NVMe BLS boot) instead of direct payload upload
        #[arg(long)]
        proxy: bool,
        /// Show early kernel console on the phone display (`console=tty0 loglevel=7`)
        #[arg(long, default_value_t = true, action = clap::ArgAction::Set)]
        console: bool,
        /// Stream live kernel + Android init logs over the iPhone's USB serial (05ac:4144) and save to out/<board>/last-boot.log
        #[arg(long)]
        usb_console: bool,
        /// Pass `--busy-cpu` to orchard (stabilizes A11 checkm8 USB timing on some Linux hosts)
        #[arg(long)]
        busy_cpu: bool,
        /// Use Orchard's stock m1n1 instead of the local patched m1n1.bin
        #[arg(long)]
        stock_m1n1: bool,
        /// Do not append `x-droid.cpuidle=1` to kernel bootargs (keeps A11 CPU deep-idle off)
        #[arg(long)]
        no_cpuidle: bool,
        /// Print the orchard command instead of running it
        #[arg(long)]
        dry_run: bool,
    },
    /// Attach to the phone's live USB serial console (the ttyACM* with USB ID 05ac:4144) in pure Rust
    /// to follow boot logs or run a shell command on Android's console service
    Console {
        /// Serial device (default: the ttyACM* with the iPhone's USB ID 05ac:4144)
        #[arg(long)]
        device: Option<PathBuf>,
        /// Optional log file to tee captured output into
        #[arg(long)]
        log: Option<PathBuf>,
        /// Append to `--log` instead of truncating it
        #[arg(long)]
        append: bool,
        /// Seconds to wait for the serial device to appear
        #[arg(long, default_value_t = 30)]
        wait_secs: u64,
        /// Stop after this many seconds (omit to follow until disconnect / Ctrl+C)
        #[arg(long)]
        duration_secs: Option<u64>,
        /// Stop early after this many seconds of silence (once >10 KiB captured)
        #[arg(long)]
        idle_secs: Option<u64>,
        /// Run a single shell command on Android's console service and print its output
        #[arg(long)]
        exec: Option<String>,
        /// Timeout in seconds for `--exec`
        #[arg(long, default_value_t = 10)]
        timeout_secs: u64,
    },
}

/// Sizes of the partitions `loi` creates (userdata takes the rest of the free space).
#[derive(Debug, clap::Args)]
struct Layout {
    #[arg(long, default_value_t = 1024)]
    boot_mib: u64,
    #[arg(long, default_value_t = 1024)]
    vendor_mib: u64,
    #[arg(long, default_value_t = 6144)]
    system_mib: u64,
    #[arg(long, default_value_t = 6)]
    min_userdata_gib: u64,
}

impl From<Layout> for PartitionPlanRequest {
    fn from(l: Layout) -> Self {
        Self {
            boot_mib: l.boot_mib,
            vendor_mib: l.vendor_mib,
            system_mib: l.system_mib,
            min_userdata_gib: l.min_userdata_gib,
        }
    }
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
            detach: true,
            ..
        } => build::detach(workspace)?,
        Commands::Build {
            workspace,
            boards,
            steps,
            jobs,
            generic_ramdisk,
            gsi,
            detach: false,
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
        Commands::Plan { disk_json, layout } => {
            let content = fs::read_to_string(&disk_json)
                .with_context(|| format!("unable to read {}", disk_json.display()))?;
            let disk: DiskSnapshot = serde_json::from_str(&content)?;
            let plan = plan_android_layout(&disk, &layout.into())?;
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
            workspace,
            layout,
            dry_run,
            no_boot,
            update_vendor,
            update_system,
            busy_cpu,
            yes,
        } => install::run(install::InstallRequest {
            workspace,
            board,
            layout: layout.into(),
            dry_run_disk: dry_run,
            no_boot,
            update_vendor,
            update_system,
            busy_cpu,
            yes,
        })?,
        Commands::Clean {
            workspace,
            targets,
            all,
            dry_run,
        } => clean::run(clean::CleanRequest {
            workspace,
            targets,
            all,
            dry_run,
        })?,
        Commands::Launch {
            workspace,
            board,
            entry,
            proxy,
            console,
            usb_console,
            busy_cpu,
            stock_m1n1,
            no_cpuidle,
            dry_run,
        } => {
            let ws = build::paths(workspace)?;
            let mut cmd = orchard_command(&ws.orchard);
            let mut boot_log_path: Option<PathBuf> = None;
            let use_proxy = proxy || entry.is_some();
            if use_proxy {
                cmd.arg("launch");
                if let Some(ref entry) = entry {
                    cmd.arg("--entry").arg(entry);
                }
            } else {
                let board_id = resolve_installed_board(&ws.out, board.as_deref())?;
                let board_out = ws.out.join(&board_id);
                boot_log_path = Some(board_out.join("last-boot.log"));
                let record_path = board_out.join(install::RECORD);
                let raw = std::fs::read(&record_path).with_context(|| {
                    format!(
                        "missing {}; run `loi install --board {board_id}` first",
                        record_path.display()
                    )
                })?;
                let installed: install::Installed = serde_json::from_slice(&raw)
                    .with_context(|| format!("failed to parse {}", record_path.display()))?;
                let boot_dir = board_out.join("boot");
                let kernel = boot_dir.join("linux");
                let initrd = boot_dir.join("initrd");
                let dtb_name = Path::new(&installed.entry.devicetree)
                    .file_name()
                    .context("install-record.json has invalid devicetree path")?;
                let dtb = boot_dir.join(dtb_name);
                for (label, path) in [("kernel", &kernel), ("initrd", &initrd), ("dtb", &dtb)] {
                    anyhow::ensure!(
                        path.is_file(),
                        "missing {label} at {}; run `loi build --board {board_id}`",
                        path.display()
                    );
                }
                let mut bootargs = installed.entry.cmdline.clone();
                apply_a11_cma_default(&mut bootargs);
                if !bootargs
                    .iter()
                    .any(|a| a.starts_with("androidboot.verifiedbootstate="))
                {
                    bootargs.push("androidboot.verifiedbootstate=orange".into());
                }
                if console {
                    if !bootargs.iter().any(|a| a.starts_with("console=tty0")) {
                        bootargs.push("console=tty0".into());
                    }
                    if !bootargs.iter().any(|a| a.starts_with("loglevel=")) {
                        bootargs.push("loglevel=7".into());
                    }
                }
                if usb_console {
                    // Use 05ac:4144 so Orchard's udev rule grants the user rw access to its ttyACM node.
                    bootargs.push("g_serial.enable=1".into());
                    bootargs.push("g_serial.idVendor=0x05ac".into());
                    bootargs.push("g_serial.idProduct=0x4144".into());
                    bootargs.push("console=ttyGS0,115200".into());
                    if !bootargs.iter().any(|a| a.starts_with("printk.devkmsg=")) {
                        bootargs.push("printk.devkmsg=on".into());
                    }
                    if !bootargs.iter().any(|a| a.starts_with("loglevel=")) {
                        bootargs.push("loglevel=7".into());
                    }
                } else {
                    // Leave 230100000.usbdev free for Android's configfs adbd gadget.
                    bootargs.push("g_serial.enable=0".into());
                }
                let patched_m1n1 = if stock_m1n1 {
                    None
                } else {
                    resolve_patched_m1n1(&boot_dir, &ws.out)
                };
                if patched_m1n1.is_some() {
                    apply_cpuidle_bootarg(&mut bootargs, no_cpuidle);
                }
                cmd.arg("run").arg("--palera1n").arg("--no-wait");
                if busy_cpu {
                    cmd.arg("--busy-cpu");
                }
                if let Some(ref m1n1) = patched_m1n1 {
                    cmd.arg("--m1n1").arg(m1n1);
                }
                cmd.arg("--kernel")
                    .arg(&kernel)
                    .arg("--dtb")
                    .arg(&dtb)
                    .arg("--initramfs")
                    .arg(&initrd)
                    .arg("--bootargs")
                    .arg(bootargs.join(" "));
            }
            if dry_run {
                println!("{cmd:?}");
            } else if use_proxy {
                let status = cmd.status().context("failed to run orchard launch")?;
                anyhow::ensure!(status.success(), "orchard launch failed ({status})");
            } else {
                let args: Vec<std::ffi::OsString> =
                    cmd.get_args().map(|a| a.to_os_string()).collect();
                run_clean_launch(&ws.orchard, &args, usb_console, boot_log_path.as_deref())?;
            }
        }
        Commands::Console {
            device,
            log,
            append,
            wait_secs,
            duration_secs,
            idle_secs,
            exec,
            timeout_secs,
        } => {
            let device = match device {
                Some(device) => device,
                None => console::wait_for_iphone_tty(Duration::from_secs(wait_secs))?,
            };
            if let Some(cmd) = exec {
                let out = console::exec_command(&device, &cmd, Duration::from_secs(timeout_secs))?;
                print!("{out}");
            } else {
                console::capture(
                    &device,
                    log.as_deref(),
                    Duration::from_secs(wait_secs),
                    duration_secs.map(Duration::from_secs),
                    idle_secs.map(Duration::from_secs),
                    append,
                )?;
            }
        }
    }
    Ok(())
}

#[derive(Debug, serde::Deserialize)]
struct OrchardDeviceList {
    #[serde(default)]
    devices: Vec<OrchardDevice>,
}

#[derive(Debug, serde::Deserialize)]
struct OrchardDevice {
    mode: Option<String>,
    location: Option<String>,
    product: Option<String>,
    serial_port: Option<String>,
}

fn query_orchard_device(orchard_checkout: &Path) -> Option<OrchardDevice> {
    let out = orchard_command(orchard_checkout)
        .args(["devices", "--json"])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let parsed: OrchardDeviceList = serde_json::from_slice(&out.stdout).ok()?;
    parsed.devices.into_iter().next()
}

fn run_clean_launch(
    orchard_checkout: &Path,
    orchard_args: &[std::ffi::OsString],
    usb_console: bool,
    boot_log_path: Option<&Path>,
) -> Result<()> {
    let start = Instant::now();
    let ts = |s: Instant| format!("[{:5.1}s]", s.elapsed().as_secs_f32());
    let mut attempt = 0u32;

    loop {
        attempt += 1;
        println!(
            "{} Checking connected device (attempt {attempt})...",
            ts(start)
        );
        if let Some(dev) = query_orchard_device(orchard_checkout) {
            let mode = dev.mode.as_deref().unwrap_or("unknown");
            let loc = dev.location.as_deref().unwrap_or("?");
            let prod = dev.product.as_deref().unwrap_or("device");
            println!(
                "{} Device state: mode={mode} location={loc} product=\"{prod}\" serial={}",
                ts(start),
                dev.serial_port.as_deref().unwrap_or("none")
            );
            if mode != "dfu" {
                match mode {
                    "m1n1" => {
                        println!(
                            "  -> Phone is stuck in bare m1n1. Force-reboot to iOS (quick Vol Up, quick Vol Down, hold Side until Apple logo), then enter DFU."
                        );
                    }
                    "recovery" => {
                        println!(
                            "  -> Phone is in Recovery Mode. Run `orchard recovery auto-boot on` to boot iOS, then enter DFU."
                        );
                    }
                    "normal" => {
                        println!(
                            "  -> Phone is in iOS. Put it into DFU mode (Vol Up -> Vol Down -> hold Side until black -> Side+Vol Down 5s -> Vol Down 10s)."
                        );
                    }
                    _ => {
                        println!("  -> Put the phone into DFU mode.");
                    }
                }
                println!("{} Waiting for DFU mode (05ac:1227)...", ts(start));
                let mut last_mode = mode.to_string();
                loop {
                    std::thread::sleep(Duration::from_millis(500));
                    let cur = query_orchard_device(orchard_checkout)
                        .and_then(|d| d.mode)
                        .unwrap_or_else(|| "disconnected".into());
                    if cur != last_mode {
                        println!("{} USB state changed: {last_mode} -> {cur}", ts(start));
                        last_mode = cur.clone();
                    }
                    if cur == "dfu" {
                        break;
                    }
                }
            }
        } else {
            println!(
                "{} No device detected yet. Waiting for DFU mode (05ac:1227)...",
                ts(start)
            );
            let mut last_mode = "disconnected".to_string();
            loop {
                std::thread::sleep(Duration::from_millis(500));
                let cur = query_orchard_device(orchard_checkout)
                    .and_then(|d| d.mode)
                    .unwrap_or_else(|| "disconnected".into());
                if cur != last_mode {
                    println!("{} USB state changed: {last_mode} -> {cur}", ts(start));
                    last_mode = cur.clone();
                }
                if cur == "dfu" {
                    break;
                }
            }
        }

        println!(
            "{} DFU detected! Uploading PongoOS -> m1n1 -> LineageOS 24 (single-shot, no m1n1 proxy)...",
            ts(start)
        );
        let mut cmd = orchard_command(orchard_checkout);
        cmd.args(orchard_args)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = cmd.spawn().context("failed to spawn orchard run")?;
        let stdout = child.stdout.take();
        let stderr = child.stderr.take();

        let pump = |stream: Box<dyn std::io::Read + Send>, tag: &'static str, s: Instant| {
            std::thread::spawn(move || {
                let reader = BufReader::new(stream);
                let mut prev = String::new();
                for line in reader.lines().map_while(Result::ok) {
                    let clean = strip_ansi_and_spinner(&line);
                    if clean.is_empty() || clean == prev {
                        continue;
                    }
                    println!("[{:5.1}s] [{tag}] {clean}", s.elapsed().as_secs_f32());
                    prev = clean;
                }
            })
        };
        let t_out = stdout.map(|s| pump(Box::new(s), "orchard", start));
        let t_err = stderr.map(|s| pump(Box::new(s), "orchard", start));

        let status = child.wait().context("failed waiting for orchard run")?;
        if let Some(t) = t_out {
            let _ = t.join();
        }
        if let Some(t) = t_err {
            let _ = t.join();
        }
        if status.success() {
            break;
        }
        if status.code() == Some(8) {
            println!(
                "{} A11 checkm8 missed the race and the phone restarted normally (normal on A11). Re-enter DFU to retry automatically (Ctrl+C to stop).",
                ts(start)
            );
            continue;
        }
        anyhow::bail!("orchard run failed ({status})");
    }
    if usb_console {
        let log_display = boot_log_path
            .map(|p| p.display().to_string())
            .unwrap_or_else(|| "(stdout only)".into());
        println!(
            "{} Boot payload handed off! Waiting for the iPhone's USB serial console ({}:{}) -> {log_display}",
            ts(start),
            console::IPHONE_USB_ID.0,
            console::IPHONE_USB_ID.1
        );
        let tty = console::wait_for_iphone_tty(Duration::from_secs(60))?;
        println!("{} iPhone console is {}", ts(start), tty.display());
        console::capture(
            &tty,
            boot_log_path,
            Duration::from_secs(30),
            Some(Duration::from_secs(90)),
            Some(Duration::from_secs(20)),
            false,
        )?;
        return Ok(());
    }

    println!(
        "{} Boot payload handed off to LineageOS 24! Watching USB/ADB for 30s...",
        ts(start)
    );
    let watch_end = Instant::now() + Duration::from_secs(30);
    let mut last_usb = String::new();
    while Instant::now() < watch_end {
        if let Ok(out) = Command::new("lsusb").output() {
            let text = String::from_utf8_lossy(&out.stdout);
            let interesting: Vec<&str> = text
                .lines()
                .filter(|l| {
                    let lo = l.to_ascii_lowercase();
                    lo.contains("apple")
                        || lo.contains("1209:316d")
                        || lo.contains("18d1:")
                        || lo.contains("0525:")
                        || lo.contains("android")
                        || lo.contains("adb")
                        || lo.contains("lineage")
                })
                .collect();
            let joined = interesting.join(" | ");
            if joined != last_usb {
                println!(
                    "{} USB: {}",
                    ts(start),
                    if joined.is_empty() {
                        "(enumerating...)"
                    } else {
                        &joined
                    }
                );
                last_usb = joined;
            }
        }
        std::thread::sleep(Duration::from_secs(1));
    }
    println!(
        "{} Done watching USB. Check the iPhone X display or `adb devices`!",
        ts(start)
    );
    Ok(())
}

fn strip_ansi_and_spinner(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\x1b' {
            if matches!(chars.peek(), Some('[')) {
                chars.next();
                for ch in chars.by_ref() {
                    if ch.is_ascii_alphabetic() {
                        break;
                    }
                }
            }
            continue;
        }
        if c == '\r' || ('\u{2800}'..='\u{28ff}').contains(&c) {
            continue;
        }
        out.push(c);
    }
    out.trim().to_string()
}

fn resolve_patched_m1n1(boot_dir: &Path, out_dir: &Path) -> Option<PathBuf> {
    let board_m1n1 = boot_dir.join("m1n1.bin");
    if board_m1n1.is_file() {
        return Some(board_m1n1);
    }
    let shared_m1n1 = out_dir.join("m1n1").join("m1n1.bin");
    if shared_m1n1.is_file() {
        return Some(shared_m1n1);
    }
    None
}

fn apply_cpuidle_bootarg(bootargs: &mut Vec<String>, no_cpuidle: bool) {
    if !no_cpuidle && !bootargs.iter().any(|a| a.starts_with("x-droid.cpuidle=")) {
        bootargs.push("x-droid.cpuidle=1".into());
    }
}

fn resolve_installed_board(out: &Path, requested: Option<&str>) -> Result<String> {
    if let Some(board) = requested {
        return Ok(board.to_string());
    }
    let mut found = Vec::new();
    if let Ok(entries) = std::fs::read_dir(out) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir()
                && path.join(install::RECORD).is_file()
                && let Some(name) = path.file_name().and_then(|n| n.to_str())
            {
                found.push(name.to_string());
            }
        }
    }
    found.sort();
    match found.as_slice() {
        [only] => Ok(only.clone()),
        [] => anyhow::bail!(
            "no {} found under {}; pass --board <id> or run `loi install` first",
            install::RECORD,
            out.display()
        ),
        many => anyhow::bail!(
            "multiple installed boards found ({}); pass --board <id>",
            many.join(", ")
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cpuidle_bootarg_appends_by_default_and_respects_overrides() {
        let mut args = vec!["root=PARTUUID=abc".to_string(), "ro".to_string()];
        apply_cpuidle_bootarg(&mut args, false);
        assert!(args.iter().any(|a| a == "x-droid.cpuidle=1"));

        let mut no_args = vec!["root=PARTUUID=abc".to_string()];
        apply_cpuidle_bootarg(&mut no_args, true);
        assert!(!no_args.iter().any(|a| a.starts_with("x-droid.cpuidle=")));

        let mut explicit_off = vec!["x-droid.cpuidle=0".to_string()];
        apply_cpuidle_bootarg(&mut explicit_off, false);
        assert_eq!(explicit_off, vec!["x-droid.cpuidle=0".to_string()]);
    }

    #[test]
    fn resolve_patched_m1n1_prefers_board_boot_dir_then_shared_out() {
        let base =
            std::env::temp_dir().join(format!("loi-m1n1-resolve-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let boot_dir = base.join("d221").join("boot");
        let shared_dir = base.join("m1n1");
        fs::create_dir_all(&boot_dir).unwrap();
        fs::create_dir_all(&shared_dir).unwrap();

        assert_eq!(resolve_patched_m1n1(&boot_dir, &base), None);

        let shared = shared_dir.join("m1n1.bin");
        fs::write(&shared, b"shared").unwrap();
        assert_eq!(resolve_patched_m1n1(&boot_dir, &base), Some(shared));

        let board = boot_dir.join("m1n1.bin");
        fs::write(&board, b"board").unwrap();
        assert_eq!(resolve_patched_m1n1(&boot_dir, &base), Some(board));

        let _ = fs::remove_dir_all(&base);
    }
}
