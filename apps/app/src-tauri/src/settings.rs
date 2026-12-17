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
    /// Copy the newest text, link or image clip from another device when the app opens.
    pub auto_copy_newest: bool,
    /// The last clip id copied that way, so a resume does not copy it again.
    pub last_auto_copied: Option<String>,
    /// Add what the clipboard holds (text or an image) as a clip when the app opens.
    pub auto_add_copied: bool,
    /// Hash of the content that setting added last, so a restart does not add it again.
    pub last_auto_added: Option<String>,
    /// Hash of the last content the app put on the clipboard itself, so opening the app does not
    /// turn Scrip's own copy (copy-on-open or the copy button) back into a clip.
    pub last_written_hash: Option<String>,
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

    pub fn auto_add_copied(&self) -> bool {
        self.lock().auto_add_copied
    }

    pub fn last_auto_added(&self) -> Option<String> {
        self.lock().last_auto_added.clone()
    }

    /// Turns the add-on-open setting on or off. The last added text is kept, so turning it back
    /// on does not add something that was already added this way.
    pub fn set_auto_add_copied(&self, on: bool) -> Result<(), String> {
        let mut state = self.lock();
        let previous = state.auto_add_copied;
        state.auto_add_copied = on;
        if let Err(e) = self.save(&state) {
            state.auto_add_copied = previous;
            return Err(e);
        }
        Ok(())
    }

    /// Records the hash of the content added from the clipboard, so a restart does not add it
    /// again.
    pub fn remember_auto_added(&self, hash: &str) -> Result<(), String> {
        let mut state = self.lock();
        let previous = state.last_auto_added.take();
        state.last_auto_added = Some(hash.to_owned());
        if let Err(e) = self.save(&state) {
            state.last_auto_added = previous;
            return Err(e);
        }
        Ok(())
    }

    pub fn last_written_hash(&self) -> Option<String> {
        self.lock().last_written_hash.clone()
    }

    /// Records the hash of content the app put on the clipboard itself.
    pub fn remember_written(&self, hash: &str) -> Result<(), String> {
        let mut state = self.lock();
        let previous = state.last_written_hash.take();
        state.last_written_hash = Some(hash.to_owned());
        if let Err(e) = self.save(&state) {
            state.last_written_hash = previous;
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

    #[test]
    fn the_add_on_open_setting_and_its_hashes_survive_a_restart() -> Result<(), String> {
        let dir = tempfile::tempdir().map_err(|e| e.to_string())?;
        let store = SettingsStore::open(dir.path());
        assert!(!store.auto_add_copied());
        assert_eq!(store.last_auto_added(), None);
        assert_eq!(store.last_written_hash(), None);

        store.set_auto_add_copied(true)?;
        store.remember_auto_added("hash-added")?;
        store.remember_written("hash-written")?;

        let reopened = SettingsStore::open(dir.path());
        assert!(reopened.auto_add_copied());
        assert_eq!(reopened.last_auto_added().as_deref(), Some("hash-added"));
        assert_eq!(
            reopened.last_written_hash().as_deref(),
            Some("hash-written")
        );
        Ok(())
    }

    #[test]
    fn turning_add_on_open_off_keeps_the_last_added_text() -> Result<(), String> {
        let dir = tempfile::tempdir().map_err(|e| e.to_string())?;
        let store = SettingsStore::open(dir.path());
        store.remember_auto_added("hash-added")?;
        store.set_auto_add_copied(true)?;
        store.set_auto_add_copied(false)?;

        let reopened = SettingsStore::open(dir.path());
        assert!(!reopened.auto_add_copied());
        assert_eq!(reopened.last_auto_added().as_deref(), Some("hash-added"));
        Ok(())
    }

    #[test]
    fn an_older_file_without_the_new_fields_reads_as_off() -> Result<(), String> {
        let dir = tempfile::tempdir().map_err(|e| e.to_string())?;
        std::fs::write(
            dir.path().join(FILE_NAME),
            r#"{"autoCopyNewest":true,"lastAutoCopied":"clip-1"}"#,
        )
        .map_err(|e| e.to_string())?;
        let store = SettingsStore::open(dir.path());
        assert!(store.auto_copy_newest());
        assert!(!store.auto_add_copied());
        assert_eq!(store.last_auto_added(), None);
        assert_eq!(store.last_written_hash(), None);
        Ok(())
    }
}
