//! Device identity and friendly name formatting for TIDAL Connect.

use md5::{Digest as _, Md5};
use music::connect::Naming;

pub(super) const MODEL_NAME: &str = "Sonora";
const DEVICE_NAME: &str = "Sonora";
const FALLBACK_ID: &str = "sonora-tidal-connect";

/// Computes a stable 32-character lowercase hex device id matching tidal-connect-ng's
/// `DeviceInfo::deviceId("", "")`: `md5(md5("tisoc" + machine_id + "cosit"))`.
/// Set `TIDAL_CONNECT_DEVICE_ID` to override the seed when running multiple instances on one host.
pub(super) fn device_id() -> String {
    if let Ok(override_id) = std::env::var("TIDAL_CONNECT_DEVICE_ID") {
        let trimmed = override_id.trim();
        if !trimmed.is_empty() {
            let base = md5_hex(&format!("tisoc{trimmed}cosit"));
            return md5_hex(&base);
        }
    }
    let raw = machine_id().unwrap_or_else(|| {
        let host = gethostname::gethostname().to_string_lossy().into_owned();
        if host.is_empty() {
            FALLBACK_ID.to_owned()
        } else {
            host
        }
    });
    let base = md5_hex(&format!("tisoc{raw}cosit"));
    md5_hex(&base)
}

/// Formats how Sonora appears in TIDAL's device picker.
pub(super) fn device_name(naming: &Naming) -> String {
    let host = || {
        let name = gethostname::gethostname();
        let name = name.to_string_lossy();
        let name = name.trim();
        (!name.is_empty()).then(|| name.to_owned())
    };
    let both = || match host() {
        Some(host) => format!("{DEVICE_NAME} ({host})"),
        None => DEVICE_NAME.to_owned(),
    };
    match naming {
        Naming::App => DEVICE_NAME.to_owned(),
        Naming::AppOnComputer => both(),
        Naming::Computer => host().unwrap_or_else(|| DEVICE_NAME.to_owned()),
        Naming::Custom(custom) => match custom.trim() {
            "" => both(),
            name => name.to_owned(),
        },
    }
}

fn md5_hex(input: &str) -> String {
    let digest = Md5::digest(input.as_bytes());
    let mut out = String::with_capacity(digest.len() * 2);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{byte:02x}");
    }
    out
}

#[cfg(target_os = "linux")]
fn machine_id() -> Option<String> {
    for path in ["/etc/machine-id", "/var/lib/dbus/machine-id"] {
        if let Ok(content) = std::fs::read_to_string(path) {
            let trimmed = content.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_owned());
            }
        }
    }
    None
}

#[cfg(not(target_os = "linux"))]
fn machine_id() -> Option<String> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn md5_hex_matches_known_digest() {
        assert_eq!(md5_hex("tisocabc123cosit").len(), 32);
        assert_eq!(md5_hex(""), "d41d8cd98f00b204e9800998ecf8427e");
    }

    #[test]
    fn device_id_is_32_lowercase_hex() {
        let id = device_id();
        assert_eq!(id.len(), 32);
        assert!(id.chars().all(|c| matches!(c, '0'..='9' | 'a'..='f')));
    }

    #[test]
    fn device_name_custom_trims_and_falls_back() {
        assert_eq!(device_name(&Naming::App), "Sonora");
        assert_eq!(
            device_name(&Naming::Custom("  Living Room  ".to_owned())),
            "Living Room"
        );
        assert!(!device_name(&Naming::Custom("   ".to_owned())).is_empty());
    }
}
