//! `loi clean`: free disk space in a workspace. Every target is something a
//! later `loi build` makes again, so cleaning only costs rebuild time. The
//! LineageOS source tree is the exception in cost (a ~100 GB re-download), so
//! it's never part of the default or `--all`, and must be named.

use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use clap::ValueEnum;
use walkdir::WalkDir;

use crate::build::{self, Paths};

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum Target {
    /// Kernel object tree (out/kernel/obj); keeps out/kernel/artifacts
    KernelObj,
    /// Pinned kernel source checkout (out/linux), fetched again by the kernel step
    KernelSource,
    /// Per-board outputs: firmware, vendor, lineage copies, images, boot (out/<board>)
    Boards,
    /// Recovery payload and Orchard's build of it (out/recovery)
    Recovery,
    /// Cargo build directory shared by all components (target/)
    Cargo,
    /// LineageOS build output (lineage/out); the next build starts from scratch
    LineageOut,
    /// The whole LineageOS repo client (sources and output; re-sync is ~100 GB)
    LineageSource,
    /// Job logs (out/logs) and leftover temporary directories of interrupted runs
    Temp,
}

/// `loi clean` with no target: what's large and cheap to rebuild.
const DEFAULT: [Target; 3] = [Target::KernelObj, Target::Cargo, Target::Temp];
/// `--all`: everything except the LineageOS sources.
const ALL: [Target; 7] = [
    Target::KernelObj,
    Target::KernelSource,
    Target::Boards,
    Target::Recovery,
    Target::Cargo,
    Target::LineageOut,
    Target::Temp,
];
/// Prefixes of temporary directories `loi` creates under out/.
const TEMP_PREFIXES: [&str; 2] = [".loi-install-", ".loi-firmware-"];

pub struct CleanRequest {
    pub workspace: Option<PathBuf>,
    pub targets: Vec<Target>,
    pub all: bool,
    pub dry_run: bool,
}

fn paths_of(ws: &Paths, target: Target) -> Vec<PathBuf> {
    let out = &ws.out;
    let children = |dir: &Path, keep: &dyn Fn(&str) -> bool| -> Vec<PathBuf> {
        fs::read_dir(dir)
            .into_iter()
            .flatten()
            .filter_map(|e| e.ok())
            .filter(|e| keep(&e.file_name().to_string_lossy()))
            .map(|e| e.path())
            .collect()
    };
    match target {
        Target::KernelObj => vec![out.join("kernel/obj")],
        Target::KernelSource => vec![out.join("linux")],
        Target::Boards => ws.boards.iter().map(|b| out.join(b)).collect(),
        Target::Recovery => vec![out.join("recovery")],
        Target::Cargo => vec![ws.target.clone()],
        Target::LineageOut => ws.lineage.iter().map(|t| t.join("out")).collect(),
        Target::LineageSource => ws.lineage.iter().cloned().collect(),
        Target::Temp => {
            let mut v = children(out, &|n| TEMP_PREFIXES.iter().any(|p| n.starts_with(p)));
            v.push(out.join("logs"));
            v
        }
    }
}

/// A process using something inside `path`: its current directory or an open
/// file is there (a LineageOS build started by hand, or by an older `loi`
/// without the lock, writing its log). Linux only; elsewhere the build lock is
/// the only guard.
fn busy(path: &Path) -> Option<(u32, PathBuf)> {
    let path = path.canonicalize().ok()?;
    fs::read_dir("/proc")
        .ok()?
        .filter_map(|e| e.ok())
        .find_map(|e| {
            let pid: u32 = e.file_name().to_str()?.parse().ok()?;
            if pid == std::process::id() {
                return None;
            }
            let proc_dir = e.path();
            let fds = fs::read_dir(proc_dir.join("fd")).into_iter().flatten();
            std::iter::once(proc_dir.join("cwd"))
                .chain(fds.filter_map(|fd| fd.ok()).map(|fd| fd.path()))
                .filter_map(|link| fs::read_link(link).ok())
                .find(|target| target.starts_with(&path))
                .map(|target| (pid, target))
        })
}

