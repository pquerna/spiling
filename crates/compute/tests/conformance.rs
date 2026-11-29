// SPDX-FileCopyrightText: 2026 Spiling contributors
// SPDX-License-Identifier: OSL-3.0

use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};

use spiling_compute::*;

fn coordinates() -> Vec<f64> {
    let mut values = vec![
        -f64::MAX,
        -1e200,
        -1.0,
        -f64::MIN_POSITIVE,
        -f64::from_bits(1),
        -0.0,
        0.0,
        f64::from_bits(1),
        f64::MIN_POSITIVE,
        1.0,
        f64::from_bits(1.0f64.to_bits() + 1),
        1e200,
        f64::MAX,
    ];
    let mut state = 0x18e9_f19d_7ab4_33c5u64;
    for _ in 0..93 {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        let value = f64::from_bits(state);
        if value.is_finite() {
            values.push(value);
        }
    }
    values
}

fn assert_masks() {
    let cancel = AtomicBool::new(false);
    let values = coordinates();
    for (columns, rows) in [
        (1usize, 1usize),
        (3, 2),
        (1, 4_099),
        (7, 593),
        (31, 137),
        (32, 131),
        (33, 137),
        (63, 131),
        (64, 67),
        (65, 67),
        (137, 1_031),
        (2_051, 129),
    ] {
        let ranges: Vec<_> = (0..columns)
            .map(|index| {
                [
                    values[index % values.len()],
                    values[(index * 7 + 3) % values.len()],
                ]
            })
            .collect();
        let queries: Vec<_> = (0..rows)
            .map(|index| values[index % values.len()])
            .collect();
        let crossings = row_crossings(&ranges, &queries, &cancel).unwrap();
        let closed = interval_membership(&ranges, &queries, &cancel).unwrap();
        assert_eq!((crossings.rows(), crossings.columns()), (rows, columns));
        for (row, coordinate) in queries.iter().enumerate() {
            let mut selected = Vec::new();
            for (column, [start, end]) in ranges.iter().enumerate() {
                let expected = (start <= coordinate && coordinate < end)
                    || (end <= coordinate && coordinate < start);
                let expected_closed = (start <= coordinate && coordinate <= end)
                    || (end <= coordinate && coordinate <= start);
                assert_eq!(
                    crossings.get(row, column),
                    Some(expected),
                    "crossing ({row}, {column})"
                );
                assert_eq!(
                    closed.get(row, column),
                    Some(expected_closed),
                    "interval ({row}, {column})"
                );
                if expected {
                    selected.push(column);
                }
            }
            assert_eq!(
                crossings.selected_columns(row).unwrap().collect::<Vec<_>>(),
                selected
            );
        }
        let boxes: Vec<_> = (0..columns)
            .map(|index| {
                let first = values[index % values.len()];
                let second = values[(index * 3 + 2) % values.len()];
                let third = values[(index * 13 + 1) % values.len()];
                let fourth = values[(index * 17 + 5) % values.len()];
                [
                    first.min(second),
                    third.min(fourth),
                    first.max(second),
                    third.max(fourth),
                ]
            })
            .collect();
        let queries: Vec<_> = (0..rows)
            .map(|index| {
                let first = values[(index * 3 + 2) % values.len()];
                let second = values[index % values.len()];
                let third = values[(index * 7 + 3) % values.len()];
                [first.min(second), third, first.max(second), third]
            })
            .collect();
        let overlaps = box_overlaps(&boxes, &queries, &cancel).unwrap();
        for (row, query) in queries.iter().enumerate() {
            for (column, bounds) in boxes.iter().enumerate() {
                let expected = bounds[0] <= query[2]
                    && query[0] <= bounds[2]
                    && bounds[1] <= query[3]
                    && query[1] <= bounds[3];
                assert_eq!(
                    overlaps.get(row, column),
                    Some(expected),
                    "box ({row}, {column})"
                );
            }
        }
    }
}

