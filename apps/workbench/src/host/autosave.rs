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
    pub label: String,
    pub project_id: ProjectId,
    pub revision: ProjectRevision,
    pub saved_unix_secs: u64,
}

pub(super) fn autosave_dir(store: &Path) -> PathBuf {
    store.parent().unwrap_or(store).join("autosave")
}

fn slot_token(store: &Path) -> String {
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

pub(super) fn scan_latest(store: &Path) -> Option<RecoveryDraft> {
    let dir = autosave_dir(store);
    let prefix = format!("draft-{}-", slot_token(store));
    let entries = std::fs::read_dir(dir).ok()?;
    let mut best: Option<RecoveryDraft> = None;
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if !name.starts_with(&prefix) || !name.ends_with(".meta.json") {
            continue;
        }
        let Ok(bytes) = std::fs::read(&path) else {
            continue;
        };
        let Ok(draft) = serde_json::from_slice::<RecoveryDraft>(&bytes) else {
            continue;
        };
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
}
