//! `settings.json` in the app data directory: scanner options and the thumbnail location.
//! Everything the user changes in Settings that the engine needs lives here so it survives
//! a restart (APP-4). Rewritten atomically; unknown keys survive a round trip.

use crate::ai::AiSettings;
use crate::error::{EngineError, Result};
use crate::model::ThumbLocation;
use crate::scan::{DEFAULT_CONTAINER_DIRS, DEFAULT_IGNORE};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Settings {
    #[serde(default = "schema_v1")]
    pub schema: u32,
    /// Glob patterns the scanner skips (files and directories).
    #[serde(default = "default_ignore")]
    pub ignore: Vec<String>,
    /// Sub-folder names that mark a download bundle (`scan::DEFAULT_CONTAINER_DIRS`).
    #[serde(default = "default_containers")]
    pub container_dirs: Vec<String>,
    /// Where rendered previews are written (Q5: app data by default).
    #[serde(default)]
    pub thumb_location: ThumbLocation,
    /// AI assistance (ADR-0003): provider, endpoint and model. Never the key.
    #[serde(default)]
    pub ai: AiSettings,
    /// Creator hints the user dismissed, per project id (META-7 stage 1).
    #[serde(default)]
    pub dismissed_hints: BTreeMap<String, Vec<String>>,
    /// Network use the user opted into (META-7 stage 2). Everything here defaults to off.
    #[serde(default)]
    pub network: NetworkSettings,
    /// The local MCP server for AI agents (ADR-0004). Off by default.
    #[serde(default)]
    pub mcp: McpSettings,
    #[serde(flatten)]
    pub extra: BTreeMap<String, serde_json::Value>,
}

/// Opt-in network features. The privacy policy (site/privacy) lists each one; a new field
/// here needs a new paragraph there before it ships.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct NetworkSettings {
    /// Load the model page named in a project's source link to fill creator, license and
    /// tags. Sends that URL to its site; nothing else. Off by default.
    #[serde(default)]
    pub fetch_model_pages: bool,
}

/// The local MCP server (ADR-0004): listens on 127.0.0.1 only, every request carries the
/// token. Writes are a separate switch so an agent can be read-only. `import_dirs` are the
/// only folders outside the library the agent may list and import from. `allow_ai` lets an
/// agent ask for the app's own AI suggestion, which spends the user's key (#101).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct McpSettings {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default = "default_mcp_port")]
    pub port: u16,
    /// Bearer token; generated the first time the server is enabled, never empty afterwards.
    #[serde(default)]
    pub token: String,
    #[serde(default)]
    pub allow_writes: bool,
    /// Deleting (to the trash) is a third step; it is only ever on together with writes.
    #[serde(default)]
    pub allow_deletes: bool,
    #[serde(default)]
    pub import_dirs: Vec<PathBuf>,
    /// Agents may run the in-app AI metadata suggestion (ADR-0003 rules apply; needs a key).
    #[serde(default)]
    pub allow_ai: bool,
}

pub const DEFAULT_MCP_PORT: u16 = 7340;
fn default_mcp_port() -> u16 {
    DEFAULT_MCP_PORT
}

impl Default for McpSettings {
    fn default() -> Self {
        McpSettings {
            enabled: false,
            port: DEFAULT_MCP_PORT,
            token: String::new(),
            allow_writes: false,
            allow_deletes: false,
            import_dirs: Vec::new(),
            allow_ai: false,
        }
    }
}

fn schema_v1() -> u32 {
    1
}
fn default_ignore() -> Vec<String> {
    DEFAULT_IGNORE.iter().map(|s| s.to_string()).collect()
}
fn default_containers() -> Vec<String> {
    DEFAULT_CONTAINER_DIRS.iter().map(|s| s.to_string()).collect()
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            schema: 1,
            ignore: default_ignore(),
            container_dirs: default_containers(),
            thumb_location: ThumbLocation::default(),
            ai: AiSettings::default(),
            dismissed_hints: BTreeMap::new(),
            network: NetworkSettings::default(),
            mcp: McpSettings::default(),
            extra: BTreeMap::new(),
        }
    }
}

pub struct SettingsStore {
    path: PathBuf,
    settings: Settings,
    /// `settings.json` did not parse at start: the name its content was kept under.
    set_aside: Option<String>,
}

impl SettingsStore {
    pub fn open(data_dir: &Path) -> Result<SettingsStore> {
        let path = data_dir.join("settings.json");
        let store = crate::fsutil::read_store::<Settings>(&path)?;
        Ok(SettingsStore {
            path,
            settings: store.value,
            set_aside: store.set_aside,
        })
    }

    /// See `fsutil::read_store`: `Some` when the file was broken and the defaults apply.
    pub fn set_aside(&self) -> Option<&str> {
        self.set_aside.as_deref()
    }

    pub fn get(&self) -> &Settings {
        &self.settings
    }

    /// Applies a change and persists it; the in-memory copy is only updated when the write
    /// succeeded, so a full disk never leaves the engine and the file disagreeing.
    pub fn update(&mut self, f: impl FnOnce(&mut Settings)) -> Result<&Settings> {
        let mut next = self.settings.clone();
        f(&mut next);
        let text = serde_json::to_string_pretty(&next).map_err(|e| EngineError::Serde(e.to_string()))?;
        crate::fsutil::write_atomic(&self.path, &self.path.with_extension("json.tmp"), text.as_bytes())?;
        self.settings = next;
        Ok(&self.settings)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn roundtrip_defaults_and_unknown_keys() {
        let t = tempfile::tempdir().unwrap();
        let mut s = SettingsStore::open(t.path()).unwrap();
        assert_eq!(s.get().thumb_location, ThumbLocation::AppData);
        assert!(s.get().ignore.iter().any(|p| p == ".cache"));
        s.update(|s| {
            s.thumb_location = ThumbLocation::Project;
            s.ignore.push("*.bak".into());
        })
        .unwrap();
        // an older/newer app may have written keys we do not know
        let path = t.path().join("settings.json");
        let mut v: serde_json::Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        v["futureKey"] = serde_json::json!({ "a": 1 });
        fs::write(&path, v.to_string()).unwrap();
        let mut again = SettingsStore::open(t.path()).unwrap();
        assert_eq!(again.get().thumb_location, ThumbLocation::Project);
        assert!(again.get().ignore.iter().any(|p| p == "*.bak"));
        again.update(|s| s.container_dirs = vec!["files".into()]).unwrap();
        let text = fs::read_to_string(&path).unwrap();
        assert!(text.contains("futureKey"));
        assert!(text.contains("\"project\""));
        // network features are off until the user turns them on, and the choice survives
        assert!(!again.get().network.fetch_model_pages);
        again.update(|s| s.network.fetch_model_pages = true).unwrap();
        assert!(SettingsStore::open(t.path()).unwrap().get().network.fetch_model_pages);
    }
}