#[test]
fn cpu_matches_scalar_oracles_and_tiled_tails() {
    let status = configure(ComputeSettings {
        default_backend: ComputeBackend::Cpu,
        fea_backend: None,
    })
    .unwrap();
    assert_eq!(status.default_device.backend, ComputeBackend::Cpu);
    assert!(!status.default_device.hardware_accelerated);
    assert_eq!(status.default_device, status.fea_device);
    assert_masks();
    assert_edt_and_sweep();
    let cancel = AtomicBool::new(true);
    assert_eq!(
        row_crossings(&vec![[0.0, 1.0]; 128], &[0.0; 64], &cancel),
        Err(ComputeError::Cancelled)
    );
    cancel.store(false, Ordering::Relaxed);
    let wide = row_crossings(&vec![[0.0, 1.0]; 70_000], &[0.0; 129], &cancel).unwrap();
    assert_eq!(wide.selected_columns(128).unwrap().count(), 70_000);
}

fn run_session(case: &str) {
    let mut command = Command::new(std::env::current_exe().unwrap());
    command
        .args(["--exact", "session_child", "--nocapture"])
        .env("SPILING_COMPUTE_TEST_SESSION", case);
    if case == "unavailable-vulkan" {
        command
            .env("VK_DRIVER_FILES", "/spiling-compute-test-no-such-icd.json")
            .env("VK_ICD_FILENAMES", "/spiling-compute-test-no-such-icd.json");
    }
    if case == "default" {
        command.env("CUBECL_WGPU_DEFAULT_DEVICE", "Cpu");
    }
    if case.starts_with("software-") {
        let icd = std::env::var_os("SPILING_COMPUTE_SOFTWARE_VULKAN_ICD").expect(
            "set SPILING_COMPUTE_SOFTWARE_VULKAN_ICD to an actual software Vulkan ICD manifest",
        );
        command
            .env("VK_DRIVER_FILES", &icd)
            .env("VK_ICD_FILENAMES", &icd);
    }
    let output = command.output().unwrap();
    assert!(
        output.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    eprintln!(
        "session {case}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn fresh_sessions_admit_defaults_and_explicit_fea() {
    run_session("inherit");
    run_session("explicit-cpu");
    run_session("default");
    run_session("unavailable-vulkan");
}

#[test]
fn session_child() {
    let Ok(case) = std::env::var("SPILING_COMPUTE_TEST_SESSION") else {
        return;
    };
    if case == "unavailable-vulkan" {
        let settings = ComputeSettings {
            default_backend: ComputeBackend::Vulkan,
            fea_backend: None,
        };
        assert!(matches!(
            configure(settings),
            Err(ComputeError::Initialization(_))
        ));
        assert!(matches!(status(), Err(ComputeError::Initialization(_))));
        assert_eq!(
            configure(ComputeSettings {
                default_backend: ComputeBackend::Cpu,
                fea_backend: None
            }),
            Err(ComputeError::AlreadyConfigured)
        );
        return;
    }
    let settings = match case.as_str() {
        "default" => ComputeSettings::default(),
        "explicit-cpu" => ComputeSettings {
            default_backend: ComputeBackend::Cpu,
            fea_backend: Some(ComputeBackend::Cpu),
        },
        "vulkan-fea" => ComputeSettings {
            default_backend: ComputeBackend::Cpu,
            fea_backend: Some(ComputeBackend::Vulkan),
        },
        "vulkan-default-cpu-fea" => ComputeSettings {
            default_backend: ComputeBackend::Vulkan,
            fea_backend: Some(ComputeBackend::Cpu),
        },
        "vulkan-default-auto-fea" | "software-vulkan-auto-fea" => ComputeSettings {
            default_backend: ComputeBackend::Vulkan,
            fea_backend: Some(ComputeBackend::Auto),
        },
        "vulkan" | "software-vulkan" => ComputeSettings {
            default_backend: ComputeBackend::Vulkan,
            fea_backend: None,
        },
        "software-default" => ComputeSettings::default(),
        _ => ComputeSettings {
            default_backend: ComputeBackend::Cpu,
            fea_backend: None,
        },
    };
    let first = if case == "default" {
        status().unwrap()
    } else {
        configure(settings).unwrap()
    };
    assert_eq!(first.settings, settings);
    assert_eq!(status().unwrap(), first);
    assert_eq!(configure(settings).unwrap(), first);
    assert_eq!(
        configure(ComputeSettings {
            default_backend: settings.default_backend,
            fea_backend: if settings.fea_backend.is_none() {
                Some(ComputeBackend::Auto)
            } else {
                None
            }
        }),
        Err(ComputeError::AlreadyConfigured)
    );
    first.validate().unwrap();
    if settings.fea_backend.is_none() {
        assert_eq!(first.default_device, first.fea_device);
    }
    if settings.default_backend == ComputeBackend::Auto
        && first.default_device.backend == ComputeBackend::Vulkan
    {
        assert!(first.default_device.hardware_accelerated);
    }
    if case == "vulkan-fea" {
        assert_eq!(first.default_device.backend, ComputeBackend::Cpu);
        assert_eq!(first.fea_device.backend, ComputeBackend::Vulkan);
    }
    if case == "vulkan-default-cpu-fea" {
        assert_eq!(first.default_device.backend, ComputeBackend::Vulkan);
        assert_eq!(first.fea_device.backend, ComputeBackend::Cpu);
    }
    eprintln!("resolved session: {first:?}");
    if case == "software-vulkan" || case == "software-vulkan-auto-fea" {
        assert_eq!(first.default_device.backend, ComputeBackend::Vulkan);
        assert!(!first.default_device.hardware_accelerated);
        if case == "software-vulkan-auto-fea" {
            assert_eq!(first.fea_device.backend, ComputeBackend::Cpu);
        }
    }
    if case == "software-default" {
        assert_eq!(first.default_device.backend, ComputeBackend::Cpu);
    }
    if case == "vulkan" || case == "software-vulkan" {
        assert_masks();
        assert_edt_and_sweep();
    }
}

fn assert_edt_and_sweep() {
    let cancel = AtomicBool::new(false);
    // Test multiple grid sizes (including non-multiple-of-64, empty, single-cell,
    // and multi-group batches) against exact brute-force scalar oracles.
    let cases = [
        (1usize, 1usize, 0x1111_u64),
        (13, 9, 0x2222_u64),
        (64, 17, 0x3333_u64),
        (65, 33, 0x4444_u64),
        (131, 47, 0x5555_u64),
    ];
    let mut grids_storage: Vec<(usize, usize, Vec<u64>)> = Vec::new();
    for &(cols, rows, mut seed) in &cases {
        let wpr = cols.div_ceil(64);
        let mut words = vec![0u64; rows * wpr];
        for r in 0..rows {
            for c in 0..cols {
                seed ^= seed << 13;
                seed ^= seed >> 7;
                seed ^= seed << 17;
                if seed % 19 == 0 {
                    words[r * wpr + c / 64] |= 1u64 << (c % 64);
                }
            }
        }
        grids_storage.push((cols, rows, words));
    }
    // Also include an all-empty grid.
    grids_storage.push((37, 19, vec![0u64; 19]));

    let binary_grids: Vec<BinaryGrid<'_>> = grids_storage
        .iter()
        .map(|(cols, rows, words)| BinaryGrid {
            cols: *cols,
            rows: *rows,
            words,
        })
        .collect();
    let got_edt = edt_2d_squared_groups(&binary_grids, &cancel).unwrap();
    for ((cols, rows, words), got) in grids_storage.iter().zip(&got_edt) {
        let wpr = cols.div_ceil(64);
        let mut fg = Vec::new();
        for r in 0..*rows {
            for c in 0..*cols {
                if (words[r * wpr + c / 64] >> (c % 64)) & 1 != 0 {
                    fg.push((c as i64, r as i64));
                }
            }
        }
        assert_eq!(got.len(), cols * rows);
        for r in 0..*rows {
            for c in 0..*cols {
                let expected = if fg.is_empty() {
                    u32::MAX
                } else {
                    fg.iter()
                        .map(|&(fc, fr)| {
                            let dx = c as i64 - fc;
                            let dy = r as i64 - fr;
                            (dx * dx + dy * dy) as u32
                        })
                        .min()
                        .unwrap()
                };
                assert_eq!(
                    got[r * cols + c],
                    expected,
                    "EDT mismatch at ({c}, {r}) in {cols}x{rows}"
                );
            }
        }
    }

    // Verify closed-cell dilation and erosion across both the bit-parallel
    // word kernel (r2_max <= 900) and the i32 2D EDT path (r2_max > 900).
    for r2_max in [0u32, 1, 5, 25, 1024] {
        let morph_grids: Vec<MorphGrid<'_>> = grids_storage
            .iter()
            .map(|(cols, rows, words)| MorphGrid {
                cols: *cols,
                rows: *rows,
                words,
                r2_max,
            })
            .collect();
        let dilated = morph_closed_disk_groups(&morph_grids, false, &cancel).unwrap();
        let eroded = morph_closed_disk_groups(&morph_grids, true, &cancel).unwrap();
        for (((cols, rows, words), dil), ero) in grids_storage.iter().zip(&dilated).zip(&eroded) {
            let wpr = cols.div_ceil(64);
            let is_set = |c: isize, r: isize| -> bool {
                if c < 0 || r < 0 || c as usize >= *cols || r as usize >= *rows {
                    false
                } else {
                    (words[r as usize * wpr + c as usize / 64] >> (c as usize % 64)) & 1 != 0
                }
            };
            let reach = (r2_max as f64).sqrt().floor() as isize + 1;
            for r in 0..*rows {
                for c in 0..*cols {
                    let mut exp_dil = false;
                    let mut exp_ero = true;
                    for dr in -reach..=reach {
                        let gy = dr.unsigned_abs().saturating_sub(1) as u32;
                        for dc in -reach..=reach {
                            let gx = dc.unsigned_abs().saturating_sub(1) as u32;
                            if gx * gx + gy * gy <= r2_max {
                                let v = is_set(c as isize + dc, r as isize + dr);
                                exp_dil |= v;
                                exp_ero &= v;
                            }
                        }
                    }
                    let got_dil = (dil[r * wpr + c / 64] >> (c % 64)) & 1 != 0;
                    let got_ero = (ero[r * wpr + c / 64] >> (c % 64)) & 1 != 0;
                    assert_eq!(
                        got_dil, exp_dil,
                        "dilate r2={r2_max} at ({c},{r}) in {cols}x{rows}"
                    );
                    assert_eq!(
                        got_ero, exp_ero,
                        "erode r2={r2_max} at ({c},{r}) in {cols}x{rows}"
                    );
                }
            }
        }
    }

    // Verify device-resident support_down_sweep_chunk against scalar Z-column carry.
    let (cols, rows, layers, channels) = (73usize, 29usize, 6usize, 2usize);
    let wpr = cols.div_ceil(64);
    let wpl = rows * wpr;
    let make_grid = |salt: u64| -> Vec<u64> {
        let mut s = salt;
        let mut out = vec![0u64; wpl];
        for r in 0..rows {
            for c in 0..cols {
                s ^= s << 13;
                s ^= s >> 7;
                s ^= s << 17;
                if s % 17 == 0 {
                    out[r * wpr + c / 64] |= 1u64 << (c % 64);
                }
            }
        }
        out
    };
    let occ0 = make_grid(0xA1);
    let occ1 = make_grid(0xA2);
    let mat0 = make_grid(0xB1);
    let seed0 = make_grid(0xC1);
    let seed1 = make_grid(0xC2);
    let void0 = make_grid(0xD1);
    let carry0 = make_grid(0xE1);
    let carry1 = make_grid(0xE2);

    let r2_max = 5u32;
    let dil_ref = morph_closed_disk_groups(
        &[
            MorphGrid {
                cols,
                rows,
                words: &occ0,
                r2_max,
            },
            MorphGrid {
                cols,
                rows,
                words: &occ1,
                r2_max,
            },
        ],
        false,
        &cancel,
    )
    .unwrap();

    let mut raw_occ_words = occ0.clone();
    raw_occ_words.extend_from_slice(&occ1);
    let mut seed_words = seed0.clone();
    seed_words.extend_from_slice(&seed1);
    let mut carry_in_words = carry0.clone();
    carry_in_words.extend_from_slice(&carry1);

    let fresh_slots = [u32::MAX, 0, u32::MAX, 1, u32::MAX, 0];
    let near_slots = [u32::MAX, u32::MAX, 1, u32::MAX, 0, u32::MAX];
    let mat_slots = [0, 0, 0, u32::MAX, 0, u32::MAX];
    let seed_slots = [
        u32::MAX,
        u32::MAX,
        0,
        u32::MAX,
        1,
        u32::MAX, // ch 0
        u32::MAX,
        1,
        u32::MAX,
        u32::MAX,
        0,
        1, // ch 1
    ];
    let void_slots = [
        0,
        0,
        u32::MAX,
        0,
        u32::MAX,
        0, // ch 0
        u32::MAX,
        u32::MAX,
        0,
        u32::MAX,
        0,
        u32::MAX, // ch 1
    ];

    let got_active = support_down_sweep_chunk(
        &DownSweepChunk {
            cols,
            rows,
            layers,
            channels,
            dilate_r2_max: r2_max,
            raw_occ_count: 2,
            raw_occ_words: &raw_occ_words,
            material_words: &mat0,
            seed_words: &seed_words,
            void_words: &void0,
            carry_in_words: &carry_in_words,
            fresh_slots: &fresh_slots,
            near_slots: &near_slots,
            mat_slots: &mat_slots,
            seed_slots: &seed_slots,
            void_slots: &void_slots,
        },
        &cancel,
    )
    .unwrap();

    assert_eq!(got_active.len(), channels * layers * wpl);
    for c in 0..channels {
        let mut acc = if c == 0 {
            carry0.clone()
        } else {
            carry1.clone()
        };
        for l in (0..layers).rev() {
            if fresh_slots[l] != u32::MAX {
                let d = &dil_ref[fresh_slots[l] as usize];
                for i in 0..wpl {
                    acc[i] &= !d[i];
                }
            }
            let s_slot = seed_slots[c * layers + l];
            if s_slot != u32::MAX {
                let s_src = if s_slot == 0 { &seed0 } else { &seed1 };
                for i in 0..wpl {
                    let mut s = s_src[i];
                    if mat_slots[l] != u32::MAX {
                        s &= !mat0[i];
                    }
                    if near_slots[l] != u32::MAX {
                        s &= !dil_ref[near_slots[l] as usize][i];
                    }
                    acc[i] |= s;
                }
            }
            if void_slots[c * layers + l] != u32::MAX {
                for i in 0..wpl {
                    acc[i] &= !void0[i];
                }
            }
            let base = (c * layers + l) * wpl;
            assert_eq!(
                &got_active[base..base + wpl],
                acc.as_slice(),
                "down-sweep mismatch ch={c} layer={l}"
            );
        }
    }
}

#[test]
#[ignore = "opt-in actual Vulkan execution; requires an installed Vulkan adapter/driver"]
fn vulkan_matches_scalar_oracles_and_independent_fea() {
    run_session("vulkan");
    run_session("vulkan-fea");
    run_session("vulkan-default-cpu-fea");
    run_session("vulkan-default-auto-fea");
}

#[test]
#[ignore = "opt-in actual software Vulkan; set SPILING_COMPUTE_SOFTWARE_VULKAN_ICD to its ICD manifest"]
fn software_vulkan_is_explicit_and_auto_selects_cpu() {
    run_session("software-default");
    run_session("software-vulkan");
    run_session("software-vulkan-auto-fea");
}
