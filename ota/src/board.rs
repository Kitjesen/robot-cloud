use crate::manifest::{hardware_revision_matches, is_universal_hardware_revision};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::{fs, path::Path};

pub const DEFAULT_BOARD_PROFILE_PATH: &str = "/etc/doso/board-profile.json";
pub const BOARD_PROFILE_ENV: &str = "DOSO_BOARD_PROFILE";

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
pub enum SystemSlotBackendKind {
    #[default]
    #[serde(rename = "userspace-only", alias = "userspace_only")]
    UserspaceOnly,
    #[serde(rename = "rauc")]
    Rauc,
    #[serde(rename = "uboot-ab", alias = "u-boot-ab", alias = "uboot_ab")]
    UBootAb,
}

impl SystemSlotBackendKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::UserspaceOnly => "userspace-only",
            Self::Rauc => "rauc",
            Self::UBootAb => "uboot-ab",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct BoardProfile {
    pub board_id: String,
    pub soc: String,
    pub arch: String,
    pub hardware_revision: String,
    #[serde(default)]
    pub compatible_hardware_revisions: Vec<String>,
    #[serde(default)]
    pub can_interface: String,
    #[serde(default)]
    pub audio_device: String,
    #[serde(default)]
    pub system_slot_backend: SystemSlotBackendKind,
    #[serde(default)]
    pub notes: String,
}

impl BoardProfile {
    pub fn rdk_s100p() -> Self {
        Self {
            board_id: "rdk-s100p".into(),
            soc: "RDK S100P".into(),
            arch: "aarch64".into(),
            hardware_revision: "rdk-s100p".into(),
            compatible_hardware_revisions: vec!["rdk-s100p".into(), "arm64-universal".into()],
            can_interface: "can0".into(),
            audio_device: "usb-esp32-audio".into(),
            system_slot_backend: SystemSlotBackendKind::UserspaceOnly,
            notes: "Built-in default profile for RDK S100P".into(),
        }
    }

    pub fn rk3588() -> Self {
        Self {
            board_id: "rk3588".into(),
            soc: "RK3588".into(),
            arch: "aarch64".into(),
            hardware_revision: "rk3588".into(),
            compatible_hardware_revisions: vec!["rk3588".into(), "arm64-universal".into()],
            can_interface: "can0".into(),
            audio_device: "usb-esp32-audio".into(),
            system_slot_backend: SystemSlotBackendKind::UserspaceOnly,
            notes: "Built-in default profile for RK3588".into(),
        }
    }

    pub fn generic_arm64(hardware_revision: Option<&str>) -> Self {
        let rev = hardware_revision
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("arm64-universal")
            .to_owned();
        let mut compat = Vec::new();
        if rev != "arm64-universal" {
            compat.push(rev.clone());
        }
        compat.push("arm64-universal".into());
        Self {
            board_id: "generic-arm64".into(),
            soc: "generic-arm64".into(),
            arch: "aarch64".into(),
            hardware_revision: rev,
            compatible_hardware_revisions: compat,
            can_interface: "can0".into(),
            audio_device: "default".into(),
            system_slot_backend: SystemSlotBackendKind::UserspaceOnly,
            notes: "Built-in fallback profile for generic ARM64 board".into(),
        }
    }

    pub fn default_for_revision(hw_rev: &str) -> Self {
        match hw_rev.trim().to_ascii_lowercase().as_str() {
            "rdk-s100p" => Self::rdk_s100p(),
            "rk3588" => Self::rk3588(),
            "" => Self::generic_arm64(None),
            _ => Self::generic_arm64(Some(hw_rev)),
        }
    }

    pub fn validate(&self) -> Result<()> {
        ensure!(
            !self.board_id.trim().is_empty(),
            "board_profile_board_id_empty"
        );
        ensure!(!self.soc.trim().is_empty(), "board_profile_soc_empty");
        ensure!(!self.arch.trim().is_empty(), "board_profile_arch_empty");
        ensure!(
            !self.hardware_revision.trim().is_empty(),
            "board_profile_hardware_revision_empty"
        );
        Ok(())
    }

    pub fn load_from_path(path: &Path) -> Result<Self> {
        let raw = fs::read_to_string(path)
            .with_context(|| format!("read board profile {}", path.display()))?;
        let profile: Self = serde_json::from_str(&raw)
            .with_context(|| format!("parse board profile {}", path.display()))?;
        profile.validate()?;
        Ok(profile)
    }

