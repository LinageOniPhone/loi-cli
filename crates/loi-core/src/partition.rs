use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Apple APFS Container GPT Type GUID — never modified or deleted by loi.
pub const APFS_PARTITION_TYPE_GUID: &str = "7C3457EF-0000-11AA-AA11-00306543ECAC";
/// Orchard Boot Contract: XBOOTLDR (BLS Type #1 boot partition read by m1n1, at least 1 GiB).
pub const XBOOTLDR_TYPE_GUID: &str = "BC13C2FF-59E6-4262-A352-B275FD6F7172";
/// Discoverable Partitions Specification (DPS) ARM64 root partition GUID.
pub const DPS_ARM64_ROOT_TYPE_GUID: &str = "B921B045-1DF0-41C3-AF44-4C6F280D3FAE";
/// Generic Linux filesystem GUID for Android vendor & userdata partitions.
pub const LINUX_FS_TYPE_GUID: &str = "0FC63DAF-8483-4772-8E79-3D69D8477DE4";

/// GPT partition names; first-stage init finds them as /dev/block/by-name/<label>.
pub const LABEL_BOOT: &str = "loi_boot";
pub const LABEL_VENDOR: &str = "loi_vendor";
pub const LABEL_SYSTEM: &str = "loi_system";
pub const LABEL_USERDATA: &str = "loi_userdata";

const MIB: u64 = 1024 * 1024;
const GIB: u64 = 1024 * MIB;

#[derive(Debug, Error)]
pub enum PartitionError {
    #[error(
        "insufficient free space: need at least {required_bytes} bytes, found {available_bytes} bytes (shrink APFS on-device first with Resize APFS)"
    )]
    InsufficientFreeSpace {
        required_bytes: u64,
        available_bytes: u64,
    },
    #[error(
        "safety guard triggered: planned range [{start}..{end}) overlaps protected APFS partition '{label}'"
    )]
    OverlapsApfs { label: String, start: u64, end: u64 },
    #[error("planned partition '{planned}' overlaps existing partition '{existing}'")]
    OverlapsExisting { planned: String, existing: String },
    #[error("planned partition '{0}' lies outside the disk's usable range")]
    OutsideDisk(String),
    #[error("invalid block size {0}")]
    InvalidBlockSize(u64),
    #[error(
        "XBOOTLDR boot partition must be at least 1024 MiB to satisfy the Orchard m1n1 boot contract (got {0} MiB)"
    )]
    BootPartitionTooSmall(u64),
    #[error(
        "stale partition plan: expected table fingerprint '{expected}', live disk has '{actual}'"
    )]
    StaleFingerprint { expected: String, actual: String },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiskPartition {
    pub index: u32,
    pub label: String,
    pub type_guid: String,
    pub start_lba: u64,
    pub end_lba: u64,
    /// GPT unique partition GUID (PARTUUID), when the reader reports it.
    #[serde(default)]
    pub partuuid: Option<String>,
}

impl DiskPartition {
    pub fn is_apfs(&self) -> bool {
        self.type_guid
            .eq_ignore_ascii_case(APFS_PARTITION_TYPE_GUID)
    }

