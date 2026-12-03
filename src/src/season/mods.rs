//! What mods a season runs: names, shortened versions, mod ids, and who needs
//! each one, read from the jars. Plugin jars are read here too.
//!
//! Each jar's own metadata is preferred -- NeoForge/Forge `mods.toml`, Fabric
//! `fabric.mod.json`, then the manifest -- because file names are inconsistent
//! (`mekanism-1.21.1-10.7.7.64.jar`, `sodium-neoforge-0.6.0+mc1.21.1.jar`).
//! The file name is the fallback.
//!
//! ## Who needs a mod
//!
//! Players joining the server need every mod the server runs, except those
//! that only run on servers. The jar says which it is, if its author said so
//! ([`detect_side`]):
//!
//! * NeoForge's `displayTest` -- `IGNORE_SERVER_VERSION` is a server-only mod,
//!   `IGNORE_ALL_VERSION` one either side can do without;
//! * Forge's `clientSideOnly = true`, a mod for clients only;
//! * a jar whose required `minecraft` / `neoforge` dependencies all say
//!   `side = "SERVER"` only ever loads on a server;
//! * Fabric's `environment`.
//!
//! Anything else is needed, which is the safe way to be wrong: a player
//! downloads a jar they didn't need rather than failing to join. Staff can
//! correct any of it (`season::client_mods`).

use std::collections::HashMap;
use std::fs::{self, File};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::UNIX_EPOCH;

use serde::{Deserialize, Serialize};

use super::archive::ModEntry;

/// Largest metadata file read out of a jar.
const MAX_METADATA: u64 = 256 * 1024;

/// Who a mod is for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Side {
    /// Players need it to join: listed on the download page.
    Required,
    /// Clients may have it, but can join without it. Not listed.
    Optional,
    /// Only the server runs it. Not listed.
    Server,
}

impl Side {
    pub fn parse(s: &str) -> Option<Side> {
        match s {
            "required" => Some(Side::Required),
            "optional" => Some(Side::Optional),
            "server" => Some(Side::Server),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Side::Required => "required",
            Side::Optional => "optional",
            Side::Server => "server",
        }
    }
}

/// Where a dependency has to be present, as `mods.toml` puts it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DepSide {
    Both,
    Client,
    Server,
}

/// One `[[dependencies.<mod>]]` entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Dependency {
    pub id: String,
    /// `type = "required"` (NeoForge's default when there is no `type`), or
    /// the older `mandatory = true`.
    pub required: bool,
    pub side: DepSide,
    /// `versionRange`, as written: a Maven range such as `[21.1.152,)`.
    pub version_range: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ModInfo {
    pub name: String,
    /// Shortened, see [`short_version`].
    pub version: String,
    /// The jar, as it is in `mods/`.
    pub file: String,
    pub size: u64,
    /// The mod ids the jar declares; the first is its own.
    pub ids: Vec<String>,
    /// Who needs it, going by the jar alone. Staff overrides and other mods'
    /// dependencies are applied on top, in `season::client_mods`.
    pub side: Side,
    /// Why, in a few words, for the panel.
    pub side_reason: &'static str,
    #[serde(skip)]
    pub deps: Vec<Dependency>,
}

impl ModInfo {
    /// What staff overrides are filed under: the mod id, which survives a new
    /// version of the jar, or the file name for a jar without one.
    pub fn key(&self) -> String {
        match self.ids.first() {
            Some(id) => id.clone(),
            None => format!("file:{}", self.file),
        }
    }
}

impl From<&ModInfo> for ModEntry {
    fn from(m: &ModInfo) -> Self {
        ModEntry { name: m.name.clone(), version: m.version.clone() }
    }
}

