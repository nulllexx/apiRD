//! The mods players download for the current season: every mod the server
//! runs that clients need too, and none that only the server runs.
//!
//! Who needs a mod starts from its own metadata ([`super::mods::detect_side`]),
//! then:
//!
//! 1. **Staff overrides win** (`mod-sides.json`, set with `mods.upload`).
//!    Filed under the mod id, so a new version of the jar keeps the choice.
//! 2. **Dependencies are followed.** A mod players need pulls in every mod it
//!    requires on the client (`side = "BOTH"` or `"CLIENT"`), unless staff
//!    said otherwise about that one.
//!
//! The website gets only what it shows: names, versions, sizes, and download
//! links built here from the file name. Jars are served from the server's
//! `mods/` folder directly, and only if they are on the list, so the download
//! route cannot be pointed at any other file.

use std::collections::BTreeMap;
use std::fs;
use std::io::{self, BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::mods::{self, jar_files, providers, read_mods_cached, ModInfo, Side};
use crate::config::AppConfig;

/// Where the website downloads from.
pub const FILES_URL: &str = "/api/season/mods/files";
pub const BUNDLE_URL: &str = "/api/season/mods/bundle.zip";

/// Overrides kept at most; far more mods than any pack has.
const MAX_OVERRIDES: usize = 2000;

/// A mod, with who needs it once overrides and dependencies are applied.
#[derive(Debug, Clone, Serialize)]
pub struct ClientMod {
    /// What an override for it is filed under ([`ModInfo::key`]).
    pub key: String,
    pub name: String,
    pub version: String,
    pub file: String,
    pub size: u64,
    pub ids: Vec<String>,
    /// What the jar says.
    pub detected: Side,
    pub detected_reason: &'static str,
    /// The answer.
    pub side: Side,
    pub reason: String,
    /// Staff chose `side`.
    pub overridden: bool,
}

#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct OverrideFile {
    #[serde(default)]
    overrides: BTreeMap<String, Side>,
}

/// Staff choices: mod key to side. A missing file is no choices.
pub fn read_overrides(path: &str) -> Result<BTreeMap<String, Side>, String> {
    match fs::read(path) {
        Ok(bytes) => serde_json::from_slice::<OverrideFile>(&bytes)
            .map(|f| f.overrides)
            .map_err(|e| format!("mod-sides.json can't be read ({e})")),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(BTreeMap::new()),
        Err(e) => Err(format!("mod-sides.json can't be read ({e})")),
    }
}

/// A mod key as a request may give it: what [`ModInfo::key`] produces.
pub fn valid_key(key: &str) -> bool {
    let (body, max) = match key.strip_prefix("file:") {
        Some(file) => (file, 128),
        None => (key, 64),
    };
    let allowed = |c: char| match key.starts_with("file:") {
        // A jar without a mod id is keyed by its file name.
        true => super::next_mods::jar_name_char(c),
        false => c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.' | '+'),
    };
    !body.is_empty() && body.len() <= max && body.chars().all(allowed)
}

/// Set (`Some`) or clear (`None`) staff's choice for `key`.
pub fn set_override(path: &str, key: &str, side: Option<Side>) -> Result<(), String> {
    static LOCK: Mutex<()> = Mutex::new(());
    let _guard = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    if !valid_key(key) {
        return Err("That isn't a mod id".to_string());
    }
    let mut overrides = read_overrides(path)?;
    match side {
        Some(side) => {
            if !overrides.contains_key(key) && overrides.len() >= MAX_OVERRIDES {
                return Err(format!("At most {MAX_OVERRIDES} mods can have a choice saved"));
            }
            overrides.insert(key.to_string(), side);
        }
        None => {
            overrides.remove(key);
        }
    }
    let bytes = serde_json::to_vec_pretty(&OverrideFile { overrides }).map_err(|e| e.to_string())?;
    let target = Path::new(path);
    if let Some(dir) = target.parent() {
        fs::create_dir_all(dir).map_err(|e| format!("The choice couldn't be saved ({e})"))?;
    }
    super::reset::replace_file(target, &bytes, 0o644).map_err(|e| format!("The choice couldn't be saved ({e})"))
}