    pub fn is_xbootldr(&self) -> bool {
        self.type_guid.eq_ignore_ascii_case(XBOOTLDR_TYPE_GUID)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiskSnapshot {
    pub device_path: String,
    pub block_size: u64,
    pub total_lbas: u64,
    pub first_usable_lba: u64,
    pub last_usable_lba: u64,
    pub table_fingerprint: String,
    pub partitions: Vec<DiskPartition>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PartitionPlanRequest {
    /// Orchard boot contract requires >= 1 GiB FAT32 XBOOTLDR (shared if one already exists).
    pub boot_mib: u64,
    pub vendor_mib: u64,
    pub system_mib: u64,
    pub min_userdata_gib: u64,
}

impl Default for PartitionPlanRequest {
    fn default() -> Self {
        Self {
            boot_mib: 1024,
            vendor_mib: 1024,
            // LineageOS 24 system.img is ~3 GiB; leaves room for larger GSIs.
            system_mib: 6144,
            min_userdata_gib: 6,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PartitionAction {
    pub label: String,
    pub filesystem: String,
    pub type_guid: String,
    pub start_lba: u64,
    pub end_lba: u64,
    pub size_bytes: u64,
    /// PARTUUID given to the new partition; the boot entry's `root=` names it.
    pub partuuid: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PartitionPlan {
    pub device_path: String,
    pub expected_fingerprint: String,
    pub reuse_existing_xbootldr: Option<u32>,
    pub actions: Vec<PartitionAction>,
}

impl PartitionPlan {
    /// Verifies that the live disk matches the plan's fingerprint and that no planned
    /// partition overlaps any protected Apple APFS container.
    pub fn verify_against(&self, disk: &DiskSnapshot) -> Result<(), PartitionError> {
        if self.expected_fingerprint != disk.table_fingerprint {
            return Err(PartitionError::StaleFingerprint {
                expected: self.expected_fingerprint.clone(),
                actual: disk.table_fingerprint.clone(),
            });
        }
        for action in &self.actions {
            if action.start_lba < disk.first_usable_lba
                || action.end_lba > disk.last_usable_lba
                || action.end_lba < action.start_lba
            {
                return Err(PartitionError::OutsideDisk(action.label.clone()));
            }
            for existing in &disk.partitions {
                if action.start_lba <= existing.end_lba && action.end_lba >= existing.start_lba {
                    if existing.is_apfs() {
                        return Err(PartitionError::OverlapsApfs {
                            label: existing.label.clone(),
                            start: action.start_lba,
                            end: action.end_lba,
                        });
                    }
                    return Err(PartitionError::OverlapsExisting {
                        planned: action.label.clone(),
                        existing: existing.label.clone(),
                    });
                }
            }
        }
        Ok(())
    }

    pub fn action(&self, label: &str) -> Option<&PartitionAction> {
        self.actions.iter().find(|a| a.label == label)
    }
}

fn new_partuuid() -> String {
    uuid::Uuid::new_v4().to_string()
}

fn align_up(value: u64, alignment: u64) -> u64 {
    if alignment == 0 {
        return value;
    }
    let rem = value % alignment;
    if rem == 0 {
        value
    } else {
        value + (alignment - rem)
    }
}

/// Computes an Orchard-boot-contract-compatible GPT layout (`loi_boot` XBOOTLDR if none exists,
/// `loi_vendor`, `loi_system` DPS ARM64 root, `loi_userdata`) strictly inside unallocated free space,
/// refusing to touch APFS. If an Orchard XBOOTLDR partition already exists (e.g. dual-booting with
/// Omarchy A), it is reused instead of creating a second XBOOTLDR.
pub fn plan_android_layout(
    disk: &DiskSnapshot,
    req: &PartitionPlanRequest,
) -> Result<PartitionPlan, PartitionError> {
    if disk.block_size == 0 || !disk.block_size.is_power_of_two() {
        return Err(PartitionError::InvalidBlockSize(disk.block_size));
    }
    let existing_xbootldr = disk
        .partitions
        .iter()
        .find(|p| p.is_xbootldr())
        .map(|p| p.index);
    if existing_xbootldr.is_none() && req.boot_mib < 1024 {
        return Err(PartitionError::BootPartitionTooSmall(req.boot_mib));
    }

    let align_lbas = (MIB / disk.block_size).max(1);
    let highest_end = disk
        .partitions
        .iter()
        .map(|p| p.end_lba + 1)
        .max()
        .unwrap_or(disk.first_usable_lba);

    let free_start = align_up(highest_end.max(disk.first_usable_lba), align_lbas);
    let free_end = disk.last_usable_lba;

    let boot_bytes = if existing_xbootldr.is_some() {
        0
    } else {
        req.boot_mib * MIB
    };
    let vendor_bytes = req.vendor_mib * MIB;
    let system_bytes = req.system_mib * MIB;
    let min_userdata_bytes = req.min_userdata_gib * GIB;
    let required_bytes = boot_bytes + vendor_bytes + system_bytes + min_userdata_bytes;

    let available_bytes = free_end
        .saturating_sub(free_start)
        .saturating_mul(disk.block_size);

    if available_bytes < required_bytes {
        return Err(PartitionError::InsufficientFreeSpace {
            required_bytes,
            available_bytes,
        });
    }

    let mut cursor = free_start;
    let mut actions = Vec::with_capacity(4);

    if existing_xbootldr.is_none() {
        let lbas = boot_bytes / disk.block_size;
        let start = cursor;
        let end = start + lbas - 1;
        actions.push(PartitionAction {
            label: LABEL_BOOT.into(),
            filesystem: "fat32".into(),
            type_guid: XBOOTLDR_TYPE_GUID.into(),
            start_lba: start,
            end_lba: end,
            size_bytes: boot_bytes,
            partuuid: new_partuuid(),
        });
        cursor = align_up(end + 1, align_lbas);
    }

    let android_specs = [
        (LABEL_VENDOR, "ext4", LINUX_FS_TYPE_GUID, vendor_bytes),
        (
            LABEL_SYSTEM,
            "raw-gsi",
            DPS_ARM64_ROOT_TYPE_GUID,
            system_bytes,
        ),
    ];

    for (label, fs, guid, size_bytes) in android_specs {
        let lbas = size_bytes / disk.block_size;
        let start = cursor;
        let end = start + lbas - 1;
        actions.push(PartitionAction {
            label: label.into(),
            filesystem: fs.into(),
            type_guid: guid.into(),
            start_lba: start,
            end_lba: end,
            size_bytes,
            partuuid: new_partuuid(),
        });
        cursor = align_up(end + 1, align_lbas);
    }

    let userdata_start = cursor;
    let userdata_end = free_end;
    let userdata_bytes = (userdata_end - userdata_start + 1) * disk.block_size;
    actions.push(PartitionAction {
        label: LABEL_USERDATA.into(),
        filesystem: "ext4".into(),
        type_guid: LINUX_FS_TYPE_GUID.into(),
        start_lba: userdata_start,
        end_lba: userdata_end,
        size_bytes: userdata_bytes,
        partuuid: new_partuuid(),
    });

    let plan = PartitionPlan {
        device_path: disk.device_path.clone(),
        expected_fingerprint: disk.table_fingerprint.clone(),
        reuse_existing_xbootldr: existing_xbootldr,
        actions,
    };
    plan.verify_against(disk)?;
    Ok(plan)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_64g_disk(apfs_gib: u64, with_xbootldr: bool) -> DiskSnapshot {
        let block_size = 4096;
        let total_lbas = (64 * GIB) / block_size;
        let apfs_end = (apfs_gib * GIB) / block_size;
        let mut partitions = vec![DiskPartition {
            index: 1,
            label: "Container".into(),
            type_guid: APFS_PARTITION_TYPE_GUID.into(),
            start_lba: 6,
            end_lba: apfs_end,
            partuuid: None,
        }];
        if with_xbootldr {
            let boot_start = apfs_end + 256;
            let boot_end = boot_start + (GIB / block_size) - 1;
            partitions.push(DiskPartition {
                index: 2,
                label: "OrchardBoot".into(),
                type_guid: XBOOTLDR_TYPE_GUID.into(),
                start_lba: boot_start,
                end_lba: boot_end,
                partuuid: None,
            });
        }
        DiskSnapshot {
            device_path: "/dev/nvme0n1".into(),
            block_size,
            total_lbas,
            first_usable_lba: 6,
            last_usable_lba: total_lbas - 6,
            table_fingerprint: "sha256:test-table".into(),
            partitions,
        }
    }

    #[test]
    fn plans_xbootldr_and_android_partitions_after_apfs() {
        let disk = sample_64g_disk(40, false);
        let plan = plan_android_layout(&disk, &PartitionPlanRequest::default()).unwrap();
        assert_eq!(plan.reuse_existing_xbootldr, None);
        assert_eq!(plan.actions.len(), 4);
        assert_eq!(plan.actions[0].type_guid, XBOOTLDR_TYPE_GUID);
        assert_eq!(plan.actions[2].type_guid, DPS_ARM64_ROOT_TYPE_GUID);
        assert!(plan.actions[0].start_lba > disk.partitions[0].end_lba);
        let uuids: std::collections::HashSet<_> =
            plan.actions.iter().map(|a| a.partuuid.as_str()).collect();
        assert_eq!(uuids.len(), 4);
        assert!(plan.action(LABEL_SYSTEM).is_some());
    }

    #[test]
    fn rejects_plans_over_any_existing_partition() {
        let disk = sample_64g_disk(40, true);
        let mut plan = plan_android_layout(&disk, &PartitionPlanRequest::default()).unwrap();
        plan.actions[0].start_lba = disk.partitions[1].start_lba;
        assert!(matches!(
            plan.verify_against(&disk),
            Err(PartitionError::OverlapsExisting { .. })
        ));
        plan.actions[0].start_lba = 0;
        assert!(matches!(
            plan.verify_against(&disk),
            Err(PartitionError::OutsideDisk(_))
        ));
    }

    #[test]
    fn reuses_existing_orchard_xbootldr_for_dual_boot() {
        let disk = sample_64g_disk(40, true);
        let plan = plan_android_layout(&disk, &PartitionPlanRequest::default()).unwrap();
        assert_eq!(plan.reuse_existing_xbootldr, Some(2));
        assert_eq!(plan.actions.len(), 3);
        assert_eq!(plan.actions[0].label, "loi_vendor");
    }

    #[test]
    fn refuses_disk_without_free_space() {
        let disk = sample_64g_disk(60, false);
        let err = plan_android_layout(&disk, &PartitionPlanRequest::default()).unwrap_err();
        assert!(matches!(err, PartitionError::InsufficientFreeSpace { .. }));
    }
}
