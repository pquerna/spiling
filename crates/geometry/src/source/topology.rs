// SPDX-FileCopyrightText: 2026 Spiling contributors
// SPDX-License-Identifier: OSL-3.0
// Licensed under the Open Software License version 3.0

use super::{
    normalize::{cross, dot, normal, sub},
    *,
};
use spiling_model_import::Mesh;
use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
// Contiguous incidence keeps edge and use order deterministic without one tree
// node and heap allocation per edge. Sort by triangle as well as endpoints so
// coincident-sheet pairing retains the original input order.
#[derive(Clone, Copy)]
struct EdgeUse {
    edge: (u32, u32),
    triangle: usize,
    forward: bool,
}
struct EdgeUses(Vec<EdgeUse>);
impl EdgeUses {
    fn groups(&self) -> impl Iterator<Item = &[EdgeUse]> {
        self.0.chunk_by(|a, b| a.edge == b.edge)
    }
    fn count(&self, edge: (u32, u32)) -> usize {
        let first = self.0.partition_point(|u| u.edge < edge);
        let end = self.0.partition_point(|u| u.edge <= edge);
        end - first
    }
}
pub(super) type Adjacency = Vec<Vec<(usize, bool)>>;

fn edges(triangles: &[[u32; 3]], cancel: &AtomicBool) -> Result<EdgeUses, GeometryError> {
    let mut uses = Vec::new();
    uses.try_reserve_exact(triangles.len().checked_mul(3).ok_or_else(|| {
        GeometryError::new(
            GeometryErrorCode::ResourceLimit,
            "source edge count overflow",
        )
    })?)
    .map_err(|_| {
        GeometryError::new(
            GeometryErrorCode::ResourceLimit,
            "source edge allocation failed",
        )
    })?;
    for (i, t) in triangles.iter().enumerate() {
        if i % 1024 == 0 {
            crate::check_cancel(cancel)?;
        }
        for a in 0..3 {
            let (v, w) = (t[a], t[(a + 1) % 3]);
            uses.push(EdgeUse {
                edge: (v.min(w), v.max(w)),
                triangle: i,
                forward: v < w,
            });
        }
    }
    uses.sort_unstable_by_key(|u| (u.edge, u.triangle));
    crate::check_cancel(cancel)?;
    Ok(EdgeUses(uses))
}
fn adjacency(
    triangles: &[[u32; 3]],
    partition: bool,
    cancel: &AtomicBool,
) -> Result<Adjacency, GeometryError> {
    edge_adjacency(
        triangles.len(),
        &edges(triangles, cancel)?,
        partition,
        cancel,
    )
}
fn edge_adjacency(
    triangle_count: usize,
    incidence: &EdgeUses,
    partition: bool,
    cancel: &AtomicBool,
) -> Result<Adjacency, GeometryError> {
    let mut result = vec![Vec::new(); triangle_count];
    for (index, uses) in incidence.groups().enumerate() {
        if index % 1024 == 0 {
            crate::check_cancel(cancel)?;
        }
        let mut connect = |a: &EdgeUse, b: &EdgeUse| {
            let opposite = a.forward == b.forward;
            result[a.triangle].push((b.triangle, opposite));
            result[b.triangle].push((a.triangle, opposite));
        };
        if uses.len() == 2 {
            connect(&uses[0], &uses[1]);
        } else if partition && uses.len().is_multiple_of(2) {
            let a: Vec<_> = uses.iter().filter(|u| u.forward).collect();
            let b: Vec<_> = uses.iter().filter(|u| !u.forward).collect();
            if a.len() != b.len() {
                return Err(invalid(
                    "nonmanifold source has unresolved edge orientation",
                ));
            }
            // Stable candidate pairing preserves exported component order. Each
            // proposed shell is checked independently below before composition.
            for (a, b) in a.into_iter().zip(b) {
                connect(a, b);
            }
        } else {
            return Err(invalid(
                "mesh has open or nonmanifold edges; material closure is unresolved",
            ));
        }
    }
    for neighbours in &mut result {
        neighbours.sort_unstable();
    }
    Ok(result)
}
fn subset(positions: &[[f64; 3]], triangles: &[[u32; 3]], group: &[usize]) -> Mesh {
    // IDs are assigned on first triangle use, never map iteration. Hash lookup
    // preserves that order while avoiding a tree search for every corner.
    let mut map = HashMap::with_capacity(group.len().min(positions.len()));
    let mut mesh = Mesh::default();
    for &i in group {
        mesh.triangles.push(triangles[i].map(|id| {
            *map.entry(id).or_insert_with(|| {
                let next = mesh.vertices.len() as u32;
                mesh.vertices.push(positions[id as usize]);
                next
            })
        }));
    }
    mesh
}
/// Exact-coordinate topology first; bounded crack closure only at an open
/// boundary, with mutually unique partner vertices and full closure afterward.
fn weld_boundary(
    mesh: &mut Mesh,
    incidence: &EdgeUses,
    findings: &mut Vec<ImportFinding>,
    cancel: &AtomicBool,
) -> Result<bool, GeometryError> {
    let boundary: BTreeSet<_> = incidence
        .groups()
        .filter(|uses| uses.len() == 1)
        .flat_map(|uses| [uses[0].edge.0, uses[0].edge.1])
        .collect();
    if boundary.is_empty() {
        return Ok(false);
    }
    let tolerance = TolerantPolicy::default().join_mm;
    let mut bins = BTreeMap::<[i64; 3], Vec<u32>>::new();
    let mut partners = BTreeMap::new();
    let key = |p: [f64; 3]| p.map(|v| (v / tolerance).floor() as i64);
    for &v in &boundary {
        bins.entry(key(mesh.vertices[v as usize]))
            .or_default()
            .push(v);
    }
    for &a in &boundary {
        crate::check_cancel(cancel)?;
        let p = mesh.vertices[a as usize];
        let cell = key(p);
        let mut candidates = Vec::new();
        for x in -1..=1 {
            for y in -1..=1 {
                for z in -1..=1 {
                    let Some(cx) = cell[0].checked_add(x) else {
                        continue;
                    };
                    let Some(cy) = cell[1].checked_add(y) else {
                        continue;
                    };
                    let Some(cz) = cell[2].checked_add(z) else {
                        continue;
                    };
                    for &b in bins.get(&[cx, cy, cz]).into_iter().flatten() {
                        let d = sub(p, mesh.vertices[b as usize]);
                        if a != b && dot(d, d).sqrt() <= tolerance {
                            candidates.push(b);
                        }
                    }
                }
            }
        }
        if candidates.len() == 1 {
            partners.insert(a, candidates[0]);
        }
    }
    let mut changed = Vec::new();
    let mut remap = BTreeMap::new();
    let mut maximum = 0_f64;
    for (&a, &b) in &partners {
        if a < b && partners.get(&b) == Some(&a) {
            let pa = mesh.vertices[a as usize];
            let pb = mesh.vertices[b as usize];
            let d = sub(pa, pb);
            maximum = maximum.max(dot(d, d).sqrt());
            changed.extend([pa, pb]);
            remap.insert(b, a);
        }
    }
    for t in &mut mesh.triangles {
        for v in t {
            if let Some(&a) = remap.get(v) {
                *v = a;
            }
        }
    }
    if !changed.is_empty() {
        findings.push(finding(ImportFindingKind::Changed, ImportFindingCode::BoundaryWeld,
            (changed.len()/2) as u32, "Boundary joins", "Paired open-boundary vertices joined within the source join tolerance; resulting material closure checked.", Some(point_bounds(&changed)?), Some(maximum)));
    }
    Ok(!changed.is_empty())
}
const OPT_IN_REPAIR_WELD_MM: f64 = 0.25;
const OPT_IN_REPAIR_T_JUNCTION_MM: f64 = 0.25;
const OPT_IN_REPAIR_MAX_HOLE_EDGES: usize = 256;

