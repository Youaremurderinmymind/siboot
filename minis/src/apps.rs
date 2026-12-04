//! `siboot list`: what is installed on the iPhone and when it expires.
//!
//! A development-signed app stops opening when its provisioning profile
//! expires (7 days on a free Apple Account, a year on a paid team). iOS keeps
//! the expiration in the app's metadata, which `installation_proxy`'s `Lookup`
//! returns, so listing it needs no signing and no Apple Account: just the
//! tunnel.

use std::time::{Duration, SystemTime};

use idevice::RsdService;
use idevice::installation_proxy::InstallationProxyClient;

use crate::fail::{chain, Fail, Result};
use crate::tunnel::Connection;
use crate::ui;

/// One installed app worth showing.
pub struct InstalledApp {
    pub bundle_id: String,
    pub name: String,
    pub version: Option<String>,
    /// When iOS will refuse to open it, if the metadata says.
    pub expires: Option<SystemTime>,
}

/// How long until `at`, as whole days (negative once it has passed).
pub fn days_until(at: SystemTime) -> i64 {
    let now = SystemTime::now();
    match at.duration_since(now) {
        Ok(left) => (left.as_secs() / 86_400) as i64,
        Err(past) => -((past.duration().as_secs() / 86_400) as i64),
    }
}

/// "in 5 days", "today", "2 days ago".
pub fn human_days(days: i64) -> String {
    match days {
        0 => "วันนี้".into(),
        d if d > 0 => format!("อีก {d} วัน"),
        d => format!("{} วันที่แล้ว", -d),
    }
}

/// Read the expiration out of an app's metadata. iOS nests it differently
/// across versions, so every plausible key is tried and the first date wins.
fn expiry_of(value: &plist::Value) -> Option<SystemTime> {
    fn find_date(value: &plist::Value) -> Option<SystemTime> {
        match value {
            plist::Value::Date(date) => {
                // `plist::Date` has no epoch accessor; its one stable spelling
                // is the XML form, which this module parses itself.
                let secs = parse_iso8601(&date.to_xml_format())?;
                Some(SystemTime::UNIX_EPOCH + Duration::from_secs(secs))
            }
            plist::Value::Dictionary(dict) => {
                for key in [
                    "ExpirationDate",
                    "ProfileExpirationDate",
                    "ExpiryDate",
                    "ValidUntil",
                ] {
                    if let Some(found) = dict.get(key).and_then(find_date) {
                        return Some(found);
                    }
                }
                // One level down: MCMMetadata, ProfileInfo, Entitlements, ...
                for (_, nested) in dict.iter() {
                    if matches!(nested, plist::Value::Dictionary(_)) {
                        if let Some(found) = find_date(nested) {
                            return Some(found);
                        }
                    }
                }
                None
            }
            plist::Value::Array(items) => items.iter().find_map(find_date),
            _ => None,
        }
    }
    find_date(value)
}