/// What a jar's metadata says, mod or plugin.
#[derive(Debug, Clone, Default)]
pub struct JarMeta {
    pub name: Option<String>,
    /// As written; not shortened.
    pub version: Option<String>,
    pub ids: Vec<String>,
    pub deps: Vec<Dependency>,
    /// `displayTest` of the first `[[mods]]` entry.
    pub display_test: Option<String>,
    pub client_side_only: bool,
    /// Fabric's `environment`.
    pub environment: Option<String>,
    /// Its metadata is Fabric's, not NeoForge's.
    pub fabric: bool,
    /// Carries mod-loader metadata: a `mods.toml`, a `fabric.mod.json`, or a
    /// manifest naming an `FMLModType` (a library the loader picks up).
    pub is_mod: bool,
    /// `plugin.yml` or `paper-plugin.yml`.
    pub plugin: Option<PluginMeta>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct PluginMeta {
    pub name: Option<String>,
    pub version: Option<String>,
    pub main: Option<String>,
}

/// Open `path` as a jar and read its metadata. Fails only if it is not a
/// readable zip; a zip with no metadata at all is an empty [`JarMeta`].
pub fn inspect_jar(path: &Path) -> Result<JarMeta, String> {
    let file = File::open(path).map_err(|e| format!("can't be opened ({e})"))?;
    let mut jar = zip::ZipArchive::new(file).map_err(|e| format!("isn't a valid jar ({e})"))?;
    let mut read = |name: &str| -> Option<String> {
        let entry = jar.by_name(name).ok()?;
        let mut text = String::new();
        entry.take(MAX_METADATA).read_to_string(&mut text).ok()?;
        Some(text)
    };

    let mut meta = JarMeta::default();
    let manifest = read("META-INF/MANIFEST.MF");
    let manifest_version = manifest.as_deref().and_then(|m| manifest_value(m, "Implementation-Version"));

    if let Some(text) = read("META-INF/neoforge.mods.toml").or_else(|| read("META-INF/mods.toml")) {
        let toml = parse_mods_toml(&text);
        meta.is_mod = true;
        meta.name = toml.display_name.or_else(|| toml.ids.first().cloned());
        meta.version = match toml.version {
            Some(v) if v.contains("${") => manifest_version.clone(),
            other => other,
        };
        meta.ids = toml.ids;
        meta.deps = toml.deps;
        meta.display_test = toml.display_test;
        meta.client_side_only = toml.client_side_only;
    } else if let Some(text) = read("fabric.mod.json") {
        if let Ok(json) = serde_json::from_str::<serde_json::Value>(&text) {
            let field = |k: &str| json.get(k).and_then(|v| v.as_str()).map(str::to_string);
            meta.is_mod = true;
            meta.fabric = true;
            meta.name = field("name").or_else(|| field("id"));
            meta.version = field("version");
            meta.ids = field("id").into_iter().collect();
            meta.environment = field("environment");
        }
    } else if let Some(m) = manifest.as_deref() {
        meta.is_mod = manifest_value(m, "FMLModType").is_some();
        meta.name = manifest_value(m, "Implementation-Title");
        meta.version = manifest_version.clone();
    }

    if let Some(yml) = read("plugin.yml").or_else(|| read("paper-plugin.yml")) {
        meta.plugin = Some(PluginMeta {
            name: yaml_value(&yml, "name"),
            version: yaml_value(&yml, "version"),
            main: yaml_value(&yml, "main"),
        });
    }
    Ok(meta)
}

/// Who needs a mod, going by its metadata alone, and why.
pub fn detect_side(meta: &JarMeta) -> (Side, &'static str) {
    if !meta.is_mod {
        return (Side::Required, "No mod metadata; listed to be safe");
    }
    match meta.environment.as_deref() {
        Some("server") => return (Side::Server, "Server only (fabric.mod.json)"),
        Some("client") => return (Side::Optional, "Client only (fabric.mod.json)"),
        _ => {}
    }
    if meta.client_side_only {
        return (Side::Optional, "Client only (clientSideOnly)");
    }
    let loader_deps: Vec<&Dependency> = meta
        .deps
        .iter()
        .filter(|d| d.required && matches!(d.id.as_str(), "minecraft" | "neoforge" | "forge"))
        .collect();
    let server_loaded = !loader_deps.is_empty() && loader_deps.iter().all(|d| d.side == DepSide::Server);
    match meta.display_test.as_deref().map(str::to_ascii_uppercase).as_deref() {
        Some("IGNORE_SERVER_VERSION") => return (Side::Server, "Server only (displayTest)"),
        Some("IGNORE_ALL_VERSION") if server_loaded => {
            return (Side::Server, "Server only (displayTest, server-side dependencies)")
        }
        Some("IGNORE_ALL_VERSION") => return (Side::Optional, "Clients can join without it (displayTest)"),
        _ => {}
    }
    if server_loaded {
        return (Side::Server, "Server only (its dependencies are server-side)");
    }
    (Side::Required, "Players need it to join")
}

/// Every `*.jar` directly in `dir` that is a regular file, read and sorted
/// by name. Disabled jars (`.jar.disabled`, `.bak`) are not running, so they
/// are not listed.
pub fn read_mods(dir: &Path, minecraft: Option<&str>) -> Vec<ModInfo> {
    let mut mods: Vec<ModInfo> = jar_files(dir)
        .into_iter()
        .map(|(file, size, _)| {
            let stem = &file[..file.len() - 4];
            let (fallback_name, fallback_version) = from_file_name(stem);
            let meta = inspect_jar(&dir.join(&file)).unwrap_or_default();
            let raw = meta.version.clone().filter(|v| !v.contains("${"));
            let version = raw.as_deref().unwrap_or(&fallback_version);
            let (side, side_reason) = detect_side(&meta);
            ModInfo {
                name: meta.name.clone().filter(|n| !n.trim().is_empty()).unwrap_or(fallback_name),
                version: short_version(version, minecraft),
                file,
                size,
                ids: meta.ids,
                side,
                side_reason,
                deps: meta.deps,
            }
        })
        .collect();
    mods.sort_by_key(|m| m.name.to_lowercase());
    mods
}

/// [`read_mods`], remembered until a jar in `dir` is added, removed or
/// changed. Reading every jar takes a while, and the public download page
/// asks on every visit.
pub fn read_mods_cached(dir: &Path, minecraft: Option<&str>) -> Vec<ModInfo> {
    // One entry per folder: the server's mods and the client-only ones are
    // both read on every visit to the download page.
    static CACHE: Mutex<Vec<(PathBuf, String, Vec<ModInfo>)>> = Mutex::new(Vec::new());
    let key = format!("{}|{}", minecraft.unwrap_or(""), fingerprint(dir));
    if let Some((_, _, mods)) = CACHE.lock().unwrap_or_else(|e| e.into_inner()).iter().find(|(d, k, _)| d == dir && *k == key) {
        return mods.clone();
    }
    let mods = read_mods(dir, minecraft);
    let mut cache = CACHE.lock().unwrap_or_else(|e| e.into_inner());
    cache.retain(|(d, _, _)| d != dir);
    cache.push((dir.to_path_buf(), key, mods.clone()));
    if cache.len() > 8 {
        cache.remove(0);
    }
    mods
}

/// The jars in `dir` -- `(file, size, modified)` -- regular files only, never
/// through a symlink.
pub fn jar_files(dir: &Path) -> Vec<(String, u64, u128)> {
    let Ok(entries) = fs::read_dir(dir) else { return Vec::new() };
    let mut out: Vec<(String, u64, u128)> = entries
        .flatten()
        .filter_map(|e| {
            let meta = fs::symlink_metadata(e.path()).ok()?;
            if !meta.is_file() {
                return None;
            }
            let file = e.file_name().to_str()?.to_string();
            if !file.to_ascii_lowercase().ends_with(".jar") {
                return None;
            }
            let modified = meta
                .modified()
                .ok()
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map_or(0, |d| d.as_nanos());
            Some((file, meta.len(), modified))
        })
        .collect();
    out.sort();
    out
}

/// Changes whenever a jar in `dir` is added, removed, resized or rewritten.
pub fn fingerprint(dir: &Path) -> String {
    jar_files(dir)
        .iter()
        .map(|(f, s, m)| format!("{f}:{s}:{m}"))
        .collect::<Vec<_>>()
        .join("/")
}

/// The plugins in `dir`, by jar: `(file, size, metadata)`, sorted by file.
pub fn read_plugins(dir: &Path) -> Vec<(String, u64, PluginMeta)> {
    jar_files(dir)
        .into_iter()
        .map(|(file, size, _)| {
            let plugin = inspect_jar(&dir.join(&file)).ok().and_then(|m| m.plugin).unwrap_or_default();
            (file, size, plugin)
        })
        .collect()
}

/// A `[[dependencies.*]]` entry as read, before defaults: `(modId, type,
/// mandatory, side)`.
/// `modId`, `type`, `mandatory`, `side`, `versionRange`.
type RawDep = (Option<String>, Option<String>, Option<bool>, Option<String>, Option<String>);

fn manifest_value(manifest: &str, key: &str) -> Option<String> {
    manifest.lines().find_map(|line| {
        let (k, v) = line.split_once(':')?;
        (k.trim() == key).then(|| v.trim().to_string()).filter(|v| !v.is_empty())
    })
}

/// A top-level `key: value` of a YAML file, unquoted. Enough for the three
/// one-line fields of a `plugin.yml` this needs.
fn yaml_value(yml: &str, key: &str) -> Option<String> {
    yml.lines().find_map(|line| {
        if line.starts_with([' ', '\t', '#', '-']) {
            return None;
        }
        let (k, v) = line.split_once(':')?;
        if k.trim() != key {
            return None;
        }
        let v = v.trim();
        let v = match v.chars().next() {
            Some(q @ ('"' | '\'')) => v[1..].split(q).next().unwrap_or(""),
            _ => v.split(" #").next().unwrap_or(v).trim(),
        };
        (!v.is_empty()).then(|| v.chars().take(200).collect())
    })
}

/// What [`parse_mods_toml`] finds.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct ModsToml {
    /// `modId` of every `[[mods]]` entry, in order.
    pub ids: Vec<String>,
    /// `displayName`, `version` and `displayTest` of the first entry.
    pub display_name: Option<String>,
    pub version: Option<String>,
    pub display_test: Option<String>,
    /// Top-level `clientSideOnly = true`.
    pub client_side_only: bool,
    pub deps: Vec<Dependency>,
}

