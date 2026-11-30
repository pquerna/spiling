// SPDX-FileCopyrightText: 2026 Spiling contributors
// SPDX-License-Identifier: OSL-3.0
// Licensed under the Open Software License version 3.0

//! Atomic crash-recovery draft metadata and directory management for Workbench autosave.
//! The engine remains the single `.spil` writer via `ProjectCommand::Save { copy_only: true }`.

use serde::{Deserialize, Serialize};
use spiling_contracts::{
    geometry::NativePath,
    project::{ProjectId, ProjectRevision},
};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

/// Debounce after the latest dirty project change before writing an automatic recovery draft.
pub(super) const AUTOSAVE_DEBOUNCE: std::time::Duration = std::time::Duration::from_secs(20);

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RecoveryDraft {
    pub path: NativePath,
    pub meta_path: PathBuf,
    pub slot: String,
    pub label: String,
    pub project_id: ProjectId,
    pub revision: ProjectRevision,
    pub saved_unix_secs: u64,
}

pub(super) fn autosave_dir(store: &Path) -> PathBuf {
    store.parent().unwrap_or(store).join("autosave")
}

pub(super) fn slot_token(store: &Path) -> String {
    let raw = store
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("default");
    let clean: String = raw
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    if clean.is_empty() {
        "default".into()
    } else {
        clean
    }
}

pub(super) fn next_draft_paths(
    store: &Path,
    nonce: u64,
) -> Result<(PathBuf, PathBuf, NativePath), String> {
    let dir = autosave_dir(store);
    std::fs::create_dir_all(&dir).map_err(|e| format!("Cannot create autosave directory: {e}"))?;
    let slot = slot_token(store);
    let stamp = unix_secs();
    let pid = std::process::id();
    let stem = format!("draft-{slot}-{stamp}-{pid}-{nonce}");
    let spil_path = dir.join(format!("{stem}.spil"));
    let meta_path = dir.join(format!("{stem}.meta.json"));
    let native = NativePath::from_os_str(spil_path.as_os_str())
        .map_err(|e| format!("Invalid autosave draft path: {e}"))?;
    Ok((spil_path, meta_path, native))
}

pub(super) fn write_meta_atomic(meta_path: &Path, draft: &RecoveryDraft) -> Result<(), String> {
    let bytes = serde_json::to_vec(draft)
        .map_err(|e| format!("Cannot serialize autosave metadata: {e}"))?;
    let tmp = meta_path.with_extension("json.tmp");
    std::fs::write(&tmp, &bytes).map_err(|e| format!("Cannot write autosave metadata: {e}"))?;
    std::fs::rename(&tmp, meta_path)
        .map_err(|e| format!("Cannot commit autosave metadata: {e}"))?;
    Ok(())
}

pub(super) fn remove_draft_files(spil_path: &Path, meta_path: &Path) {
    let _ = std::fs::remove_file(meta_path);
    let _ = std::fs::remove_file(spil_path);
    let mut wal = spil_path.as_os_str().to_os_string();
    wal.push("-wal");
    let _ = std::fs::remove_file(&wal);
    let mut shm = spil_path.as_os_str().to_os_string();
    shm.push("-shm");
    let _ = std::fs::remove_file(&shm);
}

fn slot_lock_is_live(store_parent: &Path, slot: &str) -> bool {
    if slot.is_empty() || slot.contains(['/', '\\']) || slot == "." || slot == ".." {
        return false;
    }
    let dir = store_parent.join(slot);
    if !dir.is_dir() {
        return false;
    }
    for lock_name in ["workbench-slot.lock", "owner.lock"] {
        let lock_path = dir.join(lock_name);
        if !lock_path.exists() {
            continue;
        }
        let Ok(file) = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&lock_path)
        else {
            continue;
        };
        if file.try_lock().is_err() {
            return true;
        }
    }
    false
}

