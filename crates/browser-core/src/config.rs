use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use directories::ProjectDirs;
use serde::{Deserialize, Serialize};

use crate::CoreError;

static TMP_FILE_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Internal speed-dial page URL used as the default homepage.
pub const SPEED_DIAL_URL: &str = "cavatina://speeddial";

/// Persistent browser configuration loaded from and saved to TOML.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct Config {
    /// Initial URL opened in new windows or when submitting an empty omnibox.
    pub homepage: String,
    /// Search engine URL template (`{}` is replaced with the percent-encoded query).
    pub default_search_url: String,
    /// Inactivity duration in seconds before background tabs are eligible for hibernation.
    pub hibernation_timeout_secs: u64,
    /// Disables WebKitGTK DMA-BUF rendering when GPU drivers misbehave.
    pub disable_dmabuf: bool,
    /// Enables the built-in ad & tracker content blocker by default.
    pub adblock_enabled: bool,
    /// HTTPS Adblock Plus filter list URLs fetched in the background (e.g. EasyList / EasyPrivacy).
    pub adblock_list_urls: Vec<String>,
    /// Opera-style bang keyword search templates keyed by short token (e.g. `"g"`, `"gh"`).
    pub bangs: BTreeMap<String, String>,
    /// Restores open tabs from the previous normal session on startup.
    pub restore_session: bool,
    /// UI appearance preference: `"system"`, `"light"`, or `"dark"`.
    pub color_scheme: String,
}

impl Default for Config {
    fn default() -> Self {
        let bangs = BTreeMap::from([
            (
                "g".to_string(),
                "https://www.google.com/search?q={}".to_string(),
            ),
            (
                "gh".to_string(),
                "https://github.com/search?q={}".to_string(),
            ),
            (
                "rs".to_string(),
                "https://docs.rs/releases/search?query={}".to_string(),
            ),
            (
                "crates".to_string(),
                "https://crates.io/search?q={}".to_string(),
            ),
            (
                "mdn".to_string(),
                "https://developer.mozilla.org/en-US/search?q={}".to_string(),
            ),
            (
                "ddg".to_string(),
                "https://duckduckgo.com/?q={}".to_string(),
            ),
        ]);

        Self {
            homepage: SPEED_DIAL_URL.to_string(),
            default_search_url: "https://duckduckgo.com/?q={}".to_string(),
            hibernation_timeout_secs: 900,
            disable_dmabuf: false,
            adblock_enabled: true,
            adblock_list_urls: crate::adblock::DEFAULT_FILTER_LIST_URLS
                .iter()
                .map(|url| (*url).to_string())
                .collect(),
            bangs,
            restore_session: true,
            color_scheme: "system".to_string(),
        }
    }
}

impl Config {
    fn project_dirs() -> crate::Result<ProjectDirs> {
        ProjectDirs::from("dev", "titanmaru", "cavatina")
            .ok_or_else(|| CoreError::NotFound("project directories unavailable".to_string()))
    }

    /// Returns the default XDG path for `config.toml`.
    pub fn default_config_path() -> crate::Result<PathBuf> {
        Ok(Self::project_dirs()?.config_dir().join("config.toml"))
    }

    /// Returns the default XDG local data directory for persistent browser state.
    pub fn default_data_dir() -> crate::Result<PathBuf> {
        Ok(Self::project_dirs()?.data_local_dir().to_path_buf())
    }

    /// Loads configuration from `path`, or returns `Config::default()` if the file does not exist.
    pub fn load_or_default(path: &Path) -> crate::Result<Self> {
        if !path.exists() {
            return Ok(Self::default());
        }
        let raw = std::fs::read_to_string(path)?;
        let config = toml::from_str(&raw)?;
        Ok(config)
    }

    /// Serializes configuration as pretty TOML and atomically replaces `path`,
    /// preserving restrictive (`0600`) permissions and protecting any existing valid
    /// configuration file from interrupted or failed writes.
    pub fn save(&self, path: &Path) -> crate::Result<()> {
        ensure_private_parent_dir(path)?;
        let encoded = toml::to_string_pretty(self)?;
        write_private_file_atomic(path, encoded.as_bytes())?;
        Ok(())
    }
}

fn write_private_file_atomic(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let file_name = path
        .file_name()
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("config.toml");

    let (mut file, tmp_path) = create_unique_private_temp_file(parent, file_name)?;
    let write_res = (|| -> std::io::Result<()> {
        file.write_all(bytes)?;
        file.sync_all()?;
        Ok(())
    })();
    drop(file);

    if let Err(err) = write_res {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(err);
    }

    if let Err(err) = set_private_file_permissions(&tmp_path) {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(err);
    }

    if let Err(err) = std::fs::rename(&tmp_path, path) {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(err);
    }

    sync_parent_dir(parent);
    Ok(())
}

