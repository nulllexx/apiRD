//! The server economy switch: the shop, selling, `/sendmoney` and the balance
//! on the scoreboard, all on or all off.
//!
//! The Console view writes `economy.json` into ServerSideUtils' data folder
//! and the plugin re-reads it every two seconds, so a change needs no
//! restart; with the server stopped it applies at the next start. The plugin
//! reads only `enabled`. Anything it can't read -- no file, bad JSON, a
//! missing or non-boolean `enabled` -- means off, the side on which no money
//! changes hands, and this module reports such a file the same way.
//!
//! Field names are shared with ServerSideUtils (`EconomyToggle.java`); change
//! both together.

use std::io;
use std::path::Path;

use serde::{Deserialize, Serialize};

/// What `economy.json` holds.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Economy {
    pub enabled: bool,
    /// Who last switched it, for people reading the file or the panel.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub changed_by: Option<String>,
    /// When, RFC 3339 in UTC.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub changed_at: Option<String>,
}

/// The switch as the panel shows it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct State {
    #[serde(flatten)]
    pub economy: Economy,
    /// Set when the file exists but the plugin would not accept it, which
    /// leaves the economy off. Saving from the panel replaces the file.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub problem: Option<String>,
}

/// The switch on disk. Off if there is no file, as the plugin reads it.
pub async fn read(path: &str) -> Result<State, String> {
    match tokio::fs::read(path).await {
        Ok(bytes) => Ok(parse(&bytes)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(State { economy: Economy::default(), problem: None }),
        Err(e) => Err(format!("the economy setting can't be read ({e})")),
    }
}

/// Reads the file the way the plugin does: only a boolean `enabled` turns it
/// on, and anything else is off with the reason given.
fn parse(bytes: &[u8]) -> State {
    let off = |problem: &str| State { economy: Economy::default(), problem: Some(problem.to_string()) };
    let Ok(value) = serde_json::from_slice::<serde_json::Value>(bytes) else {
        return off("economy.json is not valid JSON, so the server treats the economy as off");
    };
    let Some(enabled) = value.get("enabled").and_then(serde_json::Value::as_bool) else {
        return off("economy.json has no \"enabled\": true or false, so the server treats the economy as off");
    };
    let text = |key: &str| value.get(key).and_then(serde_json::Value::as_str).map(str::to_string);
    State {
        economy: Economy { enabled, changed_by: text("changed_by"), changed_at: text("changed_at") },
        problem: None,
    }
}

/// Switches the economy, recording who did it. Atomic: the plugin never sees
/// half a file.
pub async fn write(path: &str, enabled: bool, by: &str) -> io::Result<Economy> {
    let economy = Economy {
        enabled,
        changed_by: Some(by.to_string()),
        changed_at: Some(chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true)),
    };
    let bytes = serde_json::to_vec_pretty(&economy).map_err(io::Error::other)?;
    let path = path.to_string();
    tokio::task::spawn_blocking(move || {
        let path = Path::new(&path);
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        crate::season::reset::replace_file(path, &bytes, 0o644)
    })
    .await
    .map_err(io::Error::other)??;
    Ok(economy)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn off_without_a_file_and_round_trips() {
        let dir = std::env::temp_dir().join(format!("apird-economy-{}", uuid::Uuid::new_v4()));
        let path = dir.join("ServerSideUtils/economy.json");
        let path = path.to_str().unwrap();
        let state = read(path).await.unwrap();
        assert!(!state.economy.enabled);
        assert_eq!(state.problem, None);

        let written = write(path, true, "bako").await.unwrap();
        let state = read(path).await.unwrap();
        assert_eq!(state.economy, written);
        assert!(state.economy.enabled);
        assert_eq!(state.economy.changed_by.as_deref(), Some("bako"));

        // The plugin reads exactly this key.
        let raw: serde_json::Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
        assert_eq!(raw["enabled"], serde_json::Value::Bool(true));

        write(path, false, "bako").await.unwrap();
        assert!(!read(path).await.unwrap().economy.enabled);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_file_the_plugin_would_refuse_reads_as_off() {
        for bad in [&b"not json"[..], b"[true]", b"{}", b"{\"enabled\": \"yes\"}", b"{\"enabled\": 1}"] {
            let state = parse(bad);
            assert!(!state.economy.enabled, "{}", String::from_utf8_lossy(bad));
            assert!(state.problem.is_some(), "{}", String::from_utf8_lossy(bad));
        }
        let state = parse(br#"{"enabled": true, "changed_by": 5}"#);
        assert!(state.economy.enabled);
        assert_eq!(state.economy.changed_by, None);
    }
}