fn remove_degenerate_and_duplicate_facets(
    mesh: &mut Mesh,
    cancel: &AtomicBool,
) -> Result<u32, GeometryError> {
    let before = mesh.triangles.len();
    mesh.triangles
        .retain(|&t| normal(&mesh.vertices, t).is_some());
    let mut seen = BTreeSet::<[u32; 3]>::new();
    mesh.triangles.retain(|t| {
        let min = (0..3).min_by_key(|&i| t[i]).unwrap();
        let key = [t[min], t[(min + 1) % 3], t[(min + 2) % 3]];
        seen.insert(key)
    });
    crate::check_cancel(cancel)?;
    Ok((before.saturating_sub(mesh.triangles.len())) as u32)
}

fn strip_dangling_fins(
    mesh: &mut Mesh,
    incidence: &EdgeUses,
    changed: &mut Vec<[f64; 3]>,
    cancel: &AtomicBool,
) -> Result<u32, GeometryError> {
    let mut removed = 0u32;
    let mut keep = vec![true; mesh.triangles.len()];
    for (i, t) in mesh.triangles.iter().enumerate() {
        if i % 1024 == 0 {
            crate::check_cancel(cancel)?;
        }
        let mut has_open = false;
        let mut has_nonmanifold = false;
        for a in 0..3 {
            let (v, w) = (t[a], t[(a + 1) % 3]);
            let count = incidence.count((v.min(w), v.max(w)));
            if count == 1 {
                has_open = true;
            } else if count > 2 {
                has_nonmanifold = true;
            }
        }
        if has_open && has_nonmanifold {
            keep[i] = false;
            changed.extend(t.map(|v| mesh.vertices[v as usize]));
            removed = removed.saturating_add(1);
        }
    }
    if removed > 0 {
        let mut idx = 0usize;
        mesh.triangles.retain(|_| {
            let k = keep[idx];
            idx += 1;
            k
        });
    }
    Ok(removed)
}

