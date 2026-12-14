//! API keys entered in the web console (“bring your own key”).
//!
//! Keys are stored in `<data_dir>/secrets.toml` with file mode 0600 and looked
//! up by the env-var name an agent is configured with (`api_key_env`). The
//! store is consulted before the process environment. Values are never
//! returned by the API, only whether a key is set.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::RwLock;

use anyhow::{Context, Result};

static STORE: RwLock<Option<Store>> = RwLock::new(None);

struct Store {
    path: PathBuf,
    values: BTreeMap<String, String>,
}

/// Load the store from `data_dir` (call once at startup; later calls switch files).
pub fn init(data_dir: &Path) -> Result<()> {
    let path = data_dir.join("secrets.toml");
    let values = match std::fs::read_to_string(&path) {
        Ok(s) => toml::from_str(&s).with_context(|| format!("parsing {}", path.display()))?,
        Err(_) => BTreeMap::new(),
    };
    *STORE.write().unwrap() = Some(Store { path, values });
    Ok(())
}

/// Load the store unless one is loaded already (one hub per process).
pub fn init_once(data_dir: &Path) -> Result<()> {
    if STORE.read().unwrap().is_some() {
        return Ok(());
    }
    init(data_dir)
}

/// The value for `name`: the saved key, else the environment variable.
pub fn var(name: &str) -> Option<String> {
    let saved = STORE.read().unwrap().as_ref().and_then(|s| s.values.get(name).cloned());
    saved.or_else(|| std::env::var(name).ok()).filter(|v| !v.trim().is_empty())
}

/// Where a key comes from: "saved", "env" or None.
pub fn source(name: &str) -> Option<&'static str> {
    if STORE.read().unwrap().as_ref().is_some_and(|s| s.values.contains_key(name)) {
        Some("saved")
    } else if std::env::var(name).ok().is_some_and(|v| !v.trim().is_empty()) {
        Some("env")
    } else {
        None
    }
}

fn valid_name(name: &str) -> bool {
    !name.is_empty() && name.len() <= 64 && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// Save (`Some`) or delete (`None`) a key and write the file (0600).
pub fn set(name: &str, value: Option<&str>) -> Result<()> {
    anyhow::ensure!(valid_name(name), "invalid key name '{name}'");
    let mut guard = STORE.write().unwrap();
    let store = guard.as_mut().context("secret store not initialised")?;
    match value.map(str::trim).filter(|v| !v.is_empty()) {
        Some(v) => {
            store.values.insert(name.to_string(), v.to_string());
        }
        None => {
            store.values.remove(name);
        }
    }
    if let Some(dir) = store.path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let body = toml::to_string(&store.values)?;
    write_private(&store.path, body.as_bytes())
}

fn write_private(path: &Path, bytes: &[u8]) -> Result<()> {
    use std::io::Write;
    let tmp = path.with_extension("toml.tmp");
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut f = opts.open(&tmp).with_context(|| format!("writing {}", tmp.display()))?;
    f.write_all(bytes)?;
    f.sync_all()?;
    std::fs::rename(&tmp, path)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn saves_privately_and_prefers_saved_values() {
        let dir = std::env::temp_dir().join(format!("kspaces-secrets-{}", uuid::Uuid::new_v4()));
        init(&dir).unwrap();
        assert_eq!(var("KSPACES_TEST_ONLY_KEY"), None);
        set("KSPACES_TEST_ONLY_KEY", Some(" abc ")).unwrap();
        assert_eq!(var("KSPACES_TEST_ONLY_KEY").as_deref(), Some("abc"));
        assert_eq!(source("KSPACES_TEST_ONLY_KEY"), Some("saved"));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(dir.join("secrets.toml")).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        init(&dir).unwrap();
        assert_eq!(var("KSPACES_TEST_ONLY_KEY").as_deref(), Some("abc"), "reloaded from disk");
        set("KSPACES_TEST_ONLY_KEY", None).unwrap();
        assert_eq!(var("KSPACES_TEST_ONLY_KEY"), None);
        assert!(set("bad name", Some("x")).is_err());
        let _ = std::fs::remove_dir_all(dir);
    }
}