/// Scan the shared autosave directory across all window slots and return the
/// newest recoverable draft that does not belong to another currently running
/// Workbench window.
pub(super) fn scan_latest(store: &Path) -> Option<RecoveryDraft> {
    let parent = store.parent().unwrap_or(store);
    let dir = autosave_dir(store);
    let my_slot = slot_token(store);
    let entries = std::fs::read_dir(dir).ok()?;
    let mut best: Option<RecoveryDraft> = None;
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if !name.starts_with("draft-") || !name.ends_with(".meta.json") {
            continue;
        }
        let Ok(bytes) = std::fs::read(&path) else {
            continue;
        };
        let Ok(draft) = serde_json::from_slice::<RecoveryDraft>(&bytes) else {
            continue;
        };
        if draft.slot != my_slot && slot_lock_is_live(parent, &draft.slot) {
            continue;
        }
        let Ok(spil_os) = draft.path.to_os_string() else {
            continue;
        };
        if !Path::new(&spil_os).is_file() {
            continue;
        }
        let better = best.as_ref().is_none_or(|old| {
            (draft.saved_unix_secs, draft.revision.0) > (old.saved_unix_secs, old.revision.0)
        });
        if better {
            best = Some(draft);
        }
    }
    best
}

pub(super) fn unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn autosave_meta_roundtrip_scan_latest_and_cleanup() {
        let dir = tempfile::tempdir().unwrap();
        let store = dir.path().join("engine-operations");
        let (spil1, meta1, native1) = next_draft_paths(&store, 1).unwrap();
        std::fs::write(&spil1, b"fake-spil-1").unwrap();
        let d1 = RecoveryDraft {
            path: native1,
            meta_path: meta1.clone(),
            slot: slot_token(&store),
            label: "Bracket.spil".into(),
            project_id: ProjectId::new(),
            revision: ProjectRevision(2),
            saved_unix_secs: 100,
        };
        write_meta_atomic(&meta1, &d1).unwrap();

        let (spil2, meta2, native2) = next_draft_paths(&store, 2).unwrap();
        std::fs::write(&spil2, b"fake-spil-2").unwrap();
        let d2 = RecoveryDraft {
            path: native2,
            meta_path: meta2.clone(),
            slot: slot_token(&store),
            label: "Bracket.spil".into(),
            project_id: d1.project_id.clone(),
            revision: ProjectRevision(5),
            saved_unix_secs: 200,
        };
        write_meta_atomic(&meta2, &d2).unwrap();

        assert_eq!(scan_latest(&store), Some(d2));
        remove_draft_files(&spil2, &meta2);
        assert_eq!(scan_latest(&store), Some(d1));
        remove_draft_files(&spil1, &meta1);
        assert_eq!(scan_latest(&store), None);
    }

    #[test]
    fn multi_window_crashed_draft_is_recovered_while_live_window_draft_is_skipped() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().join("engine-operations");
        let (win1, lock1) = crate::host::select_available_store(&base);
        let (win2, lock2) = crate::host::select_available_store(&base);
        assert_eq!(win1, base);
        assert_eq!(win2, dir.path().join("engine-operations-window-2"));
        assert!(lock1.is_some() && lock2.is_some());

        // Window 2 writes a draft while still running.
        let (spil2, meta2, native2) = next_draft_paths(&win2, 1).unwrap();
        std::fs::write(&spil2, b"fake-win2").unwrap();
        let draft2 = RecoveryDraft {
            path: native2,
            meta_path: meta2.clone(),
            slot: slot_token(&win2),
            label: "Window2.spil".into(),
            project_id: ProjectId::new(),
            revision: ProjectRevision(9),
            saved_unix_secs: 300,
        };
        write_meta_atomic(&meta2, &draft2).unwrap();

        // While Window 2 holds its slot lock, Window 1 must NOT treat Window 2's active draft as crashed.
        assert_eq!(scan_latest(&win1), None);

        // Once Window 2 crashes (releases its lock), Window 1 discovers and recovers Window 2's draft!
        drop(lock2);
        assert_eq!(scan_latest(&win1), Some(draft2));
        drop(lock1);
    }
}