/// Read what this module needs out of a `mods.toml`: a line-by-line reader for
/// the one-line `key = value` pairs these files are made of, not a full TOML
/// parser. Multi-line strings (descriptions) are skipped over.
pub fn parse_mods_toml(text: &str) -> ModsToml {
    enum Section {
        Top,
        Mod(usize),
        Dep,
        Other,
    }
    let mut out = ModsToml::default();
    let mut section = Section::Top;
    let mut mods_seen = 0;
    let mut dep: Option<RawDep> = None;
    let mut in_multiline: Option<&str> = None;

    let finish_dep = |dep: &mut Option<RawDep>,
                          out: &mut ModsToml| {
        if let Some((Some(id), kind, mandatory, side, version_range)) = dep.take() {
            let required = match kind.as_deref().map(str::to_ascii_lowercase).as_deref() {
                Some("required") => true,
                Some(_) => false,
                // NeoForge's default; Forge's `mandatory` predates `type`.
                None => mandatory.unwrap_or(true),
            };
            let side = match side.as_deref().map(str::to_ascii_uppercase).as_deref() {
                Some("CLIENT") => DepSide::Client,
                Some("SERVER") => DepSide::Server,
                _ => DepSide::Both,
            };
            out.deps.push(Dependency { id, required, side, version_range });
        }
    };

    for raw in text.lines() {
        let line = raw.trim();
        if let Some(close) = in_multiline {
            if line.contains(close) {
                in_multiline = None;
            }
            continue;
        }
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if line.starts_with('[') {
            finish_dep(&mut dep, &mut out);
            let header = line.trim_start_matches('[').split(']').next().unwrap_or("").trim();
            section = if header == "mods" && line.starts_with("[[") {
                mods_seen += 1;
                Section::Mod(mods_seen - 1)
            } else if header.starts_with("dependencies") && line.starts_with("[[") {
                dep = Some((None, None, None, None, None));
                Section::Dep
            } else {
                Section::Other
            };
            continue;
        }
        let Some((key, value)) = line.split_once('=') else { continue };
        let (key, value) = (key.trim(), value.trim());
        for close in ["\"\"\"", "'''"] {
            if value.starts_with(close) && !value[3..].contains(close) {
                in_multiline = Some(close);
            }
        }
        if in_multiline.is_some() {
            continue;
        }
        let string = toml_string(value);
        let boolean = match value.split('#').next().unwrap_or("").trim() {
            "true" => Some(true),
            "false" => Some(false),
            _ => None,
        };
        match section {
            Section::Top if key == "clientSideOnly" => out.client_side_only = boolean == Some(true),
            Section::Mod(index) => match key {
                "modId" => {
                    if let Some(id) = string {
                        out.ids.push(id);
                    }
                }
                "displayName" if index == 0 => out.display_name = string,
                "version" if index == 0 => out.version = string,
                "displayTest" if index == 0 => out.display_test = string,
                _ => {}
            },
            Section::Dep => {
                if let Some(d) = dep.as_mut() {
                    match key {
                        "modId" => d.0 = string,
                        "type" => d.1 = string,
                        "mandatory" => d.2 = boolean,
                        "side" => d.3 = string,
                        "versionRange" => d.4 = string,
                        _ => {}
                    }
                }
            }
            _ => {}
        }
    }
    finish_dep(&mut dep, &mut out);
    out
}