fn repair_weld_open_boundaries(
    mesh: &mut Mesh,
    incidence: &EdgeUses,
    tolerance: f64,
    changed: &mut Vec<[f64; 3]>,
    max_displacement: &mut f64,
    cancel: &AtomicBool,
) -> Result<u32, GeometryError> {
    let boundary: Vec<u32> = incidence
        .groups()
        .filter(|uses| uses.len() == 1)
        .flat_map(|uses| [uses[0].edge.0, uses[0].edge.1])
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    if boundary.len() < 2 {
        return Ok(0);
    }
    let mut bins = BTreeMap::<[i64; 3], Vec<u32>>::new();
    let key = |p: [f64; 3]| p.map(|v| (v / tolerance).floor() as i64);
    for &v in &boundary {
        bins.entry(key(mesh.vertices[v as usize]))
            .or_default()
            .push(v);
    }
    let mut parent: BTreeMap<u32, u32> = boundary.iter().map(|&v| (v, v)).collect();
    let find = |parent: &mut BTreeMap<u32, u32>, mut v: u32| -> u32 {
        while let Some(&p) = parent.get(&v) {
            if p == v {
                break;
            }
            v = p;
        }
        v
    };
    let mut pairs = Vec::<(f64, u32, u32)>::new();
    for &a in &boundary {
        crate::check_cancel(cancel)?;
        let pa = mesh.vertices[a as usize];
        let cell = key(pa);
        for dx in -1..=1 {
            for dy in -1..=1 {
                for dz in -1..=1 {
                    let (Some(cx), Some(cy), Some(cz)) = (
                        cell[0].checked_add(dx),
                        cell[1].checked_add(dy),
                        cell[2].checked_add(dz),
                    ) else {
                        continue;
                    };
                    for &b in bins.get(&[cx, cy, cz]).into_iter().flatten() {
                        if b <= a {
                            continue;
                        }
                        let d = sub(pa, mesh.vertices[b as usize]);
                        let dist = dot(d, d).sqrt();
                        if dist <= tolerance {
                            pairs.push((dist, a, b));
                        }
                    }
                }
            }
        }
    }
    pairs.sort_by(|x, y| x.0.total_cmp(&y.0).then(x.1.cmp(&y.1)).then(x.2.cmp(&y.2)));
    for (dist, a, b) in pairs {
        let ra = find(&mut parent, a);
        let rb = find(&mut parent, b);
        if ra != rb {
            let (lo, hi) = if ra < rb { (ra, rb) } else { (rb, ra) };
            let span = sub(mesh.vertices[lo as usize], mesh.vertices[hi as usize]);
            if dot(span, span).sqrt() <= tolerance {
                parent.insert(hi, lo);
                *max_displacement = max_displacement.max(dist);
            }
        }
    }
    let mut remap = BTreeMap::new();
    for &v in &boundary {
        let root = find(&mut parent, v);
        if root != v {
            changed.push(mesh.vertices[v as usize]);
            changed.push(mesh.vertices[root as usize]);
            remap.insert(v, root);
        }
    }
    if remap.is_empty() {
        return Ok(0);
    }
    for t in &mut mesh.triangles {
        for v in t {
            if let Some(&target) = remap.get(v) {
                *v = target;
            }
        }
    }
    let _ = remove_degenerate_and_duplicate_facets(mesh, cancel)?;
    Ok(remap.len() as u32)
}