fn create_unique_private_temp_file(
    parent: &Path,
    base_name: &str,
) -> std::io::Result<(std::fs::File, PathBuf)> {
    let pid = std::process::id();
    for _ in 0..64 {
        let seq = TMP_FILE_COUNTER.fetch_add(1, Ordering::Relaxed);
        let tmp_path = parent.join(format!(".{base_name}.{pid}.{seq}.tmp"));
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        match opts.open(&tmp_path) {
            Ok(file) => return Ok((file, tmp_path)),
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(err) => return Err(err),
        }
    }
    Err(std::io::Error::new(
        std::io::ErrorKind::AlreadyExists,
        "unable to allocate unique temporary config file",
    ))
}

fn sync_parent_dir(parent: &Path) {
    #[cfg(unix)]
    {
        if let Ok(dir) = std::fs::File::open(parent) {
            let _ = dir.sync_all();
        }
    }
    #[cfg(not(unix))]
    {
        let _ = parent;
    }
}

fn ensure_private_parent_dir(path: &Path) -> std::io::Result<()> {
    let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) else {
        return Ok(());
    };

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;

        let mut created_dirs = Vec::new();
        let mut current = Some(parent);
        while let Some(dir) = current {
            if dir.exists() {
                break;
            }
            created_dirs.push(dir.to_path_buf());
            current = dir.parent().filter(|p| !p.as_os_str().is_empty());
        }

        std::fs::create_dir_all(parent)?;
        for dir in created_dirs {
            std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700))?;
        }
        if parent != Path::new("/") && parent != Path::new(".") {
            std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700))?;
        }
    }

    #[cfg(not(unix))]
    {
        std::fs::create_dir_all(parent)?;
    }

    Ok(())
}