    pub fn load_from_path_or_default(path: &Path, fallback_hw_rev: &str) -> Result<Self> {
        if path.exists() {
            Self::load_from_path(path)
        } else {
            Ok(Self::default_for_revision(fallback_hw_rev))
        }
    }

    pub fn load_from_env(fallback_hw_rev: &str) -> Result<Self> {
        let path = std::env::var_os(BOARD_PROFILE_ENV)
            .filter(|v| !v.is_empty())
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|| std::path::PathBuf::from(DEFAULT_BOARD_PROFILE_PATH));
        Self::load_from_path_or_default(&path, fallback_hw_rev)
    }

    /// Returns true if a release targeting `manifest_hw` is allowed to install on this board.
    /// Honors `arm64-universal` / `*` / `any`, the board's primary `hardware_revision`, and all
    /// declared `compatible_hardware_revisions`.
    pub fn is_hardware_revision_compatible(&self, manifest_hw: &str) -> bool {
        if is_universal_hardware_revision(manifest_hw)
            || hardware_revision_matches(manifest_hw, &self.hardware_revision)
        {
            return true;
        }
        let target = manifest_hw.trim();
        self.compatible_hardware_revisions
            .iter()
            .any(|rev| rev.trim() == target)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_canonical_board_profile_json_and_system_slot_backends() {
        let raw = r#"{
            "boardId": "rk3588",
            "soc": "Rockchip RK3588",
            "arch": "aarch64",
            "hardwareRevision": "rk3588",
            "compatibleHardwareRevisions": ["rk3588", "rk3588-evt", "arm64-universal"],
            "canInterface": "can0",
            "audioDevice": "usb-esp32-audio",
            "systemSlotBackend": "uboot-ab",
            "notes": "RK3588 production board"
        }"#;
        let profile: BoardProfile = serde_json::from_str(raw).unwrap();
        profile.validate().unwrap();
        assert_eq!(profile.board_id, "rk3588");
        assert_eq!(profile.soc, "Rockchip RK3588");
        assert_eq!(profile.arch, "aarch64");
        assert_eq!(profile.hardware_revision, "rk3588");
        assert_eq!(profile.system_slot_backend, SystemSlotBackendKind::UBootAb);
        assert!(profile.is_hardware_revision_compatible("rk3588"));
        assert!(profile.is_hardware_revision_compatible("rk3588-evt"));
        assert!(profile.is_hardware_revision_compatible("arm64-universal"));
        assert!(!profile.is_hardware_revision_compatible("rdk-s100p"));

        let roundtrip = serde_json::to_value(&profile).unwrap();
        assert_eq!(roundtrip["boardId"], "rk3588");
        assert_eq!(roundtrip["systemSlotBackend"], "uboot-ab");
    }

    #[test]
    fn loads_from_file_and_falls_back_gracefully_when_missing() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("missing-board-profile.json");
        let fallback_s100p =
            BoardProfile::load_from_path_or_default(&missing, "rdk-s100p").unwrap();
        assert_eq!(fallback_s100p.board_id, "rdk-s100p");
        assert_eq!(
            fallback_s100p.system_slot_backend,
            SystemSlotBackendKind::UserspaceOnly
        );

        let fallback_rk = BoardProfile::load_from_path_or_default(&missing, "rk3588").unwrap();
        assert_eq!(fallback_rk.board_id, "rk3588");
        assert!(fallback_rk.is_hardware_revision_compatible("arm64-universal"));
        assert!(!fallback_rk.is_hardware_revision_compatible("rdk-s100p"));

        let fallback_generic =
            BoardProfile::load_from_path_or_default(&missing, "custom-rev1").unwrap();
        assert_eq!(fallback_generic.board_id, "generic-arm64");
        assert_eq!(fallback_generic.hardware_revision, "custom-rev1");
        assert!(fallback_generic.is_hardware_revision_compatible("custom-rev1"));
        assert!(fallback_generic.is_hardware_revision_compatible("arm64-universal"));

        let profile_file = dir.path().join("board-profile.json");
        fs::write(
            &profile_file,
            serde_json::to_string_pretty(&BoardProfile::rk3588()).unwrap(),
        )
        .unwrap();
        let loaded = BoardProfile::load_from_path_or_default(&profile_file, "rdk-s100p").unwrap();
        assert_eq!(loaded.board_id, "rk3588");

        let bad_file = dir.path().join("bad.json");
        fs::write(
            &bad_file,
            r#"{"boardId": "", "soc": "x", "arch": "aarch64", "hardwareRevision": "rk3588"}"#,
        )
        .unwrap();
        assert!(BoardProfile::load_from_path_or_default(&bad_file, "rk3588").is_err());
    }
}
