//! Client-only mods: jars players need that the server must not run, such as
//! a mod's separate client jar, or a rendering or UI mod the pack depends on.
//!
//! They live in `CLIENT_MODS_DIR`, a folder outside the server directory and
//! the web root, so the server never loads them and the website never serves
//! them directly. The public mod list, the per-file downloads and the
//! "download all" zip include them alongside the server mods players need
//! (`season::client_mods`).
//!
//! Unlike the next season's mods (`season::next_mods`), they apply straight
//! away: the server never runs them, so adding or removing one mid-season
//! changes nothing on it. The season end leaves them alone.
//!
//! The same rules as other uploads hold: a plain jar name, a NeoForge mod
//! (not a plugin, not a Fabric mod), at most `next_mods::MAX_JAR_BYTES`, the account's
//! password and an audit entry (in the routes). A mod the server already runs
//! is refused: if players need it, it is marked Required in the list instead,
//! so the server and the players never get different copies.
//!
//! Everything here is blocking filesystem work; callers run it on the
//! blocking pool, holding [`LOCK`].

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use serde::Serialize;

use super::mods::{inspect_jar, read_mods_cached, ModInfo};
use super::next_mods::{check_jar_name, Incoming, StageError};
use crate::config::AppConfig;

/// Most client-only jars at once.
pub const MAX_CLIENT_ONLY: usize = 200;
/// Most bytes of client-only jars at once.
pub const MAX_CLIENT_ONLY_BYTES: u64 = 2 * 1024 * 1024 * 1024;

/// Held by every change to the folder.
pub static LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// One client-only jar, as the panel shows it.
#[derive(Debug, Clone, Serialize)]
pub struct ClientOnlyMod {
    pub name: String,
    pub version: String,
    pub file: String,
    pub size: u64,
    pub ids: Vec<String>,
}

impl From<&ModInfo> for ClientOnlyMod {
    fn from(m: &ModInfo) -> Self {
        ClientOnlyMod { name: m.name.clone(), version: m.version.clone(), file: m.file.clone(), size: m.size, ids: m.ids.clone() }
    }
}

/// What an upload added.
#[derive(Debug, Clone, Serialize)]
pub struct Added {
    #[serde(flatten)]
    pub jar: ClientOnlyMod,
    pub sha256: String,
}

pub struct ClientOnly {
    dir: PathBuf,
}

fn io_err(what: &'static str) -> impl Fn(io::Error) -> StageError {
    move |e| StageError::Io(format!("{what}: {e}"))
}

fn minecraft(cfg: &AppConfig) -> Option<String> {
    super::end::read_season_info(&cfg.season_info_path).ok().and_then(|i| i.minecraft)
}

