//! The server software: the Arclight jar the Minecraft container runs, and
//! replacing it with another official build from the admin panel.
//!
//! The container runs `software.jar` from the server directory as it is
//! (`TYPE: CUSTOM` in docker-compose.yml), so updating the software means
//! swapping that one file while the server is stopped. On its first start
//! the new jar installs the NeoForge version it bundles; nothing else on the
//! server is touched.
//!
//! Whoever asks, these hold:
//!
//! * **Official builds only.** Builds are listed from Arclight's own file
//!   server (the one behind arclight.izzel.io), and only for the Minecraft
//!   version and loader the server already runs. A different Minecraft
//!   version would mean a different world format and a different modpack,
//!   so it is never offered and never installed.
//! * **Checked by content.** The file server names each build by its SHA-1.
//!   A download that doesn't hash to that name is thrown away, the jar must
//!   say it is Arclight for the right Minecraft version and loader, and the
//!   copy put in place is hashed again before it replaces the old one.
//! * **Mods are checked against it.** Each build bundles its own NeoForge
//!   version. A mod whose `neoforge` dependency range doesn't include it
//!   would stop the server from starting, so such a build is refused unless
//!   the person installing it says otherwise.
//! * **Nothing is lost.** The jar being replaced is kept under
//!   `SOFTWARE_DIR/backups/` (the last [`KEEP_BACKUPS`]), and any of them can
//!   be installed again the same way: that is the rollback.
//! * **One thing at a time.** Updating stops and starts the server, so it is
//!   refused while a season is being ended, and power actions, scheduled
//!   restarts and season ends are refused while it runs.
//!
//! An update runs now, or is queued for the next restart the way a season end
//! is (`routes::console::queue_power_action`). The routes are in
//! `routes::software`.

use std::cmp::Ordering;
use std::fs;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sha1::{Digest, Sha1};
use sha2::Sha256;

use crate::config::AppConfig;
use crate::season::client_mods::open_regular;
use crate::season::mods::ModInfo;

/// The largest jar accepted. Arclight builds are under 12 MiB.
pub const MAX_JAR_BYTES: u64 = 64 * 1024 * 1024;
/// How many replaced jars are kept to roll back to.
pub const KEEP_BACKUPS: usize = 5;
/// How many checked-but-not-installed downloads are kept.
pub const KEEP_DOWNLOADS: usize = 3;
/// How long the server gets to answer RCON after an update before the job
/// says so. The first start after an update also installs the new NeoForge,
/// which downloads its libraries.
pub const START_WAIT: Duration = Duration::from_secs(15 * 60);
/// How long a list of builds is reused before the file server is asked again.
const LISTING_TTL: Duration = Duration::from_secs(5 * 60);

/// The loaders Arclight is built for, as they appear in its jars
/// (`io/izzel/arclight/boot/<loader>/`).
const LOADERS: [&str; 3] = ["neoforge", "forge", "fabric"];

/// Serialises everything that writes to `SOFTWARE_DIR` or `software.jar`.
pub static LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

// ------------------------------------------------------------------ jars

/// What a jar is, read from the jar itself.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JarInfo {
    /// Arclight's own version, e.g. `1.0.1-8ec9529` or `1.0.2-SNAPSHOT-a3e2991`.
    pub version: String,
    pub minecraft: String,
    pub loader: String,
    /// The loader version the build installs, e.g. NeoForge `21.1.192`.
    pub loader_version: Option<String>,
    pub sha1: String,
    pub sha256: String,
    pub size: u64,
}

impl JarInfo {
    pub fn stable(&self) -> bool {
        !self.version.to_ascii_uppercase().contains("SNAPSHOT")
    }
}

/// A name or version as it may appear in a URL or a file name.
pub fn valid_token(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 64
        && value.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '+' | '_'))
}

pub fn is_sha1(value: &str) -> bool {
    value.len() == 40 && value.chars().all(|c| c.is_ascii_digit() || ('a'..='f').contains(&c))
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// SHA-1, SHA-256 and size of a file, read without following a final symlink.
pub fn hash_file(path: &Path) -> io::Result<(String, String, u64)> {
    let mut file = open_regular(path)?;
    let (mut sha1, mut sha256) = (Sha1::new(), Sha256::new());
    let mut buffer = vec![0u8; 1024 * 1024];
    let mut size = 0u64;
    loop {
        let n = file.read(&mut buffer)?;
        if n == 0 {
            break;
        }
        sha1.update(&buffer[..n]);
        sha256.update(&buffer[..n]);
        size += n as u64;
        if size > MAX_JAR_BYTES {
            return Err(io::Error::other(format!("larger than {} MiB", MAX_JAR_BYTES / (1024 * 1024))));
        }
    }
    Ok((hex(&sha1.finalize()), hex(&sha256.finalize()), size))
}

fn manifest_value(manifest: &str, key: &str) -> Option<String> {
    // Long values wrap onto lines that start with a single space.
    let mut lines = manifest.lines().peekable();
    while let Some(line) = lines.next() {
        if let Some(rest) = line.strip_prefix(key).and_then(|r| r.strip_prefix(':')) {
            let mut value = rest.trim_start().to_string();
            while let Some(next) = lines.peek().and_then(|l| l.strip_prefix(' ')) {
                value.push_str(next);
                lines.next();
            }
            return Some(value.trim_end().to_string());
        }
    }
    None
}

fn read_entry<R: Read + io::Seek>(zip: &mut zip::ZipArchive<R>, name: &str, limit: u64) -> Result<Option<String>, String> {
    let entry = match zip.by_name(name) {
        Ok(entry) => entry,
        Err(zip::result::ZipError::FileNotFound) => return Ok(None),
        Err(e) => return Err(format!("its {name} can't be read ({e})")),
    };
    let mut text = String::new();
    entry
        .take(limit)
        .read_to_string(&mut text)
        .map_err(|e| format!("its {name} can't be read ({e})"))?;
    Ok(Some(text))
}

/// The loader a build is for: the one `io/izzel/arclight/boot/<loader>/`
/// folder it has.
fn loader_of<'a>(names: impl Iterator<Item = &'a str>) -> Result<&'static str, String> {
    let mut found: Vec<&'static str> = Vec::new();
    for name in names {
        if let Some(rest) = name.strip_prefix("io/izzel/arclight/boot/") {
            let segment = rest.split('/').next().unwrap_or("");
            if let Some(loader) = LOADERS.iter().find(|l| **l == segment) {
                if !found.contains(loader) {
                    found.push(loader);
                }
            }
        }
    }
    match found.as_slice() {
        [one] => Ok(one),
        [] => Err("it doesn't say which mod loader it is for".to_string()),
        _ => Err("it is built for more than one mod loader".to_string()),
    }
}