fn repair_split_t_junctions(
    mesh: &mut Mesh,
    incidence: &EdgeUses,
    tolerance: f64,
    changed: &mut Vec<[f64; 3]>,
    max_displacement: &mut f64,
    cancel: &AtomicBool,
) -> Result<u32, GeometryError> {
    let mut open_edges = Vec::<(usize, u32, u32)>::new();
    let mut open_verts = BTreeSet::<u32>::new();
    for uses in incidence.groups() {
        if uses.len() == 1 {
            let u = uses[0];
            let (a, b) = if u.forward {
                u.edge
            } else {
                (u.edge.1, u.edge.0)
            };
            open_edges.push((u.triangle, a, b));
            open_verts.insert(a);
            open_verts.insert(b);
        }
    }
    if open_edges.is_empty() || open_verts.len() < 3 {
        return Ok(0);
    }
    let mut splits = BTreeMap::<usize, (u32, u32, u32, f64)>::new();
    for (tri_idx, a, b) in open_edges {
        crate::check_cancel(cancel)?;
        if splits.contains_key(&tri_idx) {
            continue;
        }
        let pa = mesh.vertices[a as usize];
        let pb = mesh.vertices[b as usize];
        let ab = sub(pb, pa);
        let ab_len2 = dot(ab, ab);
        if ab_len2 <= 1e-12 {
            continue;
        }
        let ab_len = ab_len2.sqrt();
        let mut best: Option<(f64, u32)> = None;
        for &p in &open_verts {
            if p == a || p == b {
                continue;
            }
            let pp = mesh.vertices[p as usize];
            let ap = sub(pp, pa);
            let t = dot(ap, ab) / ab_len2;
            if !(0.005..=0.995).contains(&t) {
                continue;
            }
            let proj = [pa[0] + ab[0] * t, pa[1] + ab[1] * t, pa[2] + ab[2] * t];
            let diff = sub(pp, proj);
            let dist = dot(diff, diff).sqrt();
            if dist <= tolerance && dist < ab_len * 0.25 && best.is_none_or(|(d, _)| dist < d) {
                best = Some((dist, p));
            }
        }
        if let Some((dist, p)) = best {
            splits.insert(tri_idx, (a, b, p, dist));
        }
    }
    if splits.is_empty() {
        return Ok(0);
    }
    let mut new_tris = Vec::with_capacity(splits.len());
    let mut split_count = 0u32;
    for (tri_idx, (a, b, p, dist)) in splits {
        let tri = mesh.triangles[tri_idx];
        let Some(c) = tri.into_iter().find(|&v| v != a && v != b) else {
            continue;
        };
        if c == p {
            continue;
        }
        // Preserve original winding (a -> b -> c) as (a -> p -> c) and (p -> b -> c).
        let t1 = [a, p, c];
        let t2 = [p, b, c];
        if normal(&mesh.vertices, t1).is_some() && normal(&mesh.vertices, t2).is_some() {
            mesh.triangles[tri_idx] = t1;
            new_tris.push(t2);
            changed.push(mesh.vertices[p as usize]);
            *max_displacement = max_displacement.max(dist);
            split_count = split_count.saturating_add(1);
        }
    }
    mesh.triangles.extend(new_tris);
    Ok(split_count)
}