/// Bytes on disk under `path` (allocated blocks, so compressed or sparse
/// files count as what they really take).
fn size(path: &Path) -> u64 {
    use std::os::unix::fs::MetadataExt;
    WalkDir::new(path)
        .follow_links(false)
        .into_iter()
        .filter_map(|e| e.ok())
        .filter_map(|e| e.metadata().ok())
        .map(|m| m.blocks() * 512)
        .sum()
}

fn human(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];
    let mut v = bytes as f64;
    let mut unit = 0;
    while v >= 1024.0 && unit < UNITS.len() - 1 {
        v /= 1024.0;
        unit += 1;
    }
    format!("{v:.1} {}", UNITS[unit])
}

pub fn run(req: CleanRequest) -> Result<()> {
    let ws = build::paths(req.workspace)?;
    if let Some(pid) = build::running_build(&ws.out) {
        bail!("loi build (pid {pid}) is running in this workspace; clean after it ends");
    }
    let mut targets: Vec<Target> = if req.all {
        ALL.to_vec()
    } else if req.targets.is_empty() {
        DEFAULT.to_vec()
    } else {
        Vec::new()
    };
    for t in req.targets {
        if !targets.contains(&t) {
            targets.push(t);
        }
    }

    let mut total = 0;
    for target in targets {
        for path in paths_of(&ws, target) {
            if path.symlink_metadata().is_err() {
                continue;
            }
            if let Some((pid, used)) = busy(&path) {
                println!(
                    "{:>12} {:>10}  {} (process {pid} is using {})",
                    "skipping",
                    "",
                    path.display(),
                    used.display()
                );
                continue;
            }
            // Never follow a link out of the workspace: remove the link itself.
            let bytes = size(&path);
            total += bytes;
            let verb = if req.dry_run {
                "would remove"
            } else {
                "removing"
            };
            println!("{verb:>12} {:>10}  {}", human(bytes), path.display());
            if !req.dry_run {
                let meta = path.symlink_metadata()?;
                if meta.is_dir() {
                    fs::remove_dir_all(&path)
                } else {
                    fs::remove_file(&path)
                }
                .with_context(|| format!("removing {}", path.display()))?;
            }
        }
    }
    println!(
        "{} {}",
        if req.dry_run { "would free" } else { "freed" },
        human(total)
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ws(root: &Path) -> Paths {
        Paths {
            out: root.join("out"),
            orchard: root.join("orchard"),
            target: root.join("target"),
            boards: vec!["d22".into()],
            lineage: Some(root.join("lineage")),
        }
    }

    #[test]
    fn default_targets_are_cheap_and_lineage_sources_need_naming() {
        assert!(!DEFAULT.contains(&Target::LineageSource));
        assert!(!ALL.contains(&Target::LineageSource));
        assert!(ALL.iter().all(|t| *t != Target::LineageSource));
    }

    #[test]
    fn maps_targets_to_workspace_paths() {
        let tmp = tempfile::tempdir().unwrap();
        let w = ws(tmp.path());
        fs::create_dir_all(w.out.join(".loi-install-abc")).unwrap();
        fs::write(w.out.join("lineage-run.log"), "x").unwrap();
        fs::create_dir_all(w.out.join("d22/images")).unwrap();
        let temp = paths_of(&w, Target::Temp);
        assert!(temp.contains(&w.out.join(".loi-install-abc")));
        assert!(!temp.contains(&w.out.join("lineage-run.log")));
        assert!(!temp.contains(&w.out.join("d22")));
        assert_eq!(paths_of(&w, Target::Boards), [w.out.join("d22")]);
        assert_eq!(
            paths_of(&w, Target::LineageOut),
            [tmp.path().join("lineage/out")]
        );
    }

    #[test]
    fn sizes_count_allocated_bytes() {
        let tmp = tempfile::tempdir().unwrap();
        fs::write(tmp.path().join("a"), vec![1u8; 100_000]).unwrap();
        assert!(size(tmp.path()) >= 100_000);
        assert_eq!(human(1536), "1.5 KiB");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn notices_processes_working_inside_a_path() {
        let tmp = tempfile::tempdir().unwrap();
        let mut child = std::process::Command::new("sleep")
            .arg("5")
            .current_dir(tmp.path())
            .spawn()
            .unwrap();
        let found = busy(tmp.path());
        child.kill().unwrap();
        child.wait().unwrap();
        assert_eq!(found.map(|(pid, _)| pid), Some(child.id()));
    }
}