/// Read what a jar is. Fails for anything that isn't an Arclight build.
pub fn inspect(path: &Path) -> Result<JarInfo, String> {
    let (sha1, sha256, size) = hash_file(path).map_err(|e| format!("The jar can't be read ({e})"))?;
    let file = open_regular(path).map_err(|e| format!("The jar can't be read ({e})"))?;
    let mut zip = zip::ZipArchive::new(io::BufReader::new(file)).map_err(|_| "The file isn't a jar".to_string())?;
    let manifest = read_entry(&mut zip, "META-INF/MANIFEST.MF", 64 * 1024)?
        .ok_or("The jar has no manifest, so it isn't an Arclight build")?;
    if manifest_value(&manifest, "Implementation-Title").as_deref() != Some("Arclight") {
        return Err("The jar isn't an Arclight build".to_string());
    }
    let implementation =
        manifest_value(&manifest, "Implementation-Version").ok_or("The jar doesn't say which Arclight version it is")?;
    let installer = read_entry(&mut zip, "META-INF/installer.json", 1024 * 1024)?
        .ok_or("The jar has no installer.json, so its Minecraft version is unknown")?;
    let installer: serde_json::Value =
        serde_json::from_str(&installer).map_err(|e| format!("The jar's installer.json can't be read ({e})"))?;
    let installer = &installer["installer"];
    let minecraft = installer["minecraft"]
        .as_str()
        .filter(|v| valid_token(v))
        .ok_or("The jar's installer.json has no Minecraft version")?
        .to_string();
    let loader = loader_of(zip.file_names()).map_err(|e| format!("The jar isn't usable: {e}"))?.to_string();
    let version = implementation
        .strip_prefix(&format!("arclight-{minecraft}-"))
        .filter(|v| valid_token(v))
        .ok_or_else(|| format!("The jar's version ({implementation}) isn't for Minecraft {minecraft}"))?
        .to_string();
    let loader_key = if loader == "fabric" { "fabricLoader" } else { loader.as_str() };
    let loader_version = installer[loader_key].as_str().filter(|v| valid_token(v)).map(str::to_string);
    Ok(JarInfo { version, minecraft, loader, loader_version, sha1, sha256, size })
}

/// [`inspect`], remembered for as long as the file's size and modification
/// time stay the same: the panel asks for the current jar on every visit.
pub fn inspect_cached(path: &Path) -> Result<JarInfo, String> {
    type Key = (PathBuf, u64, Option<SystemTime>);
    static CACHE: Mutex<Vec<(Key, JarInfo)>> = Mutex::new(Vec::new());
    let meta = fs::symlink_metadata(path).map_err(|e| format!("The jar can't be read ({e})"))?;
    let key: Key = (path.to_path_buf(), meta.len(), meta.modified().ok());
    if let Some((_, info)) = CACHE.lock().unwrap_or_else(|e| e.into_inner()).iter().find(|(k, _)| *k == key) {
        return Ok(info.clone());
    }
    let info = inspect(path)?;
    let mut cache = CACHE.lock().unwrap_or_else(|e| e.into_inner());
    cache.retain(|(k, _)| k.0 != key.0);
    cache.push((key, info.clone()));
    if cache.len() > 32 {
        cache.remove(0);
    }
    Ok(info)
}

// ------------------------------------------------------------------ what the server runs

/// The Minecraft version and loader every build must match.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Expected {
    pub minecraft: String,
    pub loader: String,
}

/// The current jar, if it can be read, and what a replacement must match. If
/// the current jar can't be read -- missing or damaged, which is exactly when
/// an update is wanted -- the configured Minecraft version and loader stand in.
pub fn current(cfg: &AppConfig) -> (Option<JarInfo>, Option<String>, Expected) {
    let fallback = Expected { minecraft: cfg.minecraft_assets_version.clone(), loader: cfg.arclight_loader.clone() };
    match inspect_cached(Path::new(&cfg.software_jar_path)) {
        Ok(info) => {
            let mut problem = None;
            if info.loader != cfg.arclight_loader {
                problem = Some(format!(
                    "software.jar is Arclight for {}, but ARCLIGHT_LOADER says {}",
                    info.loader, cfg.arclight_loader
                ));
            }
            let expected = Expected { minecraft: info.minecraft.clone(), loader: cfg.arclight_loader.clone() };
            (Some(info), problem, expected)
        }
        Err(e) => (None, Some(format!("{} ({})", e, cfg.software_jar_path)), fallback),
    }
}

/// Why a build can't replace the current one, if it can't.
pub fn mismatch(info: &JarInfo, expected: &Expected) -> Option<String> {
    if info.minecraft != expected.minecraft {
        Some(format!(
            "Arclight {} is for Minecraft {}, but the server runs {}. Changing the Minecraft version needs a new modpack and world, so it isn't done from here.",
            info.version, info.minecraft, expected.minecraft
        ))
    } else if info.loader != expected.loader {
        Some(format!("Arclight {} is for {}, but the server runs {}.", info.version, info.loader, expected.loader))
    } else {
        None
    }
}

// ------------------------------------------------------------------ versions

#[derive(Debug, Clone, PartialEq, Eq)]
enum Item {
    Number(u64),
    Text(String),
}

fn items(version: &str) -> Vec<Item> {
    let mut out = Vec::new();
    for part in version.trim().split(['.', '-', '+', '_']) {
        // `1rc2` is 1, rc, 2: digits and letters are separate items.
        let mut current = String::new();
        let mut digits = None;
        for c in part.chars() {
            let is_digit = c.is_ascii_digit();
            if digits.is_some_and(|d| d != is_digit) {
                out.push(item(&current));
                current.clear();
            }
            digits = Some(is_digit);
            current.push(c);
        }
        if !current.is_empty() {
            out.push(item(&current));
        }
    }
    // `21.1` and `21.1.0` are the same version.
    while matches!(out.last(), Some(Item::Number(0))) {
        out.pop();
    }
    out
}

fn item(text: &str) -> Item {
    match text.parse() {
        Ok(n) => Item::Number(n),
        Err(_) => Item::Text(text.to_ascii_lowercase()),
    }
}

/// Where a qualifier sorts against a release, Maven's way: pre-releases
/// before it, `ga`/`final` equal to it, anything else after.
fn qualifier_rank(q: &str) -> i32 {
    match q {
        "alpha" | "a" => -5,
        "beta" | "b" => -4,
        "milestone" | "m" => -3,
        "rc" | "cr" => -2,
        "snapshot" => -1,
        "" | "ga" | "final" | "release" => 0,
        "sp" => 1,
        _ => 2,
    }
}

fn compare_items(a: Option<&Item>, b: Option<&Item>) -> Ordering {
    match (a, b) {
        (None, None) => Ordering::Equal,
        (Some(Item::Number(x)), None) => x.cmp(&0),
        (None, Some(Item::Number(y))) => 0.cmp(y),
        (Some(Item::Text(q)), None) => qualifier_rank(q).cmp(&0),
        (None, Some(Item::Text(q))) => 0.cmp(&qualifier_rank(q)),
        (Some(Item::Number(x)), Some(Item::Number(y))) => x.cmp(y),
        // A number is a later release than any qualifier.
        (Some(Item::Number(_)), Some(Item::Text(_))) => Ordering::Greater,
        (Some(Item::Text(_)), Some(Item::Number(_))) => Ordering::Less,
        (Some(Item::Text(p)), Some(Item::Text(q))) => qualifier_rank(p).cmp(&qualifier_rank(q)).then_with(|| p.cmp(q)),
    }
}