fn repair_patch_open_holes(
    mesh: &mut Mesh,
    incidence: &EdgeUses,
    changed: &mut Vec<[f64; 3]>,
    cancel: &AtomicBool,
) -> Result<u32, GeometryError> {
    // Collect directed boundary half-edges (a -> b) from single-use edges.
    // The cap must run along (b -> a) so every boundary edge becomes 2-use
    // with opposite half-edge orientation.
    let mut next_map = BTreeMap::<u32, Vec<u32>>::new();
    for uses in incidence.groups() {
        if uses.len() == 1 {
            let u = uses[0];
            let (a, b) = if u.forward {
                u.edge
            } else {
                (u.edge.1, u.edge.0)
            };
            // Reverse direction (b -> a) for the closing cap loop.
            next_map.entry(b).or_default().push(a);
        }
    }
    if next_map.is_empty() {
        return Ok(0);
    }
    let mut used = BTreeSet::<(u32, u32)>::new();
    let mut added_tris = Vec::<[u32; 3]>::new();
    let starts: Vec<u32> = next_map.keys().copied().collect();
    for start in starts {
        crate::check_cancel(cancel)?;
        let Some(outs) = next_map.get(&start) else {
            continue;
        };
        for &first_next in outs {
            if !used.insert((start, first_next)) {
                continue;
            }
            let mut loop_verts = vec![start];
            let mut curr = first_next;
            let mut closed = false;
            while loop_verts.len() <= OPT_IN_REPAIR_MAX_HOLE_EDGES {
                if curr == start {
                    closed = true;
                    break;
                }
                if loop_verts.contains(&curr) {
                    break;
                }
                loop_verts.push(curr);
                let next_candidate = next_map
                    .get(&curr)
                    .and_then(|cands| cands.iter().copied().find(|&n| !used.contains(&(curr, n))));
                let Some(next) = next_candidate else {
                    break;
                };
                used.insert((curr, next));
                curr = next;
            }
            if !closed || loop_verts.len() < 3 || loop_verts.len() > OPT_IN_REPAIR_MAX_HOLE_EDGES {
                continue;
            }
            // Newell normal of the closing cap loop.
            let mut n_loop = [0.0; 3];
            for idx in 0..loop_verts.len() {
                let p = mesh.vertices[loop_verts[idx] as usize];
                let q = mesh.vertices[loop_verts[(idx + 1) % loop_verts.len()] as usize];
                n_loop[0] += (p[1] - q[1]) * (p[2] + q[2]);
                n_loop[1] += (p[2] - q[2]) * (p[0] + q[0]);
                n_loop[2] += (p[0] - q[0]) * (p[1] + q[1]);
            }
            if loop_verts.len() == 3 {
                let tri = [loop_verts[0], loop_verts[1], loop_verts[2]];
                if normal(&mesh.vertices, tri).is_some() {
                    changed.extend(tri.map(|v| mesh.vertices[v as usize]));
                    added_tris.push(tri);
                }
                continue;
            }
            // Deterministic ear clipping for general polygons; falls back to
            // centroid fan if a non-planar crease stalls ear clipping.
            let mut poly = loop_verts.clone();
            let mut ear_tris = Vec::with_capacity(poly.len() - 2);
            let mut stalled = false;
            while poly.len() > 3 {
                let n = poly.len();
                let mut best_ear: Option<(usize, f64)> = None;
                for i in 0..n {
                    let prev = poly[(i + n - 1) % n];
                    let curr = poly[i];
                    let next = poly[(i + 1) % n];
                    let tri = [prev, curr, next];
                    let Some(tri_n) = normal(&mesh.vertices, tri) else {
                        continue;
                    };
                    if dot(tri_n, n_loop) < -1e-6 {
                        continue;
                    }
                    let d = sub(mesh.vertices[prev as usize], mesh.vertices[next as usize]);
                    let chord = dot(d, d).sqrt();
                    if best_ear.is_none_or(|(_, best_c)| chord < best_c) {
                        best_ear = Some((i, chord));
                    }
                }
                if let Some((ear_idx, _)) = best_ear {
                    let prev = poly[(ear_idx + n - 1) % n];
                    let curr = poly[ear_idx];
                    let next = poly[(ear_idx + 1) % n];
                    ear_tris.push([prev, curr, next]);
                    poly.remove(ear_idx);
                } else {
                    stalled = true;
                    break;
                }
            }
            if !stalled && poly.len() == 3 {
                let last = [poly[0], poly[1], poly[2]];
                if normal(&mesh.vertices, last).is_some() {
                    ear_tris.push(last);
                    for tri in ear_tris {
                        changed.extend(tri.map(|v| mesh.vertices[v as usize]));
                        added_tris.push(tri);
                    }
                    continue;
                }
            }
            // Centroid fan fallback for non-planar loops.
            let mut center = [0.0; 3];
            for &v in &loop_verts {
                let p = mesh.vertices[v as usize];
                for a in 0..3 {
                    center[a] += p[a];
                }
            }
            let inv = 1.0 / loop_verts.len() as f64;
            center = center.map(|v| v * inv);
            let Ok(center_id) = u32::try_from(mesh.vertices.len()) else {
                continue;
            };
            mesh.vertices.push(center);
            let mut fan = Vec::with_capacity(loop_verts.len());
            let mut fan_ok = true;
            for i in 0..loop_verts.len() {
                let tri = [
                    loop_verts[i],
                    loop_verts[(i + 1) % loop_verts.len()],
                    center_id,
                ];
                if normal(&mesh.vertices, tri).is_none() {
                    fan_ok = false;
                    break;
                }
                fan.push(tri);
            }
            if fan_ok {
                for tri in fan {
                    changed.extend(tri.map(|v| mesh.vertices[v as usize]));
                    added_tris.push(tri);
                }
            } else {
                mesh.vertices.pop();
            }
        }
    }
    let added = added_tris.len() as u32;
    mesh.triangles.extend(added_tris);
    Ok(added)
}

