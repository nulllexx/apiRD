//! The next season's mods and plugins: uploaded ahead of time (`mods.upload`),
//! held in a staging folder, and installed by "End season" while the server
//! is down between seasons.
//!
//! ## What this protects, and what it does not
//!
//! A jar is code. Whoever can put one in `mods/` or `plugins/` runs code on
//! the server as its user, which here is root. No check can tell a good jar
//! from a malicious one, so the permission is the real control, and these
//! rules are about everything around it:
//!
//! 1. **Nothing runs early.** Uploads land in `MOD_STAGING_DIR`, outside the
//!    server directory and outside the web root, where neither the server nor
//!    the website reads them. They reach `mods/` and `plugins/` only during the
//!    end-season job, or a mid-season apply (`super::apply`), with the server
//!    stopped.
//! 2. **Only jars of the right kind.** A name is a plain `*.jar` name; the file
//!    must be a readable jar of at most [`MAX_JAR_BYTES`], with NeoForge mod
//!    metadata for a mod and a `plugin.yml` for a plugin.
//! 3. **What was reviewed is what is installed.** Every upload's SHA-256 is
//!    recorded, shown, and checked again before the jar is installed; a staged
//!    file that changed since is refused. The panel sends the staging version
//!    it showed with "End season" (or "Apply"), and a mismatch is refused.
//!    While a season end or an apply is queued or running, the staging area
//!    is frozen.
//! 4. **Nothing is lost.** Jars that go -- removed, or replaced by an upload of
//!    the same mod or plugin -- are moved to `.rd-replaced/` in the server
//!    directory, never deleted. If any step of the install fails, every step
//!    is undone. Plugin data folders are never touched.
//! 5. **A password and an audit trail.** Uploading needs the account's
//!    password, not only its session, and every change is recorded in the
//!    console audit log with the jar's hash (in the routes).
//!
//! Everything here is blocking filesystem work; callers run it on the
//! blocking pool, holding [`LOCK`].

use std::collections::BTreeSet;
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::mods::{inspect_jar, read_mods, read_plugins};
use crate::config::AppConfig;

/// Largest jar accepted. Bigger than any mod in the pack by a wide margin;
/// nginx must allow a little more on the upload route.
pub const MAX_JAR_BYTES: u64 = 128 * 1024 * 1024;
/// Most uploads staged at once.
pub const MAX_STAGED: usize = 300;
/// Most bytes staged at once.
pub const MAX_STAGED_BYTES: u64 = 4 * 1024 * 1024 * 1024;
/// Longest jar name.
const MAX_NAME: usize = 128;

/// Held by every change to the staging area, and by "End season" while it
/// checks the version and claims the job, so neither interleaves.
pub static LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Which folder a jar is for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    Mods,
    Plugins,
}

impl Kind {
    pub fn parse(s: &str) -> Option<Kind> {
        match s {
            "mods" => Some(Kind::Mods),
            "plugins" => Some(Kind::Plugins),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Kind::Mods => "mods",
            Kind::Plugins => "plugins",
        }
    }

    /// The server folder the kind installs into.
    pub fn target(self, cfg: &AppConfig) -> PathBuf {
        match self {
            Kind::Mods => PathBuf::from(&cfg.mods_dir),
            Kind::Plugins => PathBuf::from(&cfg.plugins_dir),
        }
    }
}

/// One staged jar.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Upload {
    pub kind: Kind,
    pub file: String,
    pub size: u64,
    pub sha256: String,
    pub name: String,
    pub version: String,
    /// Mod ids, for a mod; what decides which current jar it replaces.
    #[serde(default)]
    pub ids: Vec<String>,
    /// The `plugin.yml` name, for a plugin; same purpose.
    #[serde(default)]
    pub plugin: Option<String>,
    pub uploaded_by: String,
    pub uploaded_at: String,
}

/// A current jar the next season goes without.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Removal {
    pub kind: Kind,
    pub file: String,
    pub by: String,
    pub at: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Manifest {
    #[serde(default)]
    uploads: Vec<Upload>,
    #[serde(default)]
    removals: Vec<Removal>,
}

/// A current jar, and what the next season does with it.
#[derive(Debug, Clone, Serialize)]
pub struct Current {
    pub kind: Kind,
    pub file: String,
    pub name: String,
    pub version: String,
    pub size: u64,
    /// Marked for removal.
    pub removed: bool,
    /// The staged jar that takes its place.
    pub replaced_by: Option<String>,
}

/// A staged jar, and the current one it takes the place of.
#[derive(Debug, Clone, Serialize)]
pub struct Staged {
    #[serde(flatten)]
    pub upload: Upload,
    pub replaces: Vec<String>,
}

/// Everything the next season changes, for the panel and the end-season plan.
#[derive(Debug, Clone, Serialize)]
pub struct Summary {
    /// Changes whenever the staged changes do. "End season" sends back the
    /// one it showed.
    pub version: String,
    pub uploads: Vec<Staged>,
    pub removals: Vec<Removal>,
    /// How many current jars go, removed or replaced.
    pub leaving: usize,
    pub empty: bool,
    /// Staged removals of jars that are no longer there.
    pub notes: Vec<String>,
}

/// Refusals, with what the panel should say.
#[derive(Debug)]
pub enum StageError {
    /// The request itself is wrong: a bad name, a jar of the wrong kind.
    Invalid(String),
    /// It clashes with what is staged, or staging is frozen.
    Conflict(String),
    Io(String),
}

impl std::fmt::Display for StageError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            StageError::Invalid(m) | StageError::Conflict(m) | StageError::Io(m) => f.write_str(m),
        }
    }
}