/// Compare two versions the way NeoForge does (Maven's ordering, closely
/// enough for loader versions): `21.1.9 < 21.1.10`, `21.1 == 21.1.0`,
/// `21.1.0-beta < 21.1.0`.
pub fn compare_versions(a: &str, b: &str) -> Ordering {
    let (a, b) = (items(a), items(b));
    for i in 0..a.len().max(b.len()) {
        let order = compare_items(a.get(i), b.get(i));
        if order != Ordering::Equal {
            return order;
        }
    }
    Ordering::Equal
}

/// Whether `version` is inside a Maven version range as `mods.toml` writes
/// them: `[21.1.152,)`, `[1.0,2.0)`, `(,21.2)`, `[21.1.192]`, several joined
/// by commas, or a bare version or `*`, which accept anything. `None` if the
/// range can't be read, so that nothing is refused on a guess.
pub fn range_allows(range: &str, version: &str) -> Option<bool> {
    let range = range.trim();
    if range.is_empty() || range == "*" {
        return Some(true);
    }
    if !range.starts_with(['[', '(']) {
        // A bare version is only a recommendation; Maven accepts any.
        return Some(true);
    }
    let mut rest = range;
    let mut allowed = false;
    while !rest.is_empty() {
        let open = rest.chars().next()?;
        if !matches!(open, '[' | '(') {
            return None;
        }
        let close_at = rest.find([']', ')'])?;
        let close = rest[close_at..].chars().next()?;
        let inner = &rest[1..close_at];
        let in_this = match inner.split_once(',') {
            None => {
                // `[1.0]` is exactly that version; `(1.0)` means nothing.
                if open != '[' || close != ']' || inner.trim().is_empty() {
                    return None;
                }
                compare_versions(version, inner) == Ordering::Equal
            }
            Some((low, high)) => {
                let (low, high) = (low.trim(), high.trim());
                if high.contains(',') {
                    return None;
                }
                let above = low.is_empty()
                    || match compare_versions(version, low) {
                        Ordering::Greater => true,
                        Ordering::Equal => open == '[',
                        Ordering::Less => false,
                    };
                let below = high.is_empty()
                    || match compare_versions(version, high) {
                        Ordering::Less => true,
                        Ordering::Equal => close == ']',
                        Ordering::Greater => false,
                    };
                above && below
            }
        };
        allowed |= in_this;
        rest = rest[close_at + 1..].trim_start();
        rest = rest.strip_prefix(',').unwrap_or(rest).trim_start();
    }
    Some(allowed)
}

/// A mod that wouldn't load on a build.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Conflict {
    pub file: String,
    pub name: String,
    /// The range it asks for, as written.
    pub needs: String,
}

/// The mods whose required dependency on the loader doesn't accept
/// `loader_version`. Only NeoForge and Forge are checked: they are the
/// loaders that read `mods.toml`.
pub fn conflicts(mods: &[ModInfo], loader: &str, loader_version: &str) -> Vec<Conflict> {
    if !matches!(loader, "neoforge" | "forge") {
        return Vec::new();
    }
    let mut out = Vec::new();
    for m in mods {
        let refused = m.deps.iter().find(|d| {
            d.required
                && d.id == loader
                && d.version_range.as_deref().is_some_and(|r| range_allows(r, loader_version) == Some(false))
        });
        if let Some(dep) = refused {
            out.push(Conflict {
                file: m.file.clone(),
                name: m.name.clone(),
                needs: dep.version_range.clone().unwrap_or_default(),
            });
        }
    }
    out
}

// ------------------------------------------------------------------ the official builds

/// One build on Arclight's file server.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Build {
    pub name: String,
    /// Listed as a stable release, not a snapshot.
    pub stable: bool,
    pub published: String,
    pub sha1: String,
}

#[derive(Deserialize)]
struct Listing {
    #[serde(default)]
    files: Vec<ListingEntry>,
}

#[derive(Deserialize)]
struct ListingEntry {
    #[serde(default)]
    name: String,
    #[serde(rename = "last-modified", default)]
    last_modified: String,
    #[serde(default)]
    permlink: Option<String>,
    #[serde(rename = "type", default)]
    kind: String,
}

/// Read one `versions-stable` or `versions-snapshot` listing. Entries that
/// aren't plain builds named by their SHA-1 are left out.
pub fn parse_listing(bytes: &[u8], stable: bool) -> Result<Vec<Build>, String> {
    let listing: Listing =
        serde_json::from_slice(bytes).map_err(|e| format!("Arclight's build list can't be read ({e})"))?;
    Ok(listing
        .files
        .into_iter()
        .filter(|e| e.kind == "object" && valid_token(&e.name))
        .filter_map(|e| {
            let sha1 = e.permlink.as_deref()?.rsplit('/').next()?.to_ascii_lowercase();
            is_sha1(&sha1).then(|| Build { name: e.name, stable, published: e.last_modified, sha1 })
        })
        .collect())
}

fn published_at(build: &Build) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(&build.published).ok().map(|d| d.with_timezone(&Utc))
}

/// Stable builds and snapshots as one list, newest first. Stable releases are
/// also in the snapshot listing; they are kept once, as stable.
pub fn merge(stable: Vec<Build>, snapshots: Vec<Build>) -> Vec<Build> {
    let mut out = stable;
    for build in snapshots {
        if !out.iter().any(|b| b.sha1 == build.sha1) {
            out.push(build);
        }
    }
    out.sort_by(|a, b| published_at(b).cmp(&published_at(a)).then_with(|| b.published.cmp(&a.published)));
    out
}

pub fn listing_url(base: &str, minecraft: &str, loader: &str, stable: bool) -> String {
    let kind = if stable { "stable" } else { "snapshot" };
    format!("{}/v1/files/arclight/minecraft/{minecraft}/loaders/{loader}/versions-{kind}", base.trim_end_matches('/'))
}

pub fn object_url(base: &str, sha1: &str) -> String {
    format!("{}/v1/objects/{sha1}", base.trim_end_matches('/'))
}

fn client() -> &'static reqwest::Client {
    static CLIENT: std::sync::LazyLock<reqwest::Client> = std::sync::LazyLock::new(|| {
        reqwest::Client::builder()
            .user_agent("apiRD server-software updater")
            .connect_timeout(Duration::from_secs(15))
            .timeout(Duration::from_secs(300))
            .build()
            .expect("an HTTP client with no custom TLS settings always builds")
    });
    &CLIENT
}

