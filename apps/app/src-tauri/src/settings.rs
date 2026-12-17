//! Settings that belong to this device alone: never synced, never part of the mesh.
//!
//! They live in `settings.json` in the app's data directory, next to (not inside) the core's
//! `scrip` directory. Turning a setting on writes the whole file through a temporary sibling so
//! a crash cannot leave half a JSON document behind. A missing or unreadable file means defaults.

use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};

use serde::{Deserialize, Serialize};

/// File name inside the app's data directory.
pub const FILE_NAME: &str = "settings.json";

/// The persisted settings, with defaults for anything an older build did not write.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct LocalSettings {
    /// Copy the newest text or link clip from another device when the app opens.
    pub auto_copy_newest: bool,
    /// The last clip id copied that way, so a resume does not copy it again.
    pub last_auto_copied: Option<String>,
}

/// This device's settings, kept in memory and written through to disk on every change.
pub struct SettingsStore {
    path: PathBuf,
    state: Mutex<LocalSettings>,
}

impl SettingsStore {
    /// Opens the settings in `data_dir`, falling back to defaults when the file is absent or
    /// unreadable (a corrupt file must not stop the app from opening).
    pub fn open(data_dir: &Path) -> Self {
        let path = data_dir.join(FILE_NAME);
        let state = std::fs::read(&path)
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default();
        Self {
            path,
            state: Mutex::new(state),
        }
    }

    fn lock(&self) -> MutexGuard<'_, LocalSettings> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn auto_copy_newest(&self) -> bool {
        self.lock().auto_copy_newest
    }

    pub fn last_auto_copied(&self) -> Option<String> {
        self.lock().last_auto_copied.clone()
    }

    /// Turns the copy-on-open setting on or off. The last copied clip is kept, so turning it
    /// back on does not copy a clip that was already delivered this way.
    pub fn set_auto_copy_newest(&self, on: bool) -> Result<(), String> {
        let mut state = self.lock();
        let previous = state.auto_copy_newest;
        state.auto_copy_newest = on;
        if let Err(e) = self.save(&state) {
            state.auto_copy_newest = previous;
            return Err(e);
        }
        Ok(())
    }

    /// Records that `id` was copied automatically, so it is not copied again on the next open.
    pub fn remember_auto_copied(&self, id: &str) -> Result<(), String> {
        let mut state = self.lock();
        let previous = state.last_auto_copied.take();
        state.last_auto_copied = Some(id.to_owned());
        if let Err(e) = self.save(&state) {
            state.last_auto_copied = previous;
            return Err(e);
        }
        Ok(())
    }

    fn save(&self, state: &LocalSettings) -> Result<(), String> {
        if let Some(dir) = self.path.parent() {
            std::fs::create_dir_all(dir)
                .map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
        }
        let json = serde_json::to_vec_pretty(state).map_err(|e| e.to_string())?;
        let temporary = self.path.with_extension("json.tmp");
        std::fs::write(&temporary, json)
            .map_err(|e| format!("cannot write {}: {e}", temporary.display()))?;
        std::fs::rename(&temporary, &self.path)
            .map_err(|e| format!("cannot replace {}: {e}", self.path.display()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings_survive_a_restart() -> Result<(), String> {
        let dir = tempfile::tempdir().map_err(|e| e.to_string())?;
        let store = SettingsStore::open(dir.path());
        assert!(!store.auto_copy_newest());
        assert_eq!(store.last_auto_copied(), None);

        store.set_auto_copy_newest(true)?;
        store.remember_auto_copied("0190a1b2-0000-7000-8000-000000000001")?;

        let reopened = SettingsStore::open(dir.path());
        assert!(reopened.auto_copy_newest());
        assert_eq!(
            reopened.last_auto_copied().as_deref(),
            Some("0190a1b2-0000-7000-8000-000000000001")
        );
        Ok(())
    }

    #[test]
    fn a_missing_or_corrupt_file_starts_from_defaults() -> Result<(), String> {
        let dir = tempfile::tempdir().map_err(|e| e.to_string())?;
        assert!(!SettingsStore::open(dir.path()).auto_copy_newest());

        std::fs::write(dir.path().join(FILE_NAME), "{not json").map_err(|e| e.to_string())?;
        let store = SettingsStore::open(dir.path());
        assert!(!store.auto_copy_newest());
        assert_eq!(store.last_auto_copied(), None);
        // It can still be written over.
        store.set_auto_copy_newest(true)?;
        assert!(SettingsStore::open(dir.path()).auto_copy_newest());
        Ok(())
    }

    #[test]
    fn turning_the_setting_off_keeps_the_last_copied_clip() -> Result<(), String> {
        let dir = tempfile::tempdir().map_err(|e| e.to_string())?;
        let store = SettingsStore::open(dir.path());
        store.remember_auto_copied("clip-1")?;
        store.set_auto_copy_newest(true)?;
        store.set_auto_copy_newest(false)?;

        let reopened = SettingsStore::open(dir.path());
        assert!(!reopened.auto_copy_newest());
        assert_eq!(reopened.last_auto_copied().as_deref(), Some("clip-1"));
        Ok(())
    }
}