impl From<StageError> for crate::error::AppError {
    fn from(e: StageError) -> Self {
        match e {
            StageError::Invalid(m) => crate::error::AppError::BadRequest(m),
            StageError::Conflict(m) => crate::error::AppError::Conflict(m),
            StageError::Io(m) => {
                log::error!("mods: {m}");
                crate::error::AppError::Internal("The staging folder couldn't be updated".to_string())
            }
        }
    }
}

fn io_err(what: &str) -> impl Fn(io::Error) -> StageError + '_ {
    move |e| StageError::Io(format!("{what}: {e}"))
}

/// Whether `c` may appear in a jar name. Besides letters and digits, the
/// punctuation mod authors put in release names, such as
/// `[1.21.1-neoforge]-Siege-Machines-1.33.jar` or `Mod (fabric) 1.2.jar`.
/// Nothing a path, a shell or markup treats specially: names are only ever
/// file names in one folder, shown as text and percent-encoded in links.
pub fn jar_name_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-' | '+' | '[' | ']' | '(' | ')' | ' ')
}

/// A jar name: letters, digits, spaces and `. _ - + [ ] ( )`, ending in
/// `.jar`, not hidden, not starting with a space. Checked before anything is
/// written or recorded.
pub fn check_jar_name(name: &str) -> Result<(), StageError> {
    let ok = name.len() <= MAX_NAME
        && name.len() > 4
        && name.ends_with(".jar")
        && !name.starts_with(['.', ' '])
        && !name.contains("..")
        && name.chars().all(jar_name_char);
    if ok {
        Ok(())
    } else {
        Err(StageError::Invalid(format!(
            "`{}` isn't an accepted jar name: letters, digits, spaces and . _ - + [ ] ( ), ending in .jar, \
             at most {MAX_NAME} characters",
            name.chars().take(80).collect::<String>()
        )))
    }
}

/// The name a browser sent, without any folder it put in front.
pub fn base_name(sent: &str) -> &str {
    sent.rsplit(['/', '\\']).next().unwrap_or(sent)
}