/// Every build for `minecraft` and `loader`, newest first. Reused for a few
/// minutes, so opening the dialog repeatedly doesn't hammer the file server.
pub async fn builds(base: &str, minecraft: &str, loader: &str) -> Result<Vec<Build>, String> {
    static CACHE: Mutex<Option<(String, std::time::Instant, Vec<Build>)>> = Mutex::new(None);
    if !valid_token(minecraft) || !valid_token(loader) {
        return Err("The server's Minecraft version or loader can't be looked up".to_string());
    }
    let key = format!("{base}|{minecraft}|{loader}");
    if let Some((k, at, list)) = CACHE.lock().unwrap_or_else(|e| e.into_inner()).as_ref() {
        if *k == key && at.elapsed() < LISTING_TTL {
            return Ok(list.clone());
        }
    }
    let fetch = |stable: bool| async move {
        let url = listing_url(base, minecraft, loader, stable);
        let response = client()
            .get(&url)
            .send()
            .await
            .map_err(|e| format!("Arclight's file server can't be reached ({e})"))?;
        // A Minecraft version can have snapshots and no stable release yet.
        if response.status() == reqwest::StatusCode::NOT_FOUND {
            return Ok(Vec::new());
        }
        if !response.status().is_success() {
            return Err(format!("Arclight's file server answered {}", response.status()));
        }
        let bytes = response.bytes().await.map_err(|e| format!("Arclight's build list didn't arrive ({e})"))?;
        parse_listing(&bytes, stable)
    };
    let (stable, snapshots) = tokio::try_join!(fetch(true), fetch(false))?;
    let list = merge(stable, snapshots);
    *CACHE.lock().unwrap_or_else(|e| e.into_inner()) = Some((key, std::time::Instant::now(), list.clone()));
    Ok(list)
}

/// Download the build named `sha1` into `dir` as `<sha1>.jar`, and check it.
/// Nothing is left behind unless it hashes to its name and is an Arclight jar.
pub async fn download(base: &str, sha1: &str, dir: &Path) -> Result<(PathBuf, JarInfo), String> {
    use tokio::io::AsyncWriteExt;
    if !is_sha1(sha1) {
        return Err("That isn't a build id".to_string());
    }
    tokio::fs::create_dir_all(dir).await.map_err(|e| format!("The download folder can't be created ({e})"))?;
    let mut response = client()
        .get(object_url(base, sha1))
        .send()
        .await
        .map_err(|e| format!("Arclight's file server can't be reached ({e})"))?;
    if !response.status().is_success() {
        return Err(format!("Arclight's file server answered {} for that build", response.status()));
    }
    if response.content_length().is_some_and(|n| n > MAX_JAR_BYTES) {
        return Err(format!("The build is larger than {} MiB, so it wasn't downloaded", MAX_JAR_BYTES / (1024 * 1024)));
    }
    let partial = dir.join(format!(".incoming-{}.jar", uuid::Uuid::new_v4().simple()));
    let result: Result<(PathBuf, JarInfo), String> = async {
        let mut file = tokio::fs::File::create(&partial).await.map_err(|e| format!("The download can't be saved ({e})"))?;
        let mut hash = Sha1::new();
        let mut size = 0u64;
        while let Some(chunk) = response.chunk().await.map_err(|e| format!("The download was cut off ({e})"))? {
            size += chunk.len() as u64;
            if size > MAX_JAR_BYTES {
                return Err(format!("The build is larger than {} MiB, so it wasn't kept", MAX_JAR_BYTES / (1024 * 1024)));
            }
            hash.update(&chunk);
            file.write_all(&chunk).await.map_err(|e| format!("The download can't be saved ({e})"))?;
        }
        file.sync_all().await.map_err(|e| format!("The download can't be saved ({e})"))?;
        drop(file);
        let got = hex(&hash.finalize());
        if got != sha1 {
            return Err(format!("The download doesn't match its build id (got {got}), so it wasn't kept"));
        }
        let checked = partial.clone();
        let info = tokio::task::spawn_blocking(move || inspect(&checked))
            .await
            .map_err(|e| format!("The download couldn't be checked ({e})"))??;
        let path = dir.join(format!("{sha1}.jar"));
        tokio::fs::rename(&partial, &path).await.map_err(|e| format!("The download can't be saved ({e})"))?;
        Ok((path, info))
    }
    .await;
    if result.is_err() {
        let _ = tokio::fs::remove_file(&partial).await;
    }
    result
}

// ------------------------------------------------------------------ SOFTWARE_DIR

/// Where a jar on hand came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Origin {
    /// Downloaded from Arclight's file server and checked.
    Download,
    /// A jar this server ran before.
    Backup,
}

/// A jar this server ran before, kept to roll back to.
#[derive(Debug, Clone, Serialize)]
pub struct Backup {
    #[serde(flatten)]
    pub info: JarInfo,
    /// When it was replaced.
    pub replaced_at: Option<String>,
}

/// `SOFTWARE_DIR`: downloaded builds, the jars that were replaced, and the
/// update queued for the next restart.
pub struct Store {
    dir: PathBuf,
}

fn modified(path: &Path) -> Option<SystemTime> {
    fs::symlink_metadata(path).and_then(|m| m.modified()).ok()
}

fn rfc3339(time: SystemTime) -> String {
    DateTime::<Utc>::from(time).to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
}

impl Store {
    pub fn new(cfg: &AppConfig) -> Self {
        Store { dir: PathBuf::from(&cfg.software_dir) }
    }

    pub fn downloads(&self) -> PathBuf {
        self.dir.join("downloads")
    }

    fn backups(&self) -> PathBuf {
        self.dir.join("backups")
    }

    pub fn pending_path(&self) -> PathBuf {
        self.dir.join("pending.json")
    }

    /// The folder must not be one the server or the website reads: the server
    /// would load a stray jar from its own directory, and the website would
    /// publish it.
    pub fn check_location(&self, cfg: &AppConfig) -> Result<(), String> {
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
                return Err(format!(
                    "SOFTWARE_DIR ({}) is inside {what}; it must be somewhere neither the server nor the website reads",
                    self.dir.display()
                ));
            }
        }
        Ok(())
    }

    /// The jar named `sha1`, if one is on hand.
    pub fn find(&self, sha1: &str) -> Option<(PathBuf, Origin)> {
        if !is_sha1(sha1) {
            return None;
        }
        let name = format!("{sha1}.jar");
        [(self.downloads(), Origin::Download), (self.backups(), Origin::Backup)]
            .into_iter()
            .map(|(dir, origin)| (dir.join(&name), origin))
            .find(|(path, _)| fs::symlink_metadata(path).is_ok_and(|m| m.is_file()))
    }

    /// Keep a copy of the jar being replaced.
    pub fn back_up(&self, current: &Path, info: &JarInfo) -> Result<(), String> {
        let dir = self.backups();
        fs::create_dir_all(&dir).map_err(|e| format!("The backup folder can't be created ({e})"))?;
        let path = dir.join(format!("{}.jar", info.sha1));
        if fs::symlink_metadata(&path).is_err() {
            copy_checked(current, &path, &info.sha1, 0o644).map_err(|e| format!("The current jar couldn't be backed up ({e})"))?;
        }
        // Newest backup first, by when it was replaced.
        fs::File::options()
            .write(true)
            .open(&path)
            .and_then(|f| f.set_modified(SystemTime::now()))
            .map_err(|e| format!("The backup couldn't be dated ({e})"))
    }

    /// The jars this server ran before, newest first.
    pub fn backups_list(&self) -> Vec<Backup> {
        let mut out: Vec<(Option<SystemTime>, Backup)> = jars_in(&self.backups())
            .into_iter()
            .filter_map(|path| {
                let info = inspect_cached(&path).ok()?;
                let at = modified(&path);
                Some((at, Backup { info, replaced_at: at.map(rfc3339) }))
            })
            .collect();
        out.sort_by(|a, b| b.0.cmp(&a.0));
        out.into_iter().map(|(_, b)| b).collect()
    }

    /// Drop all but the newest downloads and backups, never one in `keep`.
    pub fn prune(&self, keep: &[&str]) {
        for (dir, limit) in [(self.downloads(), KEEP_DOWNLOADS), (self.backups(), KEEP_BACKUPS)] {
            let mut jars: Vec<(Option<SystemTime>, PathBuf)> =
                jars_in(&dir).into_iter().map(|p| (modified(&p), p)).collect();
            jars.sort_by(|a, b| b.0.cmp(&a.0));
            for (_, path) in jars.into_iter().skip(limit) {
                let stem = path.file_stem().and_then(|s| s.to_str()).unwrap_or("");
                if !keep.contains(&stem) {
                    let _ = fs::remove_file(&path);
                }
            }
            // Partial downloads from a crash.
            if let Ok(entries) = fs::read_dir(&dir) {
                for entry in entries.flatten() {
                    let name = entry.file_name().to_string_lossy().into_owned();
                    let old = modified(&entry.path())
                        .and_then(|m| m.elapsed().ok())
                        .is_some_and(|age| age > Duration::from_secs(3600));
                    if name.starts_with(".incoming-") && old {
                        let _ = fs::remove_file(entry.path());
                    }
                }
            }
        }
    }
}