/// A one-line TOML string value; multi-line ones are not names or versions.
fn toml_string(value: &str) -> Option<String> {
    let quote = value.chars().next().filter(|c| *c == '"' || *c == '\'')?;
    if value.starts_with("\"\"\"") || value.starts_with("'''") {
        return None;
    }
    let rest = &value[1..];
    let end = rest.find(quote)?;
    Some(rest[..end].to_string())
}

/// `mekanism-1.21.1-10.7.7.64` to (`mekanism`, `1.21.1-10.7.7.64`): the name
/// is everything before the first part that starts with a digit.
fn from_file_name(stem: &str) -> (String, String) {
    let parts: Vec<&str> = stem.split(['-', '_']).collect();
    let at = parts
        .iter()
        .position(|p| p.chars().next().is_some_and(|c| c.is_ascii_digit()) || p.starts_with("mc1"))
        .unwrap_or(parts.len());
    let name = parts[..at.max(1)].join("-");
    (name, parts[at.min(parts.len())..].join("-"))
}

/// Words in version strings that say what a jar is built for, not which
/// version of the mod it is.
const LOADERS: &[&str] = &["neoforge", "forge", "fabric", "quilt", "universal", "all", "mc"];

/// Shorten a mod version to at most `major.minor.patch` of the mod itself.
///
/// Drops what is not the mod's version -- the Minecraft version
/// (`1.21.1-…`, `mc1.21.1`), loader names, build metadata after `+` -- and
/// keeps the first three numeric parts of what is left:
/// `1.21.1-10.7.7.64` is `10.7.7`, `0.6.0+mc1.21.1` is `0.6.0`. A version
/// that is only the Minecraft version is kept as such; one with no numbers
/// at all is kept as written.
pub fn short_version(raw: &str, minecraft: Option<&str>) -> String {
    let trimmed = raw.trim();
    let base = trimmed.split('+').next().unwrap_or(trimmed);
    let tokens: Vec<&str> = base.split(['-', '_', ' ']).filter(|t| !t.is_empty()).collect();

    let is_minecraft = |token: &str| {
        let t = token.strip_prefix("mc").or_else(|| token.strip_prefix("MC")).unwrap_or(token);
        match minecraft {
            Some(mc) => t == mc || mc.starts_with(&format!("{t}.")) && t.matches('.').count() >= 1,
            None => token.starts_with("mc1") || token.starts_with("MC1"),
        }
    };
    let numeric = |t: &str| t.trim_start_matches(['v', 'V']).chars().next().is_some_and(|c| c.is_ascii_digit());

    let chosen = tokens
        .iter()
        .find(|t| numeric(t) && !is_minecraft(t) && !LOADERS.contains(&t.to_ascii_lowercase().as_str()))
        .or_else(|| tokens.iter().find(|t| numeric(t)));

    let Some(token) = chosen else {
        let kept: String = trimmed.chars().take(40).collect();
        return if kept.is_empty() { "unknown".to_string() } else { kept };
    };
    let token = token.trim_start_matches(['v', 'V']);
    let parts: Vec<&str> = token
        .split('.')
        .map(|p| p.split(|c: char| !c.is_ascii_digit()).next().unwrap_or(""))
        .take_while(|p| !p.is_empty())
        .take(3)
        .collect();
    if parts.is_empty() {
        token.chars().take(40).collect()
    } else {
        parts.join(".")
    }
}