fn apply_opt_in_repair(
    mesh: &mut Mesh,
    incidence: &mut EdgeUses,
    findings: &mut Vec<ImportFinding>,
    cancel: &AtomicBool,
) -> Result<(), GeometryError> {
    let mut changed = Vec::new();
    let mut max_displacement = 0.0_f64;
    let mut total_fins = 0u32;
    let mut total_welds = 0u32;
    let mut total_splits = 0u32;
    let mut total_patches = 0u32;

    for _round in 0..3 {
        if !incidence.groups().any(|u| u.len() != 2) {
            break;
        }
        let mut progressed = false;
        let fins = strip_dangling_fins(mesh, incidence, &mut changed, cancel)?;
        if fins > 0 {
            total_fins = total_fins.saturating_add(fins);
            *incidence = edges(&mesh.triangles, cancel)?;
            progressed = true;
        }
        let welds = repair_weld_open_boundaries(
            mesh,
            incidence,
            OPT_IN_REPAIR_WELD_MM,
            &mut changed,
            &mut max_displacement,
            cancel,
        )?;
        if welds > 0 {
            total_welds = total_welds.saturating_add(welds);
            *incidence = edges(&mesh.triangles, cancel)?;
            progressed = true;
        }
        let splits = repair_split_t_junctions(
            mesh,
            incidence,
            OPT_IN_REPAIR_T_JUNCTION_MM,
            &mut changed,
            &mut max_displacement,
            cancel,
        )?;
        if splits > 0 {
            total_splits = total_splits.saturating_add(splits);
            *incidence = edges(&mesh.triangles, cancel)?;
            progressed = true;
        }
        let patches = repair_patch_open_holes(mesh, incidence, &mut changed, cancel)?;
        if patches > 0 {
            total_patches = total_patches.saturating_add(patches);
            *incidence = edges(&mesh.triangles, cancel)?;
            progressed = true;
        }
        if !progressed {
            break;
        }
    }
    let total = total_fins
        .saturating_add(total_welds)
        .saturating_add(total_splits)
        .saturating_add(total_patches);
    if total > 0 && !changed.is_empty() {
        let mut parts = Vec::new();
        if total_welds > 0 {
            parts.push(format!("welded {total_welds} boundary vertices"));
        }
        if total_splits > 0 {
            parts.push(format!("split {total_splits} T-junctions"));
        }
        if total_patches > 0 {
            parts.push(format!("patched {total_patches} open-hole facets"));
        }
        if total_fins > 0 {
            parts.push(format!("removed {total_fins} dangling fins"));
        }
        let detail = bounded_text(
            &format!(
                "Opt-in mesh repair applied ({}); resulting closed-manifold validity checked.",
                parts.join(", ")
            ),
            MAX_DISPLAY_LABEL_BYTES as usize,
        );
        findings.push(finding(
            ImportFindingKind::Changed,
            ImportFindingCode::MeshRepair,
            total,
            "Opt-in mesh repair",
            &detail,
            Some(point_bounds(&changed)?),
            Some(max_displacement),
        ));
    }
    Ok(())
}