/// `<sha1>.jar` files directly in `dir`, regular files only.
fn jars_in(dir: &Path) -> Vec<PathBuf> {
    let Ok(entries) = fs::read_dir(dir) else { return Vec::new() };
    entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.extension().is_some_and(|e| e == "jar")
                && p.file_stem().and_then(|s| s.to_str()).is_some_and(is_sha1)
                && fs::symlink_metadata(p).is_ok_and(|m| m.is_file())
        })
        .collect()
}

/// Copy `from` to `to` through a temporary file beside it, check the copy
/// hashes to `sha1`, then rename it into place. `to` is either the old file
/// or the new one, never half of either.
pub fn copy_checked(from: &Path, to: &Path, sha1: &str, mode: u32) -> io::Result<()> {
    let dir = to.parent().ok_or_else(|| io::Error::other("no parent folder"))?;
    let name = to.file_name().and_then(|n| n.to_str()).unwrap_or("jar");
    let tmp = dir.join(format!(".{name}.{}.tmp", uuid::Uuid::new_v4().simple()));
    let result = (|| {
        let mut source = open_regular(from)?;
        let mut options = fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(mode);
        }
        #[cfg(not(unix))]
        let _ = mode;
        let mut target = options.open(&tmp)?;
        io::copy(&mut source, &mut target)?;
        target.flush()?;
        target.sync_all()?;
        drop(target);
        let (copied, _, _) = hash_file(&tmp)?;
        if copied != sha1 {
            return Err(io::Error::other(format!("the copy hashes to {copied}, not {sha1}")));
        }
        fs::rename(&tmp, to)?;
        if let Ok(d) = fs::File::open(dir) {
            let _ = d.sync_all();
        }
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result
}

// ------------------------------------------------------------------ queued for the next restart

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Pending {
    pub sha1: String,
    pub version: String,
    pub loader_version: Option<String>,
    /// Install it even though some mods don't accept its loader version.
    #[serde(default)]
    pub ignore_conflicts: bool,
    pub queued_by: String,
    pub queued_at: DateTime<Utc>,
}

pub fn pending_exists(cfg: &AppConfig) -> bool {
    fs::symlink_metadata(Store::new(cfg).pending_path()).is_ok()
}

pub async fn read_pending(cfg: &AppConfig) -> Result<Option<Pending>, String> {
    match tokio::fs::read(Store::new(cfg).pending_path()).await {
        Ok(bytes) => serde_json::from_slice(&bytes)
            .map(Some)
            .map_err(|e| format!("the queued software update can't be read ({e})")),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(format!("the queued software update can't be read ({e})")),
    }
}

pub async fn write_pending(cfg: &AppConfig, pending: &Pending) -> Result<(), String> {
    let bytes = serde_json::to_vec_pretty(pending).map_err(|e| e.to_string())?;
    let path = Store::new(cfg).pending_path();
    tokio::task::spawn_blocking(move || {
        if let Some(dir) = path.parent() {
            fs::create_dir_all(dir)?;
        }
        crate::season::reset::replace_file(&path, &bytes, 0o644)
    })
    .await
    .map_err(|e| e.to_string())?
    .map_err(|e| format!("the update couldn't be queued ({e})"))
}

pub async fn clear_pending(cfg: &AppConfig) -> io::Result<()> {
    match tokio::fs::remove_file(Store::new(cfg).pending_path()).await {
        Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}

// ------------------------------------------------------------------ the update itself

/// What is checked before anything is touched, both when an update is asked
/// for and again when it runs.
pub struct Ready {
    pub source: PathBuf,
    pub info: JarInfo,
    pub current: Option<JarInfo>,
    pub conflicts: Vec<Conflict>,
}

/// Check the jar named `sha1` can replace the current one. Conflicting mods
/// are returned, not refused: the caller decides.
pub fn prepare(cfg: &AppConfig, sha1: &str) -> Result<Ready, String> {
    let store = Store::new(cfg);
    store.check_location(cfg)?;
    let (source, _) = store.find(sha1).ok_or("That build isn't on this server any more; check it again")?;
    let info = inspect(&source)?;
    if info.sha1 != sha1 {
        return Err("The jar on hand has changed since it was checked; check it again".to_string());
    }
    let (current, _, expected) = current(cfg);
    if let Some(why) = mismatch(&info, &expected) {
        return Err(why);
    }
    if current.as_ref().is_some_and(|c| c.sha1 == info.sha1) {
        return Err(format!("Arclight {} is already what the server runs", info.version));
    }
    let conflicts = match &info.loader_version {
        Some(v) => conflicts(&crate::season::mods::read_mods(Path::new(&cfg.mods_dir), Some(&info.minecraft)), &info.loader, v),
        None => Vec::new(),
    };
    Ok(Ready { source, info, current, conflicts })
}

/// Put the checked jar in place of `software.jar`, keeping the old one.
/// The server must be stopped.
pub fn swap(cfg: &AppConfig, ready: &Ready) -> Result<(), String> {
    let store = Store::new(cfg);
    let target = Path::new(&cfg.software_jar_path);
    if let Some(current) = &ready.current {
        store.back_up(target, current)?;
    } else if fs::symlink_metadata(target).is_ok() {
        // Unreadable as Arclight, but still something: keep it under its hash.
        let (sha1, _, _) = hash_file(target).map_err(|e| format!("The current jar can't be read to back it up ({e})"))?;
        let dir = store.backups();
        fs::create_dir_all(&dir).map_err(|e| format!("The backup folder can't be created ({e})"))?;
        copy_checked(target, &dir.join(format!("{sha1}.unreadable")), &sha1, 0o644)
            .map_err(|e| format!("The current jar couldn't be backed up ({e})"))?;
    }
    copy_checked(&ready.source, target, &ready.info.sha1, 0o644)
        .map_err(|e| format!("The new jar couldn't be put in place ({e}); the old one is still there"))?;
    store.prune(&[ready.info.sha1.as_str()]);
    Ok(())
}

/// What the server does once the new jar is in place.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum After {
    Start,
    LeaveStopped,
    /// Start it only if it was running before.
    AsItWas,
}

#[derive(Debug, Clone, Serialize)]
pub struct Progress {
    pub id: String,
    /// `running`, `done` or `failed`.
    pub state: &'static str,
    /// `check`, `stop`, `install`, `start`, `wait`, then `finished`.
    pub stage: &'static str,
    pub stage_label: String,
    pub from: Option<String>,
    pub to: String,
    pub by: String,
    pub started_at: String,
    pub finished_at: Option<String>,
    pub notes: Vec<String>,
    /// Finished, but something needs a look: the server hasn't answered.
    pub warning: Option<String>,
    pub error: Option<String>,
}

pub type Job = Arc<Mutex<Progress>>;

fn slot() -> &'static Mutex<Option<Job>> {
    static CURRENT: Mutex<Option<Job>> = Mutex::new(None);
    &CURRENT
}

