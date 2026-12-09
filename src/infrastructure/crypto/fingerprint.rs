//! Trait and factory for platform-specific hardware fingerprint collectors.

use crate::domain::crypto::{FingerprintError, HardwareFingerprint};
use std::path::Path;

/// Contract for collecting hardware machine identifiers on a host.
pub trait FingerprintCollector: Send + Sync {
    /// Collects hardware probes and constructs a validated `HardwareFingerprint`.
    fn collect(&self) -> Result<HardwareFingerprint, FingerprintError>;
}

/// Detects the current platform and returns the appropriate hardware collector.
pub fn get_platform_collector() -> Box<dyn FingerprintCollector> {
    #[cfg(target_os = "windows")]
    {
        Box::new(super::windows::WindowsFingerprintCollector::new())
    }

    #[cfg(target_os = "android")]
    {
        Box::new(super::termux::AndroidTermuxFingerprintCollector::new())
    }

    #[cfg(not(any(target_os = "windows", target_os = "android")))]
    {
        if is_android_or_termux_environment() {
            Box::new(super::termux::AndroidTermuxFingerprintCollector::new())
        } else {
            Box::new(super::linux::LinuxFingerprintCollector::new())
        }
    }
}

/// Detects if execution is running on Android OS or inside Termux / Android container.
#[allow(dead_code)]
pub fn is_android_or_termux_environment() -> bool {
    #[cfg(target_os = "android")]
    {
        true
    }
    #[cfg(not(target_os = "android"))]
    {
        is_termux_environment()
            || Path::new("/system/build.prop").exists()
            || Path::new("/system/bin/getprop").exists()
    }
}

/// Detects if execution is running inside Android Termux.
#[allow(dead_code)]
pub fn is_termux_environment() -> bool {
    #[cfg(target_os = "android")]
    {
        true
    }
    #[cfg(not(target_os = "android"))]
    {
        std::env::var("TERMUX_VERSION").is_ok()
            || Path::new("/data/data/com.termux").exists()
            || std::env::var("PREFIX")
                .map(|p| p.contains("com.termux"))
                .unwrap_or(false)
    }
}

/// Parses SoC/CPU hardware identifiers from `/proc/cpuinfo` across x86, legacy ARM, and GKI ARM64 kernels.
///
/// When `include_vendor_prefix` is `true`, x86 `vendor_id` and `model name` are combined
/// (preserving legacy Linux fingerprint parity). On Android/Termux, only `model name` is used.
pub fn parse_proc_cpuinfo(content: &str, include_vendor_prefix: bool) -> Option<String> {
    let mut hardware = None;
    let mut model = None;
    let mut vendor = None;
    let mut implementer = None;
    let mut part = None;
    let mut architecture = None;

    for line in content.lines() {
        let trimmed = line.trim();
        let after_colon = || {
            trimmed
                .find(':')
                .map(|p| trimmed[p + 1..].trim().to_string())
        };
        if trimmed.starts_with("Hardware") && hardware.is_none() {
            hardware = after_colon();
        } else if trimmed.starts_with("model name") && model.is_none() {
            model = after_colon();
        } else if trimmed.starts_with("vendor_id") && vendor.is_none() {
            vendor = after_colon();
        } else if trimmed.starts_with("Model") && model.is_none() {
            model = after_colon();
        } else if trimmed.starts_with("CPU implementer") && implementer.is_none() {
            implementer = after_colon();
        } else if trimmed.starts_with("CPU part") && part.is_none() {
            part = after_colon();
        } else if trimmed.starts_with("CPU architecture") && architecture.is_none() {
            architecture = after_colon();
        }
    }

    if let Some(h) = hardware {
        return Some(h);
    }
    if include_vendor_prefix && let (Some(v), Some(m)) = (vendor.as_deref(), model.as_deref()) {
        return Some(format!("{v} {m}"));
    }
    if let Some(m) = model {
        return Some(m);
    }
    if let Some(v) = vendor
        && include_vendor_prefix
    {
        return Some(v);
    }
    if let (Some(imp), Some(prt)) = (implementer, part) {
        let arch = architecture.unwrap_or_else(|| "8".into());
        return Some(format!("arm:imp={imp}:part={prt}:arch={arch}"));
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_get_platform_collector_returns_valid_instance() {
        let collector = get_platform_collector();
        // Just verify trait object instantiates without panic
        assert!(std::any::type_name_of_val(&collector).contains("Box"));
    }

    #[test]
    fn test_environment_check_does_not_panic() {
        let _ = is_android_or_termux_environment();
        let _ = is_termux_environment();
    }
}
