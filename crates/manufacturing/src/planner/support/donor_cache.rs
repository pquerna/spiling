// SPDX-FileCopyrightText: 2026 Spiling contributors
// SPDX-License-Identifier: OSL-3.0

use super::established::{self, Donor};
use super::{LayerDagTrace, LayerStep, Root, reserve_owned, sweep::PartContact, vec_bytes};
use crate::{check_cancel, error};
use spiling_contracts::manufacturing::{
    ManufacturingError, ManufacturingErrorCode, PlanarPrintRecipe, PrintLayer,
};

#[derive(Default)]
enum Receipt {
    #[default]
    Pending,
    Ready(Vec<Donor>),
    Released,
}

#[derive(Default)]
struct DonorSlot {
    last_reader: Option<usize>,
    receipt: Receipt,
}

pub(super) struct DonorCache {
    slots: Vec<DonorSlot>,
    donor_bytes: usize,
    /// Cached `inward_donors` bitsets keyed by the exact ordered donor-layer
    /// sequence, evicted as soon as any constituent donor layer is released.
    inward_cache: Vec<(Vec<usize>, super::grid::Bits)>,
    inward_bytes: usize,
}

pub(super) struct DonorInput<'a> {
    pub(super) layers: &'a [PrintLayer],
    pub(super) target: usize,
    pub(super) contact_top: Option<usize>,
    pub(super) recipe: &'a PlanarPrintRecipe,
    pub(super) raster: &'a super::grid::Raster<'a>,
    pub(super) owned_bytes: usize,
}

impl DonorCache {
    pub(super) fn new<'a>(
        layers: usize,
        roots: &[Root],
        proposals: impl IntoIterator<Item = (usize, &'a PartContact)>,
        outside: usize,
        cancel: &std::sync::atomic::AtomicBool,
        work: &mut usize,
    ) -> Result<Self, ManufacturingError> {
        let mut slots = Vec::new();
        reserve_owned(&mut slots, layers, outside)?;
        slots.resize_with(layers, DonorSlot::default);
        for (layer, proposal) in proposals {
            check_cancel(cancel)?;
            for &root in &proposal.roots {
                super::super::native::charge_support_clearance(work, cancel)?;
                if let Root::Part { object_layer, .. } = roots[root] {
                    let slot = &mut slots[object_layer];
                    slot.last_reader = slot.last_reader.max(Some(layer));
                }
            }
        }
        Ok(Self {
            slots,
            donor_bytes: 0,
            inward_cache: Vec::new(),
            inward_bytes: 0,
        })
    }

    pub(super) fn bytes(&self) -> usize {
        vec_bytes(&self.slots)
            .saturating_add(self.donor_bytes)
            .saturating_add(self.inward_bytes)
    }

    /// Return cached `inward_donors` cells for `donor_layers` (building once
    /// if absent), keeping memory strictly accounted and released on last use.
    pub(super) fn inward_cells(
        &mut self,
        donor_layers: &[usize],
        donors: &[Donor],
        raster: &super::grid::Raster<'_>,
    ) -> Result<(super::grid::Bits, usize), ManufacturingError> {
        if let Some((_, cached)) = self
            .inward_cache
            .iter()
            .find(|(key, _)| key.as_slice() == donor_layers)
        {
            return Ok((cached.clone(), self.bytes()));
        }
        let built = established::inward_donors(raster, donors)?;
        let entry_bytes = built
            .bytes()
            .saturating_add(std::mem::size_of_val(donor_layers));
        // Only cache non-empty reusable donor sets when byte-admitted.
        if !donor_layers.is_empty() && (raster.admit)(entry_bytes).is_ok() {
            if self.inward_cache.len() >= 8 {
                let (old_key, old_bits) = self.inward_cache.remove(0);
                self.inward_bytes = self.inward_bytes.saturating_sub(
                    old_bits
                        .bytes()
                        .saturating_add(old_key.capacity() * std::mem::size_of::<usize>()),
                );
            }
            let key = donor_layers.to_vec();
            let added = built
                .bytes()
                .saturating_add(key.capacity() * std::mem::size_of::<usize>());
            self.inward_bytes = self.inward_bytes.saturating_add(added);
            self.inward_cache.push((key, built.clone()));
        }
        Ok((built, self.bytes()))
    }

    /// The donor layer, the immediately lower deposition and its selected
    /// contact top are final before the receiver's support can read them.
    /// All receivers share the exact same measured donor spans.
    pub(super) fn get(
        &mut self,
        input: DonorInput<'_>,
        trace: &mut LayerDagTrace,
    ) -> Result<(&[Donor], usize), ManufacturingError> {
        let DonorInput {
            layers,
            target,
            contact_top,
            recipe,
            raster,
            owned_bytes,
        } = input;
        let slot = &mut self.slots[target];
        if matches!(slot.receipt, Receipt::Pending) {
            let started = trace.start();
            let mut donors = Vec::new();
            established::local_donors(
                layers,
                target,
                contact_top,
                recipe,
                raster,
                owned_bytes,
                &mut donors,
            )?;
            self.donor_bytes = self.donor_bytes.saturating_add(vec_bytes(&donors));
            slot.receipt = Receipt::Ready(donors);
            trace.finish(LayerStep::DonorPreparation, target, started);
        }
        let total_bytes = self.bytes();
        match &self.slots[target].receipt {
            Receipt::Ready(donors) => Ok((donors, total_bytes)),
            Receipt::Pending | Receipt::Released => Err(error(
                ManufacturingErrorCode::NativeAnalysisIndeterminate,
                "final part donors were requested after their last receiver",
            )),
        }
    }

    pub(super) fn release(
        &mut self,
        receiver: usize,
        roots: &[Root],
        proposal: &PartContact,
        cancel: &std::sync::atomic::AtomicBool,
        work: &mut usize,
    ) -> Result<(), ManufacturingError> {
        for &root in &proposal.roots {
            super::super::native::charge_support_clearance(work, cancel)?;
            if let Root::Part { object_layer, .. } = roots[root] {
                let slot = &mut self.slots[object_layer];
                if slot.last_reader == Some(receiver)
                    && let Receipt::Ready(donors) =
                        std::mem::replace(&mut slot.receipt, Receipt::Released)
                {
                    self.donor_bytes -= vec_bytes(&donors);
                    self.inward_cache.retain(|(key, bits)| {
                        if key.contains(&object_layer) {
                            self.inward_bytes = self.inward_bytes.saturating_sub(
                                bits.bytes()
                                    .saturating_add(key.capacity() * std::mem::size_of::<usize>()),
                            );
                            false
                        } else {
                            true
                        }
                    });
                }
            }
        }
        Ok(())
    }
}
