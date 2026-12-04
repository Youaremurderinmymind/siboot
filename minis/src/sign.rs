//! Step 5: sign the IPA step 1 got (download.rs) for this iPhone, as Side by
//! Side does for another one: register the device, then isideload's
//! `sign_app` with the app group and no Increased Memory Limit
//! (`SideBySideView.signApp`).

use std::path::{Path, PathBuf};

use isideload::sideload::sideloader::MemoryLimit;

use crate::account::Session;
use crate::fail::{Fail, Result};
use crate::tunnel::DeviceInfo;
use crate::ui;
pub use crate::web::CertificateMode;

pub struct Signed {
    /// The signed `.app` folder, ready to upload.
    pub app_dir: PathBuf,
    pub bundle_id: String,
    pub name: String,
    /// `CFBundleShortVersionString`, when it has one.
    pub version: Option<String>,
    /// The provisioning profile the signature was made with, as it was
    /// embedded (`embedded.mobileprovision`). Exported beside a `.p12`, since
    /// most other signing tools want the pair.
    pub profile: Option<Vec<u8>>,
}

pub async fn sign(
    session: &mut Session,
    ipa: &Path,
    device: &DeviceInfo,
    certificate_mode: CertificateMode,
) -> Result<Signed> {
    ui::status("signing; this takes a while here");
    match certificate_mode {
        CertificateMode::Automatic => {}
        CertificateMode::ExistingOnly | CertificateMode::OwnP12 => {
            session.sideloader.use_existing_certificate_only();
        }
    }
    let (app_dir, _special) = session
        .sideloader
        .sign_app(
            ipa.to_path_buf(),
            None,
            MemoryLimit::Off,
            true,
            Some((device.name.as_str(), device.udid.as_str())),
            None,
        )
        .await
        .map_err(|e| {
            let text = crate::error_text::report_text(&e);
            Fail::new(sign_advice(&text), text)
        })?;
    let (bundle_id, name, version) = bundle_info(&app_dir)?;
    // The signer embeds the team's profile into the app; keep a copy so a
    // later export can hand out the certificate and its profile together.
    let profile = std::fs::read(app_dir.join("embedded.mobileprovision")).ok();
    ui::ok(&format!("signed {name} as {bundle_id}"));
    Ok(Signed {
        app_dir,
        bundle_id,
        name,
        version,
        profile,
    })
}

/// Advice for the refusals SideInstaller's own signing explains.
fn sign_advice(text: &str) -> String {
    if text.contains("No existing development certificate matches") {
        "The chosen certificate's private key doesn't match an active development certificate on this Apple team. Its matching private key is required to sign; nothing was created, imported, or revoked. Choose a .p12 whose key belongs to a certificate on this team.".into()
    } else if text.contains("No Payload directory") {
        "ไฟล์ที่เลือกไม่ใช่ IPA ที่สมบูรณ์ — ไม่พบโฟลเดอร์ Payload/ ข้างใน. มักเกิดจากไฟล์ยังโหลดจาก iCloud ไม่ครบ หรือไฟล์นั้นเป็น ZIP ธรรมดา. ให้เปิดไฟล์ในแอป Files ให้โหลดครบ (แตะค้าง → ดาวน์โหลด) แล้วเลือกใหม่, หรืออัปโหลด IPA ที่ดาวน์โหลดมาจริง ๆ".into()
    } else if text.starts_with("device registration failed") {
        "Apple wouldn't register this iPhone with your developer team, so it won't issue a \
         provisioning profile."
            .into()
    } else if text.contains("7460") {
        "Apple won't issue a signing certificate: it says one already exists (error 7460).".into()
    } else if text.contains("9401")
        || text
            .to_ascii_lowercase()
            .contains("maximum number of app ids")
    {
        "This Apple Account has reached its limit of App IDs for the week. Wait for one to expire, \
         or use another account."
            .into()
    } else {
        "Signing failed.".into()
    }
}

/// Bundle id, Home Screen name and version of the signed app.
fn bundle_info(app_dir: &Path) -> Result<(String, String, Option<String>)> {
    let info: plist::Dictionary = plist::from_file(app_dir.join("Info.plist"))
        .map_err(|e| Fail::new("The signed app has no readable Info.plist.", e.to_string()))?;
    let text = |key: &str| {
        info.get(key)
            .and_then(|v| v.as_string())
            .map(str::to_string)
    };
    let bundle_id = text("CFBundleIdentifier").ok_or_else(|| {
        Fail::new(
            "The signed app has no bundle identifier.",
            "CFBundleIdentifier missing",
        )
    })?;
    let name = text("CFBundleDisplayName")
        .filter(|n| !n.is_empty())
        .or_else(|| text("CFBundleName"))
        .unwrap_or_else(|| "SideInstaller".into());
    let version = text("CFBundleShortVersionString").filter(|v| !v.is_empty());
    Ok((bundle_id, name, version))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn existing_only_mismatch_advice_explains_the_missing_private_key() {
        let advice = sign_advice(
            "No existing development certificate matches the private key already stored",
        );
        assert!(advice.contains("matching private key"));
        assert!(advice.contains("nothing was created, imported, or revoked"));
    }

    #[test]
    fn the_bundle_id_and_name_come_from_info_plist() {
        let dir = std::env::temp_dir().join(format!(
            "siboot-app-{}/SideInstaller.app",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let mut info = plist::Dictionary::new();
        info.insert(
            "CFBundleIdentifier".into(),
            "com.frizzlem.sideinstaller.ABCDE12345".into(),
        );
        info.insert("CFBundleName".into(), "SideInstaller".into());
        plist::to_file_xml(dir.join("Info.plist"), &info).unwrap();
        let (id, name, version) = bundle_info(&dir).unwrap();
        assert_eq!(id, "com.frizzlem.sideinstaller.ABCDE12345");
        assert_eq!(name, "SideInstaller");
        assert_eq!(version, None);
        info.insert("CFBundleShortVersionString".into(), "1.7.0".into());
        plist::to_file_xml(dir.join("Info.plist"), &info).unwrap();
        assert_eq!(bundle_info(&dir).unwrap().2.as_deref(), Some("1.7.0"));
    }
}
