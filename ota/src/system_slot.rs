use crate::board::SystemSlotBackendKind;
use anyhow::{Result, bail, ensure};
use serde::{Deserialize, Serialize};
use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum SystemSlotId {
    A,
    B,
}

impl SystemSlotId {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::A => "a",
            Self::B => "b",
        }
    }

    pub fn other(self) -> Self {
        match self {
            Self::A => Self::B,
            Self::B => Self::A,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct SystemSlotStatus {
    pub backend: String,
    pub os_ab_supported: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_slot: Option<SystemSlotId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inactive_slot: Option<SystemSlotId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub boot_good: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_image_version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct StagedSystemImage {
    pub target_slot: SystemSlotId,
    pub image_path: PathBuf,
    pub version: String,
    pub sha256: String,
}

/// Pluggable OS-level A/B slot backend abstraction.
///
/// Today's RDK S100P and initial RK3588 brings up use `UserspaceOnlyBackend` (atomic symlink slots
/// under `/opt/doso/components`). When OS-level rootfs/kernel A/B is enabled on RK3588 via RAUC or
/// U-Boot A/B, the concrete backend plugs into this trait without changing cloud or manifest wire
/// contracts.
pub trait SystemSlotBackend: Send + Sync {
    fn backend_name(&self) -> &'static str;
    fn probe_status(&self) -> Result<SystemSlotStatus>;
    fn stage_system_image(
        &self,
        image_path: &Path,
        version: &str,
        expected_sha256: &str,
    ) -> Result<StagedSystemImage>;
    fn activate_slot(&self, slot: SystemSlotId) -> Result<()>;
    fn mark_boot_good(&self) -> Result<()>;
    fn trigger_rollback(&self, reason: &str) -> Result<()>;
}

fn validate_stage_inputs(image_path: &Path, version: &str, expected_sha256: &str) -> Result<()> {
    ensure!(
        image_path.is_file(),
        "system_image_not_found: {}",
        image_path.display()
    );
    ensure!(!version.trim().is_empty(), "system_image_version_empty");
    ensure!(
        expected_sha256.len() == 64 && expected_sha256.bytes().all(|b| b.is_ascii_hexdigit()),
        "system_image_sha256_invalid"
    );
    Ok(())
}

/// Default backend for boards that manage userspace OTA releases atomically via symlinks without
/// OS-level rootfs A/B switching.
#[derive(Debug, Clone, Default)]
pub struct UserspaceOnlyBackend;

impl SystemSlotBackend for UserspaceOnlyBackend {
    fn backend_name(&self) -> &'static str {
        "userspace-only"
    }

    fn probe_status(&self) -> Result<SystemSlotStatus> {
        Ok(SystemSlotStatus {
            backend: self.backend_name().to_owned(),
            os_ab_supported: false,
            active_slot: None,
            inactive_slot: None,
            boot_good: Some(true),
            active_image_version: None,
            detail: Some("userspace_atomic_symlinks_only".into()),
        })
    }

    fn stage_system_image(
        &self,
        _image_path: &Path,
        _version: &str,
        _expected_sha256: &str,
    ) -> Result<StagedSystemImage> {
        bail!("system_slot_os_ab_unsupported: backend=userspace-only")
    }

    fn activate_slot(&self, _slot: SystemSlotId) -> Result<()> {
        bail!("system_slot_os_ab_unsupported: backend=userspace-only")
    }

    fn mark_boot_good(&self) -> Result<()> {
        Ok(())
    }

    fn trigger_rollback(&self, _reason: &str) -> Result<()> {
        bail!("system_slot_os_ab_unsupported: backend=userspace-only")
    }
}

/// Structured adapter stub for RAUC-managed rootfs A/B partitions (RK3588 OS-level OTA target).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RaucSlotBackend {
    pub rauc_bin: PathBuf,
    pub system_conf: PathBuf,
    pub slot_a_name: String,
    pub slot_b_name: String,
}

impl Default for RaucSlotBackend {
    fn default() -> Self {
        Self {
            rauc_bin: PathBuf::from("/usr/bin/rauc"),
            system_conf: PathBuf::from("/etc/rauc/system.conf"),
            slot_a_name: "rootfs.0".into(),
            slot_b_name: "rootfs.1".into(),
        }
    }
}

impl RaucSlotBackend {
    pub fn rauc_slot_name(&self, slot: SystemSlotId) -> &str {
        match slot {
            SystemSlotId::A => &self.slot_a_name,
            SystemSlotId::B => &self.slot_b_name,
        }
    }
}

impl SystemSlotBackend for RaucSlotBackend {
    fn backend_name(&self) -> &'static str {
        "rauc"
    }

    fn probe_status(&self) -> Result<SystemSlotStatus> {
        let ready = self.rauc_bin.exists() && self.system_conf.exists();
        let detail = if ready {
            format!(
                "rauc_adapter_stub: slots=({},{})",
                self.slot_a_name, self.slot_b_name
            )
        } else {
            format!(
                "rauc_adapter_stub_unprovisioned: bin={} conf={}",
                self.rauc_bin.display(),
                self.system_conf.display()
            )
        };
        Ok(SystemSlotStatus {
            backend: self.backend_name().to_owned(),
            os_ab_supported: true,
            active_slot: None,
            inactive_slot: None,
            boot_good: None,
            active_image_version: None,
            detail: Some(detail),
        })
    }

    fn stage_system_image(
        &self,
        image_path: &Path,
        version: &str,
        expected_sha256: &str,
    ) -> Result<StagedSystemImage> {
        validate_stage_inputs(image_path, version, expected_sha256)?;
        bail!(
            "rauc_backend_not_implemented: stage {} (version={})",
            image_path.display(),
            version
        )
    }

    fn activate_slot(&self, slot: SystemSlotId) -> Result<()> {
        bail!(
            "rauc_backend_not_implemented: activate slot={} ({})",
            slot.as_str(),
            self.rauc_slot_name(slot)
        )
    }

    fn mark_boot_good(&self) -> Result<()> {
        bail!("rauc_backend_not_implemented: mark_boot_good")
    }

    fn trigger_rollback(&self, reason: &str) -> Result<()> {
        bail!("rauc_backend_not_implemented: trigger_rollback (reason={reason})")
    }
}

