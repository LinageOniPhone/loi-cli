use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArtifactDigest {
    pub file: String,
    pub bytes: u64,
    pub sha256: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReleaseIndex {
    pub schema: u32,
    pub kind: String,
    pub distro: String,
    pub release: ArtifactDigest,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReleaseManifest {
    pub schema: u32,
    pub kind: String,
    pub distro: String,
    pub name: String,
    pub version: String,
    pub android_version: String,
    pub lineage_version: String,
    pub boot_method: String,
    pub pongo: ArtifactDigest,
    pub m1n1: ArtifactDigest,
    pub recovery: ArtifactDigest,
    pub kernel: ArtifactDigest,
    pub vendor: ArtifactDigest,
    pub system_gsi: Option<ArtifactDigest>,
    pub boards: BTreeMap<String, ArtifactDigest>,
}

impl ReleaseManifest {
    pub fn to_toml_string(&self) -> Result<String, toml::ser::Error> {
        toml::to_string_pretty(self)
    }

    pub fn from_toml_str(input: &str) -> Result<Self, toml::de::Error> {
        toml::from_str(input)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips_release_manifest() {
        let dummy = |name: &str| ArtifactDigest {
            file: name.into(),
            bytes: 1234,
            sha256: "0".repeat(64),
            url: None,
        };
        let mut boards = BTreeMap::new();
        boards.insert("d22".into(), dummy("t8015-d22.dtb"));
        boards.insert("d221".into(), dummy("t8015-d221.dtb"));

        let manifest = ReleaseManifest {
            schema: 1,
            kind: "loi.install".into(),
            distro: "lineage-24-iphone-x".into(),
            name: "LinageOniPhone (LineageOS 24)".into(),
            version: "0.1.0".into(),
            android_version: "17".into(),
            lineage_version: "24.0".into(),
            boot_method: "checkm8-pongo-m1n1".into(),
            pongo: dummy("pongo.bin"),
            m1n1: dummy("m1n1.bin"),
            recovery: dummy("recovery-t8015.bin"),
            kernel: dummy("Image.gz"),
            vendor: dummy("vendor-a11.img"),
            system_gsi: Some(dummy("lineage-24-arm64-gsi.img")),
            boards,
        };

        let encoded = manifest.to_toml_string().unwrap();
        let decoded = ReleaseManifest::from_toml_str(&encoded).unwrap();
        assert_eq!(manifest, decoded);
    }
}