/// Who needs each of `mods`, given staff's `overrides`.
pub fn classify(mods: &[ModInfo], overrides: &BTreeMap<String, Side>) -> Vec<ClientMod> {
    let mut out: Vec<ClientMod> = mods
        .iter()
        .map(|m| {
            let key = m.key();
            let chosen = overrides.get(&key).copied();
            ClientMod {
                name: m.name.clone(),
                version: m.version.clone(),
                file: m.file.clone(),
                size: m.size,
                ids: m.ids.clone(),
                detected: m.side,
                detected_reason: m.side_reason,
                side: chosen.unwrap_or(m.side),
                reason: match chosen {
                    Some(_) => "Set by staff".to_string(),
                    None => m.side_reason.to_string(),
                },
                overridden: chosen.is_some(),
                key,
            }
        })
        .collect();

    // A mod players need brings what it needs on the client with it.
    let by_id = providers(mods);
    let mut queue: Vec<usize> = (0..out.len()).filter(|&i| out[i].side == Side::Required).collect();
    while let Some(i) = queue.pop() {
        for dep in mods[i].deps.iter().filter(|d| d.required && d.side != mods::DepSide::Server) {
            let Some(&j) = by_id.get(dep.id.as_str()) else { continue };
            if j == i || out[j].overridden || out[j].side == Side::Required {
                continue;
            }
            out[j].side = Side::Required;
            out[j].reason = format!("Needed by {}", out[i].name);
            queue.push(j);
        }
    }
    out
}

/// The server's mods, classified. Errors only if staff's choices can't be
/// read: guessing without them could hide a mod players need.
pub fn current(cfg: &AppConfig) -> Result<Vec<ClientMod>, String> {
    let minecraft = super::end::read_season_info(&cfg.season_info_path).ok().and_then(|i| i.minecraft);
    let mods = read_mods_cached(Path::new(&cfg.mods_dir), minecraft.as_deref());
    Ok(classify(&mods, &read_overrides(&cfg.mod_sides_path)?))
}

#[derive(Debug, Serialize)]
pub struct Loader {
    pub name: &'static str,
    pub version: String,
}

#[derive(Debug, Serialize)]
pub struct PublicMod {
    pub name: String,
    pub version: String,
    pub file: String,
    pub size: u64,
    pub url: String,
}

/// What the download page shows.
#[derive(Debug, Serialize)]
pub struct PublicList {
    pub season: Option<u32>,
    pub theme: Option<String>,
    pub minecraft: Option<String>,
    pub loader: Option<Loader>,
    pub mods: Vec<PublicMod>,
    pub total_bytes: u64,
    /// The one-click download of all of them; absent with no mods.
    pub bundle_url: Option<String>,
    /// Mods the server runs that players don't need.
    pub left_out: usize,
}

pub fn public_list(cfg: &AppConfig) -> Result<PublicList, String> {
    let info = super::end::read_season_info(&cfg.season_info_path).ok();
    let all = current(cfg)?;
    let (needed, left_out): (Vec<ClientMod>, Vec<ClientMod>) = all.into_iter().partition(|m| m.side == Side::Required);
    let mods: Vec<PublicMod> = needed
        .into_iter()
        .map(|m| PublicMod {
            url: format!("{FILES_URL}/{}", urlencoding::encode(&m.file)),
            name: m.name,
            version: m.version,
            file: m.file,
            size: m.size,
        })
        .collect();
    Ok(PublicList {
        season: info.as_ref().map(|i| i.season),
        theme: info.as_ref().map(|i| i.theme.clone()),
        minecraft: info.and_then(|i| i.minecraft),
        loader: mods::neoforge_version(Path::new(&cfg.minecraft_server_dir))
            .map(|version| Loader { name: "NeoForge", version }),
        total_bytes: mods.iter().map(|m| m.size).sum(),
        bundle_url: (!mods.is_empty()).then(|| BUNDLE_URL.to_string()),
        left_out: left_out.len(),
        mods,
    })
}

/// The jar for `file`, if players need it. Anything else -- a server-only mod,
/// a name with a path in it, a file that isn't a jar -- is `None`.
pub fn required_file(cfg: &AppConfig, file: &str) -> Result<Option<PathBuf>, String> {
    let listed = current(cfg)?.into_iter().any(|m| m.side == Side::Required && m.file == file);
    Ok(listed.then(|| Path::new(&cfg.mods_dir).join(file)))
}

/// Open a file for serving without following a final symlink, and only if
/// it is a regular file.
pub fn open_regular(path: &Path) -> io::Result<fs::File> {
    let mut o = fs::OpenOptions::new();
    o.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        o.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let file = o.open(path)?;
    if !file.metadata()?.is_file() {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "not a regular file"));
    }
    Ok(file)
}