/// Structured adapter stub for U-Boot environment A/B partition switching (RK3588 eMMC/NVMe A/B).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UBootAbSlotBackend {
    pub fw_printenv_bin: PathBuf,
    pub fw_setenv_bin: PathBuf,
    pub slot_var: String,
    pub bootcount_var: String,
    pub slot_a_device: PathBuf,
    pub slot_b_device: PathBuf,
}

impl Default for UBootAbSlotBackend {
    fn default() -> Self {
        Self {
            fw_printenv_bin: PathBuf::from("/usr/bin/fw_printenv"),
            fw_setenv_bin: PathBuf::from("/usr/bin/fw_setenv"),
            slot_var: "doso_boot_slot".into(),
            bootcount_var: "bootcount".into(),
            slot_a_device: PathBuf::from("/dev/mmcblk0p2"),
            slot_b_device: PathBuf::from("/dev/mmcblk0p3"),
        }
    }
}

impl UBootAbSlotBackend {
    pub fn device_for_slot(&self, slot: SystemSlotId) -> &Path {
        match slot {
            SystemSlotId::A => &self.slot_a_device,
            SystemSlotId::B => &self.slot_b_device,
        }
    }
}

impl SystemSlotBackend for UBootAbSlotBackend {
    fn backend_name(&self) -> &'static str {
        "uboot-ab"
    }

    fn probe_status(&self) -> Result<SystemSlotStatus> {
        let ready = self.fw_printenv_bin.exists() && self.fw_setenv_bin.exists();
        let detail = if ready {
            format!(
                "uboot_ab_adapter_stub: var={} a={} b={}",
                self.slot_var,
                self.slot_a_device.display(),
                self.slot_b_device.display()
            )
        } else {
            format!(
                "uboot_ab_adapter_stub_unprovisioned: var={} printenv={}",
                self.slot_var,
                self.fw_printenv_bin.display()
            )
        };
        Ok(SystemSlotStatus {
            backend: self.backend_name().to_owned(),
            os_ab_supported: true,
            active_slot: None,
            inactive_slot: None,
            boot_good: None,
            active_image_version: None,
            detail: Some(detail),
        })
    }

    fn stage_system_image(
        &self,
        image_path: &Path,
        version: &str,
        expected_sha256: &str,
    ) -> Result<StagedSystemImage> {
        validate_stage_inputs(image_path, version, expected_sha256)?;
        bail!(
            "uboot_ab_backend_not_implemented: stage {} (version={})",
            image_path.display(),
            version
        )
    }

    fn activate_slot(&self, slot: SystemSlotId) -> Result<()> {
        bail!(
            "uboot_ab_backend_not_implemented: activate slot={} var={} device={}",
            slot.as_str(),
            self.slot_var,
            self.device_for_slot(slot).display()
        )
    }

    fn mark_boot_good(&self) -> Result<()> {
        bail!(
            "uboot_ab_backend_not_implemented: reset {}=0",
            self.bootcount_var
        )
    }

    fn trigger_rollback(&self, reason: &str) -> Result<()> {
        bail!("uboot_ab_backend_not_implemented: trigger_rollback (reason={reason})")
    }
}

