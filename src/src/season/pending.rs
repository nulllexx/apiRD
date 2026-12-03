//! A season end queued for the next restart.
//!
//! "End season" can leave the server running on the old world: the details
//! are written here, and the next time the server is restarted -- by the
//! restart schedule, from the panel, or through `POST /api/v1/restart` -- that
//! restart is the end-season job instead (see
//! `routes::console::queue_power_action`). A Stop does the same and leaves the
//! server down, so the next Start brings up the new season.
//!
//! The world is archived as soon as it is queued, with the server left
//! running (see `season::end::run_archive`); the restart replaces that
//! archive with the final world. Nothing else is touched while it waits, so
//! it can be cancelled at any time. It
//! is kept on disk, at [`AppConfig::season_pending_path`](crate::config::AppConfig),
//! so it survives the API restarting.

use std::io;
use std::path::Path;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use super::end::EndRequest;
use super::reset;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Pending {
    /// What the job will be run with, exactly as it was checked.
    pub request: EndRequest,
    pub queued_by: String,
    pub queued_at: DateTime<Utc>,
    /// Set once the world has been archived early, with the server left
    /// running (see [`super::end::run_archive`]). The restart that ends the
    /// season then replaces that download with the final world, and taking
    /// the season end off the queue removes it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub archived: Option<EarlyArchive>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EarlyArchive {
    pub at: DateTime<Utc>,
    pub by: String,
    /// The zip's size in bytes.
    pub size: u64,
}

fn parse(bytes: &[u8]) -> Result<Pending, String> {
    serde_json::from_slice(bytes).map_err(|e| format!("the queued season end can't be read ({e})"))
}

/// Whether anything is queued, readable or not.
pub fn exists(path: &str) -> bool {
    std::fs::symlink_metadata(path).is_ok()
}

pub async fn read(path: &str) -> Result<Option<Pending>, String> {
    match tokio::fs::read(path).await {
        Ok(bytes) => parse(&bytes).map(Some),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(format!("the queued season end can't be read ({e})")),
    }
}

pub async fn write(path: &str, pending: &Pending) -> io::Result<()> {
    let bytes = serde_json::to_vec_pretty(pending).map_err(io::Error::other)?;
    let path = path.to_string();
    tokio::task::spawn_blocking(move || {
        let path = Path::new(&path);
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        reset::replace_file(path, &bytes, 0o644)
    })
    .await
    .map_err(io::Error::other)?
}

/// Remove it. Absent already is fine.
pub async fn clear(path: &str) -> io::Result<()> {
    match tokio::fs::remove_file(path).await {
        Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn it_round_trips_and_a_missing_file_is_nothing_queued() {
        let dir = std::env::temp_dir().join(format!("apird-pending-{}", uuid::Uuid::new_v4()));
        let path = dir.join("sub/season-end-pending.json").to_string_lossy().into_owned();
        assert!(read(&path).await.unwrap().is_none());
        assert!(!exists(&path));

        let request: EndRequest = serde_json::from_value(serde_json::json!({
            "season": 9, "started": null, "ended": "2026-12-01", "additional_info": "GG",
            "next_season": 10, "next_theme": "Glacier", "seed": "42", "at_next_restart": true
        }))
        .unwrap();
        let pending = Pending { request, queued_by: "bako".into(), queued_at: Utc::now(), archived: None };
        write(&path, &pending).await.unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(!text.contains("at_next_restart"), "the flag is how it was queued, not part of it");
        let back = read(&path).await.unwrap().unwrap();
        assert_eq!((back.request.season, back.request.next_theme.as_str()), (9, "Glacier"));
        assert!(!back.request.at_next_restart);

        std::fs::write(&path, b"{oops").unwrap();
        assert!(read(&path).await.is_err());
        assert!(exists(&path), "a damaged file still counts as queued");
        clear(&path).await.unwrap();
        clear(&path).await.unwrap();
        assert!(!exists(&path));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