/// The zip of every mod players need, built once for each set of jars and
/// kept in `MOD_BUNDLE_DIR` until the set changes. Returns its path.
pub fn bundle(cfg: &AppConfig) -> Result<PathBuf, String> {
    let needed: Vec<String> = current(cfg)?.into_iter().filter(|m| m.side == Side::Required).map(|m| m.file).collect();
    if needed.is_empty() {
        return Err("No mods are needed this season".to_string());
    }
    let dir = Path::new(&cfg.mods_dir);
    let jars: Vec<(String, u64, u128)> = jar_files(dir).into_iter().filter(|(f, _, _)| needed.contains(f)).collect();
    let mut hash = Sha256::new();
    for (f, s, m) in &jars {
        hash.update(format!("{f}:{s}:{m}\n"));
    }
    let key: String = hash.finalize().iter().take(12).map(|b| format!("{b:02x}")).collect();
    let out_dir = PathBuf::from(&cfg.mod_bundle_dir);
    let target = out_dir.join(format!("mods-{key}.zip"));
    if fs::symlink_metadata(&target).is_ok_and(|m| m.is_file()) {
        return Ok(target);
    }

    // One build at a time; whoever waited finds it built.
    static BUILD: Mutex<()> = Mutex::new(());
    let _guard = BUILD.lock().unwrap_or_else(|e| e.into_inner());
    if fs::symlink_metadata(&target).is_ok_and(|m| m.is_file()) {
        return Ok(target);
    }
    fs::create_dir_all(&out_dir).map_err(|e| format!("The download folder can't be created ({e})"))?;
    let tmp = out_dir.join(format!(".mods-{key}.{}.partial", uuid::Uuid::new_v4().simple()));
    let built = write_bundle(dir, &jars, &tmp).and_then(|_| fs::rename(&tmp, &target));
    if let Err(e) = built {
        let _ = fs::remove_file(&tmp);
        return Err(format!("The mods zip couldn't be built ({e})"));
    }
    // Older sets aren't served any more.
    if let Ok(entries) = fs::read_dir(&out_dir) {
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.starts_with("mods-") && name.ends_with(".zip") && entry.path() != target {
                let _ = fs::remove_file(entry.path());
            }
        }
    }
    log::info!("mods: built the mods zip for {} jars", jars.len());
    Ok(target)
}

