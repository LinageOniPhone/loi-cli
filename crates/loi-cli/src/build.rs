//! `loi build`: drive every component build of a LinageOniPhone workspace
//! (the `loi-workspace` repo with each component as a git submodule).
//!
//! Each component keeps its own tool (`loi-kbuild`, `loi-vendor-pack`) and
//! `loi` only orchestrates them, so no build logic lives in two places.
//! Independent jobs run in parallel: the kernel build alongside one
//! firmware -> vendor chain per board. Every job logs to `out/logs/<job>.log`.

use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::Instant;

use anyhow::{Context, Result, bail, ensure};
use clap::ValueEnum;
use loi_core::AppleBoard;
use loi_ipsw::prepare_orchard_firmware;
use serde::Deserialize;

pub const MANIFEST: &str = "loi-workspace.toml";

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum Step {
    /// Image.gz, board DTBs and modules (loi-kbuild)
    Kernel,
    /// Verified private IPSW firmware per board (Orchard recipe)
    Firmware,
    /// Staged /vendor tree per board (loi-vendor-pack)
    Vendor,
}

#[derive(Debug, Deserialize)]
struct Manifest {
    components: Components,
    build: BuildDefaults,
}

#[derive(Debug, Deserialize)]
struct Components {
    kernel: PathBuf,
    vendor: PathBuf,
    orchard: PathBuf,
}

#[derive(Debug, Deserialize)]
struct BuildDefaults {
    out: PathBuf,
    boards: Vec<String>,
}

pub struct BuildRequest {
    pub workspace: Option<PathBuf>,
    pub boards: Vec<String>,
    pub steps: Vec<Step>,
    pub jobs: Option<usize>,
}

/// Paths resolved against the workspace root.
struct Workspace {
    kernel: PathBuf,
    vendor: PathBuf,
    orchard: PathBuf,
    out: PathBuf,
    target: PathBuf,
}

impl Workspace {
    fn log(&self, job: &str) -> Result<File> {
        let dir = self.out.join("logs");
        fs::create_dir_all(&dir)?;
        Ok(File::create(dir.join(format!("{job}.log")))?)
    }

    fn tool(&self, name: &str) -> PathBuf {
        self.target.join("release").join(name)
    }
}

pub fn run(req: BuildRequest) -> Result<()> {
    let root = match req.workspace {
        Some(root) => root,
        None => find_root(&std::env::current_dir()?)?,
    };
    let root = root
        .canonicalize()
        .with_context(|| format!("workspace {} not found", root.display()))?;
    let manifest_path = root.join(MANIFEST);
    let manifest: Manifest = toml::from_str(
        &fs::read_to_string(&manifest_path)
            .with_context(|| format!("failed to read {}", manifest_path.display()))?,
    )
    .with_context(|| format!("failed to parse {}", manifest_path.display()))?;

    let ws = Workspace {
        kernel: root.join(&manifest.components.kernel),
        vendor: root.join(&manifest.components.vendor),
        orchard: root.join(&manifest.components.orchard),
        out: root.join(&manifest.build.out),
        // One target dir for every component so shared crates compile once.
        target: root.join("target"),
    };
    let boards: Vec<AppleBoard> = if req.boards.is_empty() {
        &manifest.build.boards
    } else {
        &req.boards
    }
    .iter()
    .map(|b| AppleBoard::lookup(b).map_err(anyhow::Error::from))
    .collect::<Result<_>>()?;
    let steps = if req.steps.is_empty() {
        vec![Step::Kernel, Step::Firmware, Step::Vendor]
    } else {
        req.steps
    };
    let jobs = req
        .jobs
        .unwrap_or_else(|| thread::available_parallelism().map_or(1, usize::from));
    let want = |s| steps.contains(&s);

    for (step, dir) in [(Step::Kernel, &ws.kernel), (Step::Vendor, &ws.vendor)] {
        if want(step) {
            ensure!(
                dir.join("Cargo.toml").is_file(),
                "{} is empty; run `git submodule update --init`",
                dir.display()
            );
        }
    }
    if want(Step::Kernel) {
        cargo_build(&ws, &ws.kernel)?;
    }
    if want(Step::Vendor) {
        cargo_build(&ws, &ws.vendor)?;
    }

    let started = Instant::now();
    let results: Vec<(String, Result<()>)> = thread::scope(|s| {
        let mut handles = Vec::new();
        if want(Step::Kernel) {
            handles.push(("kernel".to_string(), s.spawn(|| kernel(&ws, jobs))));
        }
        for board in &boards {
            let ws = &ws;
            let steps = &steps;
            handles.push((
                board.board_id.to_string(),
                s.spawn(move || board_chain(ws, board, steps)),
            ));
        }
        handles
            .into_iter()
            .map(|(name, h)| {
                let result = h
                    .join()
                    .unwrap_or_else(|_| Err(anyhow::anyhow!("{name} job panicked")));
                (name, result)
            })
            .collect()
    });

    let mut failed = 0;
    for (name, result) in &results {
        match result {
            Ok(()) => println!("ok     {name}"),
            Err(e) => {
                failed += 1;
                println!("FAILED {name}: {e:#}");
            }
        }
    }
    println!(
        "{} job(s) in {:.0?}; outputs in {}, logs in {}",
        results.len(),
        started.elapsed(),
        ws.out.display(),
        ws.out.join("logs").display()
    );
    ensure!(failed == 0, "{failed} build job(s) failed");
    Ok(())
}