fn set_private_file_permissions(path: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
    }
    #[cfg(not(unix))]
    {
        let _ = path;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    type TestResult = std::result::Result<(), Box<dyn std::error::Error>>;

    #[test]
    fn defaults_match_expected_values() {
        let cfg = Config::default();
        assert_eq!(cfg.homepage, SPEED_DIAL_URL);
        assert_eq!(cfg.default_search_url, "https://duckduckgo.com/?q={}");
        assert_eq!(cfg.hibernation_timeout_secs, 900);
        assert!(!cfg.disable_dmabuf);
        assert!(cfg.restore_session);
        assert_eq!(cfg.color_scheme, "system");
        assert_eq!(cfg.bangs.len(), 6);
        assert_eq!(
            cfg.bangs.get("g").map(String::as_str),
            Some("https://www.google.com/search?q={}")
        );
        assert_eq!(
            cfg.bangs.get("gh").map(String::as_str),
            Some("https://github.com/search?q={}")
        );
        assert_eq!(
            cfg.bangs.get("rs").map(String::as_str),
            Some("https://docs.rs/releases/search?query={}")
        );
        assert_eq!(
            cfg.bangs.get("crates").map(String::as_str),
            Some("https://crates.io/search?q={}")
        );
        assert_eq!(
            cfg.bangs.get("mdn").map(String::as_str),
            Some("https://developer.mozilla.org/en-US/search?q={}")
        );
        assert_eq!(
            cfg.bangs.get("ddg").map(String::as_str),
            Some("https://duckduckgo.com/?q={}")
        );
    }

    #[test]
    fn load_or_default_returns_default_when_missing() -> TestResult {
        let dir = tempfile::tempdir()?;
        let missing = dir.path().join("nonexistent.toml");
        let loaded = Config::load_or_default(&missing)?;
        assert_eq!(loaded, Config::default());
        Ok(())
    }

    #[test]
    fn save_and_load_round_trip_creates_parent_dirs() -> TestResult {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("nested/sub/config.toml");

        let mut cfg = Config {
            homepage: "https://example.com".to_string(),
            default_search_url: "https://kagi.com/search?q={}".to_string(),
            hibernation_timeout_secs: 1800,
            disable_dmabuf: true,
            restore_session: false,
            color_scheme: "dark".to_string(),
            ..Config::default()
        };
        cfg.bangs.insert(
            "wiki".to_string(),
            "https://en.wikipedia.org/w/index.php?search={}".to_string(),
        );

        cfg.save(&path)?;
        assert!(path.exists());

        let loaded = Config::load_or_default(&path)?;
        assert_eq!(loaded, cfg);
        Ok(())
    }

    #[test]
    fn partial_toml_uses_serde_defaults() -> TestResult {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("partial.toml");
        std::fs::write(
            &path,
            r#"
disable_dmabuf = true
hibernation_timeout_secs = 420
"#,
        )?;

        let loaded = Config::load_or_default(&path)?;
        let defaults = Config::default();
        assert!(loaded.disable_dmabuf);
        assert_eq!(loaded.hibernation_timeout_secs, 420);
        assert_eq!(loaded.homepage, defaults.homepage);
        assert_eq!(loaded.default_search_url, defaults.default_search_url);
        assert_eq!(loaded.bangs, defaults.bangs);
        assert!(loaded.restore_session);
        assert_eq!(loaded.color_scheme, "system");
        assert_eq!(loaded.restore_session, defaults.restore_session);
        assert_eq!(loaded.color_scheme, defaults.color_scheme);
        Ok(())
    }

    #[test]
    fn invalid_toml_returns_config_parse_error() -> TestResult {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("broken.toml");
        std::fs::write(&path, "hibernation_timeout_secs = \"not_a_number\"\n")?;

        let err = Config::load_or_default(&path);
        assert!(matches!(err, Err(CoreError::ConfigParse(_))));
        Ok(())
    }

    #[test]
    fn default_paths_end_with_expected_components() -> TestResult {
        let config_path = Config::default_config_path()?;
        let data_dir = Config::default_data_dir()?;
        assert_eq!(
            config_path.file_name().and_then(|s| s.to_str()),
            Some("config.toml")
        );
        assert!(config_path.to_string_lossy().contains("cavatina"));
        assert!(data_dir.to_string_lossy().contains("cavatina"));
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn save_enforces_private_file_permissions() -> TestResult {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir()?;
        let parent = dir.path().join("private");
        let path = parent.join("config.toml");
        Config::default().save(&path)?;

        let dir_mode = std::fs::metadata(&parent)?.permissions().mode();
        assert_eq!(dir_mode & 0o077, 0);

        let file_mode = std::fs::metadata(&path)?.permissions().mode();
        assert_eq!(file_mode & 0o077, 0);
        Ok(())
    }

    #[test]
    fn save_replaces_existing_config_atomically_and_leaves_no_temp_files() -> TestResult {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("config.toml");

        let v1 = Config {
            homepage: "https://first.example".to_owned(),
            ..Config::default()
        };
        v1.save(&path)?;

        let v2 = Config {
            homepage: "https://second.example".to_owned(),
            hibernation_timeout_secs: 300,
            ..Config::default()
        };
        v2.save(&path)?;

        let loaded = Config::load_or_default(&path)?;
        assert_eq!(loaded, v2);

        let leftover_tmps: Vec<String> = std::fs::read_dir(dir.path())?
            .filter_map(Result::ok)
            .filter_map(|entry| entry.file_name().into_string().ok())
            .filter(|name| name.ends_with(".tmp"))
            .collect();
        assert!(
            leftover_tmps.is_empty(),
            "unexpected temporary files left after atomic config save: {leftover_tmps:?}"
        );
        Ok(())
    }

    #[test]
    fn failed_atomic_save_cleans_up_temp_file_and_does_not_corrupt_target() -> TestResult {
        let dir = tempfile::tempdir()?;
        // Target path is a directory, forcing `rename` to fail after temp-file creation.
        let target_dir = dir.path().join("config.toml");
        std::fs::create_dir(&target_dir)?;

        let res = Config::default().save(&target_dir);
        assert!(res.is_err());

        let leftover_tmps: Vec<String> = std::fs::read_dir(dir.path())?
            .filter_map(Result::ok)
            .filter_map(|entry| entry.file_name().into_string().ok())
            .filter(|name| name.ends_with(".tmp"))
            .collect();
        assert!(
            leftover_tmps.is_empty(),
            "failed atomic save leaked temporary file(s): {leftover_tmps:?}"
        );
        assert!(target_dir.is_dir());
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn save_tightens_existing_permissive_parent_dir() -> TestResult {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir()?;
        let parent = dir.path().join("cavatina-config");
        std::fs::create_dir_all(&parent)?;
        std::fs::set_permissions(&parent, std::fs::Permissions::from_mode(0o755))?;

        let path = parent.join("config.toml");
        Config::default().save(&path)?;

        let dir_mode = std::fs::metadata(&parent)?.permissions().mode() & 0o777;
        assert_eq!(dir_mode, 0o700);
        let file_mode = std::fs::metadata(&path)?.permissions().mode() & 0o777;
        assert_eq!(file_mode, 0o600);
        Ok(())
    }
}
