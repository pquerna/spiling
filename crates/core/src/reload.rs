// SPDX-FileCopyrightText: 2026 Spiling contributors
// SPDX-License-Identifier: OSL-3.0
// Licensed under the Open Software License version 3.0

//! Atomic single-transaction CAD revision reload (`v1 -> v2`) inside `spiling-core`.
//!
//! Replaces `old_definition_id` with `new_source` across every print layout,
//! occurrence, surface overlay, process document, semantic face rule, surface
//! color construction, and analysis case using the explicit `face_remapping`
//! table. Invalidates stale compiled manufacturing/analysis outputs atomically
//! while keeping Undo/Redo 100% lossless in one transaction.

use super::*;
use std::collections::{BTreeMap, BTreeSet};

fn remap_face(face_id: &FaceId, remapping: &BTreeMap<FaceId, Option<FaceId>>) -> Option<FaceId> {
    match remapping.get(face_id) {
        Some(mapped) => mapped.clone(),
        // Any face absent from the remapping table is treated as removed
        // (no invented identity preservation across changed CAD revisions).
        None => None,
    }
}

pub(crate) fn apply_reload_definition(
    snapshot: &mut Snapshot,
    old_definition_id: &DefinitionId,
    new_source: Arc<SourceAsset>,
    face_remapping: &BTreeMap<FaceId, Option<FaceId>>,
) -> Result<(), ProjectError> {
    if !snapshot.sources.contains_key(old_definition_id) {
        return Err(invalid("cannot reload unknown definition"));
    }
    let new_def_id = new_source.record.definition_id.clone();
    let new_hash = new_source.record.provenance.source_hash.clone();

    // 1. Replace source definition entry cleanly.
    if &new_def_id != old_definition_id {
        snapshot.sources.remove(old_definition_id);
    }
    snapshot.sources.insert(new_def_id.clone(), new_source);

    // 2. Update every occurrence across every print layout, collecting affected
    //    occurrence IDs so face-bound manufacturing rules remap cleanly.
    let mut affected_occurrences: BTreeSet<OccurrenceId> = BTreeSet::new();
    for layout in &mut snapshot.layouts {
        let mut layout_affected: BTreeSet<OccurrenceId> = BTreeSet::new();
        for (occ_id, occ) in &mut layout.occurrences {
            if &occ.definition_id == old_definition_id {
                occ.definition_id = new_def_id.clone();
                affected_occurrences.insert(*occ_id);
                layout_affected.insert(*occ_id);
            }
        }
        if layout_affected.is_empty() {
            continue;
        }
        // Invalidate compiled manufacturing artifact for affected layouts.
        layout.manufacturing_artifact = None;

        // Remap semantic face rules & surface color constructions on intent.
        if let Some(intent_arc) = layout.manufacturing_intent.as_mut() {
            let intent = Arc::make_mut(intent_arc);
            intent.recipe.face_rules.retain_mut(|rule| {
                if !layout_affected.contains(&rule.occurrence_id) {
                    return true;
                }
                if let Some(new_face) = remap_face(&rule.face_id, face_remapping) {
                    rule.face_id = new_face;
                    true
                } else {
                    false
                }
            });
            if let JobWorkflow::FixedDualMarlin { job } = &mut intent.printer.workflow {
                job.surface_constructions.retain_mut(|c| {
                    if &c.definition_id != old_definition_id {
                        return true;
                    }
                    c.definition_id = new_def_id.clone();
                    c.source_hash = new_hash.clone();
                    c.faces.retain_mut(|f| {
                        if let Some(new_face) = remap_face(&f.face_id, face_remapping) {
                            f.face_id = new_face;
                            true
                        } else {
                            false
                        }
                    });
                    !c.faces.is_empty()
                });
            }
        }
    }

    // 3. Remap project-wide SurfaceOverlays (scope + face_id) and prune removed faces.
    if snapshot
        .surface_overlays
        .layers
        .iter()
        .any(|layer| match &layer.scope {
            SurfaceScope::Definition { definition_id } => definition_id == old_definition_id,
            SurfaceScope::Occurrence {
                occurrence_id,
                expected_definition_id,
            } => {
                expected_definition_id == old_definition_id
                    || affected_occurrences.contains(occurrence_id)
            }
        })
    {
        let overlays = Arc::make_mut(&mut snapshot.surface_overlays);
        overlays.layers.retain_mut(|layer| {
            let matches_def = match &mut layer.scope {
                SurfaceScope::Definition { definition_id } => {
                    if definition_id == old_definition_id {
                        *definition_id = new_def_id.clone();
                        true
                    } else {
                        false
                    }
                }
                SurfaceScope::Occurrence {
                    occurrence_id,
                    expected_definition_id,
                } => {
                    if expected_definition_id == old_definition_id
                        || affected_occurrences.contains(occurrence_id)
                    {
                        *expected_definition_id = new_def_id.clone();
                        true
                    } else {
                        false
                    }
                }
            };
            if !matches_def {
                return true;
            }
            if let Some(new_face) = remap_face(&layer.face_id, face_remapping) {
                layer.face_id = new_face;
                true
            } else {
                false
            }
        });
    }

    // 4. Update ProcessDocument definition scopes (box regions stay valid in part coords).
    if snapshot
        .process_document
        .layers
        .iter()
        .any(|layer| match &layer.scope {
            SurfaceScope::Definition { definition_id } => definition_id == old_definition_id,
            SurfaceScope::Occurrence {
                occurrence_id,
                expected_definition_id,
            } => {
                expected_definition_id == old_definition_id
                    || affected_occurrences.contains(occurrence_id)
            }
        })
    {
        let doc = Arc::make_mut(&mut snapshot.process_document);
        for layer in &mut doc.layers {
            match &mut layer.scope {
                SurfaceScope::Definition { definition_id } => {
                    if definition_id == old_definition_id {
                        *definition_id = new_def_id.clone();
                    }
                }
                SurfaceScope::Occurrence {
                    occurrence_id,
                    expected_definition_id,
                } => {
                    if expected_definition_id == old_definition_id
                        || affected_occurrences.contains(occurrence_id)
                    {
                        *expected_definition_id = new_def_id.clone();
                    }
                }
            }
        }
    }

    // 5. Remap AnalysisCases referencing `old_definition_id` and drop stale results.
    if snapshot
        .analysis
        .cases
        .iter()
        .any(|rec| &rec.case.definition_id == old_definition_id)
    {
        let analysis = Arc::make_mut(&mut snapshot.analysis);
        let mut invalidated_cases: BTreeSet<spiling_contracts::analysis::AnalysisCaseId> =
            BTreeSet::new();
        for rec in &mut analysis.cases {
            if &rec.case.definition_id != old_definition_id {
                continue;
            }
            rec.case.definition_id = new_def_id.clone();
            rec.case.source_hash = new_hash.clone();
            rec.case.loads.retain_mut(|load| {
                if let Some(new_face) = remap_face(&load.face_id, face_remapping) {
                    load.face_id = new_face;
                    true
                } else {
                    false
                }
            });
            rec.case.restraints.retain_mut(|r| {
                if let Some(new_face) = remap_face(&r.face_id, face_remapping) {
                    r.face_id = new_face;
                    true
                } else {
                    false
                }
            });
            rec.case.fasteners.retain_mut(|f| {
                let mut ok = true;
                for bore in &mut f.hole.bore_faces {
                    if let Some(new_face) = remap_face(bore, face_remapping) {
                        *bore = new_face;
                    } else {
                        ok = false;
                    }
                }
                for cap in &mut f.hole.cap_faces {
                    if let Some(new_face) = remap_face(cap, face_remapping) {
                        *cap = new_face;
                    } else {
                        ok = false;
                    }
                }
                ok
            });
            invalidated_cases.insert(rec.case.id.clone());
        }
        analysis
            .results
            .retain(|res| !invalidated_cases.contains(&res.case_id));
        let keep_hashes: BTreeSet<SourceHash> =
            analysis.results.iter().map(|r| r.hash.clone()).collect();
        snapshot
            .analysis_results
            .retain(|h, _| keep_hashes.contains(h));
    }

    Ok(())
}