fn find_root(start: &Path) -> Result<PathBuf> {
    start
        .ancestors()
        .find(|dir| dir.join(MANIFEST).is_file())
        .map(Path::to_path_buf)
        .with_context(|| format!("no {MANIFEST} above {}; pass --workspace", start.display()))
}

fn cargo_build(ws: &Workspace, component: &Path) -> Result<()> {
    exec(
        Command::new("cargo")
            .args(["build", "--release", "--locked", "--manifest-path"])
            .arg(component.join("Cargo.toml"))
            .env("CARGO_TARGET_DIR", &ws.target),
        None,
    )
}

fn kernel(ws: &Workspace, jobs: usize) -> Result<()> {
    exec(
        Command::new(ws.tool("loi-kbuild"))
            .arg("--repo")
            .arg(&ws.kernel)
            .arg("build")
            .arg("--source")
            .arg(ws.out.join("linux"))
            .arg("--out")
            .arg(ws.out.join("kernel"))
            .arg(format!("--jobs={jobs}")),
        Some(ws.log("kernel")?),
    )
}

/// firmware -> vendor for one board; vendor stages the firmware just built.
fn board_chain(ws: &Workspace, board: &AppleBoard, steps: &[Step]) -> Result<()> {
    let dir = ws.out.join(board.board_id);
    let firmware = dir.join("firmware");
    if steps.contains(&Step::Firmware) {
        // prepare_orchard_firmware insists on a fresh directory.
        remove_if_present(&firmware)?;
        prepare_orchard_firmware(&ws.orchard, board, &firmware, None)
            .with_context(|| format!("firmware for {}", board.board_id))?;
    }
    if steps.contains(&Step::Vendor) {
        let vendor = dir.join("vendor");
        remove_if_present(&vendor)?;
        let mut cmd = Command::new(ws.tool("loi-vendor-pack"));
        cmd.arg("stage")
            .arg("--root")
            .arg(&ws.vendor)
            .arg("--output")
            .arg(&vendor);
        if firmware.is_dir() {
            cmd.arg("--firmware-bundle").arg(&firmware);
        }
        exec(
            &mut cmd,
            Some(ws.log(&format!("{}-vendor", board.board_id))?),
        )?;
    }
    Ok(())
}

fn remove_if_present(path: &Path) -> Result<()> {
    if path.symlink_metadata().is_ok() {
        fs::remove_dir_all(path).with_context(|| format!("failed to clear {}", path.display()))?;
    }
    Ok(())
}

/// Runs `cmd`, sending output to `log` when given (parallel jobs) or the terminal.
fn exec(cmd: &mut Command, log: Option<File>) -> Result<()> {
    if let Some(log) = log {
        cmd.stdout(log.try_clone()?).stderr(log);
    }
    let status = cmd
        .stdin(Stdio::null())
        .status()
        .with_context(|| format!("failed to start {}", cmd.get_program().to_string_lossy()))?;
    if !status.success() {
        bail!("{cmd:?} exited with {status}");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_workspace_root_from_a_component_directory() {
        let tmp = tempfile::tempdir().unwrap();
        fs::write(tmp.path().join(MANIFEST), "").unwrap();
        let nested = tmp.path().join("loi-cli/crates");
        fs::create_dir_all(&nested).unwrap();
        assert_eq!(find_root(&nested).unwrap(), tmp.path());
    }

    #[test]
    fn parses_workspace_manifest() {
        let m: Manifest = toml::from_str(
            r#"
            [components]
            cli = "loi-cli"
            kernel = "loi-kernel-apple"
            vendor = "loi-vendor-a11"
            device = "loi-device-d22"
            orchard = "orchard"
            [build]
            out = "out"
            boards = ["d22", "d221"]
            "#,
        )
        .unwrap();
        assert_eq!(m.components.kernel, Path::new("loi-kernel-apple"));
        assert_eq!(m.build.boards, ["d22", "d221"]);
    }
}