fn now() -> String {
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// SHA-256 of a file, read without following a final symlink.
pub fn sha256_file(path: &Path) -> io::Result<(String, u64)> {
    let mut file = super::client_mods::open_regular(path)?;
    let mut hash = Sha256::new();
    let mut buffer = vec![0u8; 1024 * 1024];
    let mut size = 0u64;
    loop {
        let n = file.read(&mut buffer)?;
        if n == 0 {
            break;
        }
        hash.update(&buffer[..n]);
        size += n as u64;
    }
    Ok((hex(&hash.finalize()), size))
}

/// A jar being received, written to the staging area's `.incoming` folder and
/// hashed as it arrives.
pub struct Incoming {
    path: PathBuf,
    file: Option<File>,
    hash: Sha256,
    size: u64,
}

impl Incoming {
    pub fn write(&mut self, chunk: &[u8]) -> Result<(), StageError> {
        if self.size + chunk.len() as u64 > MAX_JAR_BYTES {
            return Err(StageError::Invalid(format!("A jar can be at most {} MiB", MAX_JAR_BYTES / (1024 * 1024))));
        }
        let file = self.file.as_mut().ok_or_else(|| StageError::Io("upload already closed".into()))?;
        file.write_all(chunk).map_err(io_err("writing the upload"))?;
        self.hash.update(chunk);
        self.size += chunk.len() as u64;
        Ok(())
    }

    pub fn size(&self) -> u64 {
        self.size
    }

    /// Finish receiving: the file flushed to disk, with its SHA-256 and size.
    /// It stays where it is, and is removed when this is dropped.
    pub fn seal(&mut self) -> Result<(PathBuf, String, u64), StageError> {
        if let Some(f) = self.file.take() {
            f.sync_all().map_err(io_err("receiving the upload"))?;
        }
        let sha256 = hex(&std::mem::take(&mut self.hash).finalize());
        Ok((self.path.clone(), sha256, self.size))
    }
}

impl Drop for Incoming {
    /// Whatever wasn't staged is removed.
    fn drop(&mut self) {
        self.file.take();
        let _ = fs::remove_file(&self.path);
    }
}

/// The staging area.
pub struct Staging {
    dir: PathBuf,
}

impl Staging {
    pub fn new(cfg: &AppConfig) -> Self {
        Staging { dir: PathBuf::from(&cfg.mod_staging_dir) }
    }

    fn manifest_path(&self) -> PathBuf {
        self.dir.join("manifest.json")
    }

    fn jar_path(&self, kind: Kind, file: &str) -> PathBuf {
        self.dir.join(kind.as_str()).join(file)
    }

    /// The staging folder must not be one the server or website reads.
    fn check_location(&self, cfg: &AppConfig) -> Result<(), StageError> {
        let resolve = |p: &Path| fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
        let inside = |a: &Path, b: &Path| a.starts_with(b) || b.starts_with(a);
        for (outside, what) in [
            (&cfg.minecraft_server_dir, "the server directory"),
            (&cfg.seasons_path, "the website"),
            (&cfg.archives_dir, "the website"),
            (&cfg.storage_base, "the website"),
        ] {
            let other = Path::new(outside);
            if inside(&self.dir, other) || inside(&resolve(&self.dir), &resolve(other)) {
                return Err(StageError::Io(format!(
                    "MOD_STAGING_DIR ({}) is inside {what}; staged jars must be somewhere neither the server nor the website reads",
                    self.dir.display()
                )));
            }
        }
        Ok(())
    }

    fn read(&self) -> Result<(Manifest, Vec<u8>), StageError> {
        match fs::read(self.manifest_path()) {
            Ok(bytes) => serde_json::from_slice(&bytes)
                .map(|m| (m, bytes))
                .map_err(|e| StageError::Io(format!("the staging manifest can't be read ({e})"))),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok((Manifest::default(), Vec::new())),
            Err(e) => Err(StageError::Io(format!("the staging manifest can't be read ({e})"))),
        }
    }

    fn write(&self, manifest: &Manifest) -> Result<(), StageError> {
        fs::create_dir_all(&self.dir).map_err(io_err("creating the staging folder"))?;
        let bytes = serde_json::to_vec_pretty(manifest).map_err(|e| StageError::Io(e.to_string()))?;
        super::reset::replace_file(&self.manifest_path(), &bytes, 0o600).map_err(io_err("writing the staging manifest"))
    }

    /// Start receiving a jar.
    pub fn receive(&self, cfg: &AppConfig) -> Result<Incoming, StageError> {
        self.check_location(cfg)?;
        let incoming = self.dir.join(".incoming");
        fs::create_dir_all(&incoming).map_err(io_err("creating the staging folder"))?;
        // Left behind only if the API stopped mid-upload: an hour is longer
        // than any upload takes.
        if let Ok(entries) = fs::read_dir(&incoming) {
            for e in entries.flatten() {
                let old = e.metadata().ok().and_then(|m| m.modified().ok()).and_then(|t| t.elapsed().ok());
                if old.is_some_and(|age| age > std::time::Duration::from_secs(3600)) {
                    let _ = fs::remove_file(e.path());
                }
            }
        }
        let path = incoming.join(format!("{}.part", uuid::Uuid::new_v4().simple()));
        let mut options = fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let file = options.open(&path).map_err(io_err("receiving the upload"))?;
        Ok(Incoming { path, file: Some(file), hash: Sha256::new(), size: 0 })
    }

    /// Check a received jar and stage it as `file`.
    pub fn add(&self, mut incoming: Incoming, kind: Kind, file: &str, by: &str) -> Result<Upload, StageError> {
        check_jar_name(file)?;
        if incoming.size == 0 {
            return Err(StageError::Invalid(format!("{file} is empty")));
        }
        let (_, sha256, _) = incoming.seal()?;

        let meta = inspect_jar(&incoming.path).map_err(|e| StageError::Invalid(format!("{file} {e}")))?;
        let (name, version, ids, plugin) = match kind {
            Kind::Mods => {
                if meta.fabric {
                    return Err(StageError::Invalid(format!("{file} is a Fabric mod; this server runs NeoForge")));
                }
                if !meta.is_mod {
                    return Err(StageError::Invalid(if meta.plugin.is_some() {
                        format!("{file} is a plugin, not a mod: upload it under Plugins")
                    } else {
                        format!("{file} has no NeoForge mod metadata (META-INF/neoforge.mods.toml), so it isn't a mod")
                    }));
                }
                let fallback = file.trim_end_matches(".jar").to_string();
                (
                    meta.name.clone().filter(|n| !n.trim().is_empty()).unwrap_or(fallback),
                    meta.version.clone().filter(|v| !v.contains("${")).unwrap_or_default(),
                    meta.ids.clone(),
                    None,
                )
            }
            Kind::Plugins => {
                let plugin = meta.plugin.clone().filter(|p| p.name.is_some() && p.main.is_some()).ok_or_else(|| {
                    StageError::Invalid(if meta.is_mod {
                        format!("{file} is a mod, not a plugin: upload it under Mods")
                    } else {
                        format!("{file} has no plugin.yml with a name and main class, so it isn't a plugin")
                    })
                })?;
                let name = plugin.name.clone().unwrap_or_default();
                (name.clone(), plugin.version.clone().unwrap_or_default(), Vec::new(), Some(name))
            }
        };

        let (mut manifest, _) = self.read()?;
        let staged_bytes: u64 = manifest.uploads.iter().map(|u| u.size).sum();
        if manifest.uploads.len() >= MAX_STAGED {
            return Err(StageError::Conflict(format!("At most {MAX_STAGED} jars can be staged")));
        }
        if staged_bytes + incoming.size > MAX_STAGED_BYTES {
            return Err(StageError::Conflict("The staging folder is full".to_string()));
        }
        for other in manifest.uploads.iter().filter(|u| u.kind == kind) {
            if other.file == file {
                return Err(StageError::Conflict(format!("{file} is already staged; remove it first to upload it again")));
            }
            if let Some(id) = other.ids.iter().find(|id| ids.contains(id)) {
                return Err(StageError::Conflict(format!("{} is already staged for the mod `{id}`", other.file)));
            }
            if plugin.is_some() && other.plugin.as_deref().map(str::to_lowercase) == plugin.as_deref().map(str::to_lowercase) {
                return Err(StageError::Conflict(format!("{} is already staged for the plugin {name}", other.file)));
            }
        }

        let target = self.jar_path(kind, file);
        fs::create_dir_all(target.parent().expect("has a parent")).map_err(io_err("creating the staging folder"))?;
        // A hard link fails if the name is taken, so nothing is overwritten.
        fs::hard_link(&incoming.path, &target).map_err(|e| match e.kind() {
            io::ErrorKind::AlreadyExists => StageError::Conflict(format!("{file} is already in the staging folder")),
            _ => StageError::Io(format!("staging {file}: {e}")),
        })?;
        let upload = Upload {
            kind,
            file: file.to_string(),
            size: incoming.size,
            sha256,
            name: name.chars().take(120).collect(),
            version: version.chars().take(60).collect(),
            ids,
            plugin,
            uploaded_by: by.to_string(),
            uploaded_at: now(),
        };
        manifest.uploads.push(upload.clone());
        if let Err(e) = self.write(&manifest) {
            let _ = fs::remove_file(&target);
            return Err(e);
        }
        Ok(upload)
    }

    /// Take a staged jar back out.
    pub fn unstage(&self, kind: Kind, file: &str) -> Result<Upload, StageError> {
        check_jar_name(file)?;
        let (mut manifest, _) = self.read()?;
        let at = manifest
            .uploads
            .iter()
            .position(|u| u.kind == kind && u.file == file)
            .ok_or_else(|| StageError::Conflict(format!("{file} isn't staged")))?;
        let upload = manifest.uploads.remove(at);
        self.write(&manifest)?;
        let _ = fs::remove_file(self.jar_path(kind, file));
        Ok(upload)
    }

    /// Mark a current jar to go (`remove`), or to stay.
    pub fn set_removal(&self, cfg: &AppConfig, kind: Kind, file: &str, remove: bool, by: &str) -> Result<(), StageError> {
        check_jar_name(file)?;
        let (mut manifest, _) = self.read()?;
        let marked = manifest.removals.iter().position(|r| r.kind == kind && r.file == file);
        match (remove, marked) {
            (true, Some(_)) | (false, None) => return Ok(()),
            (false, Some(at)) => {
                manifest.removals.remove(at);
            }
            (true, None) => {
                let present = fs::symlink_metadata(kind.target(cfg).join(file)).is_ok_and(|m| m.is_file());
                if !present {
                    return Err(StageError::Conflict(format!("{}/{file} isn't on the server", kind.as_str())));
                }
                if manifest.removals.len() >= MAX_STAGED {
                    return Err(StageError::Conflict(format!("At most {MAX_STAGED} jars can be marked")));
                }
                manifest.removals.push(Removal { kind, file: file.to_string(), by: by.to_string(), at: now() });
            }
        }
        self.write(&manifest)
    }

    /// The current jars of both kinds, each with what the next season does to
    /// it, and the summary of staged changes.
    pub fn overview(&self, cfg: &AppConfig) -> Result<(Vec<Current>, Summary), StageError> {
        let (manifest, bytes) = self.read()?;
        let minecraft = super::end::read_season_info(&cfg.season_info_path).ok().and_then(|i| i.minecraft);
        let mods = read_mods(&Kind::Mods.target(cfg), minecraft.as_deref());
        let plugins = read_plugins(&Kind::Plugins.target(cfg));

        let removed = |kind: Kind, file: &str| manifest.removals.iter().any(|r| r.kind == kind && r.file == file);
        let replacing = |kind: Kind, file: &str, ids: &[String], plugin: Option<&str>| -> Option<String> {
            manifest
                .uploads
                .iter()
                .filter(|u| u.kind == kind)
                .find(|u| {
                    u.file == file
                        || u.ids.iter().any(|id| ids.contains(id))
                        || (plugin.is_some()
                            && u.plugin.as_deref().map(str::to_lowercase) == plugin.map(str::to_lowercase))
                })
                .map(|u| u.file.clone())
        };

        let mut current = Vec::new();
        for m in &mods {
            current.push(Current {
                kind: Kind::Mods,
                file: m.file.clone(),
                name: m.name.clone(),
                version: m.version.clone(),
                size: m.size,
                removed: removed(Kind::Mods, &m.file),
                replaced_by: replacing(Kind::Mods, &m.file, &m.ids, None),
            });
        }
        for (file, size, p) in &plugins {
            current.push(Current {
                kind: Kind::Plugins,
                file: file.clone(),
                name: p.name.clone().unwrap_or_else(|| file.trim_end_matches(".jar").to_string()),
                version: p.version.clone().unwrap_or_default(),
                size: *size,
                removed: removed(Kind::Plugins, file),
                replaced_by: replacing(Kind::Plugins, file, &[], p.name.as_deref()),
            });
        }

        let uploads = manifest
            .uploads
            .iter()
            .map(|u| Staged {
                replaces: current
                    .iter()
                    .filter(|c| c.kind == u.kind && c.replaced_by.as_deref() == Some(u.file.as_str()))
                    .map(|c| c.file.clone())
                    .collect(),
                upload: u.clone(),
            })
            .collect();
        let notes = manifest
            .removals
            .iter()
            .filter(|r| !current.iter().any(|c| c.kind == r.kind && c.file == r.file))
            .map(|r| format!("{}/{} was marked for removal but is no longer on the server", r.kind.as_str(), r.file))
            .collect();
        let summary = Summary {
            version: super::archive::version_of(&bytes),
            leaving: current.iter().filter(|c| c.removed || c.replaced_by.is_some()).count(),
            empty: manifest.uploads.is_empty() && manifest.removals.is_empty(),
            uploads,
            removals: manifest.removals.clone(),
            notes,
        };
        Ok((current, summary))
    }

    pub fn summary(&self, cfg: &AppConfig) -> Result<Summary, StageError> {
        self.overview(cfg).map(|(_, s)| s)
    }

    /// Install the staged changes into the server's folders. The server must
    /// be stopped. `Ok(None)` if nothing is staged.
    pub fn install(&self, cfg: &AppConfig, season: u32) -> Result<Option<Installed>, String> {
        let (current, summary) = self.overview(cfg).map_err(|e| e.to_string())?;
        if summary.empty {
            return Ok(None);
        }
        // Checked again: the jar installed must be the jar that was uploaded.
        for staged in &summary.uploads {
            let u = &staged.upload;
            let path = self.jar_path(u.kind, &u.file);
            let (sha256, size) = sha256_file(&path).map_err(|e| format!("The staged {} can't be read ({e})", u.file))?;
            if sha256 != u.sha256 || size != u.size {
                return Err(format!("The staged {} changed since it was uploaded, so nothing was installed", u.file));
            }
        }

        let backup = Path::new(&cfg.minecraft_server_dir)
            .join(".rd-replaced")
            .join(format!("season-{season}-{}", &uuid::Uuid::new_v4().simple().to_string()[..8]));
        let mut done = Installed { steps: Vec::new(), backup: backup.clone(), installed: 0, moved: 0 };
        let result = (|| -> Result<(), String> {
            for c in current.iter().filter(|c| c.removed || c.replaced_by.is_some()) {
                let from = c.kind.target(cfg).join(&c.file);
                let to_dir = backup.join(c.kind.as_str());
                fs::create_dir_all(&to_dir).map_err(|e| format!("The backup folder can't be created ({e})"))?;
                let to = to_dir.join(&c.file);
                move_file(&from, &to).map_err(|e| format!("{}/{} couldn't be moved aside ({e})", c.kind.as_str(), c.file))?;
                done.steps.push(Step::Moved { from, to });
                done.moved += 1;
            }
            for staged in &summary.uploads {
                let u = &staged.upload;
                let dir = u.kind.target(cfg);
                fs::create_dir_all(&dir).map_err(|e| format!("{}/ can't be created ({e})", u.kind.as_str()))?;
                let target = dir.join(&u.file);
                let partial = dir.join(format!(".{}.{}.rd-partial", u.file, uuid::Uuid::new_v4().simple()));
                let copied = copy_new(&self.jar_path(u.kind, &u.file), &partial)
                    .and_then(|_| fs::hard_link(&partial, &target));
                let _ = fs::remove_file(&partial);
                copied.map_err(|e| match e.kind() {
                    io::ErrorKind::AlreadyExists => format!(
                        "{}/{} is already on the server and isn't being replaced; mark it for removal or rename the upload",
                        u.kind.as_str(),
                        u.file
                    ),
                    _ => format!("{} couldn't be installed ({e})", u.file),
                })?;
                done.steps.push(Step::Installed { path: target });
                done.installed += 1;
            }
            Ok(())
        })();
        if let Err(e) = result {
            return Err(match done.undo() {
                Ok(()) => format!("{e}. The mods and plugins were put back as they were."),
                Err(u) => format!("{e}. Putting the mods and plugins back ALSO failed: {u}"),
            });
        }
        Ok(Some(done))
    }

    /// Forget everything staged: after it was installed.
    pub fn clear(&self) -> Result<(), String> {
        self.write(&Manifest::default()).map_err(|e| e.to_string())?;
        for kind in [Kind::Mods, Kind::Plugins] {
            if let Ok(entries) = fs::read_dir(self.dir.join(kind.as_str())) {
                for e in entries.flatten() {
                    let _ = fs::remove_file(e.path());
                }
            }
        }
        Ok(())
    }

    /// Every staged jar, by kind and file.
    pub fn staged_files(&self) -> BTreeSet<(Kind, String)> {
        self.read().map(|(m, _)| m.uploads.into_iter().map(|u| (u.kind, u.file)).collect()).unwrap_or_default()
    }
}

/// Put back what an earlier [`Staging::install`] changed, given what it
/// installed and what it moved aside into `backup`: the jars it installed
/// are moved to `backup/undone/`, and the ones it moved aside go back. The
/// server must be stopped. Everything is checked before anything moves, and
/// if a move fails the ones before it are undone.
pub fn revert(
    cfg: &AppConfig,
    backup: &Path,
    installed: &[(Kind, String)],
    moved: &[(Kind, String)],
) -> Result<Installed, String> {
    let is_file = |p: &Path| fs::symlink_metadata(p).is_ok_and(|m| m.is_file());
    for (_, file) in installed.iter().chain(moved) {
        check_jar_name(file).map_err(|e| e.to_string())?;
    }
    for (kind, file) in installed {
        if !is_file(&kind.target(cfg).join(file)) {
            return Err(format!("{}/{file}, which was installed then, isn't on the server any more", kind.as_str()));
        }
    }
    for (kind, file) in moved {
        if !is_file(&backup.join(kind.as_str()).join(file)) {
            return Err(format!("The kept {}/{file} is missing from {}", kind.as_str(), backup.display()));
        }
        let freed = installed.iter().any(|(k, f)| k == kind && f == file);
        if !freed && fs::symlink_metadata(kind.target(cfg).join(file)).is_ok() {
            return Err(format!("{}/{file} is on the server again, so the kept one can't be put back", kind.as_str()));
        }
    }

    let undone = backup.join("undone");
    let mut done = Installed { steps: Vec::new(), backup: undone.clone(), installed: 0, moved: 0 };
    let result = (|| -> Result<(), String> {
        for (kind, file) in installed {
            let dir = undone.join(kind.as_str());
            fs::create_dir_all(&dir).map_err(|e| format!("{} can't be created ({e})", dir.display()))?;
            let (from, to) = (kind.target(cfg).join(file), dir.join(file));
            move_file(&from, &to).map_err(|e| format!("{}/{file} couldn't be moved aside ({e})", kind.as_str()))?;
            done.steps.push(Step::Moved { from, to });
            done.moved += 1;
        }
        for (kind, file) in moved {
            let (kept, target) = (backup.join(kind.as_str()).join(file), kind.target(cfg).join(file));
            move_file(&kept, &target).map_err(|e| format!("{}/{file} couldn't be put back ({e})", kind.as_str()))?;
            // Undone by moving it back where it was kept.
            done.steps.push(Step::Moved { from: kept, to: target });
            done.installed += 1;
        }
        Ok(())
    })();
    if let Err(e) = result {
        return Err(match done.undo() {
            Ok(()) => format!("{e}. The mods and plugins were left as they were."),
            Err(u) => format!("{e}. Putting the mods and plugins back ALSO failed: {u}"),
        });
    }
    Ok(done)
}

enum Step {
    Moved { from: PathBuf, to: PathBuf },
    Installed { path: PathBuf },
}

/// What an install did, so it can be undone.
pub struct Installed {
    steps: Vec<Step>,
    /// Where the jars that went are kept.
    pub backup: PathBuf,
    pub installed: usize,
    pub moved: usize,
}

impl Installed {
    /// Put the server's folders back as they were, newest step first.
    pub fn undo(&mut self) -> Result<(), String> {
        let mut problems = Vec::new();
        while let Some(step) = self.steps.pop() {
            match step {
                Step::Installed { path } => {
                    if let Err(e) = fs::remove_file(&path) {
                        problems.push(format!("{} couldn't be removed ({e})", path.display()));
                    }
                }
                Step::Moved { from, to } => {
                    if let Err(e) = move_file(&to, &from) {
                        problems.push(format!("{} couldn't be put back from {} ({e})", from.display(), to.display()));
                    }
                }
            }
        }
        let _ = fs::remove_dir(self.backup.join("mods"));
        let _ = fs::remove_dir(self.backup.join("plugins"));
        let _ = fs::remove_dir(&self.backup);
        if problems.is_empty() {
            Ok(())
        } else {
            Err(problems.join("; "))
        }
    }

    /// What to tell the person ending the season.
    pub fn describe(&self, server_dir: &str) -> String {
        let shown = self.backup.strip_prefix(server_dir).unwrap_or(&self.backup).display().to_string();
        if self.moved > 0 {
            format!("Installed {} staged jar(s); the {} jar(s) they replace or that were removed are kept in {shown}", self.installed, self.moved)
        } else {
            format!("Installed {} staged jar(s)", self.installed)
        }
    }
}

/// Copy into a new file (never over one), then sync it.
fn copy_new(from: &Path, to: &Path) -> io::Result<()> {
    let mut src = super::client_mods::open_regular(from)?;
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o644);
    }
    let mut dst = options.open(to)?;
    io::copy(&mut src, &mut dst)?;
    dst.sync_all()
}