pub fn system_slot_backend_for_kind(kind: SystemSlotBackendKind) -> Arc<dyn SystemSlotBackend> {
    match kind {
        SystemSlotBackendKind::UserspaceOnly => Arc::new(UserspaceOnlyBackend),
        SystemSlotBackendKind::Rauc => Arc::new(RaucSlotBackend::default()),
        SystemSlotBackendKind::UBootAb => Arc::new(UBootAbSlotBackend::default()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn userspace_only_backend_reports_status_and_blocks_os_ab_mutations() {
        let backend = system_slot_backend_for_kind(SystemSlotBackendKind::UserspaceOnly);
        assert_eq!(backend.backend_name(), "userspace-only");
        let status = backend.probe_status().unwrap();
        assert_eq!(status.backend, "userspace-only");
        assert!(!status.os_ab_supported);
        assert_eq!(status.boot_good, Some(true));
        backend.mark_boot_good().unwrap();

        let dir = tempfile::tempdir().unwrap();
        let img = dir.path().join("os.raucb");
        fs::write(&img, b"img").unwrap();
        let sha = "a".repeat(64);
        assert!(
            backend
                .stage_system_image(&img, "1.0.0", &sha)
                .unwrap_err()
                .to_string()
                .contains("system_slot_os_ab_unsupported")
        );
        assert!(backend.activate_slot(SystemSlotId::B).is_err());
        assert!(backend.trigger_rollback("test").is_err());
    }

    #[test]
    fn rauc_and_uboot_ab_stubs_validate_inputs_and_expose_structured_metadata() {
        let dir = tempfile::tempdir().unwrap();
        let img = dir.path().join("rk3588-os.img");
        fs::write(&img, b"image-bytes").unwrap();
        let valid_sha = "0123456789abcdef".repeat(4);

        let rauc = RaucSlotBackend::default();
        assert_eq!(rauc.backend_name(), "rauc");
        assert_eq!(rauc.rauc_slot_name(SystemSlotId::A), "rootfs.0");
        assert_eq!(rauc.rauc_slot_name(SystemSlotId::B), "rootfs.1");
        let rauc_status = rauc.probe_status().unwrap();
        assert!(rauc_status.os_ab_supported);
        assert_eq!(rauc_status.backend, "rauc");
        assert!(
            rauc.stage_system_image(&img, "2.0.0", "bad-sha")
                .unwrap_err()
                .to_string()
                .contains("system_image_sha256_invalid")
        );
        assert!(
            rauc.stage_system_image(&img, "2.0.0", &valid_sha)
                .unwrap_err()
                .to_string()
                .contains("rauc_backend_not_implemented")
        );
        assert!(rauc.activate_slot(SystemSlotId::B).is_err());
        assert!(rauc.mark_boot_good().is_err());
        assert!(rauc.trigger_rollback("boot_failed").is_err());

        let uboot = UBootAbSlotBackend::default();
        assert_eq!(uboot.backend_name(), "uboot-ab");
        assert_eq!(
            uboot.device_for_slot(SystemSlotId::A),
            Path::new("/dev/mmcblk0p2")
        );
        assert_eq!(
            uboot.device_for_slot(SystemSlotId::B),
            Path::new("/dev/mmcblk0p3")
        );
        let uboot_status = uboot.probe_status().unwrap();
        assert!(uboot_status.os_ab_supported);
        assert_eq!(uboot_status.backend, "uboot-ab");
        assert!(
            uboot
                .stage_system_image(&dir.path().join("missing.img"), "2.0.0", &valid_sha)
                .unwrap_err()
                .to_string()
                .contains("system_image_not_found")
        );
        assert!(
            uboot
                .stage_system_image(&img, "2.0.0", &valid_sha)
                .unwrap_err()
                .to_string()
                .contains("uboot_ab_backend_not_implemented")
        );
        assert!(uboot.activate_slot(SystemSlotId::A).is_err());
        assert!(uboot.mark_boot_good().is_err());
        assert!(uboot.trigger_rollback("kernel_panic").is_err());
        assert_eq!(SystemSlotId::A.other(), SystemSlotId::B);
        assert_eq!(SystemSlotId::B.other(), SystemSlotId::A);
    }
}