impl ClientOnly {
    pub fn new(cfg: &AppConfig) -> Self {
        ClientOnly { dir: PathBuf::from(&cfg.client_mods_dir) }
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// The folder must not be one the server, the website or the staging
    /// area reads.
    fn check_location(&self, cfg: &AppConfig) -> Result<(), StageError> {
        let resolve = |p: &Path| fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
        let inside = |a: &Path, b: &Path| a.starts_with(b) || b.starts_with(a);
        for (outside, what) in [
            (&cfg.minecraft_server_dir, "the server directory"),
            (&cfg.mods_dir, "the server's mods folder"),
            (&cfg.seasons_path, "the website"),
            (&cfg.archives_dir, "the website"),
            (&cfg.storage_base, "the website"),
            (&cfg.mod_staging_dir, "the next season's staging folder"),
        ] {
            let other = Path::new(outside);
            if inside(&self.dir, other) || inside(&resolve(&self.dir), &resolve(other)) {
                return Err(StageError::Io(format!(
                    "CLIENT_MODS_DIR ({}) is inside {what}; client-only jars must be somewhere the server never loads",
                    self.dir.display()
                )));
            }
        }
        Ok(())
    }

    /// The jars, sorted by name. A missing folder is none.
    pub fn mods(&self, cfg: &AppConfig) -> Vec<ModInfo> {
        read_mods_cached(&self.dir, minecraft(cfg).as_deref())
    }

    pub fn list(&self, cfg: &AppConfig) -> Vec<ClientOnlyMod> {
        self.mods(cfg).iter().map(ClientOnlyMod::from).collect()
    }

    /// Where `file` is, if it is one of them.
    pub fn path_of(&self, cfg: &AppConfig, file: &str) -> Option<PathBuf> {
        self.mods(cfg).iter().any(|m| m.file == file).then(|| self.dir.join(file))
    }

    /// Check a received jar and add it as `file`.
    pub fn add(&self, cfg: &AppConfig, mut incoming: Incoming, file: &str) -> Result<Added, StageError> {
        check_jar_name(file)?;
        self.check_location(cfg)?;
        let (received, sha256, size) = incoming.seal()?;
        if size == 0 {
            return Err(StageError::Invalid(format!("{file} is empty")));
        }
        let meta = inspect_jar(&received).map_err(|e| StageError::Invalid(format!("{file} {e}")))?;
        if meta.fabric {
            return Err(StageError::Invalid(format!("{file} is a Fabric mod; players run NeoForge")));
        }
        if !meta.is_mod {
            return Err(StageError::Invalid(if meta.plugin.is_some() {
                format!("{file} is a plugin; plugins only run on the server")
            } else {
                format!("{file} has no NeoForge mod metadata (META-INF/neoforge.mods.toml), so it isn't a mod")
            }));
        }

        let existing = self.mods(cfg);
        if existing.len() >= MAX_CLIENT_ONLY {
            return Err(StageError::Conflict(format!("At most {MAX_CLIENT_ONLY} client-only jars can be listed")));
        }
        if existing.iter().map(|m| m.size).sum::<u64>() + size > MAX_CLIENT_ONLY_BYTES {
            return Err(StageError::Conflict("The client-only folder is full".to_string()));
        }
        for other in &existing {
            if other.file == file {
                return Err(StageError::Conflict(format!("{file} is already listed; remove it first to upload it again")));
            }
            if let Some(id) = other.ids.iter().find(|id| meta.ids.contains(id)) {
                return Err(StageError::Conflict(format!(
                    "{} is already listed for the mod `{id}`; remove it first to replace it",
                    other.file
                )));
            }
        }
        let server = read_mods_cached(Path::new(&cfg.mods_dir), minecraft(cfg).as_deref());
        for other in &server {
            if other.file == file {
                return Err(StageError::Conflict(format!(
                    "The server runs a jar named {file} already; if players need it, set it to Required in the list instead"
                )));
            }
            if let Some(id) = other.ids.iter().find(|id| meta.ids.contains(id)) {
                return Err(StageError::Conflict(format!(
                    "The server runs `{id}` already ({}); if players need it, set it to Required in the list instead",
                    other.file
                )));
            }
        }

        // Copied, not linked: the staging area may be on another filesystem.
        fs::create_dir_all(&self.dir).map_err(io_err("creating the client-only folder"))?;
        let tmp = self.dir.join(format!(".{}.part", uuid::Uuid::new_v4().simple()));
        let placed = (|| {
            fs::copy(&received, &tmp)?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                fs::set_permissions(&tmp, fs::Permissions::from_mode(0o644))?;
            }
            fs::File::open(&tmp)?.sync_all()?;
            // A hard link fails if the name is taken, so nothing is overwritten.
            fs::hard_link(&tmp, self.dir.join(file))
        })();
        let _ = fs::remove_file(&tmp);
        placed.map_err(|e| match e.kind() {
            io::ErrorKind::AlreadyExists => StageError::Conflict(format!("{file} is already in the client-only folder")),
            _ => StageError::Io(format!("adding {file}: {e}")),
        })?;

        let fallback = file.trim_end_matches(".jar").to_string();
        let jar = self
            .mods(cfg)
            .iter()
            .find(|m| m.file == file)
            .map(ClientOnlyMod::from)
            .unwrap_or(ClientOnlyMod {
                name: meta.name.unwrap_or(fallback),
                version: meta.version.unwrap_or_default(),
                file: file.to_string(),
                size,
                ids: meta.ids,
            });
        Ok(Added { jar, sha256 })
    }

    /// Take a jar off the list. It is deleted: it never ran on the server,
    /// and whoever needs it again uploads it again.
    pub fn remove(&self, file: &str) -> Result<(), StageError> {
        check_jar_name(file)?;
        let path = self.dir.join(file);
        match fs::symlink_metadata(&path) {
            Ok(meta) if meta.is_file() => fs::remove_file(&path).map_err(io_err("removing the jar")),
            Ok(_) => Err(StageError::Invalid(format!("{file} isn't a regular file"))),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Err(StageError::Conflict(format!("{file} isn't listed"))),
            Err(e) => Err(StageError::Io(format!("removing {file}: {e}"))),
        }
    }
}
