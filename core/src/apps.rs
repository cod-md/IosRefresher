use idevice::{IdeviceService, installation_proxy::InstallationProxyClient};
use serde::{Deserialize, Serialize};

use crate::{Core, device::get_provider, error::AppError};

/// Metadata for a user app installed on the connected iOS/iPadOS device.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InstalledAppInfo {
    pub bundle_id: String,
    pub name: String,
    pub version: String,
    pub signer_identity: String,
    pub team_id: String,
    pub is_sideloaded: bool,
}

/// Metadata parsed from an `.ipa`'s `Payload/*.app/Info.plist`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct IpaMetadata {
    pub bundle_id: String,
    pub name: String,
    pub version: String,
}

fn is_developer_signed(signer: &str) -> bool {
    let lower = signer.to_ascii_lowercase();
    lower.contains("apple development")
        || lower.contains("iphone developer")
        || lower.contains("ios development")
}

impl Core {
    /// Lists installed user apps on the selected iOS device via `installation_proxy`,
    /// sorted with developer-signed (sideloaded) apps first, then alphabetically by name.
    pub async fn list_installed_apps(&self) -> Result<Vec<InstalledAppInfo>, AppError> {
        let device = self.selected_device()?;
        let provider = get_provider(&device.info).await?;
        let mut installation_proxy =
            InstallationProxyClient::connect(&provider)
                .await
                .map_err(|e| {
                    AppError::DeviceComsWithMessage(
                        "Failed to connect to installation proxy".into(),
                        e.to_string(),
                    )
                })?;

        let installed_apps = installation_proxy
            .get_apps(Some("User"), None)
            .await
            .map_err(|e| {
                AppError::DeviceComsWithMessage(
                    "Failed to list installed apps".into(),
                    e.to_string(),
                )
            })?;

        let mut apps = Vec::with_capacity(installed_apps.len());
        for (bundle_id, value) in installed_apps {
            let Some(dict) = value.as_dictionary() else {
                continue;
            };
            let name = dict
                .get("CFBundleDisplayName")
                .and_then(|v| v.as_string())
                .or_else(|| dict.get("CFBundleName").and_then(|v| v.as_string()))
                .unwrap_or(&bundle_id)
                .to_string();
            let version = dict
                .get("CFBundleShortVersionString")
                .and_then(|v| v.as_string())
                .or_else(|| dict.get("CFBundleVersion").and_then(|v| v.as_string()))
                .unwrap_or("")
                .to_string();
            let signer_identity = dict
                .get("SignerIdentity")
                .and_then(|v| v.as_string())
                .unwrap_or("")
                .to_string();
            let team_id = dict
                .get("Entitlements")
                .and_then(|v| v.as_dictionary())
                .and_then(|ent| ent.get("com.apple.developer.team-identifier"))
                .and_then(|v| v.as_string())
                .unwrap_or("")
                .to_string();
            let is_sideloaded = is_developer_signed(&signer_identity);

            apps.push(InstalledAppInfo {
                bundle_id,
                name,
                version,
                signer_identity,
                team_id,
                is_sideloaded,
            });
        }

        apps.sort_by(|a, b| {
            b.is_sideloaded
                .cmp(&a.is_sideloaded)
                .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
        });
        Ok(apps)
    }

    /// Parses an XML or binary `Info.plist` extracted from an `.ipa` file.
    pub fn parse_info_plist(&self, bytes: Vec<u8>) -> Result<IpaMetadata, AppError> {
        let value = plist::Value::from_reader(std::io::Cursor::new(bytes)).map_err(|e| {
            AppError::Misc(format!("Failed to parse Info.plist from IPA: {e}"))
        })?;
        let dict = value
            .as_dictionary()
            .ok_or_else(|| AppError::Misc("Info.plist root is not a dictionary".into()))?;
        let bundle_id = dict
            .get("CFBundleIdentifier")
            .and_then(|v| v.as_string())
            .ok_or_else(|| AppError::Misc("Info.plist missing CFBundleIdentifier".into()))?
            .to_string();
        let name = dict
            .get("CFBundleDisplayName")
            .and_then(|v| v.as_string())
            .or_else(|| dict.get("CFBundleName").and_then(|v| v.as_string()))
            .unwrap_or(&bundle_id)
            .to_string();
        let version = dict
            .get("CFBundleShortVersionString")
            .and_then(|v| v.as_string())
            .or_else(|| dict.get("CFBundleVersion").and_then(|v| v.as_string()))
            .unwrap_or("")
            .to_string();

        Ok(IpaMetadata {
            bundle_id,
            name,
            version,
        })
    }
}
