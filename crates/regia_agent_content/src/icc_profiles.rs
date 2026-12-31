// SPDX-License-Identifier: MPL-2.0
//! `platform.icc_profiles`: the ICC profiles installed on the host (ADR-16019, book
//! `agents/icc-profiles.md`).

use regia_platform::icc::{IccScan, InstalledIccProfile, installed_icc_profiles};
use serde_json::{Value, json};

use crate::protocol::RpcError;

/// Scans the OS's profile folders now and lists what is there.
pub fn icc_profiles(_params: &Value) -> Result<Value, RpcError> {
    Ok(scan_json(&installed_icc_profiles()))
}

fn scan_json(scan: &IccScan) -> Value {
    json!({
        "folders": scan.folders.iter().map(|p| p.display().to_string()).collect::<Vec<_>>(),
        "profiles": scan.profiles.iter().map(profile_json).collect::<Vec<_>>(),
        "rejected": scan.rejected.iter().map(|r| json!({
            "path": r.path.display().to_string(),
            "code": r.error.code(),
            "error": r.error.to_string(),
        })).collect::<Vec<_>>(),
        "duplicates": scan.duplicates,
        "truncated": scan.truncated,
    })
}

fn profile_json(profile: &InstalledIccProfile) -> Value {
    let tag = |bytes: [u8; 4]| String::from_utf8_lossy(&bytes).trim_end().to_owned();
    let header = &profile.header;
    json!({
        "name": profile.name,
        "path": profile.path.display().to_string(),
        "class": header.class.name(),
        "version": format!("{}.{}", header.version[0], header.version[1]),
        "color_space": tag(header.color_space),
        "pcs": tag(header.pcs),
        "size": header.size,
        "id": profile.id.iter().map(|b| format!("{b:02x}")).collect::<String>(),
        "id_checked": profile.id_checked,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use regia_platform::icc::{IccError, RejectedIccFile};

    #[test]
    fn a_refused_file_is_listed_with_its_code() {
        let scan = IccScan {
            folders: vec!["/fixture".into()],
            rejected: vec![RejectedIccFile {
                path: "/fixture/a.icc".into(),
                error: IccError::BadSignature,
            }],
            duplicates: 2,
            ..IccScan::default()
        };
        let out = scan_json(&scan);
        assert_eq!(out["rejected"][0]["code"], json!("bad_signature"));
        assert_eq!(out["duplicates"], json!(2));
        assert_eq!(out["profiles"], json!([]));
    }

    #[test]
    fn the_host_scan_has_the_documented_keys() {
        let out = icc_profiles(&json!({})).expect("scan");
        for key in ["folders", "profiles", "rejected"] {
            assert!(out[key].is_array(), "{key}");
        }
        assert!(out["truncated"].is_boolean());
    }
}