/// Rename, or copy and remove where a rename can't cross between mounts.
/// Never replaces a file at `to`, and never follows a symlink at `from`.
fn move_file(from: &Path, to: &Path) -> io::Result<()> {
    if !fs::symlink_metadata(from)?.is_file() {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "not a regular file"));
    }
    if fs::symlink_metadata(to).is_ok() {
        return Err(io::Error::new(io::ErrorKind::AlreadyExists, "the destination exists"));
    }
    match fs::rename(from, to) {
        Ok(()) => Ok(()),
        #[cfg(unix)]
        Err(e) if e.raw_os_error() == Some(libc::EXDEV) => {
            copy_new(from, to)?;
            fs::remove_file(from)
        }
        Err(e) => Err(e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::season::mods::tests::jar;

    struct Scratch(PathBuf);
    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn setup() -> (Scratch, AppConfig) {
        let base = std::env::temp_dir().join(format!("apird-next-mods-{}", uuid::Uuid::new_v4()));
        for d in ["server/mods", "server/plugins", "uploads"] {
            fs::create_dir_all(base.join(d)).unwrap();
        }
        jar(&base.join("server/mods"), "create-6.0.6.jar", &[("META-INF/neoforge.mods.toml", "[[mods]]\nmodId=\"create\"\nversion=\"6.0.6\"\n")]);
        jar(&base.join("server/mods"), "jei-19.0.jar", &[("META-INF/neoforge.mods.toml", "[[mods]]\nmodId=\"jei\"\nversion=\"19.0\"\n")]);
        jar(&base.join("server/plugins"), "EssentialsX-2.21.jar", &[("plugin.yml", "name: Essentials\nversion: 2.21\nmain: a.B\n")]);
        let b = base.clone();
        let cfg = AppConfig::build(move |key| {
            let p = |rel: &str| Some(b.join(rel).to_string_lossy().into_owned());
            match key {
                "DB_HOST" | "DB_USER" | "DB_PASSWORD" | "DB_NAME" | "JWT_SECRET" => Some("x".into()),
                "MINECRAFT_SERVER_DIR" => p("server"),
                "MODS_DIR" => p("server/mods"),
                "PLUGINS_DIR" => p("server/plugins"),
                "MOD_STAGING_DIR" => p("staging"),
                "SEASON_INFO_PATH" => p("server/season.json"),
                "SEASONS_PATH" => p("content"),
                "ARCHIVES_DIR" => p("archives"),
                "STORAGE_BASE" => p("projects"),
                _ => None,
            }
        })
        .unwrap();
        (Scratch(base), cfg)
    }

    /// Build a jar in `uploads/` and feed it through `receive` as an upload would.
    fn upload(s: &Scratch, cfg: &AppConfig, kind: Kind, file: &str, entries: &[(&str, &str)]) -> Result<Upload, StageError> {
        jar(&s.0.join("uploads"), file, entries);
        let bytes = fs::read(s.0.join("uploads").join(file)).unwrap();
        let staging = Staging::new(cfg);
        let mut incoming = staging.receive(cfg)?;
        for chunk in bytes.chunks(7) {
            incoming.write(chunk)?;
        }
        staging.add(incoming, kind, file, "bako")
    }

    fn create_7() -> [(&'static str, &'static str); 1] {
        [("META-INF/neoforge.mods.toml", "[[mods]]\nmodId=\"create\"\ndisplayName=\"Create\"\nversion=\"6.0.7\"\n")]
    }

    #[test]
    fn jar_names_are_plain() {
        for ok in [
            "create-1.21.1-6.0.6.jar",
            "Mekanism-1.21.1-10.7.14.79.jar",
            "sodium+mc1.21.jar",
            "a_b.jar",
            "[1.21.1-neoforge]-Siege-Machines-1.33.jar",
            "Some Mod (neoforge) 1.2.jar",
        ] {
            assert!(check_jar_name(ok).is_ok(), "{ok}");
        }
        for bad in [".hidden.jar", "x.zip", ".jar", "a/b.jar", "a\\b.jar", "a..b.jar", " lead.jar", "x.JAR", "a'b.jar", "a&b.jar", "a%20b.jar", "a{b}.jar", "é.jar", "x.jar\0", &format!("{}.jar", "a".repeat(130))] {
            assert!(check_jar_name(bad).is_err(), "{bad:?}");
        }
        assert_eq!(base_name("C:\\Users\\me\\create.jar"), "create.jar");
        assert_eq!(base_name("../../create.jar"), "create.jar");
    }

    #[test]
    fn only_real_jars_of_the_right_kind_are_staged() {
        let (s, cfg) = setup();
        let refused = |r: Result<Upload, StageError>| match r {
            Err(StageError::Invalid(m)) => m,
            other => panic!("expected a refusal, got {other:?}"),
        };
        assert!(refused(upload(&s, &cfg, Kind::Plugins, "create-6.0.7.jar", &create_7())).contains("is a mod, not a plugin"));
        assert!(refused(upload(&s, &cfg, Kind::Mods, "Vault.jar", &[("plugin.yml", "name: Vault\nmain: a.B\n")])).contains("upload it under Plugins"));
        assert!(refused(upload(&s, &cfg, Kind::Mods, "readme.jar", &[("a.txt", "x")])).contains("no NeoForge mod metadata"));
        assert!(refused(upload(&s, &cfg, Kind::Mods, "sodium.jar", &[("fabric.mod.json", r#"{"id":"sodium"}"#)])).contains("Fabric"));

        // Not a zip at all.
        let staging = Staging::new(&cfg);
        let mut incoming = staging.receive(&cfg).unwrap();
        incoming.write(b"MZ this is not a jar").unwrap();
        assert!(matches!(staging.add(incoming, Kind::Mods, "evil.jar", "bako"), Err(StageError::Invalid(m)) if m.contains("isn't a valid jar")));

        let mut big = staging.receive(&cfg).unwrap();
        big.size = MAX_JAR_BYTES - 1;
        assert!(big.write(b"xx").is_err(), "the size limit holds while receiving");
        drop(big);
        assert_eq!(fs::read_dir(s.0.join("staging/.incoming")).unwrap().count(), 0, "nothing received is left behind");
        assert!(staging.staged_files().is_empty());
    }

    #[test]
    fn uploads_replace_the_same_mod_or_plugin_and_clash_with_each_other() {
        let (s, cfg) = setup();
        let up = upload(&s, &cfg, Kind::Mods, "create-6.0.7.jar", &create_7()).unwrap();
        assert_eq!((up.name.as_str(), up.version.as_str(), up.ids.as_slice()), ("Create", "6.0.7", &["create".to_string()][..]));
        assert_eq!(up.sha256.len(), 64);
        upload(&s, &cfg, Kind::Plugins, "EssentialsX-2.22.jar", &[("plugin.yml", "name: essentials\nversion: 2.22\nmain: a.B\n")]).unwrap();

        let again = upload(&s, &cfg, Kind::Mods, "create-6.0.8.jar", &[("META-INF/neoforge.mods.toml", "[[mods]]\nmodId=\"create\"\n")]);
        assert!(matches!(again, Err(StageError::Conflict(m)) if m.contains("already staged for the mod `create`")));
        let same_name = upload(&s, &cfg, Kind::Mods, "create-6.0.7.jar", &create_7());
        assert!(matches!(same_name, Err(StageError::Conflict(_))));

        let staging = Staging::new(&cfg);
        let (current, summary) = staging.overview(&cfg).unwrap();
        let create = current.iter().find(|c| c.file == "create-6.0.6.jar").unwrap();
        assert_eq!(create.replaced_by.as_deref(), Some("create-6.0.7.jar"));
        let ess = current.iter().find(|c| c.file == "EssentialsX-2.21.jar").unwrap();
        assert_eq!(ess.replaced_by.as_deref(), Some("EssentialsX-2.22.jar"), "plugins match by name, any case");
        assert_eq!(summary.leaving, 2);
        assert_eq!(summary.uploads[0].replaces, ["create-6.0.6.jar"]);

        let before = summary.version.clone();
        staging.set_removal(&cfg, Kind::Mods, "jei-19.0.jar", true, "bako").unwrap();
        assert!(staging.set_removal(&cfg, Kind::Mods, "missing.jar", true, "bako").is_err());
        let after = staging.summary(&cfg).unwrap();
        assert_ne!(after.version, before, "any change moves the version");
        assert_eq!(after.leaving, 3);
        staging.set_removal(&cfg, Kind::Mods, "jei-19.0.jar", false, "bako").unwrap();
        staging.unstage(Kind::Plugins, "EssentialsX-2.22.jar").unwrap();
        assert!(!s.0.join("staging/plugins/EssentialsX-2.22.jar").exists());
        assert_eq!(staging.summary(&cfg).unwrap().leaving, 1);
    }

    #[test]
    fn installing_moves_the_old_jars_aside_and_puts_in_the_new() {
        let (s, cfg) = setup();
        upload(&s, &cfg, Kind::Mods, "create-6.0.7.jar", &create_7()).unwrap();
        upload(&s, &cfg, Kind::Mods, "spark-1.0.jar", &[("META-INF/neoforge.mods.toml", "[[mods]]\nmodId=\"spark\"\n")]).unwrap();
        let staging = Staging::new(&cfg);
        staging.set_removal(&cfg, Kind::Plugins, "EssentialsX-2.21.jar", true, "bako").unwrap();

        let done = staging.install(&cfg, 9).unwrap().expect("something staged");
        let names = |d: &str| -> Vec<String> {
            let mut n: Vec<String> = fs::read_dir(s.0.join(d)).unwrap().flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect();
            n.sort();
            n
        };
        assert_eq!(names("server/mods"), ["create-6.0.7.jar", "jei-19.0.jar", "spark-1.0.jar"]);
        assert!(names("server/plugins").is_empty());
        assert_eq!((done.installed, done.moved), (2, 2));
        assert!(done.backup.join("mods/create-6.0.6.jar").is_file());
        assert!(done.backup.join("plugins/EssentialsX-2.21.jar").is_file());
        assert!(done.describe(&cfg.minecraft_server_dir).contains(".rd-replaced/season-9-"));

        staging.clear().unwrap();
        assert!(staging.summary(&cfg).unwrap().empty);
        assert!(staging.install(&cfg, 10).unwrap().is_none(), "nothing staged, nothing done");
    }

    #[test]
    fn an_install_can_be_reverted_and_a_revert_that_cant_finish_changes_nothing() {
        let (s, cfg) = setup();
        // Same name as the jar it replaces: the revert must free the name first.
        upload(&s, &cfg, Kind::Mods, "create-6.0.6.jar", &create_7()).unwrap();
        upload(&s, &cfg, Kind::Mods, "spark-1.0.jar", &[("META-INF/neoforge.mods.toml", "[[mods]]\nmodId=\"spark\"\n")]).unwrap();
        let staging = Staging::new(&cfg);
        staging.set_removal(&cfg, Kind::Plugins, "EssentialsX-2.21.jar", true, "bako").unwrap();
        let done = staging.install(&cfg, 9).unwrap().unwrap();
        let installed = [(Kind::Mods, "create-6.0.6.jar".to_string()), (Kind::Mods, "spark-1.0.jar".to_string())];
        let moved = [(Kind::Mods, "create-6.0.6.jar".to_string()), (Kind::Plugins, "EssentialsX-2.21.jar".to_string())];
        let names = |d: &Path| -> Vec<String> {
            let mut n: Vec<String> = fs::read_dir(d).map(|r| r.flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect()).unwrap_or_default();
            n.sort();
            n
        };
        let version_of_create = || fs::read(s.0.join("server/mods/create-6.0.6.jar")).unwrap();
        let installed_create = version_of_create();

        // A jar the revert would put back is in the way: nothing moves.
        fs::write(s.0.join("server/plugins/EssentialsX-2.21.jar"), b"someone put it back by hand").unwrap();
        let err = revert(&cfg, &done.backup, &installed, &moved).err().expect("refused");
        assert!(err.contains("plugins/EssentialsX-2.21.jar is on the server again"), "{err}");
        assert_eq!(names(&s.0.join("server/mods")), ["create-6.0.6.jar", "jei-19.0.jar", "spark-1.0.jar"]);
        assert_eq!(version_of_create(), installed_create);
        fs::remove_file(s.0.join("server/plugins/EssentialsX-2.21.jar")).unwrap();

        // An installed jar that's gone: refused too.
        let err = revert(&cfg, &done.backup, &[(Kind::Mods, "nope.jar".to_string())], &[]).err().expect("refused");
        assert!(err.contains("isn't on the server any more"), "{err}");
        assert!(revert(&cfg, &done.backup, &[(Kind::Mods, "../x.jar".to_string())], &[]).is_err(), "plain names only");

        let reverted = revert(&cfg, &done.backup, &installed, &moved).unwrap();
        assert_eq!((reverted.installed, reverted.moved), (2, 2));
        assert_eq!(names(&s.0.join("server/mods")), ["create-6.0.6.jar", "jei-19.0.jar"]);
        assert_ne!(version_of_create(), installed_create, "the old jar is back");
        assert_eq!(names(&s.0.join("server/plugins")), ["EssentialsX-2.21.jar"]);
        assert_eq!(names(&done.backup.join("undone/mods")), ["create-6.0.6.jar", "spark-1.0.jar"], "the applied jars are kept");
    }

    #[test]
    fn a_failed_install_puts_everything_back() {
        let (s, cfg) = setup();
        upload(&s, &cfg, Kind::Mods, "create-6.0.7.jar", &create_7()).unwrap();
        // Something that isn't a jar already has the name: nothing replaces
        // it, so the install refuses to overwrite it, after the first jar
        // went in.
        upload(&s, &cfg, Kind::Mods, "zz-jei-19.0.jar", &[("META-INF/neoforge.mods.toml", "[[mods]]\nmodId=\"jeiplus\"\n")]).unwrap();
        fs::create_dir_all(s.0.join("server/mods/zz-jei-19.0.jar")).unwrap();

        let staging = Staging::new(&cfg);
        let err = staging.install(&cfg, 9).err().expect("refused");
        assert!(err.contains("already on the server") && err.contains("put back"), "{err}");
        let mut mods: Vec<String> = fs::read_dir(s.0.join("server/mods")).unwrap().flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect();
        mods.sort();
        assert_eq!(mods, ["create-6.0.6.jar", "jei-19.0.jar", "zz-jei-19.0.jar"], "as it was, no partial files");
        assert!(!staging.summary(&cfg).unwrap().empty, "still staged for another try");
    }

    #[test]
    fn a_staged_jar_that_changed_is_not_installed() {
        let (s, cfg) = setup();
        upload(&s, &cfg, Kind::Mods, "create-6.0.7.jar", &create_7()).unwrap();
        let staged = s.0.join("staging/mods/create-6.0.7.jar");
        let mut bytes = fs::read(&staged).unwrap();
        bytes.push(0);
        fs::remove_file(&staged).unwrap();
        fs::write(&staged, bytes).unwrap();
        let err = Staging::new(&cfg).install(&cfg, 9).err().expect("refused");
        assert!(err.contains("changed since it was uploaded"), "{err}");
        assert!(s.0.join("server/mods/create-6.0.6.jar").is_file());
    }

    #[test]
    fn staging_inside_the_server_directory_is_refused() {
        let (_s, mut cfg) = setup();
        cfg.mod_staging_dir = format!("{}/staged", cfg.minecraft_server_dir);
        assert!(matches!(Staging::new(&cfg).receive(&cfg), Err(StageError::Io(m)) if m.contains("server directory")));
    }
}