fn write_bundle(dir: &Path, jars: &[(String, u64, u128)], tmp: &Path) -> io::Result<()> {
    use zip::write::SimpleFileOptions;
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    let mut zip = zip::ZipWriter::new(BufWriter::new(options.open(tmp)?));
    let mut buffer = vec![0u8; 1024 * 1024];
    for (file, size, _) in jars {
        let mut jar = open_regular(&dir.join(file))?;
        // Jars are zips already: compressing them again gains nothing.
        let opts = SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Stored)
            .unix_permissions(0o644)
            .large_file(*size >= u32::MAX as u64);
        zip.start_file(file.as_str(), opts)?;
        loop {
            let n = jar.read(&mut buffer)?;
            if n == 0 {
                break;
            }
            zip.write_all(&buffer[..n])?;
        }
    }
    let writer = zip.finish()?;
    let file = writer.into_inner().map_err(|e| e.into_error())?;
    file.sync_all()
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

    fn toml(id: &str, extra: &str) -> String {
        format!("[[mods]]\nmodId=\"{id}\"\ndisplayName=\"{id}\"\nversion=\"1.0.0\"\n{extra}")
    }

    fn scratch() -> (Scratch, AppConfig) {
        let base = std::env::temp_dir().join(format!("apird-client-mods-{}", uuid::Uuid::new_v4()));
        let mods = base.join("server/mods");
        fs::create_dir_all(&mods).unwrap();
        fs::create_dir_all(base.join("server/plugins/ServerSideUtils")).unwrap();
        fs::write(base.join("server/plugins/ServerSideUtils/season.json"), r#"{"season":9,"theme":"S8 reboot","minecraft":"1.21.1"}"#).unwrap();
        let dep = |id: &str, side: &str| format!("[[dependencies.x]]\nmodId=\"{id}\"\ntype=\"required\"\nside=\"{side}\"\n");
        jar(&mods, "create-6.0.6.jar", &[("META-INF/neoforge.mods.toml", &toml("create", &dep("ponderlib", "CLIENT")))]);
        // A library Create needs on the client, which on its own says clients
        // can do without it.
        jar(&mods, "ponderlib-1.0.jar", &[("META-INF/neoforge.mods.toml", &toml("ponderlib", "displayTest=\"IGNORE_ALL_VERSION\"\n"))]);
        jar(&mods, "pricecore-1.0.0.jar", &[(
            "META-INF/neoforge.mods.toml",
            &toml("pricecore", &format!("displayTest=\"IGNORE_ALL_VERSION\"\n{}", dep("neoforge", "SERVER"))),
        )]);
        jar(&mods, "spark-1.0.jar", &[("META-INF/neoforge.mods.toml", &toml("spark", ""))]);
        fs::create_dir_all(base.join("server/libraries/net/neoforged/neoforge/21.1.192")).unwrap();
        let b = base.clone();
        let cfg = AppConfig::build(move |key| {
            let p = |rel: &str| Some(b.join(rel).to_string_lossy().into_owned());
            match key {
                "DB_HOST" | "DB_USER" | "DB_PASSWORD" | "DB_NAME" | "JWT_SECRET" => Some("x".into()),
                "MINECRAFT_SERVER_DIR" => p("server"),
                "MODS_DIR" => p("server/mods"),
                "SEASON_INFO_PATH" => p("server/plugins/ServerSideUtils/season.json"),
                "MOD_SIDES_PATH" => p("data/mod-sides.json"),
                "MOD_BUNDLE_DIR" => p("data/bundles"),
                _ => None,
            }
        })
        .unwrap();
        (Scratch(base), cfg)
    }

    fn sides(cfg: &AppConfig) -> Vec<(String, Side)> {
        current(cfg).unwrap().into_iter().map(|m| (m.file, m.side)).collect()
    }

    #[test]
    fn server_only_mods_are_left_out_and_dependencies_are_pulled_in() {
        let (_s, cfg) = scratch();
        assert_eq!(
            sides(&cfg),
            [
                ("create-6.0.6.jar".to_string(), Side::Required),
                ("ponderlib-1.0.jar".into(), Side::Required),
                ("pricecore-1.0.0.jar".into(), Side::Server),
                ("spark-1.0.jar".into(), Side::Required),
            ]
        );
        let ponder = current(&cfg).unwrap().into_iter().find(|m| m.key == "ponderlib").unwrap();
        assert_eq!(ponder.detected, Side::Optional);
        assert_eq!(ponder.reason, "Needed by create");

        let list = public_list(&cfg).unwrap();
        assert_eq!((list.season, list.minecraft.as_deref()), (Some(9), Some("1.21.1")));
        assert_eq!(list.loader.as_ref().map(|l| l.version.as_str()), Some("21.1.192"));
        assert_eq!(list.mods.len(), 3);
        assert_eq!(list.left_out, 1);
        assert_eq!(list.mods[0].url, "/api/season/mods/files/create-6.0.6.jar");
    }

    #[test]
    fn staff_choices_win_and_stop_dependencies_too() {
        let (_s, cfg) = scratch();
        set_override(&cfg.mod_sides_path, "spark", Some(Side::Server)).unwrap();
        set_override(&cfg.mod_sides_path, "ponderlib", Some(Side::Optional)).unwrap();
        set_override(&cfg.mod_sides_path, "pricecore", Some(Side::Required)).unwrap();
        let got = sides(&cfg);
        assert_eq!(got[1].1, Side::Optional, "an explicit choice beats a dependency");
        assert_eq!(got[2].1, Side::Required);
        assert_eq!(got[3].1, Side::Server);
        set_override(&cfg.mod_sides_path, "spark", None).unwrap();
        assert_eq!(sides(&cfg)[3].1, Side::Required, "cleared, back to what the jar says");
        assert!(set_override(&cfg.mod_sides_path, "../etc", Some(Side::Server)).is_err());
        assert!(valid_key("file:plain-lib-2.5.1.jar") && !valid_key("file:") && !valid_key("a b"));
        assert!(valid_key("file:[1.21.1-neoforge]-Siege-Machines-1.33.jar"), "any accepted jar name");

        fs::write(&cfg.mod_sides_path, b"{ not json").unwrap();
        assert!(current(&cfg).is_err(), "unreadable choices are an error, not a guess");
    }

    #[test]
    fn only_listed_jars_are_served() {
        let (s, cfg) = scratch();
        assert!(required_file(&cfg, "create-6.0.6.jar").unwrap().is_some());
        for refused in ["pricecore-1.0.0.jar", "../server.properties", "missing.jar", ""] {
            assert!(required_file(&cfg, refused).unwrap().is_none(), "{refused}");
        }
        #[cfg(unix)]
        {
            fs::write(s.0.join("secret"), b"x").unwrap();
            std::os::unix::fs::symlink(s.0.join("secret"), s.0.join("server/mods/link.jar")).unwrap();
            assert!(required_file(&cfg, "link.jar").unwrap().is_none(), "symlinks aren't mods");
            assert!(open_regular(&s.0.join("server/mods/link.jar")).is_err());
        }
    }

    #[test]
    fn the_bundle_holds_the_needed_jars_and_is_rebuilt_when_they_change() {
        let (s, cfg) = scratch();
        let first = bundle(&cfg).unwrap();
        assert_eq!(bundle(&cfg).unwrap(), first, "built once");
        let names: Vec<String> = {
            let zip = zip::ZipArchive::new(fs::File::open(&first).unwrap()).unwrap();
            let mut n: Vec<String> = zip.file_names().map(str::to_string).collect();
            n.sort();
            n
        };
        assert_eq!(names, ["create-6.0.6.jar", "ponderlib-1.0.jar", "spark-1.0.jar"]);

        jar(&s.0.join("server/mods"), "jei-19.0.jar", &[("META-INF/neoforge.mods.toml", &toml("jei", ""))]);
        let second = bundle(&cfg).unwrap();
        assert_ne!(second, first);
        assert!(!first.exists(), "the old set's zip is removed");
    }
}