fn locked(job: &Job) -> std::sync::MutexGuard<'_, Progress> {
    job.lock().unwrap_or_else(|e| e.into_inner())
}

/// Whether the software is being updated right now.
pub fn is_running() -> bool {
    slot().lock().unwrap_or_else(|e| e.into_inner()).as_ref().is_some_and(|j| locked(j).state == "running")
}

/// The running update, or the last one to finish.
pub fn current_job() -> Option<Progress> {
    slot().lock().unwrap_or_else(|e| e.into_inner()).as_ref().map(|j| locked(j).clone())
}

/// Claim the single job slot, or `None` if an update is already running.
pub fn begin(to: &str, by: &str) -> Option<Job> {
    let mut slot = slot().lock().unwrap_or_else(|e| e.into_inner());
    if slot.as_ref().is_some_and(|j| locked(j).state == "running") {
        return None;
    }
    let job = Arc::new(Mutex::new(Progress {
        id: uuid::Uuid::new_v4().to_string(),
        state: "running",
        stage: "check",
        stage_label: "Checking the new jar".to_string(),
        from: None,
        to: to.to_string(),
        by: by.to_string(),
        started_at: rfc3339(SystemTime::now()),
        finished_at: None,
        notes: Vec::new(),
        warning: None,
        error: None,
    }));
    *slot = Some(job.clone());
    Some(job)
}

/// End a job that never got going, so the slot is free again.
pub fn abandon(job: &Job, why: String) {
    finish(job, Err(why));
}

fn stage(job: &Job, stage: &'static str, label: impl Into<String>) {
    let mut p = locked(job);
    p.stage = stage;
    p.stage_label = label.into();
}

fn note(job: &Job, text: impl Into<String>) {
    locked(job).notes.push(text.into());
}

fn finish(job: &Job, result: Result<(), String>) {
    let mut p = locked(job);
    p.state = if result.is_ok() { "done" } else { "failed" };
    p.stage = "finished";
    p.stage_label = if result.is_ok() { "Finished".to_string() } else { "Failed".to_string() };
    p.error = result.err();
    p.finished_at = Some(rfc3339(SystemTime::now()));
}

/// Carry out an update. The outcome is written to the job; the returned
/// error, if any, is the same text.
pub async fn run(
    state: actix_web::web::Data<crate::AppState>,
    job: Job,
    sha1: String,
    ignore_conflicts: bool,
    after: After,
) -> Result<(), String> {
    let mut stopped_by_us = false;
    let mut swapped = false;
    let result = run_steps(&state, &job, &sha1, ignore_conflicts, after, &mut stopped_by_us, &mut swapped).await;
    let result = match result {
        Err(e) if stopped_by_us && !swapped => {
            // Nothing changed; the server doesn't stay down because of it.
            stage(&job, "start", "Starting the server again");
            match crate::season::end::power(&state, crate::console::control::PowerAction::Start, crate::season::end::START_TIMEOUT).await {
                Ok(()) => Err(format!("{e} Nothing was changed, and the server was started again.")),
                Err(why) => Err(format!("{e} Starting the server again ALSO failed ({why}); start it from the Console.")),
            }
        }
        other => other,
    };
    if let Err(e) = &result {
        log::error!("software: the update failed: {e}");
    }
    finish(&job, result.clone());
    result
}