/// The NeoForge version the server runs, from the installer's
/// `libraries/net/neoforged/neoforge/<version>` folders: the highest one.
pub fn neoforge_version(server_dir: &Path) -> Option<String> {
    let dir = server_dir.join("libraries/net/neoforged/neoforge");
    let mut versions: Vec<String> = fs::read_dir(dir)
        .ok()?
        .flatten()
        .filter(|e| fs::symlink_metadata(e.path()).is_ok_and(|m| m.is_dir()))
        .filter_map(|e| e.file_name().to_str().map(str::to_string))
        .filter(|v| v.len() <= 40 && v.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '+')))
        .filter(|v| v.starts_with(|c: char| c.is_ascii_digit()))
        .collect();
    let key = |v: &str| -> Vec<u64> {
        v.split(['.', '-', '+']).map(|p| p.parse().unwrap_or(0)).collect()
    };
    versions.sort_by_key(|v| key(v));
    versions.pop()
}

/// Mod ids to the jar that provides them, for following dependencies.
pub fn providers(mods: &[ModInfo]) -> HashMap<&str, usize> {
    let mut out = HashMap::new();
    for (i, m) in mods.iter().enumerate() {
        for id in &m.ids {
            out.entry(id.as_str()).or_insert(i);
        }
    }
    out
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn versions_are_shortened_to_the_mods_own() {
        let mc = Some("1.21.1");
        for (raw, want) in [
            ("1.21.1-10.7.7.64", "10.7.7"),
            ("21.1.90", "21.1.90"),
            ("mc1.21.1-0.6.0-neoforge", "0.6.0"),
            ("0.6.0+mc1.21.1", "0.6.0"),
            ("v2.0.1-beta.3", "2.0.1"),
            ("neoforge-1.21.1-3.4.5", "3.4.5"),
            ("1.21-2.3", "2.3"),
            ("4.0.0-beta1", "4.0.0"),
            ("12.4", "12.4"),
            ("1.21.1", "1.21.1"),
            ("release", "release"),
            ("", "unknown"),
            ("1.2.3rc1", "1.2.3"),
        ] {
            assert_eq!(short_version(raw, mc), want, "{raw}");
        }
        assert_eq!(short_version("mc1.20.1-5.0", None), "5.0");
    }

    #[test]
    fn file_names_split_into_name_and_version() {
        assert_eq!(from_file_name("mekanism-1.21.1-10.7.7.64"), ("mekanism".into(), "1.21.1-10.7.7.64".into()));
        assert_eq!(from_file_name("sodium-neoforge-0.6.0+mc1.21.1"), ("sodium-neoforge".into(), "0.6.0+mc1.21.1".into()));
        assert_eq!(from_file_name("jei_1.21.1-neoforge-19.21"), ("jei".into(), "1.21.1-neoforge-19.21".into()));
        assert_eq!(from_file_name("noversion"), ("noversion".into(), "".into()));
    }

    #[test]
    fn toml_reads_every_mod_id_the_first_mods_details_and_the_dependencies() {
        let toml = r#"
modLoader="javafml"
clientSideOnly = true # a comment
[[mods]]
modId="mekanism" # comment
displayName='Mekanism'
version="${file.jarVersion}"
displayTest="IGNORE_SERVER_VERSION"
description='''
modId="not-a-mod"
[[mods]]
'''
[[dependencies.mekanism]]
    modId="neoforge"
    type="required"
    versionRange="[21.1.152,)"
    side="SERVER"
[[dependencies."mekanism"]]
modId="jei"
mandatory=false
[[mods]]
modId="other"
displayName="Not the first"
[[dependencies.other]]
modId="flywheel"
mandatory=true
side="CLIENT"
"#;
        let got = parse_mods_toml(toml);
        assert_eq!(got.ids, ["mekanism", "other"]);
        assert_eq!(got.display_name.as_deref(), Some("Mekanism"));
        assert_eq!(got.version.as_deref(), Some("${file.jarVersion}"));
        assert_eq!(got.display_test.as_deref(), Some("IGNORE_SERVER_VERSION"));
        assert!(got.client_side_only);
        assert_eq!(
            got.deps,
            [
                Dependency {
                    id: "neoforge".into(),
                    required: true,
                    side: DepSide::Server,
                    version_range: Some("[21.1.152,)".into())
                },
                Dependency { id: "jei".into(), required: false, side: DepSide::Both, version_range: None },
                Dependency { id: "flywheel".into(), required: true, side: DepSide::Client, version_range: None },
            ]
        );
    }

    fn meta_from(toml: &str) -> JarMeta {
        let t = parse_mods_toml(toml);
        JarMeta {
            ids: t.ids,
            deps: t.deps,
            display_test: t.display_test,
            client_side_only: t.client_side_only,
            is_mod: true,
            ..JarMeta::default()
        }
    }

    /// The real metadata of jars in this server's pack.
    #[test]
    fn the_side_comes_from_the_jars_metadata() {
        // Create: required deps on both sides, a client-only one (flywheel).
        let create = meta_from(
            "[[mods]]\nmodId=\"create\"\n[[dependencies.\"create\"]]\nmodId=\"neoforge\"\ntype=\"required\"\nside=\"BOTH\"\n\
             [[dependencies.\"create\"]]\nmodId=\"flywheel\"\ntype=\"required\"\nside=\"CLIENT\"\n",
        );
        assert_eq!(detect_side(&create).0, Side::Required);
        // PriceCore, the shop's extractor: IGNORE_ALL_VERSION, and it only
        // loads where the loader is on the server side.
        let pricecore = meta_from(
            "[[mods]]\nmodId=\"pricecore\"\ndisplayTest=\"IGNORE_ALL_VERSION\"\n[[dependencies.pricecore]]\nmodId=\"neoforge\"\n\
             type=\"required\"\nside=\"SERVER\"\n[[dependencies.pricecore]]\nmodId=\"minecraft\"\ntype=\"required\"\nside=\"SERVER\"\n",
        );
        assert_eq!(detect_side(&pricecore).0, Side::Server);
        let no_component = meta_from("[[mods]]\nmodId=\"x\"\ndisplayTest=\"IGNORE_ALL_VERSION\"\n");
        assert_eq!(detect_side(&no_component).0, Side::Optional);
        assert_eq!(detect_side(&meta_from("[[mods]]\nmodId=\"x\"\ndisplayTest=\"IGNORE_SERVER_VERSION\"\n")).0, Side::Server);
        assert_eq!(detect_side(&meta_from("clientSideOnly=true\n[[mods]]\nmodId=\"x\"\n")).0, Side::Optional);
        // Only one of two loader dependencies on the server: not enough.
        let mixed = meta_from(
            "[[mods]]\nmodId=\"x\"\n[[dependencies.x]]\nmodId=\"neoforge\"\ntype=\"required\"\nside=\"SERVER\"\n\
             [[dependencies.x]]\nmodId=\"minecraft\"\ntype=\"required\"\nside=\"BOTH\"\n",
        );
        assert_eq!(detect_side(&mixed).0, Side::Required);
        let fabric = |env: &str| JarMeta { is_mod: true, environment: Some(env.into()), ..JarMeta::default() };
        assert_eq!(detect_side(&fabric("server")).0, Side::Server);
        assert_eq!(detect_side(&fabric("client")).0, Side::Optional);
        assert_eq!(detect_side(&fabric("*")).0, Side::Required);
        assert_eq!(detect_side(&JarMeta::default()).0, Side::Required, "no metadata: listed to be safe");
    }

    #[test]
    fn plugin_yml_fields_are_read_plainly() {
        let yml = "# comment\nname: \"Essentials\"\nversion: 2.22.0 # trailing\nmain: com.earth2me.essentials.Essentials\n\
                   commands:\n  name: nested\n";
        assert_eq!(yaml_value(yml, "name").as_deref(), Some("Essentials"));
        assert_eq!(yaml_value(yml, "version").as_deref(), Some("2.22.0"));
        assert_eq!(yaml_value(yml, "main").as_deref(), Some("com.earth2me.essentials.Essentials"));
        assert_eq!(yaml_value(yml, "commands"), None, "a key with no value");
        assert_eq!(yaml_value("x: 'a'\n", "missing"), None);
    }

    pub(crate) fn jar(dir: &Path, name: &str, entries: &[(&str, &str)]) {
        let mut zip = zip::ZipWriter::new(File::create(dir.join(name)).unwrap());
        for (path, body) in entries {
            zip.start_file::<_, ()>(*path, zip::write::SimpleFileOptions::default()).unwrap();
            zip.write_all(body.as_bytes()).unwrap();
        }
        zip.finish().unwrap();
    }

    #[test]
    fn reads_neoforge_fabric_manifest_and_falls_back_to_the_name() {
        let dir = std::env::temp_dir().join(format!("apird-mods-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        jar(&dir, "mekanism-1.21.1-10.7.7.64.jar", &[
            ("META-INF/neoforge.mods.toml", "[[mods]]\nmodId=\"mekanism\"\ndisplayName=\"Mekanism\"\nversion=\"${file.jarVersion}\"\n"),
            ("META-INF/MANIFEST.MF", "Manifest-Version: 1.0\nImplementation-Version: 1.21.1-10.7.7.64\n"),
        ]);
        jar(&dir, "sodium.jar", &[("fabric.mod.json", r#"{"id":"sodium","name":"Sodium","version":"0.6.0+mc1.21.1","environment":"client"}"#)]);
        jar(&dir, "plain-lib-2.5.1.jar", &[("a.txt", "x")]);
        fs::write(dir.join("broken-3.0.jar"), b"not a zip").unwrap();
        fs::write(dir.join("old-1.0.jar.disabled"), b"x").unwrap();
        fs::write(dir.join("notes.txt"), b"x").unwrap();
        fs::create_dir_all(dir.join("folder.jar")).unwrap();

        let mods = read_mods(&dir, Some("1.21.1"));
        let got: Vec<(String, String)> = mods.iter().map(|m| (m.name.clone(), m.version.clone())).collect();
        assert_eq!(
            got,
            [
                ("broken".to_string(), "3.0".to_string()),
                ("Mekanism".into(), "10.7.7".into()),
                ("plain-lib".into(), "2.5.1".into()),
                ("Sodium".into(), "0.6.0".into()),
            ]
        );
        assert_eq!(mods[1].ids, ["mekanism"]);
        assert_eq!(mods[1].key(), "mekanism");
        assert_eq!(mods[2].key(), "file:plain-lib-2.5.1.jar");
        assert_eq!(mods[3].side, Side::Optional);
        assert!(inspect_jar(&dir.join("broken-3.0.jar")).is_err());
        assert_eq!(read_mods_cached(&dir, Some("1.21.1")).len(), 4);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_newest_neoforge_install_is_the_version() {
        let dir = std::env::temp_dir().join(format!("apird-neo-{}", uuid::Uuid::new_v4()));
        for v in ["21.1.90", "21.1.192", "21.1.9", "bad name"] {
            fs::create_dir_all(dir.join("libraries/net/neoforged/neoforge").join(v)).unwrap();
        }
        assert_eq!(neoforge_version(&dir).as_deref(), Some("21.1.192"));
        assert_eq!(neoforge_version(&dir.join("nothing")), None);
        let _ = fs::remove_dir_all(&dir);
    }
}