/// `2026-12-05T10:00:00Z` → Unix seconds. A small parser keeps this module
/// free of a date-time dependency just to list apps.
fn parse_iso8601(text: &str) -> Option<u64> {
    let bytes = text.as_bytes();
    if bytes.len() < 19 {
        return None;
    }
    let num = |range: std::ops::Range<usize>| -> Option<i64> {
        text.get(range)?.parse::<i64>().ok()
    };
    let (year, month, day) = (num(0..4)?, num(5..7)?, num(8..10)?);
    let (hour, min, sec) = (num(11..13)?, num(14..16)?, num(17..19)?);
    // Days since the Unix epoch (Howard Hinnant's civil-from-days, inverted).
    let y = if month <= 2 { year - 1 } else { year };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = (month + 9) % 12;
    let doy = (153 * mp + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    let secs = days * 86_400 + hour * 3_600 + min * 60 + sec;
    u64::try_from(secs).ok()
}

/// Every installed app whose metadata carries a profile expiration, i.e. the
/// ones that will stop working. Sorted by what expires first.
pub async fn list(connection: &mut Connection) -> Result<Vec<InstalledApp>> {
    ui::status("reading this iPhone's installed apps");
    let mut proxy =
        InstallationProxyClient::connect_rsd(&mut connection.adapter, &mut connection.handshake)
            .await
            .map_err(|e| {
                Fail::new(
                    "Couldn't reach installation_proxy on this iPhone.",
                    chain(&e),
                )
            })?;
    let apps = proxy
        .get_apps(None, None)
        .await
        .map_err(|e| Fail::new("Couldn't list this iPhone's apps.", chain(&e)))?;

    let mut out: Vec<InstalledApp> = apps
        .into_iter()
        .filter_map(|(bundle_id, value)| {
            let dict = value.as_dictionary()?;
            let text = |key: &str| {
                dict.get(key)
                    .and_then(|v| v.as_string())
                    .map(str::to_string)
            };
            let expires = expiry_of(&value);
            let name = text("CFBundleDisplayName")
                .filter(|n| !n.is_empty())
                .or_else(|| text("CFBundleName"))
                .unwrap_or_else(|| bundle_id.clone());
            Some(InstalledApp {
                bundle_id: bundle_id.clone(),
                name,
                version: text("CFBundleShortVersionString").filter(|v| !v.is_empty()),
                expires,
            })
        })
        .collect();

    // Only apps that will expire are interesting here; the system's own apps
    // carry no profile expiration and never drop out.
    out.retain(|a| a.expires.is_some());
    out.sort_by_key(|a| a.expires);
    Ok(out)
}

/// Print the list on the terminal, and return how many expire soon.
pub fn report(apps: &[InstalledApp]) -> usize {
    if apps.is_empty() {
        ui::note("ไม่มีแอปที่หมดอายุบนเครื่องนี้ (หรือ iOS ไม่ได้บอกวันหมดอายุ)");
        return 0;
    }
    let mut soon = 0;
    for app in apps {
        let line = match app.expires {
            Some(at) => {
                let days = days_until(at);
                if days <= 2 {
                    soon += 1;
                }
                let version = app
                    .version
                    .as_deref()
                    .map(|v| format!(" {v}"))
                    .unwrap_or_default();
                format!(
                    "{}{version} — {} ({})",
                    app.name,
                    human_days(days),
                    app.bundle_id
                )
            }
            None => app.name.clone(),
        };
        if app.expires.is_some_and(|at| days_until(at) <= 2) {
            ui::warn(&line);
        } else {
            ui::ok(&line);
        }
    }
    soon
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn iso_timestamps_parse_to_epoch_seconds() {
        assert_eq!(parse_iso8601("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(parse_iso8601("1970-01-02T00:00:00Z"), Some(86_400));
        // 2001-01-01T00:00:00Z is Apple's reference date, 978307200.
        assert_eq!(parse_iso8601("2001-01-01T00:00:00Z"), Some(978_307_200));
        assert_eq!(parse_iso8601("nonsense"), None);
    }

    #[test]
    fn day_counts_read_naturally() {
        assert_eq!(human_days(0), "วันนี้");
        assert_eq!(human_days(3), "อีก 3 วัน");
        assert_eq!(human_days(-2), "2 วันที่แล้ว");
    }

    #[test]
    fn days_until_counts_whole_days_either_side() {
        // A few seconds of clock drift between the two `now()` calls must not
        // change the day count, so the assertions allow one day of slack.
        let past = SystemTime::now() - Duration::from_secs(3 * 86_400);
        let days = days_until(past);
        assert!((-3..=-2).contains(&days), "{days}");
        let future = SystemTime::now() + Duration::from_secs(5 * 86_400);
        let days = days_until(future);
        assert!((4..=5).contains(&days), "{days}");
    }

    #[test]
    fn expiry_is_found_under_nested_metadata() {
        let mut inner = plist::Dictionary::new();
        inner.insert(
            "ExpirationDate".into(),
            plist::Value::Date(plist::Date::from(
                std::time::UNIX_EPOCH + Duration::from_secs(978_307_200),
            )),
        );
        let mut outer = plist::Dictionary::new();
        outer.insert("MCMMetadata".into(), plist::Value::Dictionary(inner));
        let found = expiry_of(&plist::Value::Dictionary(outer)).expect("an expiration");
        assert_eq!(found, std::time::UNIX_EPOCH + Duration::from_secs(978_307_200));
    }
}
