//! What this device has installed, kept as one JSON object per line in
//! `~/.siboot/history.jsonl`.
//!
//! Only what the user would want to see again later is stored: the app's name,
//! its bundle id, version, when it happened, and whether it worked. No Apple
//! Account, no certificate, no IPA contents.

use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::ui;

/// One recorded install.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Record {
    /// Unix seconds.
    pub at: u64,
    pub name: String,
    pub bundle_id: Option<String>,
    pub version: Option<String>,
    pub ok: bool,
}

impl Record {
    /// How long ago, as whole days.
    pub fn days_ago(&self) -> i64 {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        ((now.saturating_sub(self.at)) / 86_400) as i64
    }
}

fn path(home: &Path) -> PathBuf {
    home.join("history.jsonl")
}

/// Append a record. A failure here never matters to the install, so it is
/// logged at detail level and dropped.
pub fn record(home: &Path, record: Record) {
    let _ = std::fs::create_dir_all(home);
    let line = match serde_json::to_string(&record) {
        Ok(line) => line,
        Err(_) => return,
    };
    if let Ok(mut file) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path(home))
    {
        use std::io::Write as _;
        let _ = writeln!(file, "{line}");
    }
}

/// Every record, newest first. A malformed line is skipped rather than
/// failing the whole read: the file is a convenience, not a source of truth.
pub fn read(home: &Path) -> Vec<Record> {
    let Ok(text) = std::fs::read_to_string(path(home)) else {
        return Vec::new();
    };
    let mut out: Vec<Record> = text
        .lines()
        .filter(|line| !line.trim().is_empty())
        .filter_map(|line| serde_json::from_str::<Record>(line).ok())
        .collect();
    out.sort_by(|a, b| b.at.cmp(&a.at));
    out
}

/// Print the last `limit` records.
pub fn show(home: &Path, limit: usize) {
    let all = read(home);
    if all.is_empty() {
        ui::note("ยังไม่มีประวัติการติดตั้ง");
        return;
    }
    for record in all.iter().take(limit) {
        let version = record
            .version
            .as_deref()
            .map(|v| format!(" {v}"))
            .unwrap_or_default();
        let when = match record.days_ago() {
            0 => "วันนี้".to_string(),
            d => format!("{d} วันที่แล้ว"),
        };
        let line = format!("{}{version} — {when}", record.name);
        if record.ok {
            ui::ok(&line);
        } else {
            ui::warn(&format!("{line} (ไม่สำเร็จ)"));
        }
    }
    if all.len() > limit {
        ui::note(&format!("แสดง {limit} จาก {} รายการ", all.len()));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn records_round_trip_and_come_back_newest_first() {
        let dir = std::env::temp_dir().join(format!("aelsign-hist-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);

        record(&dir, Record {
            at: 1_000,
            name: "ESign".into(),
            bundle_id: Some("com.example.esign".into()),
            version: Some("1.0".into()),
            ok: true,
        });
        record(&dir, Record {
            at: 2_000,
            name: "Ksign".into(),
            bundle_id: None,
            version: None,
            ok: false,
        });

        let read = read(&dir);
        assert_eq!(read.len(), 2);
        assert_eq!(read[0].name, "Ksign");
        assert_eq!(read[1].name, "ESign");
        assert!(read[0].days_ago() >= 0);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_missing_file_reads_as_empty() {
        let dir = std::env::temp_dir().join("aelsign-hist-missing");
        let _ = std::fs::remove_dir_all(&dir);
        assert!(read(&dir).is_empty());
    }

    #[test]
    fn broken_lines_are_skipped() {
        let dir = std::env::temp_dir().join(format!("aelsign-hist-bad-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        std::fs::write(
            path(&dir),
            "not json\n{\"at\":5,\"name\":\"ok\",\"bundle_id\":null,\"version\":null,\"ok\":true}\n",
        )
        .unwrap();
        let read = read(&dir);
        assert_eq!(read.len(), 1);
        assert_eq!(read[0].name, "ok");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