async fn run_steps(
    state: &crate::AppState,
    job: &Job,
    sha1: &str,
    ignore_conflicts: bool,
    after: After,
    stopped_by_us: &mut bool,
    swapped: &mut bool,
) -> Result<(), String> {
    use crate::console::control::{self, PowerAction, ServerState};
    use crate::season::end::{power, START_TIMEOUT, STOP_TIMEOUT};

    let cfg = state.config.clone();
    let blocking_cfg = cfg.clone();
    let wanted = sha1.to_string();
    let ready = tokio::task::spawn_blocking(move || prepare(&blocking_cfg, &wanted))
        .await
        .map_err(|e| format!("The check failed ({e})."))?
        .map_err(|e| format!("{e}. Nothing was changed."))?;
    {
        let mut p = locked(job);
        p.from = ready.current.as_ref().map(|c| c.version.clone());
        p.to = ready.info.version.clone();
    }
    if !ready.conflicts.is_empty() {
        let names: Vec<&str> = ready.conflicts.iter().map(|c| c.name.as_str()).collect();
        if !ignore_conflicts {
            return Err(format!(
                "{} don't accept {} {}. Nothing was changed.",
                names.join(", "),
                ready.info.loader,
                ready.info.loader_version.as_deref().unwrap_or("?")
            ));
        }
        note(job, format!("Installed although {} don't accept its {} version", names.join(", "), ready.info.loader));
    }

    let initial = control::status(&cfg.control_dir).await;
    if initial == ServerState::Unknown {
        return Err(
            "Server control isn't reporting the server's state, so it can't be stopped and started safely. Nothing was changed."
                .to_string(),
        );
    }

    if initial == ServerState::Running {
        stage(job, "stop", "Saving the world and stopping the server");
        if state.rcon.is_configured() {
            let _ = state
                .rcon
                .execute(&format!(
                    "say The server is restarting to update its software (Arclight {}). Back in a few minutes!",
                    ready.info.version
                ))
                .await;
            if let Err(e) = state.rcon.execute_within("save-all flush", crate::rcon::SLOW_COMMAND_TIMEOUT).await {
                note(job, format!("The world couldn't be saved before stopping ({}); the shutdown saves it", e.user_message()));
            }
        }
        power(state, PowerAction::Stop, STOP_TIMEOUT)
            .await
            .map_err(|e| format!("The server couldn't be stopped ({e}). Nothing was changed."))?;
        *stopped_by_us = true;
    } else {
        note(job, "The server was already stopped");
    }

    stage(job, "install", format!("Installing Arclight {}", ready.info.version));
    {
        let _guard = LOCK.lock().await;
        let swap_cfg = cfg.clone();
        tokio::task::spawn_blocking(move || swap(&swap_cfg, &ready))
            .await
            .map_err(|e| format!("Installing failed ({e})."))??;
    }
    *swapped = true;
    // Read first: the guard of `locked(job)` in an `if let` would live through
    // the body, and `note` takes the same lock.
    let from = locked(job).from.clone();
    if let Some(from) = from {
        note(job, format!("Arclight {from} was kept as a backup; install it again from Update… to roll back"));
    }

    let start = match after {
        After::Start => true,
        After::LeaveStopped => false,
        After::AsItWas => initial == ServerState::Running,
    };
    if !start {
        note(job, "The server was left stopped; it runs the new version at its next start");
        return Ok(());
    }
    stage(job, "start", "Starting the server");
    power(state, PowerAction::Start, START_TIMEOUT).await.map_err(|e| {
        format!("The new jar is in place, but the server couldn't be started ({e}). Start it from the Console.")
    })?;

    stage(job, "wait", "Waiting for the server to come up (the first start installs the new NeoForge)");
    if !state.rcon.is_configured() {
        note(job, "RCON isn't configured, so whether the server came up isn't checked");
        return Ok(());
    }
    let started = std::time::Instant::now();
    loop {
        tokio::time::sleep(Duration::from_secs(10)).await;
        if state.rcon.execute_within("list", Duration::from_secs(5)).await.is_ok() {
            note(job, format!("The server answered after {} s", started.elapsed().as_secs()));
            return Ok(());
        }
        if started.elapsed() >= START_WAIT {
            locked(job).warning = Some(format!(
                "The new jar is in place and the server was started, but it hasn't answered in {} minutes. \
                 Check the console; if it doesn't come up, roll back from Update….",
                START_WAIT.as_secs() / 60
            ));
            return Ok(());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::season::mods::{DepSide, Dependency, Side};

    fn temp(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("apird-software-{name}-{}", uuid::Uuid::new_v4().simple()));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// A jar shaped like an Arclight build.
    pub(crate) fn arclight_jar(path: &Path, minecraft: &str, version: &str, loader: &str, loader_version: &str) {
        let file = fs::File::create(path).unwrap();
        let mut zip = zip::ZipWriter::new(file);
        let opts = zip::write::SimpleFileOptions::default();
        zip.start_file("META-INF/MANIFEST.MF", opts).unwrap();
        write!(
            zip,
            "Manifest-Version: 1.0\r\nMain-Class: io.izzel.arclight.server.Launcher\r\nImplementation-Title: Arclight\r\n\
             Implementation-Version: arclight-{minecraft}-{version}\r\n\r\n"
        )
        .unwrap();
        zip.start_file("META-INF/installer.json", opts).unwrap();
        write!(
            zip,
            r#"{{"installer":{{"minecraft":"{minecraft}","forge":"52.1.1","neoforge":"{loader_version}","fabricLoader":"0.16.14"}}}}"#
        )
        .unwrap();
        zip.start_file(format!("io/izzel/arclight/boot/{loader}/application/Main.class"), opts).unwrap();
        zip.write_all(b"\xca\xfe\xba\xbe").unwrap();
        zip.start_file("io/izzel/arclight/boot/asm/Thing.class", opts).unwrap();
        zip.write_all(b"\xca\xfe\xba\xbe").unwrap();
        zip.finish().unwrap();
    }

    #[test]
    fn a_build_is_read_from_its_manifest_and_installer() {
        let dir = temp("inspect");
        let jar = dir.join("software.jar");
        arclight_jar(&jar, "1.21.1", "1.0.2-SNAPSHOT-a3e2991", "neoforge", "21.1.264");
        let info = inspect(&jar).unwrap();
        assert_eq!(info.version, "1.0.2-SNAPSHOT-a3e2991");
        assert_eq!(info.minecraft, "1.21.1");
        assert_eq!(info.loader, "neoforge");
        assert_eq!(info.loader_version.as_deref(), Some("21.1.264"));
        assert!(!info.stable());
        let (sha1, sha256, size) = hash_file(&jar).unwrap();
        assert_eq!((info.sha1, info.sha256, info.size), (sha1, sha256, size));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn anything_but_an_arclight_build_is_refused() {
        let dir = temp("refuse");
        let not_zip = dir.join("a.jar");
        fs::write(&not_zip, b"hello").unwrap();
        assert!(inspect(&not_zip).unwrap_err().contains("isn't a jar"));

        let other = dir.join("b.jar");
        let mut zip = zip::ZipWriter::new(fs::File::create(&other).unwrap());
        zip.start_file("META-INF/MANIFEST.MF", zip::write::SimpleFileOptions::default()).unwrap();
        zip.write_all(b"Manifest-Version: 1.0\nImplementation-Title: Paper\n").unwrap();
        zip.finish().unwrap();
        assert!(inspect(&other).unwrap_err().contains("isn't an Arclight build"));

        // Its version must be for the Minecraft version it installs.
        let wrong = dir.join("d.jar");
        let mut zip = zip::ZipWriter::new(fs::File::create(&wrong).unwrap());
        let opts = zip::write::SimpleFileOptions::default();
        zip.start_file("META-INF/MANIFEST.MF", opts).unwrap();
        zip.write_all(b"Implementation-Title: Arclight\nImplementation-Version: arclight-1.20.1-1.0.6\n").unwrap();
        zip.start_file("META-INF/installer.json", opts).unwrap();
        zip.write_all(br#"{"installer":{"minecraft":"1.21.1","neoforge":"21.1.1"}}"#).unwrap();
        zip.start_file("io/izzel/arclight/boot/neoforge/x.class", opts).unwrap();
        zip.finish().unwrap();
        assert!(inspect(&wrong).unwrap_err().contains("isn't for Minecraft 1.21.1"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_loader_is_the_one_boot_folder() {
        let names = ["io/izzel/arclight/boot/neoforge/mod/A.class", "io/izzel/arclight/boot/asm/B.class"];
        assert_eq!(loader_of(names.into_iter()), Ok("neoforge"));
        assert!(loader_of(["io/izzel/arclight/api/X.class"].into_iter()).is_err());
        let two = ["io/izzel/arclight/boot/forge/A.class", "io/izzel/arclight/boot/fabric/B.class"];
        assert!(loader_of(two.into_iter()).is_err());
    }

    #[test]
    fn manifest_values_follow_continuation_lines() {
        let m = "Manifest-Version: 1.0\r\nImplementation-Version: arclight-1.21.1-1.0.2-SNAPSHOT-a3e29\r\n 91\r\nX: y\r\n";
        assert_eq!(manifest_value(m, "Implementation-Version").as_deref(), Some("arclight-1.21.1-1.0.2-SNAPSHOT-a3e2991"));
        assert_eq!(manifest_value(m, "Implementation-Title"), None);
    }

    #[test]
    fn versions_compare_the_way_neoforge_does() {
        use Ordering::*;
        assert_eq!(compare_versions("21.1.9", "21.1.10"), Less);
        assert_eq!(compare_versions("21.1.192", "21.1.152"), Greater);
        assert_eq!(compare_versions("21.1", "21.1.0"), Equal);
        assert_eq!(compare_versions("21.1.0-beta", "21.1.0"), Less);
        assert_eq!(compare_versions("21.1.0-beta", "21.1.0-rc1"), Less);
        assert_eq!(compare_versions("21.1.1-beta", "21.1.0"), Greater);
        assert_eq!(compare_versions("21.2", "21.1.999"), Greater);
    }

    #[test]
    fn ranges_as_mods_write_them() {
        // The pack's own: Create, Mekanism, PriceCore.
        assert_eq!(range_allows("[21.1.152,)", "21.1.192"), Some(true));
        assert_eq!(range_allows("[21.1.152,)", "21.1.117"), Some(false));
        assert_eq!(range_allows("[21.1.133,)", "21.1.264"), Some(true));
        assert_eq!(range_allows("[21.1,)", "21.1.0"), Some(true));
        // Bounds, open and closed.
        assert_eq!(range_allows("[21.1,21.2)", "21.2.0"), Some(false));
        assert_eq!(range_allows("[21.1,21.2]", "21.2"), Some(true));
        assert_eq!(range_allows("(21.1.100,21.1.200)", "21.1.100"), Some(false));
        assert_eq!(range_allows("(,21.1.150]", "21.1.150"), Some(true));
        assert_eq!(range_allows("[21.1.192]", "21.1.192"), Some(true));
        assert_eq!(range_allows("[21.1.192]", "21.1.193"), Some(false));
        // Several, joined.
        assert_eq!(range_allows("[1.0,2.0),[21.1,)", "21.1.5"), Some(true));
        assert_eq!(range_allows("[1.0,2.0),[22,)", "21.1.5"), Some(false));
        // Anything goes.
        assert_eq!(range_allows("*", "21.1.5"), Some(true));
        assert_eq!(range_allows("", "21.1.5"), Some(true));
        assert_eq!(range_allows("21.1.77", "21.1.5"), Some(true));
        // Unreadable: no verdict, so nothing is refused on a guess.
        assert_eq!(range_allows("[21.1", "21.1.5"), None);
        assert_eq!(range_allows("[1,2,3]", "21.1.5"), None);
    }

    fn a_mod(file: &str, deps: Vec<Dependency>) -> ModInfo {
        ModInfo {
            name: file.trim_end_matches(".jar").to_string(),
            version: "1".into(),
            file: file.into(),
            size: 1,
            ids: vec![file.into()],
            side: Side::Required,
            side_reason: "",
            deps,
        }
    }

    fn dep(id: &str, required: bool, range: Option<&str>) -> Dependency {
        Dependency { id: id.into(), required, side: DepSide::Both, version_range: range.map(str::to_string) }
    }

    #[test]
    fn mods_that_wouldnt_load_on_a_build_are_named() {
        let mods = vec![
            a_mod("create.jar", vec![dep("neoforge", true, Some("[21.1.152,)"))]),
            a_mod("mekanism.jar", vec![dep("neoforge", true, Some("[21.1.133,)"))]),
            a_mod("optional.jar", vec![dep("neoforge", false, Some("[99,)"))]),
            a_mod("odd.jar", vec![dep("neoforge", true, Some("[garbage"))]),
            a_mod("jei.jar", vec![dep("minecraft", true, Some("[1.22,)"))]),
        ];
        // Rolling back to Arclight 1.0.0 (NeoForge 21.1.117) would break Create.
        let found = conflicts(&mods, "neoforge", "21.1.117");
        assert_eq!(found.len(), 2);
        assert_eq!((found[0].file.as_str(), found[0].needs.as_str()), ("create.jar", "[21.1.152,)"));
        assert_eq!(found[1].file, "mekanism.jar");
        assert!(conflicts(&mods, "neoforge", "21.1.192").is_empty());
        assert!(conflicts(&mods, "fabric", "0.1").is_empty(), "fabric mods don't use mods.toml");
    }

    #[test]
    fn listings_keep_only_builds_named_by_their_hash() {
        let json = br#"{"files":[
            {"name":"1.0.2-SNAPSHOT-a3e2991","last-modified":"2026-10-24T23:17:42.493Z","type":"object",
             "permlink":"https://files.hypertention.cn/v1/objects/5870606283b628e59c8ac27184a13a16aa4cee90"},
            {"name":"1.0.1-8ec9529","last-modified":"2025-07-16T16:26:52.915Z","type":"object",
             "permlink":"https://files.hypertention.cn/v1/objects/936be3371821964f06f43264e9256e2bbb5bccf0"},
            {"name":"latest","type":"link","permlink":"https://x/v1/objects/936be3371821964f06f43264e9256e2bbb5bccf0"},
            {"name":"../evil","type":"object","permlink":"https://x/v1/objects/936be3371821964f06f43264e9256e2bbb5bccf0"},
            {"name":"no-hash","type":"object","permlink":"https://x/v1/objects/latest"}
        ]}"#;
        let snapshots = parse_listing(json, false).unwrap();
        assert_eq!(snapshots.iter().map(|b| b.name.as_str()).collect::<Vec<_>>(), ["1.0.2-SNAPSHOT-a3e2991", "1.0.1-8ec9529"]);
        let stable = parse_listing(
            br#"{"files":[{"name":"1.0.1-8ec9529","last-modified":"2025-07-16T16:26:53.189Z","type":"object",
                "permlink":"https://files.hypertention.cn/v1/objects/936be3371821964f06f43264e9256e2bbb5bccf0"}]}"#,
            true,
        )
        .unwrap();
        let all = merge(stable, snapshots);
        assert_eq!(all.len(), 2, "a stable release is listed once");
        assert_eq!(all[0].name, "1.0.2-SNAPSHOT-a3e2991", "newest first");
        assert!(!all[0].stable);
        assert!(all[1].stable);
        assert!(parse_listing(b"not json", true).is_err());
    }

    #[test]
    fn urls_are_built_from_checked_parts() {
        assert_eq!(
            listing_url("https://files.hypoglycemia.icu/", "1.21.1", "neoforge", false),
            "https://files.hypoglycemia.icu/v1/files/arclight/minecraft/1.21.1/loaders/neoforge/versions-snapshot"
        );
        assert_eq!(
            object_url("https://files.hypoglycemia.icu", "936be3371821964f06f43264e9256e2bbb5bccf0"),
            "https://files.hypoglycemia.icu/v1/objects/936be3371821964f06f43264e9256e2bbb5bccf0"
        );
        assert!(!valid_token("1.21.1/../x"));
        assert!(!is_sha1("936BE3371821964F06F43264E9256E2BBB5BCCF0"));
    }

    #[test]
    fn a_checked_copy_replaces_the_target_whole_or_not_at_all() {
        let dir = temp("copy");
        let (from, to) = (dir.join("new.jar"), dir.join("software.jar"));
        fs::write(&from, b"new").unwrap();
        fs::write(&to, b"old").unwrap();
        let (sha1, _, _) = hash_file(&from).unwrap();
        assert!(copy_checked(&from, &to, "0000000000000000000000000000000000000000", 0o644).is_err());
        assert_eq!(fs::read(&to).unwrap(), b"old", "a copy that doesn't match leaves the target alone");
        copy_checked(&from, &to, &sha1, 0o644).unwrap();
        assert_eq!(fs::read(&to).unwrap(), b"new");
        let leftovers: Vec<_> = fs::read_dir(&dir).unwrap().flatten().filter(|e| e.file_name().to_string_lossy().ends_with(".tmp")).collect();
        assert!(leftovers.is_empty());
        let _ = fs::remove_dir_all(&dir);
    }
}