pub(super) fn prepare_with_repair(
    mesh: &mut Mesh,
    repair_mesh: bool,
    cancel: &AtomicBool,
) -> Result<(Adjacency, Vec<ImportFinding>), GeometryError> {
    let mut findings = Vec::new();
    let mut removed = Vec::new();
    mesh.triangles.retain(|&t| {
        if normal(&mesh.vertices, t).is_none() {
            removed.extend(t.map(|v| mesh.vertices[v as usize]));
            false
        } else {
            true
        }
    });
    if !removed.is_empty() {
        findings.push(finding(
            ImportFindingKind::Changed,
            ImportFindingCode::DegenerateFacets,
            (removed.len() / 3) as u32,
            "Zero-area facets",
            "Removed facets with no material area; surviving material closure checked.",
            Some(point_bounds(&removed)?),
            Some(0.),
        ));
    }
    if mesh.triangles.is_empty() {
        return Err(invalid("source has no material facets"));
    }
    // An odd multiplicity cannot partition into closed sheets. Deduplicate only
    // this case; even coincident sheets must retain component identity first.
    let mut incidence = edges(&mesh.triangles, cancel)?;
    if incidence.groups().any(|u| !u.len().is_multiple_of(2)) {
        let mut unique = BTreeMap::<[u32; 3], usize>::new();
        let mut removed = Vec::new();
        mesh.triangles.retain(|t| {
            let min = (0..3).min_by_key(|&i| t[i]).unwrap();
            let key = [t[min], t[(min + 1) % 3], t[(min + 2) % 3]];
            let sheets = (0..3)
                .map(|a| {
                    let v = t[a];
                    let w = t[(a + 1) % 3];
                    incidence.count((v.min(w), v.max(w))) / 2
                })
                .min()
                .unwrap()
                .max(1);
            let count = unique.entry(key).or_default();
            *count += 1;
            if *count <= sheets {
                true
            } else {
                removed.extend(t.map(|v| mesh.vertices[v as usize]));
                false
            }
        });
        if !removed.is_empty() {
            incidence = edges(&mesh.triangles, cancel)?;
            findings.push(finding(
                ImportFindingKind::Changed,
                ImportFindingCode::DuplicateFacets,
                (removed.len() / 3) as u32,
                "Repeated facets",
                "Removed identically wound repeated facets; component material closure checked.",
                Some(point_bounds(&removed)?),
                Some(0.),
            ));
        }
    }
    if weld_boundary(mesh, &incidence, &mut findings, cancel)? {
        incidence = edges(&mesh.triangles, cancel)?;
    }
    if repair_mesh && incidence.groups().any(|u| u.len() != 2) {
        apply_opt_in_repair(mesh, &mut incidence, &mut findings, cancel)?;
        if mesh.triangles.is_empty() {
            return Err(invalid("source has no material facets after opt-in repair"));
        }
    }
    let graph = edge_adjacency(mesh.triangles.len(), &incidence, true, cancel)?;
    drop(incidence);
    let mut flips = vec![None; mesh.triangles.len()];
    let mut groups = Vec::new();
    for first in 0..mesh.triangles.len() {
        if flips[first].is_some() {
            continue;
        }
        let mut group = Vec::new();
        let mut queue = VecDeque::from([first]);
        flips[first] = Some(false);
        while let Some(i) = queue.pop_front() {
            crate::check_cancel(cancel)?;
            group.push(i);
            for &(j, opposite) in &graph[i] {
                let expected = flips[i].unwrap() ^ opposite;
                match flips[j] {
                    None => {
                        flips[j] = Some(expected);
                        queue.push_back(j);
                    }
                    Some(old) if old != expected => return Err(invalid("mesh is non-orientable")),
                    _ => {}
                }
            }
        }
        let shell = subset(&mesh.vertices, &mesh.triangles, &group);
        // A pairing proposal alone never admits a shell. Check every local
        // edge's two-use incidence; constructing a discarded graph adds no check.
        if edges(&shell.triangles, cancel)?
            .groups()
            .any(|uses| uses.len() != 2)
        {
            return Err(invalid(
                "mesh has open or nonmanifold edges; material closure is unresolved",
            ));
        }
        groups.push(group);
    }
    let mut changed = Vec::new();
    for (t, flip) in mesh.triangles.iter_mut().zip(flips) {
        if flip.unwrap() {
            changed.extend(t.map(|v| mesh.vertices[v as usize]));
            t.swap(1, 2);
        }
    }
    // Strict nesting preserves enclosed cavities. Coincident boundary contact
    // belongs to component union, not an invented interior void.
    let vertices: Vec<BTreeSet<u32>> = groups
        .iter()
        .map(|g| g.iter().flat_map(|&i| mesh.triangles[i]).collect())
        .collect();
    let bounds: Vec<_> = vertices
        .iter()
        .map(|ids| {
            point_bounds(
                &ids.iter()
                    .map(|&v| mesh.vertices[v as usize])
                    .collect::<Vec<_>>(),
            )
        })
        .collect::<Result<_, _>>()?;
    let mut depths = vec![0; groups.len()];
    for (i, group) in groups.iter().enumerate() {
        let point = mesh.vertices[mesh.triangles[group[0]][0] as usize];
        for (j, other) in groups.iter().enumerate() {
            crate::check_cancel(cancel)?;
            if i == j || !vertices[i].is_disjoint(&vertices[j]) {
                continue;
            }
            if !(0..3)
                .all(|a| bounds[j].min[a] < bounds[i].min[a] && bounds[i].max[a] < bounds[j].max[a])
            {
                continue;
            }
            // Outside vertices refute nesting; positive screens still need
            // complete closed-boundary intersection. Avoid empty operands.
            let mut angle = 0.;
            for &t in other {
                let p = mesh.triangles[t].map(|v| sub(mesh.vertices[v as usize], point));
                let n = p.map(|v| dot(v, v).sqrt());
                angle += 2.
                    * dot(p[0], cross(p[1], p[2])).atan2(
                        n[0] * n[1] * n[2]
                            + dot(p[0], p[1]) * n[2]
                            + dot(p[1], p[2]) * n[0]
                            + dot(p[2], p[0]) * n[1],
                    );
            }
            if angle.abs() <= std::f64::consts::TAU {
                continue;
            }
            let outer = subset(&mesh.vertices, &mesh.triangles, other);
            let inner = subset(&mesh.vertices, &mesh.triangles, group);
            // The Boolean operands need outward orientation, independent of
            // the original cavity winding. Orient temporary copies only.
            let outward = |mut value: Mesh| {
                let o = value.vertices[value.triangles[0][0] as usize];
                let volume: f64 = value
                    .triangles
                    .iter()
                    .map(|t| {
                        let p = t.map(|v| sub(value.vertices[v as usize], o));
                        dot(p[0], cross(p[1], p[2]))
                    })
                    .sum();
                if volume < 0. {
                    for t in &mut value.triangles {
                        t.swap(1, 2);
                    }
                }
                value
            };
            if super::csg::contains(&outward(outer), &outward(inner), cancel)? {
                depths[i] += 1;
            }
        }
        let volume: f64 = group
            .iter()
            .map(|&t| {
                let p = mesh.triangles[t].map(|v| sub(mesh.vertices[v as usize], point));
                dot(p[0], cross(p[1], p[2]))
            })
            .sum();
        if !volume.is_finite() || volume == 0. {
            return Err(invalid("mesh shell has no resolved volume"));
        }
        if (volume > 0.) != (depths[i] % 2 == 0) {
            for &t in group {
                changed.extend(mesh.triangles[t].map(|v| mesh.vertices[v as usize]));
            }
        }
        if volume < 0. {
            for &t in group {
                mesh.triangles[t].swap(1, 2);
            }
        }
    }
    if !changed.is_empty() {
        findings.push(finding(
            ImportFindingKind::Changed,
            ImportFindingCode::CorrectedWinding,
            (changed.len() / 3) as u32,
            "Facet orientation",
            "Oriented closed component facets consistently before material composition.",
            Some(point_bounds(&changed)?),
            Some(0.),
        ));
    }
    if groups.len() > 1 {
        let mut order: Vec<_> = (0..groups.len()).collect();
        order.sort_by_key(|&i| (depths[i], i));
        let first = order.remove(0);
        let mut material = subset(&mesh.vertices, &mesh.triangles, &groups[first]);
        for i in order {
            let next = subset(&mesh.vertices, &mesh.triangles, &groups[i]);
            material = super::csg::compose(material, next, depths[i] % 2 == 1, cancel)?;
        }
        *mesh = material;
        findings.push(finding(
            ImportFindingKind::Information,
            ImportFindingCode::ComponentUnion,
            groups.len() as u32,
            "Material components",
            "Composed closed components; strictly nested shells remain voids.",
            Some(point_bounds(&mesh.vertices)?),
            None,
        ));
    }
    // Remove unused positions (including removed debris) from retained bounds.
    let all: Vec<_> = (0..mesh.triangles.len()).collect();
    *mesh = subset(&mesh.vertices, &mesh.triangles, &all);
    let graph = adjacency(&mesh.triangles, false, cancel)?;
    Ok((graph, findings))
}
pub(super) fn point_bounds(points: &[[f64; 3]]) -> Result<AabbMm, GeometryError> {
    let mut min = [f64::INFINITY; 3];
    let mut max = [f64::NEG_INFINITY; 3];
    for p in points {
        for a in 0..3 {
            min[a] = min[a].min(p[a]);
            max[a] = max[a].max(p[a]);
        }
    }
    AabbMm::new(min, max)
}
