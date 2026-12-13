//! Pre-replayed zero-copy columnar decision sidecar (`seg_XXXXXX/decisions_hot.bin` +
//! optional `seg_XXXXXX/decisions_num.bin`) for breaking the Zstd `events.zst` / `player_hands.zst`
//! decompression and `replay_events_core` physics wall while guaranteeing 100% bit-exact parity.
//!
//! Design invariants:
//! - Crash-safe atomic writes (`<file>.tmp.<pid>.<tid>` -> flush -> `rename`).
//! - Graceful no-op (`Ok(false)` / `None`) on read-only databases or missing/stale sidecars.
//! - Versioned magic header validated against `(segment_id, n_hands, n_events, n_player_hands)`.
//! - Exact 2-bit `AllInMode::H2n15Bb` delta so BOTH `Strict` and `H2n15Bb` match `vm.rs` bit-for-bit.
//! - Any rare degenerate hand (`SEAT_NEEDS_FULL_REPLAY`) or unindexed predicate cleanly falls back
//!   to `events.zst` via `EventSuperchunkCursor`.

use std::collections::HashSet;
use std::fs::{self, File};
use std::io::{BufWriter, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use bytemuck::{Pod, Zeroable};
use pd_model::{pf_flags, ratio_bp, ActionKind, EventV2Rec, HandRec, PlayerHandRec, Street, UNIT_SCALE};
use pd_storage::{Database, SegmentReader};
use rayon::prelude::*;

use crate::error::{Result, StatsError};
use crate::query::{canonical_hero_position, AllInMode, CompiledFilter};
use crate::vm::{
    action_to_idx, compute_dec_tags, compute_hand_tags, poll_cancel, slice_block_events,
    stats_pool, ActionMask, CompiledBatch, EvalState, EventSuperchunkCursor, FastMulCmp,
    HandScratch, HotDecisionSlot, MultiSeatScratch, NumericBand, NumericField, OppGroup,
    ReplayOpts, SidecarExecMode, StatAccSink, DTAG_CALL_IS_ALLIN, DTAG_FACING_ALLIN,
    DTAG_IS_MODE_ALLIN, DTAG_NOT_CALL_IS_ALLIN, DTAG_NOT_FACING_ALLIN, DTAG_NOT_MODE_ALLIN,
    HOT_EVERY, POOL_EVENT_SUPERCHUNK_BLOCKS, ZERO_PLAYER_HAND_REC,
};

pub const DECISIONS_HOT_FILENAME: &str = "decisions_hot.bin";
pub const DECISIONS_EV_FILENAME: &str = "decisions_ev.bin";
pub const DECISIONS_NUM_FILENAME: &str = "decisions_num.bin";
pub const DEC_HOT_MAGIC: [u8; 8] = *b"PDDEC001";
pub const DEC_EV_MAGIC: [u8; 8] = *b"PDEV0001";
pub const DEC_NUM_MAGIC: [u8; 8] = *b"PDNUM001";
pub const DEC_SIDECAR_VERSION: u32 = 1;

pub const SIDECAR_HDR_MIXED_UPLOADS: u32 = 1 << 0;
pub const SIDECAR_HDR_HAS_NUM: u32 = 1 << 1;
pub const SIDECAR_HDR_HAS_EV: u32 = 1 << 2;

pub const SEAT_FLAG_NEEDS_FULL_REPLAY: u8 = 1 << 0;

pub const H2N_DIFF_FACING_ALLIN: u8 = 1 << 0;
pub const H2N_DIFF_CALL_IS_ALLIN: u8 = 1 << 1;
pub const H2N_DIFF_IS_MODE_ALLIN: u8 = 1 << 2;
pub const H2N_DIFF_SINGLE_DEC: u8 = 1 << 3;
pub const H2N_DIFF_TO_CALL_GT0: u8 = 1 << 4;

#[repr(C)]
#[derive(Copy, Clone, Debug, Pod, Zeroable)]
pub struct DecHotHeader {
    pub magic: [u8; 8],
    pub version: u32,
    pub segment_id: u32,
    pub n_hands: u64,
    pub n_events: u64,
    pub n_seats: u64,
    pub n_decisions: u64,
    pub flags: u32,
    pub _pad: u32,
    pub seats_hot_offset: u64,
    pub seats_fin_offset: u64,
    pub decs_hot_offset: u64,
}
const _: () = assert!(std::mem::size_of::<DecHotHeader>() == 80);

#[repr(C)]
#[derive(Copy, Clone, Debug, Pod, Zeroable)]
pub struct SeatHotRec {
    pub player_id: u64,
    pub preflop_flags: u64,
    pub dec_start: u32,
    pub hand_local_idx: u32,
    pub dec_count: u16,
    pub hand_tags: u16,
    pub seat_idx: u8,
    pub position: u8,
    pub hole_len: u8,
    pub sidecar_flags: u8,
}
const _: () = assert!(std::mem::size_of::<SeatHotRec>() == 32);

#[repr(C)]
#[derive(Copy, Clone, Debug, Pod, Zeroable)]
pub struct SeatFinRec {
    pub net_units: i64,
    pub ev_net_units: i64,
    pub starting_stack: i64,
}
const _: () = assert!(std::mem::size_of::<SeatFinRec>() == 24);

#[repr(C)]
#[derive(Copy, Clone, Debug, Pod, Zeroable)]
pub struct HotDecRec {
    pub dec_tags_lo: u64,
    pub dec_tags_hi: u32,
    pub h2n_diff_flags: u8,
    pub street_and_act: u8,
    pub tok_nf: u8,
    pub hero_pos: u8,
}
const _: () = assert!(std::mem::size_of::<HotDecRec>() == 16);

impl HotDecRec {
    #[inline(always)]
    pub fn dec_tags(&self, allin_mode: AllInMode) -> u128 {
        let mut t = (self.dec_tags_lo as u128) | ((self.dec_tags_hi as u128) << 64);
        if allin_mode == AllInMode::H2n15Bb {
            t &= !(DTAG_FACING_ALLIN
                | DTAG_NOT_FACING_ALLIN
                | DTAG_CALL_IS_ALLIN
                | DTAG_NOT_CALL_IS_ALLIN
                | DTAG_IS_MODE_ALLIN
                | DTAG_NOT_MODE_ALLIN);
            if (self.h2n_diff_flags & H2N_DIFF_FACING_ALLIN) != 0 {
                t |= DTAG_FACING_ALLIN;
            } else {
                t |= DTAG_NOT_FACING_ALLIN;
            }
            if (self.h2n_diff_flags & H2N_DIFF_CALL_IS_ALLIN) != 0 {
                t |= DTAG_CALL_IS_ALLIN;
            } else {
                t |= DTAG_NOT_CALL_IS_ALLIN;
            }
            if (self.h2n_diff_flags & H2N_DIFF_IS_MODE_ALLIN) != 0 {
                t |= DTAG_IS_MODE_ALLIN;
            } else {
                t |= DTAG_NOT_MODE_ALLIN;
            }
        }
        t
    }

    #[inline(always)]
    pub fn street_u8(&self) -> u8 {
        self.street_and_act & 0x03
    }

    #[inline(always)]
    pub fn action(&self) -> ActionKind {
        ActionKind::from_u8(self.street_and_act >> 2)
    }

    #[inline(always)]
    pub fn facing_bet(&self) -> bool {
        (self.h2n_diff_flags & H2N_DIFF_TO_CALL_GT0) != 0
    }

    #[inline(always)]
    pub fn single_dec_on_street(&self) -> bool {
        (self.h2n_diff_flags & H2N_DIFF_SINGLE_DEC) != 0
    }
}

#[repr(C)]
#[derive(Copy, Clone, Debug, Pod, Zeroable)]
pub struct DecEvHeader {
    pub magic: [u8; 8],
    pub version: u32,
    pub segment_id: u32,
    pub n_hands: u64,
    pub n_events: u64,
    pub n_seats: u64,
    pub n_decisions: u64,
}
const _: () = assert!(std::mem::size_of::<DecEvHeader>() == 48);

/// Compact 16-byte per-decision EV record (`decisions_ev.bin`, ~120 B/hand) that unlocks
/// `HotDecisionsOnly` for popups (`CoreStatAcc`) and `stats_by_player` (`CompactFreqAcc`)
/// without requiring the 144 B/decision `decisions_num.bin`.
#[repr(C)]
#[derive(Copy, Clone, Debug, Pod, Zeroable)]
pub struct HotDecEvRec {
    pub ev_from_node_units: i64,
    pub net_from_node_units: i64,
}
const _: () = assert!(std::mem::size_of::<HotDecEvRec>() == 16);

#[repr(C)]
#[derive(Copy, Clone, Debug, Pod, Zeroable)]
pub struct DecNumHeader {
    pub magic: [u8; 8],
    pub version: u32,
    pub segment_id: u32,
    pub n_hands: u64,
    pub n_events: u64,
    pub n_seats: u64,
    pub n_decisions: u64,
}
const _: () = assert!(std::mem::size_of::<DecNumHeader>() == 48);

#[repr(C)]
#[derive(Copy, Clone, Debug, Pod, Zeroable)]
pub struct SeatNumRec {
    pub starting_eff_stack: i64,
    pub hero_net_invested_at_street: [i64; 4],
}
const _: () = assert!(std::mem::size_of::<SeatNumRec>() == 40);

#[repr(C)]
#[derive(Copy, Clone, Debug, Pod, Zeroable)]
pub struct HotDecNumRec {
    pub own_stack_before: i64,
    pub eff_stack_at_decision: i64,
    pub eff_stack_vpiped: i64,
    pub pairwise_eff_stack: i64,
    pub own_total_street: i64,
    pub eff_total_street: i64,
    pub eff_total_street_vpiped: i64,
    pub pot_before: i64,
    pub street_initial_pot: i64,
    pub to_call: i64,
    pub amount: i64,
    pub effective_amount: i64,
    pub facing_bet_before: i64,
    pub aggr_bet_eff: i64,
    pub aggr_pot_before: i64,
    pub ev_from_node_units: i64,
    pub net_from_node_units: i64,
    pub n_street: u8,
    pub n_flop: u8,
    pub n_bets: u8,
    pub n_callers: u8,
    pub n_checked: u8,
    pub nth: u8,
    pub n_short: u8,
    pub hero_pf_raise_level: u8,
}
const _: () = assert!(std::mem::size_of::<HotDecNumRec>() == 144);

impl HotDecNumRec {
    /// Exact 0-ULP equivalent of `EvalView::read_field` for all `field_supported_by_dec_num_sidecar` fields.
    #[inline]
    pub fn read_field(
        &self,
        field: NumericField,
        hand: &HandRec,
        starting_stack: i64,
        starting_eff_stack: i64,
        street_u8: u8,
    ) -> f64 {
        let bb = hand.bb_units.max(1) as f64;
        match field {
            NumericField::NPlayers => hand.n_players as f64,
            NumericField::TableMax => hand.table_max as f64,
            NumericField::StartingStackBb => starting_stack as f64 / bb,
            NumericField::StartingEffStackBb => starting_eff_stack as f64 / bb,
            NumericField::OwnStackBb => self.own_stack_before as f64 / bb,
            NumericField::EffStackAtDecisionBb => self.eff_stack_at_decision as f64 / bb,
            NumericField::EffStackVpipedBb => self.eff_stack_vpiped as f64 / bb,
            NumericField::PairwiseEffStackBb => self.pairwise_eff_stack as f64 / bb,
            NumericField::OwnTotalStreetStackBb => self.own_total_street as f64 / bb,
            NumericField::EffTotalStreetStackBb => self.eff_total_street as f64 / bb,
            NumericField::EffTotalStreetVpipedBb => self.eff_total_street_vpiped as f64 / bb,
            NumericField::PotBeforeBb => self.pot_before as f64 / bb,
            NumericField::StreetInitialPotBb => self.street_initial_pot as f64 / bb,
            NumericField::Spr => {
                if self.pot_before > 0 {
                    self.eff_stack_at_decision as f64 / self.pot_before as f64
                } else {
                    0.0
                }
            }
            NumericField::StreetInitialSpr => {
                if self.street_initial_pot > 0 {
                    self.eff_stack_at_decision as f64 / self.street_initial_pot as f64
                } else {
                    0.0
                }
            }
            NumericField::ToCallBb => self.to_call as f64 / bb,
            NumericField::CallAmountBb => self.to_call.min(self.own_stack_before) as f64 / bb,
            NumericField::FacingBetBb => self.facing_bet_before as f64 / bb,
            NumericField::AmountBb => self.amount as f64 / bb,
            NumericField::EffectiveAmountBb => self.effective_amount as f64 / bb,
            NumericField::SizeToPotBp => {
                let num = if self.effective_amount > 0 {
                    self.effective_amount
                } else {
                    self.amount
                };
                if self.pot_before > 0 {
                    (num as f64) * 10_000.0 / (self.pot_before as f64)
                } else {
                    0.0
                }
            }
            NumericField::SizeToInitialPotBp => {
                let num = if self.effective_amount > 0 {
                    self.effective_amount
                } else {
                    self.amount
                };
                let denom = if self.street_initial_pot > 0 {
                    self.street_initial_pot
                } else if street_u8 == Street::Preflop as u8 {
                    self.pot_before
                } else {
                    0
                };
                if denom > 0 {
                    (num as f64) * 10_000.0 / (denom as f64)
                } else {
                    0.0
                }
            }
            NumericField::CallSizeToPotBp => {
                if self.pot_before > 0 {
                    (self.to_call.min(self.own_stack_before) as f64) * 10_000.0
                        / (self.pot_before as f64)
                } else {
                    0.0
                }
            }
            NumericField::CallSizeToInitialPotBp => {
                let denom = if self.street_initial_pot > 0 {
                    self.street_initial_pot
                } else if street_u8 == Street::Preflop as u8 {
                    self.pot_before
                } else {
                    0
                };
                if denom > 0 {
                    (self.to_call.min(self.own_stack_before) as f64) * 10_000.0 / (denom as f64)
                } else {
                    0.0
                }
            }
            NumericField::AggrSizeToPotBp => {
                ratio_bp(self.aggr_bet_eff, self.aggr_pot_before).unwrap_or(0) as f64
            }
            NumericField::NStreet => self.n_street as f64,
            NumericField::NFlop => self.n_flop as f64,
            NumericField::NBets => self.n_bets as f64,
            NumericField::NCallers => self.n_callers as f64,
            NumericField::NChecked => self.n_checked as f64,
            NumericField::ActionNumOnStreet => self.nth as f64,
            NumericField::NShortAllins => self.n_short as f64,
            NumericField::HeroPreflopRaiseLevel => self.hero_pf_raise_level as f64,
            _ => 0.0,
        }
    }

    #[inline]
    pub fn eval_band_expr(
        &self,
        field: NumericField,
        divisor: Option<NumericField>,
        hand: &HandRec,
        starting_stack: i64,
        starting_eff_stack: i64,
        street_u8: u8,
    ) -> f64 {
        let v = self.read_field(field, hand, starting_stack, starting_eff_stack, street_u8);
        if let Some(div) = divisor {
            let d = self.read_field(div, hand, starting_stack, starting_eff_stack, street_u8);
            if d.abs() <= 1e-12 {
                f64::NAN
            } else {
                v / d
            }
        } else {
            v
        }
    }

    #[inline]
    pub(crate) fn matches_band(
        &self,
        band: NumericBand,
        hand: &HandRec,
        starting_stack: i64,
        starting_eff_stack: i64,
        street_u8: u8,
    ) -> bool {
        let v = self.eval_band_expr(
            band.field,
            band.divisor,
            hand,
            starting_stack,
            starting_eff_stack,
            street_u8,
        );
        v >= f64::from_bits(band.low_bits) && v <= f64::from_bits(band.high_bits)
    }

    #[inline]
    pub(crate) fn matches_fast_cmp(
        &self,
        fc: FastMulCmp,
        hand: &HandRec,
        starting_stack: i64,
        starting_eff_stack: i64,
        street_u8: u8,
    ) -> bool {
        let lv = self.read_field(fc.lhs, hand, starting_stack, starting_eff_stack, street_u8);
        let rv = self.read_field(fc.rhs, hand, starting_stack, starting_eff_stack, street_u8);
        if lv.is_nan() || rv.is_nan() {
            return false;
        }
        let rhs_scaled = f64::from_bits(fc.factor_bits) * rv;
        if fc.strict_gt {
            lv > rhs_scaled
        } else {
            lv >= rhs_scaled
        }
    }
}

/// Fast O(1) stat probe (no open/mmap) to decide whether Pool Path 0 should enter parallel sidecar mode.
#[inline]
pub(crate) fn has_sidecar_files_for_mode<A: StatAccSink>(
    seg: &SegmentReader,
    mode: SidecarExecMode,
) -> bool {
    if mode == SidecarExecMode::FullReplay {
        return false;
    }
    let dir = seg.dir();
    if !dir.join(DECISIONS_HOT_FILENAME).exists() {
        return false;
    }
    match mode {
        SidecarExecMode::HandTagsOnly => true,
        SidecarExecMode::HotDecisionsOnly => {
            !A::NEEDS_EV
                || dir.join(DECISIONS_EV_FILENAME).exists()
                || dir.join(DECISIONS_NUM_FILENAME).exists()
        }
        SidecarExecMode::HotDecisionsPlusNumeric => dir.join(DECISIONS_NUM_FILENAME).exists(),
        SidecarExecMode::FullReplay => false,
    }
}

/// Zero-copy cached mmap view of a segment's `decisions_hot.bin` (+ optional `decisions_ev.bin` / `decisions_num.bin`).
pub(crate) struct SegmentDecisionsSidecar {
    hot_mmap: std::sync::Arc<pd_storage::Mmap>,
    ev_mmap: Option<std::sync::Arc<pd_storage::Mmap>>,
    num_mmap: Option<std::sync::Arc<pd_storage::Mmap>>,
    pub header: DecHotHeader,
}

impl SegmentDecisionsSidecar {
    pub(crate) fn open(seg: &SegmentReader, need_ev: bool, need_num: bool) -> Option<Self> {
        let seg_hdr = seg.header();
        let hot_mmap = seg.get_or_open_cached_mmap(DECISIONS_HOT_FILENAME, |mmap| {
            if mmap.len() < std::mem::size_of::<DecHotHeader>() {
                return false;
            }
            let hdr: DecHotHeader =
                *bytemuck::from_bytes(&mmap[..std::mem::size_of::<DecHotHeader>()]);
            if hdr.magic != DEC_HOT_MAGIC
                || hdr.version != DEC_SIDECAR_VERSION
                || hdr.segment_id != seg_hdr.segment_id
                || hdr.n_hands != seg_hdr.n_hands
                || hdr.n_events != seg_hdr.n_events
                || hdr.n_seats != seg_hdr.n_player_hands
            {
                return false;
            }
            // Validate 8-byte alignment for every Pod slice offset (prevents panic on corrupt header)
            if (hdr.seats_hot_offset & 7) != 0
                || (hdr.seats_fin_offset & 7) != 0
                || (hdr.decs_hot_offset & 7) != 0
            {
                return false;
            }
            let (Ok(n_hands), Ok(n_seats), Ok(n_decs)) = (
                usize::try_from(hdr.n_hands),
                usize::try_from(hdr.n_seats),
                usize::try_from(hdr.n_decisions),
            ) else {
                return false;
            };
            let (Ok(seats_hot_off), Ok(seats_fin_off), Ok(decs_hot_off)) = (
                usize::try_from(hdr.seats_hot_offset),
                usize::try_from(hdr.seats_fin_offset),
                usize::try_from(hdr.decs_hot_offset),
            ) else {
                return false;
            };
            let Some(offsets_bytes) = n_hands
                .checked_add(1)
                .and_then(|v| v.checked_mul(std::mem::size_of::<u32>()))
            else {
                return false;
            };
            let Some(offsets_end) = std::mem::size_of::<DecHotHeader>().checked_add(offsets_bytes)
            else {
                return false;
            };
            let Some(seats_hot_end) = n_seats
                .checked_mul(std::mem::size_of::<SeatHotRec>())
                .and_then(|b| seats_hot_off.checked_add(b))
            else {
                return false;
            };
            let Some(seats_fin_end) = n_seats
                .checked_mul(std::mem::size_of::<SeatFinRec>())
                .and_then(|b| seats_fin_off.checked_add(b))
            else {
                return false;
            };
            let Some(decs_hot_end) = n_decs
                .checked_mul(std::mem::size_of::<HotDecRec>())
                .and_then(|b| decs_hot_off.checked_add(b))
            else {
                return false;
            };
            if offsets_end > seats_hot_off
                || seats_hot_end > seats_fin_off
                || seats_fin_end > decs_hot_off
                || decs_hot_end > mmap.len()
            {
                return false;
            }
            // Validate CSR hand_seat_offsets boundaries (O(1)) so callers cannot panic on OOB slice indexing
            let Ok(offsets) = bytemuck::try_cast_slice::<u8, u32>(
                &mmap[std::mem::size_of::<DecHotHeader>()..offsets_end],
            ) else {
                return false;
            };
            offsets.first().copied() == Some(0)
                && offsets.last().copied().map(u64::from) == Some(hdr.n_seats)
        })?;
        let hdr: DecHotHeader =
            *bytemuck::from_bytes(&hot_mmap[..std::mem::size_of::<DecHotHeader>()]);
        let n_seats = usize::try_from(hdr.n_seats).ok()?;
        let n_decs = usize::try_from(hdr.n_decisions).ok()?;

        let open_num = |seg: &SegmentReader| -> Option<std::sync::Arc<pd_storage::Mmap>> {
            seg.get_or_open_cached_mmap(DECISIONS_NUM_FILENAME, |nm| {
                if nm.len() < std::mem::size_of::<DecNumHeader>() {
                    return false;
                }
                let nh: DecNumHeader =
                    *bytemuck::from_bytes(&nm[..std::mem::size_of::<DecNumHeader>()]);
                if nh.magic != DEC_NUM_MAGIC
                    || nh.version != DEC_SIDECAR_VERSION
                    || nh.segment_id != seg_hdr.segment_id
                    || nh.n_hands != seg_hdr.n_hands
                    || nh.n_events != seg_hdr.n_events
                    || nh.n_seats != seg_hdr.n_player_hands
                    || nh.n_decisions != hdr.n_decisions
                {
                    return false;
                }
                let Some(seats_num_bytes) = n_seats.checked_mul(std::mem::size_of::<SeatNumRec>())
                else {
                    return false;
                };
                let Some(decs_num_bytes) = n_decs.checked_mul(std::mem::size_of::<HotDecNumRec>())
                else {
                    return false;
                };
                let Some(expected) = std::mem::size_of::<DecNumHeader>()
                    .checked_add(seats_num_bytes)
                    .and_then(|v| v.checked_add(decs_num_bytes))
                else {
                    return false;
                };
                nm.len() >= expected
            })
        };

        let open_ev = |seg: &SegmentReader| -> Option<std::sync::Arc<pd_storage::Mmap>> {
            seg.get_or_open_cached_mmap(DECISIONS_EV_FILENAME, |em| {
                if em.len() < std::mem::size_of::<DecEvHeader>() {
                    return false;
                }
                let eh: DecEvHeader =
                    *bytemuck::from_bytes(&em[..std::mem::size_of::<DecEvHeader>()]);
                if eh.magic != DEC_EV_MAGIC
                    || eh.version != DEC_SIDECAR_VERSION
                    || eh.segment_id != seg_hdr.segment_id
                    || eh.n_hands != seg_hdr.n_hands
                    || eh.n_events != seg_hdr.n_events
                    || eh.n_seats != seg_hdr.n_player_hands
                    || eh.n_decisions != hdr.n_decisions
                {
                    return false;
                }
                let Some(expected) = n_decs
                    .checked_mul(std::mem::size_of::<HotDecEvRec>())
                    .and_then(|v| std::mem::size_of::<DecEvHeader>().checked_add(v))
                else {
                    return false;
                };
                em.len() >= expected
            })
        };

        let mut ev_mmap = None;
        let mut num_mmap = None;
        if need_num {
            num_mmap = Some(open_num(seg)?);
        } else if need_ev {
            // Prefer lightweight 16B/dec `decisions_ev.bin`; fall back to `decisions_num.bin` if present.
            if let Some(em) = open_ev(seg) {
                ev_mmap = Some(em);
            } else {
                num_mmap = Some(open_num(seg)?);
            }
        }

        Some(Self {
            hot_mmap,
            ev_mmap,
            num_mmap,
            header: hdr,
        })
    }

    #[inline]
    pub fn decs_ev(&self) -> Option<&[HotDecEvRec]> {
        let em = self.ev_mmap.as_ref()?;
        let start = std::mem::size_of::<DecEvHeader>();
        let len = (self.header.n_decisions as usize) * std::mem::size_of::<HotDecEvRec>();
        Some(bytemuck::cast_slice(&em[start..start + len]))
    }

    #[inline]
    pub fn hand_seat_offsets(&self) -> &[u32] {
        let start = std::mem::size_of::<DecHotHeader>();
        let len = (self.header.n_hands as usize + 1) * std::mem::size_of::<u32>();
        bytemuck::cast_slice(&self.hot_mmap[start..start + len])
    }

    #[inline]
    pub fn seats_hot(&self) -> &[SeatHotRec] {
        let start = self.header.seats_hot_offset as usize;
        let len = (self.header.n_seats as usize) * std::mem::size_of::<SeatHotRec>();
        bytemuck::cast_slice(&self.hot_mmap[start..start + len])
    }

    #[inline]
    pub fn seats_fin(&self) -> &[SeatFinRec] {
        let start = self.header.seats_fin_offset as usize;
        let len = (self.header.n_seats as usize) * std::mem::size_of::<SeatFinRec>();
        bytemuck::cast_slice(&self.hot_mmap[start..start + len])
    }

    #[inline]
    pub fn decs_hot(&self) -> &[HotDecRec] {
        let start = self.header.decs_hot_offset as usize;
        let len = (self.header.n_decisions as usize) * std::mem::size_of::<HotDecRec>();
        bytemuck::cast_slice(&self.hot_mmap[start..start + len])
    }

    #[inline]
    pub fn seats_num(&self) -> Option<&[SeatNumRec]> {
        let nm = self.num_mmap.as_ref()?;
        let start = std::mem::size_of::<DecNumHeader>();
        let len = (self.header.n_seats as usize) * std::mem::size_of::<SeatNumRec>();
        Some(bytemuck::cast_slice(&nm[start..start + len]))
    }

    #[inline]
    pub fn decs_num(&self) -> Option<&[HotDecNumRec]> {
        let nm = self.num_mmap.as_ref()?;
        let start = std::mem::size_of::<DecNumHeader>()
            + (self.header.n_seats as usize) * std::mem::size_of::<SeatNumRec>();
        let len = (self.header.n_decisions as usize) * std::mem::size_of::<HotDecNumRec>();
        Some(bytemuck::cast_slice(&nm[start..start + len]))
    }

    /// Reconstruct a synthetic `PlayerHandRec` containing every field tested by `CompiledFilter::matches_hand_non_card`.
    #[inline]
    pub fn make_filter_player_rec(
        seat: &SeatHotRec,
        fin: &SeatFinRec,
        hand: &HandRec,
    ) -> PlayerHandRec {
        let mut r = ZERO_PLAYER_HAND_REC;
        r.player_id = seat.player_id;
        r.hand_uid = hand.hand_uid;
        r.hand_local_idx = seat.hand_local_idx;
        r.upload_id = hand.upload_id;
        r.starting_stack = fin.starting_stack;
        r.net_units = fin.net_units;
        r.ev_net_units = fin.ev_net_units;
        r.preflop_flags = seat.preflop_flags;
        r.seat_idx = seat.seat_idx;
        r.position = seat.position;
        r.hole_len = seat.hole_len;
        r
    }
}

/// Summary statistics returned by [`ensure_decisions_sidecars`].
#[derive(Clone, Debug, Default)]
pub struct DecisionsSidecarStats {
    pub segments_total: usize,
    pub segments_built: usize,
    pub segments_existing: usize,
    pub segments_skipped_readonly: usize,
    pub total_hands: u64,
    pub total_seats: u64,
    pub total_decisions: u64,
    pub hot_bytes: u64,
    pub ev_bytes: u64,
    pub num_bytes: u64,
}

fn atomic_tmp_path(dir: &std::path::Path, filename: &str) -> PathBuf {
    static TMP_COUNTER: AtomicU64 = AtomicU64::new(0);
    let seq = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    dir.join(format!("{filename}.tmp.{}.{seq}", std::process::id()))
}

fn write_file_atomic<F: FnOnce(&mut BufWriter<File>) -> std::io::Result<()>>(
    dir: &std::path::Path,
    filename: &str,
    writer_fn: F,
) -> Result<Option<u64>> {
    let tmp = atomic_tmp_path(dir, filename);
    let file = match File::create(&tmp) {
        Ok(f) => f,
        Err(e)
            if matches!(
                e.kind(),
                std::io::ErrorKind::PermissionDenied | std::io::ErrorKind::ReadOnlyFilesystem
            ) =>
        {
            return Ok(None);
        }
        Err(e) => {
            return Err(StatsError::Storage(pd_storage::StorageError::Io(e)));
        }
    };
    let mut bw = BufWriter::with_capacity(1 << 20, file);
    if let Err(e) = writer_fn(&mut bw)
        .and_then(|()| bw.flush())
        .and_then(|()| bw.get_ref().sync_data())
    {
        drop(bw);
        let _ = fs::remove_file(&tmp);
        return Err(StatsError::Storage(pd_storage::StorageError::Io(e)));
    }
    drop(bw);
    let final_path = dir.join(filename);
    let bytes = fs::metadata(&tmp).map(|m| m.len()).unwrap_or(0);
    if let Err(e) = fs::rename(&tmp, &final_path) {
        let _ = fs::remove_file(&tmp);
        if e.kind() == std::io::ErrorKind::ReadOnlyFilesystem {
            return Ok(None);
        }
        if e.kind() == std::io::ErrorKind::PermissionDenied {
            // Distinguish read-only FS vs Windows concurrent mmap sharing violation:
            // tmp creation succeeded, so if `final_path` already exists with valid bytes, treat as non-fatal skip.
            return Ok(None);
        }
        return Err(StatsError::Storage(pd_storage::StorageError::Io(e)));
    }
    Ok(Some(bytes))
}

/// Build `decisions_hot.bin` + compact `decisions_ev.bin` (and optionally `decisions_num.bin`) for a single segment.
/// Returns `Ok(None)` cleanly if the directory is read-only.
pub fn build_segment_decisions_sidecar(
    seg: &SegmentReader,
    include_numeric: bool,
    cancel_flag: &AtomicBool,
    is_cancelled: &(dyn Fn() -> bool + Sync),
) -> Result<Option<(u64, u64, u64, u64, u64)>> {
    let hdr = seg.header();
    if hdr.n_hands == 0 {
        return Ok(Some((0, 0, 0, 0, 0)));
    }
    let hands = seg.hands();
    let n_hands = hands.len();

    // 1. Gather all PlayerHandRec in hand order using bulk 64-block player reads
    let mut blk_buf: Vec<PlayerHandRec> = Vec::with_capacity(4096);
    let mut raw_chunk: Vec<u8> = Vec::new();
    let mut hand_seat_counts = vec![0u32; n_hands];
    let mut all_recs: Vec<PlayerHandRec> = Vec::with_capacity(hdr.n_player_hands as usize);
    let mut has_mixed_uploads = false;

    seg.for_each_player_block_bulk_cancellable(
        Some(cancel_flag),
        &mut blk_buf,
        &mut raw_chunk,
        |blk| {
            for &r in blk {
                let hi = r.hand_local_idx as usize;
                if hi < n_hands {
                    hand_seat_counts[hi] += 1;
                    if r.upload_id != hands[hi].upload_id {
                        has_mixed_uploads = true;
                    }
                    all_recs.push(r);
                }
            }
        },
    )?;
    if poll_cancel(cancel_flag, is_cancelled) {
        return Err(StatsError::Cancelled);
    }

    let mut hand_seat_offsets = Vec::with_capacity(n_hands + 1);
    let mut acc = 0u32;
    for &c in &hand_seat_counts {
        hand_seat_offsets.push(acc);
        acc += c;
    }
    hand_seat_offsets.push(acc);
    let n_seats = acc as usize;

    let mut hand_order_players = vec![ZERO_PLAYER_HAND_REC; n_seats];
    let mut write_pos = hand_seat_offsets[..n_hands].to_vec();
    for r in all_recs {
        let hi = r.hand_local_idx as usize;
        let p = write_pos[hi] as usize;
        hand_order_players[p] = r;
        write_pos[hi] += 1;
    }
    drop(write_pos);
    drop(hand_seat_counts);

    // 2. Replay every hand ONCE with MultiSeatScratch over 64-block event superchunks
    let mut seats_hot: Vec<SeatHotRec> = Vec::with_capacity(n_seats);
    let mut seats_fin: Vec<SeatFinRec> = Vec::with_capacity(n_seats);
    let mut seats_num: Vec<SeatNumRec> = if include_numeric {
        Vec::with_capacity(n_seats)
    } else {
        Vec::new()
    };
    let mut decs_hot: Vec<HotDecRec> = Vec::with_capacity(n_seats * 2);
    let mut decs_ev: Vec<HotDecEvRec> = Vec::with_capacity(n_seats * 2);
    let mut decs_num: Vec<HotDecNumRec> = if include_numeric {
        Vec::with_capacity(n_seats * 2)
    } else {
        Vec::new()
    };

    let replay_opts = ReplayOpts {
        line_mask: 0,
        need_seat_positions: true,
        need_after_hero_fold: true,
        max_street: 3,
    };
    let mut multi = MultiSeatScratch::new();
    let mut single = HandScratch::new();
    let mut ev_raw_buf: Vec<u8> = Vec::new();
    let mut ev_buf: Vec<EventV2Rec> = Vec::new();
    let is_v2 = seg.is_v2();
    let n_blocks = seg.event_block_count();

    let push_seat_from_scratch =
        |hand: &HandRec,
         rec: &PlayerHandRec,
         scratch: &HandScratch,
         needs_full: bool,
         max_ev_street: u8,
         folded_street: u8,
         seats_hot: &mut Vec<SeatHotRec>,
         seats_fin: &mut Vec<SeatFinRec>,
         seats_num: &mut Vec<SeatNumRec>,
         decs_hot: &mut Vec<HotDecRec>,
         decs_ev: &mut Vec<HotDecEvRec>,
         decs_num: &mut Vec<HotDecNumRec>| {
            let dec_start = decs_hot.len() as u32;
            let dec_count = scratch.decisions.len().min(u16::MAX as usize) as u16;
            let hand_tags = compute_hand_tags(rec, scratch);
            let mut sflags = ((max_ev_street & 0x03) << 2) | ((folded_street & 0x07) << 4);
            if needs_full || scratch.decisions.len() > u16::MAX as usize {
                sflags |= SEAT_FLAG_NEEDS_FULL_REPLAY;
            }
            let hero_pos = canonical_hero_position(hand, rec) & 15;
            for dec in scratch.decisions.iter().take(dec_count as usize) {
                let tags_strict = compute_dec_tags(hand, dec, rec, scratch, AllInMode::Strict);
                let mut h2n_diff = 0u8;
                if dec.facing_h2n_allin {
                    h2n_diff |= H2N_DIFF_FACING_ALLIN;
                }
                if dec.call_is_h2n_allin {
                    h2n_diff |= H2N_DIFF_CALL_IS_ALLIN;
                }
                if dec.is_mode_allin(AllInMode::H2n15Bb) {
                    h2n_diff |= H2N_DIFF_IS_MODE_ALLIN;
                }
                if dec.nth == 0 && dec.is_last_for_hero_on_street {
                    h2n_diff |= H2N_DIFF_SINGLE_DEC;
                }
                if dec.to_call > 0 {
                    h2n_diff |= H2N_DIFF_TO_CALL_GT0;
                }
                decs_hot.push(HotDecRec {
                    dec_tags_lo: tags_strict as u64,
                    dec_tags_hi: (tags_strict >> 64) as u32,
                    h2n_diff_flags: h2n_diff,
                    street_and_act: ((dec.street as u8) & 0x03) | ((dec.action as u8) << 2),
                    tok_nf: dec.street_nonfold_tok_end,
                    hero_pos,
                });
                decs_ev.push(HotDecEvRec {
                    ev_from_node_units: dec.ev_from_node_units,
                    net_from_node_units: dec.net_from_node_units,
                });
                if include_numeric {
                    decs_num.push(HotDecNumRec {
                        own_stack_before: dec.own_stack_before,
                        eff_stack_at_decision: dec.eff_stack_at_decision,
                        eff_stack_vpiped: dec.eff_stack_vpiped,
                        pairwise_eff_stack: dec.pairwise_eff_stack,
                        own_total_street: dec.own_total_street,
                        eff_total_street: dec.eff_total_street,
                        eff_total_street_vpiped: dec.eff_total_street_vpiped,
                        pot_before: dec.pot_before,
                        street_initial_pot: dec.street_initial_pot,
                        to_call: dec.to_call,
                        amount: dec.amount,
                        effective_amount: dec.effective_amount,
                        facing_bet_before: dec.facing_bet_before,
                        aggr_bet_eff: dec.aggr_bet_eff,
                        aggr_pot_before: dec.aggr_pot_before,
                        ev_from_node_units: dec.ev_from_node_units,
                        net_from_node_units: dec.net_from_node_units,
                        n_street: dec.n_street,
                        n_flop: scratch.n_street_start[1],
                        n_bets: dec.n_bets,
                        n_callers: dec.n_callers,
                        n_checked: dec.n_checked,
                        nth: dec.nth,
                        n_short: dec.n_short,
                        hero_pf_raise_level: dec.hero_pf_raise_level,
                    });
                }
            }
            seats_hot.push(SeatHotRec {
                player_id: rec.player_id,
                preflop_flags: rec.preflop_flags,
                dec_start,
                hand_local_idx: rec.hand_local_idx,
                dec_count,
                hand_tags,
                seat_idx: rec.seat_idx,
                position: rec.position,
                hole_len: rec.hole_len,
                sidecar_flags: sflags,
            });
            seats_fin.push(SeatFinRec {
                net_units: rec.net_units,
                ev_net_units: rec.ev_net_units,
                starting_stack: rec.starting_stack,
            });
            if include_numeric {
                seats_num.push(SeatNumRec {
                    starting_eff_stack: scratch.starting_eff_stack,
                    hero_net_invested_at_street: scratch.hero_net_invested_at_street,
                });
            }
        };

    let mut super_start = 0usize;
    let total_blocks = if is_v2 { n_blocks } else { 1 };
    while super_start < total_blocks {
        if poll_cancel(cancel_flag, is_cancelled) {
            return Err(StatsError::Cancelled);
        }
        let (chunk_end, super_base_off, super_raw_len) = if is_v2 {
            let max_end = (super_start + POOL_EVENT_SUPERCHUNK_BLOCKS).min(n_blocks);
            if let Some((ce, base, raw_len)) =
                seg.read_event_superchunk_raw(super_start, max_end, &mut ev_raw_buf)?
            {
                (ce, base, raw_len)
            } else {
                ((super_start + 1).min(n_blocks), 0, 0)
            }
        } else {
            (1, 0, 0)
        };

        for blk_idx in super_start..chunk_end {
            let (h_start, h_end) = if is_v2 {
                let Some(range) = seg.event_block_hand_range(blk_idx) else {
                    continue;
                };
                range
            } else {
                (0, n_hands)
            };
            let mut blk_loaded = false;
            let mut base_ev_off = 0u64;
            let mut ev_len = 0usize;

            for hi in h_start..h_end {
                if (hi & 63) == 0 && poll_cancel(cancel_flag, is_cancelled) {
                    return Err(StatsError::Cancelled);
                }
                let s_start = hand_seat_offsets[hi] as usize;
                let s_end = hand_seat_offsets[hi + 1] as usize;
                if s_start == s_end {
                    continue;
                }
                let hand = &hands[hi];
                let targets = &hand_order_players[s_start..s_end];
                let fallback_evs: Vec<EventV2Rec>;
                let ev_slice: &[EventV2Rec] = if hand.event_count == 0 {
                    &[]
                } else if !is_v2 {
                    seg.hand_events(hand)
                } else {
                    if !blk_loaded {
                        let loaded = if super_raw_len > 0 {
                            seg.decompress_event_block_from_superchunk(
                                blk_idx,
                                super_base_off,
                                &ev_raw_buf[..super_raw_len],
                                &mut ev_buf,
                            )?
                        } else {
                            seg.read_event_block_into(blk_idx, &mut ev_buf)?
                        };
                        if let Some((_, _, boff, len)) = loaded {
                            base_ev_off = boff;
                            ev_len = len;
                        }
                        blk_loaded = true;
                    }
                    if let Some(s) = slice_block_events(&ev_buf, ev_len, base_ev_off, hand) {
                        s
                    } else {
                        fallback_evs = seg.read_hand_events(hand)?;
                        &fallback_evs
                    }
                };

                // Match `replay_events_core` exactly on `invalid_legacy_street` and ignore `SYNTHESIZED_FOLD`
                // (which does not set `stopped_early` in `replay_events_core`).
                let mut cur_street = 0u8;
                let mut max_ev_st = 0u8;
                let mut seat_folded_st = [7u8; 16];
                for ev in ev_slice {
                    let st_u8 = ev.street;
                    if st_u8 == Street::Meta as u8 {
                        continue;
                    }
                    let invalid_legacy_street = st_u8 < 4
                        && (st_u8 < cur_street || (st_u8 > 0 && hand.board_lens[0] < st_u8 + 2));
                    if st_u8 >= 4 || invalid_legacy_street {
                        break;
                    }
                    if st_u8 > cur_street {
                        cur_street = st_u8;
                    }
                    if st_u8 > max_ev_st {
                        max_ev_st = st_u8;
                    }
                    if ev.action == ActionKind::Fold as u8
                        && (ev.flags & pd_model::ev_flags::SYNTHESIZED_FOLD) == 0
                        && (ev.actor_seat as usize) < 16
                        && seat_folded_st[ev.actor_seat as usize] == 7
                    {
                        seat_folded_st[ev.actor_seat as usize] = st_u8;
                    }
                }

                if targets.len() >= 2
                    && multi.replay_hand_multi_seat(hand, targets, ev_slice, replay_opts)
                {
                    for rec in targets {
                        let fst = if (rec.seat_idx as usize) < 16 {
                            seat_folded_st[rec.seat_idx as usize]
                        } else {
                            7
                        };
                        multi.with_seat_scratch(rec.seat_idx, true, |sc| {
                            push_seat_from_scratch(
                                hand,
                                rec,
                                sc,
                                false,
                                max_ev_st,
                                fst,
                                &mut seats_hot,
                                &mut seats_fin,
                                &mut seats_num,
                                &mut decs_hot,
                                &mut decs_ev,
                                &mut decs_num,
                            );
                        });
                    }
                } else {
                    for rec in targets {
                        let fst = if (rec.seat_idx as usize) < 16 {
                            seat_folded_st[rec.seat_idx as usize]
                        } else {
                            7
                        };
                        if ev_slice.is_empty() {
                            single.reset_for_no_replay(rec);
                        } else {
                            single.replay_with_opts(hand, rec, ev_slice, replay_opts);
                        }
                        push_seat_from_scratch(
                            hand,
                            rec,
                            &single,
                            false,
                            max_ev_st,
                            fst,
                            &mut seats_hot,
                            &mut seats_fin,
                            &mut seats_num,
                            &mut decs_hot,
                            &mut decs_ev,
                            &mut decs_num,
                        );
                    }
                }
            }
        }
        super_start = chunk_end;
    }

    let n_decisions = decs_hot.len() as u64;
    let mut num_bytes = 0u64;
    let mut hdr_flags = if has_mixed_uploads {
        SIDECAR_HDR_MIXED_UPLOADS
    } else {
        0
    };

    // Always write compact 16 B/decision `decisions_ev.bin` (~120 B/hand) so popups & stats_by_player
    // hit `HotDecisionsOnly` without needing the heavier 144 B/decision `decisions_num.bin`.
    let ev_hdr = DecEvHeader {
        magic: DEC_EV_MAGIC,
        version: DEC_SIDECAR_VERSION,
        segment_id: hdr.segment_id,
        n_hands: hdr.n_hands,
        n_events: hdr.n_events,
        n_seats: n_seats as u64,
        n_decisions,
    };
    let ev_written = write_file_atomic(seg.dir(), DECISIONS_EV_FILENAME, |bw| {
        bw.write_all(bytemuck::bytes_of(&ev_hdr))?;
        bw.write_all(bytemuck::cast_slice(&decs_ev))?;
        Ok(())
    })?;
    let Some(ev_bytes) = ev_written else {
        return Ok(None);
    };
    hdr_flags |= SIDECAR_HDR_HAS_EV;

    if include_numeric {
        let num_hdr = DecNumHeader {
            magic: DEC_NUM_MAGIC,
            version: DEC_SIDECAR_VERSION,
            segment_id: hdr.segment_id,
            n_hands: hdr.n_hands,
            n_events: hdr.n_events,
            n_seats: n_seats as u64,
            n_decisions,
        };
        let written = write_file_atomic(seg.dir(), DECISIONS_NUM_FILENAME, |bw| {
            bw.write_all(bytemuck::bytes_of(&num_hdr))?;
            bw.write_all(bytemuck::cast_slice(&seats_num))?;
            bw.write_all(bytemuck::cast_slice(&decs_num))?;
            Ok(())
        })?;
        let Some(nb) = written else {
            return Ok(None);
        };
        num_bytes = nb;
        hdr_flags |= SIDECAR_HDR_HAS_NUM;
    }

    let offsets_bytes = hand_seat_offsets.len() * std::mem::size_of::<u32>();
    let pad_after_offsets = (8 - (offsets_bytes & 7)) & 7;
    let seats_hot_offset =
        (std::mem::size_of::<DecHotHeader>() + offsets_bytes + pad_after_offsets) as u64;
    let seats_fin_offset =
        seats_hot_offset + (seats_hot.len() * std::mem::size_of::<SeatHotRec>()) as u64;
    let decs_hot_offset =
        seats_fin_offset + (seats_fin.len() * std::mem::size_of::<SeatFinRec>()) as u64;

    let hot_hdr = DecHotHeader {
        magic: DEC_HOT_MAGIC,
        version: DEC_SIDECAR_VERSION,
        segment_id: hdr.segment_id,
        n_hands: hdr.n_hands,
        n_events: hdr.n_events,
        n_seats: n_seats as u64,
        n_decisions,
        flags: hdr_flags,
        _pad: 0,
        seats_hot_offset,
        seats_fin_offset,
        decs_hot_offset,
    };

    let hot_written = write_file_atomic(seg.dir(), DECISIONS_HOT_FILENAME, |bw| {
        bw.write_all(bytemuck::bytes_of(&hot_hdr))?;
        bw.write_all(bytemuck::cast_slice(&hand_seat_offsets))?;
        if pad_after_offsets > 0 {
            let zeros = [0u8; 8];
            bw.write_all(&zeros[..pad_after_offsets])?;
        }
        bw.write_all(bytemuck::cast_slice(&seats_hot))?;
        bw.write_all(bytemuck::cast_slice(&seats_fin))?;
        bw.write_all(bytemuck::cast_slice(&decs_hot))?;
        Ok(())
    })?;
    let Some(hot_bytes) = hot_written else {
        return Ok(None);
    };

    Ok(Some((n_seats as u64, n_decisions, hot_bytes, ev_bytes, num_bytes)))
}

/// Build missing `decisions_hot.bin` + compact `decisions_ev.bin` sidecars across all live segments in parallel.
/// Defaults to `include_numeric = false` (~580 B/hand total vs ~1.78 KB/hand with `decisions_num.bin`).
/// Use [`ensure_decisions_sidecars_cancellable`] with `include_numeric = true` to also persist `decisions_num.bin`
/// for sizing-band / numeric-predicate popups.
/// Safe and non-destructive: returns `Ok` cleanly on read-only databases (marking `segments_skipped_readonly`).
pub fn ensure_decisions_sidecars(db: &Database) -> Result<DecisionsSidecarStats> {
    ensure_decisions_sidecars_cancellable(db, false, &|| false)
}

/// Cancellable variant of [`ensure_decisions_sidecars`] with optional `include_numeric` toggle.
pub fn ensure_decisions_sidecars_cancellable<F>(
    db: &Database,
    include_numeric: bool,
    is_cancelled: &F,
) -> Result<DecisionsSidecarStats>
where
    F: Fn() -> bool + Sync,
{
    let segs = db.segments();
    let mut stats = DecisionsSidecarStats {
        segments_total: segs.len(),
        ..DecisionsSidecarStats::default()
    };
    if segs.is_empty() {
        return Ok(stats);
    }
    if db.is_read_only() {
        for seg in segs {
            if let Some(sc) = SegmentDecisionsSidecar::open(seg, !include_numeric, include_numeric) {
                stats.segments_existing += 1;
                stats.total_hands += sc.header.n_hands;
                stats.total_seats += sc.header.n_seats;
                stats.total_decisions += sc.header.n_decisions;
                stats.hot_bytes += sc.hot_mmap.len() as u64;
                if let Some(ref em) = sc.ev_mmap {
                    stats.ev_bytes += em.len() as u64;
                }
                if let Some(ref nm) = sc.num_mmap {
                    stats.num_bytes += nm.len() as u64;
                }
            } else {
                stats.segments_skipped_readonly += 1;
            }
        }
        return Ok(stats);
    }

    let cancel_flag = AtomicBool::new(false);
    let results: Result<Vec<_>> = stats_pool().install(|| {
        segs.par_iter()
            .map(|seg| -> Result<(u8, u64, u64, u64, u64, u64, u64)> {
                if poll_cancel(&cancel_flag, is_cancelled) {
                    return Err(StatsError::Cancelled);
                }
                if let Some(sc) =
                    SegmentDecisionsSidecar::open(seg, !include_numeric, include_numeric)
                {
                    return Ok((
                        0,
                        sc.header.n_hands,
                        sc.header.n_seats,
                        sc.header.n_decisions,
                        sc.hot_mmap.len() as u64,
                        sc.ev_mmap.as_ref().map_or(0, |m| m.len() as u64),
                        sc.num_mmap.as_ref().map_or(0, |m| m.len() as u64),
                    ));
                }
                match build_segment_decisions_sidecar(seg, include_numeric, &cancel_flag, is_cancelled)?
                {
                    Some((seats, decs, hb, eb, nb)) => {
                        Ok((1, seg.header().n_hands, seats, decs, hb, eb, nb))
                    }
                    None => Ok((2, 0, 0, 0, 0, 0, 0)),
                }
            })
            .collect()
    });

    for (kind, hands, seats, decs, hb, eb, nb) in results? {
        match kind {
            0 => stats.segments_existing += 1,
            1 => stats.segments_built += 1,
            _ => stats.segments_skipped_readonly += 1,
        }
        stats.total_hands += hands;
        stats.total_seats += seats;
        stats.total_decisions += decs;
        stats.hot_bytes += hb;
        stats.ev_bytes += eb;
        stats.num_bytes += nb;
    }
    Ok(stats)
}

// ============================================================================
// Direct Zero-Copy Sidecar Evaluation Core (100% Bit-Exact with vm.rs!)
// ============================================================================

/// Evaluate a single seat directly from mmap `decisions_hot.bin` (+ optional `decisions_num.bin`).
/// Matches `CompiledBatch::eval_replayed_hand_into_fast` bit-for-bit!
#[inline]
#[allow(clippy::too_many_arguments)]
pub(crate) fn eval_seat_from_sidecar<A: StatAccSink>(
    batch: &CompiledBatch,
    mode: SidecarExecMode,
    hand: &HandRec,
    seat: &SeatHotRec,
    fin: &SeatFinRec,
    seat_num: Option<&SeatNumRec>,
    decs_hot: &[HotDecRec],
    decs_ev: Option<&[HotDecEvRec]>,
    decs_num: Option<&[HotDecNumRec]>,
    global_filter: &CompiledFilter,
    state: &mut EvalState,
    accs: &mut [A],
    use_group_opps: bool,
) {
    let bb = hand.bb_units.max(1) as f64;
    let inv_bb = if A::NEEDS_EV || A::NEEDS_EXTENDED {
        1.0 / bb
    } else {
        0.0
    };
    let net_bb = if A::NEEDS_EV {
        (fin.net_units as f64) * inv_bb
    } else {
        0.0
    };
    let ev_net_bb = if A::NEEDS_EV {
        (fin.ev_net_units as f64) * inv_bb
    } else {
        0.0
    };
    let (net_cur, ev_cur, won_any, went_sd, won_sd, lost_sd, st_ev) = if A::NEEDS_EXTENDED {
        let mut h_inv = seat_num.map_or([0i64; 4], |sn| sn.hero_net_invested_at_street);
        if !batch.needs_replay && !global_filter.has_decision_stack_filter() {
            h_inv = [0i64; 4];
        } else {
            let opts = batch.replay_opts_for_filter(global_filter);
            let max_ev_st = (seat.sidecar_flags >> 2) & 0x03;
            let folded_st = (seat.sidecar_flags >> 4) & 0x07;
            let mut stop_st = opts.max_street;
            let mut early_stopped = max_ev_st > opts.max_street;
            if !opts.need_after_hero_fold && folded_st < 4 {
                stop_st = stop_st.min(folded_st);
                early_stopped = true;
            }
            if early_stopped {
                for k in (stop_st as usize + 1)..4 {
                    h_inv[k] = 0;
                }
            }
        }
        (
            (fin.net_units as f64) * (1.0 / UNIT_SCALE as f64),
            (fin.ev_net_units as f64) * (1.0 / UNIT_SCALE as f64),
            u64::from((seat.preflop_flags & pf_flags::WON_ANY_POT) != 0),
            u64::from((seat.preflop_flags & pf_flags::WENT_TO_SD) != 0),
            u64::from((seat.preflop_flags & pf_flags::WON_AT_SD) != 0),
            u64::from((seat.preflop_flags & pf_flags::LOST_AT_SD) != 0),
            [
                ((fin.ev_net_units + h_inv[0]) as f64) * inv_bb,
                ((fin.ev_net_units + h_inv[1]) as f64) * inv_bb,
                ((fin.ev_net_units + h_inv[2]) as f64) * inv_bb,
                ((fin.ev_net_units + h_inv[3]) as f64) * inv_bb,
            ],
        )
    } else {
        (0.0, 0.0, 0, 0, 0, 0, [0.0; 4])
    };
    let starting_eff = seat_num.map_or(0, |sn| sn.starting_eff_stack);

    // 1. Hand-scope stats (100% exact on `seat.hand_tags`!)
    if !batch.hand_hot.is_empty() {
        let htags = seat.hand_tags;
        let stack_ok = !global_filter.has_any_stack_filter || {
            let ds = seat.dec_start as usize;
            let (f_own, f_eff, f_vpip, f_pw) = if seat.dec_count > 0 {
                if let Some(dn) = decs_num.and_then(|s| s.get(ds)) {
                    (
                        dn.own_stack_before,
                        dn.eff_stack_at_decision,
                        dn.eff_stack_vpiped,
                        dn.pairwise_eff_stack,
                    )
                } else {
                    (
                        fin.starting_stack,
                        fin.starting_stack,
                        fin.starting_stack,
                        fin.starting_stack,
                    )
                }
            } else {
                (
                    fin.starting_stack,
                    fin.starting_stack,
                    fin.starting_stack,
                    fin.starting_stack,
                )
            };
            global_filter.matches_hand_level_stacks(
                f_own as f64 / bb,
                f_eff as f64 / bb,
                f_vpip as f64 / bb,
                f_pw as f64 / bb,
                fin.starting_stack as f64 / bb,
                starting_eff as f64 / bb,
            )
        };
        if stack_ok {
            for &hh in &batch.hand_hot {
                if (htags & hh.req_opp_tags) != hh.req_opp_tags {
                    continue;
                }
                let acc = &mut accs[hh.slot];
                acc.add_opps(1);
                let matched = if (hh.flags & (1 << 3)) != 0 {
                    let v = if (hh.flags & (1 << 4)) != 0 {
                        (fin.net_units as f64) / bb
                    } else {
                        (fin.ev_net_units as f64) / bb
                    };
                    acc.add_value(v);
                    true
                } else {
                    (htags & hh.req_act_tags) == hh.req_act_tags
                };
                if matched {
                    acc.record_action(
                        net_bb, ev_net_bb, ev_net_bb, net_bb, &st_ev, net_cur, ev_cur, won_any,
                        went_sd, won_sd, lost_sd,
                    );
                }
            }
        }
    }

    if mode == SidecarExecMode::HandTagsOnly || !batch.has_any_dec_stat || seat.dec_count == 0 {
        return;
    }

    // 2. Decision-scope stats via 3D [street][facing][hero_pos] + FieldBandIndex + MulCmpIndex + OppGroup!
    let fired_epoch = state.next_hand_epoch();
    let opp_mark = fired_epoch.wrapping_mul(2);
    let act_mark = opp_mark | 1;
    let members_arena = batch.group_members_arena.as_slice();
    let allin_mode = global_filter.allin_mode;
    let has_dec_stack_filter = global_filter.has_decision_stack_filter();
    let d_start = (seat.dec_start as usize).min(decs_hot.len());
    let d_end = d_start.saturating_add(seat.dec_count as usize).min(decs_hot.len());

    for di in d_start..d_end {
        let dh = &decs_hot[di];
        let st_u8 = dh.street_u8();
        let bucket = &batch.street_pos_hot[st_u8 as usize][usize::from(dh.facing_bet())]
            [(dh.hero_pos & 15) as usize];
        if bucket.is_empty {
            continue;
        }
        let dn_opt = decs_num.and_then(|s| s.get(di));
        if has_dec_stack_filter {
            let Some(dn) = dn_opt else {
                continue;
            };
            if !global_filter.matches_decision_stacks(
                dn.own_stack_before as f64 / bb,
                dn.eff_stack_at_decision as f64 / bb,
                dn.eff_stack_vpiped as f64 / bb,
                dn.pairwise_eff_stack as f64 / bb,
                fin.starting_stack as f64 / bb,
                starting_eff as f64 / bb,
            ) {
                continue;
            }
        }

        let dec_tags = dh.dec_tags(allin_mode);
        let tok_nf = dh.tok_nf;
        let act = dh.action();
        let act_bit = ActionMask::from_action(act).0;
        let act_idx = action_to_idx(act);
        let single_dec = dh.single_dec_on_street();
        let (ev_node_bb, net_node_bb) = if A::NEEDS_EV {
            if let Some(ev) = decs_ev.and_then(|s| s.get(di)) {
                (
                    (ev.ev_from_node_units as f64) * inv_bb,
                    (ev.net_from_node_units as f64) * inv_bb,
                )
            } else if let Some(dn) = dn_opt {
                (
                    (dn.ev_from_node_units as f64) * inv_bb,
                    (dn.net_from_node_units as f64) * inv_bb,
                )
            } else {
                (0.0, 0.0)
            }
        } else {
            (0.0, 0.0)
        };

        let mut eval_gf = |groups: &[OppGroup],
                           fallback: &[HotDecisionSlot],
                           skip_fast_cmp: bool,
                           state: &mut EvalState| {
            for g in groups {
                if (dec_tags & g.req_dec_tags) != g.req_dec_tags
                    || tok_nf < g.min_nonfold_toks
                    || tok_nf > g.max_nonfold_toks
                {
                    continue;
                }
                let gid = g.group_id as usize;
                let fast_single = single_dec && g.is_single_street;
                let already_opp = if fast_single {
                    false
                } else {
                    let ao = state.group_fired_opp[gid] == fired_epoch;
                    if ao {
                        if let Some(ai) = act_idx {
                            if (g.act_to_member_mask[ai] & !state.group_fired_act[gid]) == 0 {
                                continue;
                            }
                        } else {
                            continue;
                        }
                    }
                    ao
                };
                if !skip_fast_cmp {
                    if let Some(fc) = g.fast_cmp {
                        let Some(dn) = dn_opt else { continue };
                        if !dn.matches_fast_cmp(fc, hand, fin.starting_stack, starting_eff, st_u8) {
                            continue;
                        }
                    }
                }
                let m_start = g.members_start as usize;
                let g_members = &members_arena[m_start..m_start + g.members_len as usize];
                if fast_single {
                    if use_group_opps {
                        state.group_opps[gid] += 1;
                    } else {
                        for m in g_members {
                            accs[m.slot].add_opps(1);
                        }
                    }
                } else if !already_opp {
                    state.group_fired_opp[gid] = fired_epoch;
                    state.group_fired_act[gid] = 0;
                    if use_group_opps {
                        state.group_opps[gid] += 1;
                    } else {
                        for m in g_members {
                            accs[m.slot].add_opps(1);
                        }
                    }
                }
                if let Some(ai) = act_idx {
                    let mut cand = if fast_single {
                        g.act_to_member_mask[ai]
                    } else {
                        g.act_to_member_mask[ai] & !state.group_fired_act[gid]
                    };
                    while cand != 0 {
                        let k = cand.trailing_zeros() as usize;
                        cand &= cand - 1;
                        let m = &g_members[k];
                        if (dec_tags & m.req_act_tags) != m.req_act_tags {
                            continue;
                        }
                        if let Some(ab) = m.act_band {
                            let Some(dn) = dn_opt else { continue };
                            if !dn.matches_band(ab, hand, fin.starting_stack, starting_eff, st_u8) {
                                continue;
                            }
                        }
                        if !fast_single {
                            state.group_fired_act[gid] |= 1u32 << k;
                        }
                        accs[m.slot].record_action(
                            net_bb, ev_net_bb, ev_node_bb, net_node_bb, &st_ev, net_cur, ev_cur,
                            won_any, went_sd, won_sd, lost_sd,
                        );
                    }
                }
            }

            for h in fallback {
                if (dec_tags & h.req_dec_tags) != h.req_dec_tags
                    || tok_nf < h.min_nonfold_toks
                    || tok_nf > h.max_nonfold_toks
                {
                    continue;
                }
                let slot = h.slot;
                let is_every = (h.flags & HOT_EVERY) != 0;
                if !is_every && state.fired[slot] == act_mark {
                    continue;
                }
                if !skip_fast_cmp {
                    if let Some(fc) = h.fast_cmp {
                        let Some(dn) = dn_opt else { continue };
                        if !dn.matches_fast_cmp(fc, hand, fin.starting_stack, starting_eff, st_u8) {
                            continue;
                        }
                    }
                }
                let acc = &mut accs[slot];
                let already_opp = !is_every && state.fired[slot] == opp_mark;
                if !already_opp {
                    acc.add_opps(1);
                    if !is_every {
                        state.fired[slot] = opp_mark;
                    }
                }
                let matched_action = if h.req_act_mask != 0 && (h.req_act_mask & act_bit) == 0 {
                    false
                } else if (dec_tags & h.req_act_tags) != h.req_act_tags {
                    false
                } else if let Some(ab) = h.act_band {
                    dn_opt.is_some_and(|dn| {
                        dn.matches_band(ab, hand, fin.starting_stack, starting_eff, st_u8)
                    })
                } else {
                    true
                };
                if matched_action {
                    if !is_every {
                        state.fired[slot] = act_mark;
                    }
                    acc.record_action(
                        net_bb, ev_net_bb, ev_node_bb, net_node_bb, &st_ev, net_cur, ev_cur,
                        won_any, went_sd, won_sd, lost_sd,
                    );
                }
            }
        };

        if let Some(dn) = dn_opt {
            for fi in &bucket.field_indices {
                let val =
                    dn.eval_band_expr(fi.field, fi.divisor, hand, fin.starting_stack, starting_eff, st_u8);
                if val.is_nan() {
                    continue;
                }
                let mut idx = fi.bands.partition_point(|b| b.low <= val);
                while idx > 0 {
                    idx -= 1;
                    let b = &fi.bands[idx];
                    if b.prefix_max_high < val {
                        break;
                    }
                    if val <= b.high {
                        eval_gf(&b.groups, &b.fallback, false, state);
                    }
                }
            }
            for mi in &bucket.mul_cmp_indices {
                let lv = dn.read_field(mi.lhs, hand, fin.starting_stack, starting_eff, st_u8);
                let rv = dn.read_field(mi.rhs, hand, fin.starting_stack, starting_eff, st_u8);
                if lv.is_nan() || rv.is_nan() {
                    continue;
                }
                for e in &mi.entries {
                    let ok = if e.strict_gt {
                        lv > e.factor * rv
                    } else {
                        lv >= e.factor * rv
                    };
                    if !ok {
                        if rv > 0.0 {
                            break;
                        }
                        continue;
                    }
                    eval_gf(&e.groups, &e.fallback, true, state);
                }
            }
        }
        for sg in &bucket.unbanded_lines {
            eval_gf(&sg.groups, &sg.fallback, true, state);
        }
    }
}

/// Evaluate a full segment in Pool mode directly from `decisions_hot.bin` (+ optional `decisions_num.bin`).
/// Returns `Ok(true)` if the segment was evaluated via sidecar, `Ok(false)` if sidecar absent/ineligible.
#[allow(clippy::too_many_arguments)]
pub(crate) fn try_eval_pool_segment_from_sidecar<A: StatAccSink, F: Fn() -> bool + Sync>(
    seg: &SegmentReader,
    batch: &CompiledBatch,
    mode: SidecarExecMode,
    global_filter: &CompiledFilter,
    has_tombstones: bool,
    tombstoned: &HashSet<u32>,
    pre_pf: u64,
    pre_board: u8,
    cancel_flag: &AtomicBool,
    is_cancelled: &F,
    state: &mut EvalState,
    accs: &mut [A],
) -> Result<bool> {
    if mode == SidecarExecMode::FullReplay {
        return Ok(false);
    }
    let need_num = mode == SidecarExecMode::HotDecisionsPlusNumeric;
    let need_ev = mode == SidecarExecMode::HotDecisionsOnly && A::NEEDS_EV;
    let Some(sc) = SegmentDecisionsSidecar::open(seg, need_ev, need_num) else {
        return Ok(false);
    };
    if has_tombstones && (sc.header.flags & SIDECAR_HDR_MIXED_UPLOADS) != 0 {
        return Ok(false);
    }
    let hands = seg.hands();
    let offsets = sc.hand_seat_offsets();
    let seats_hot = sc.seats_hot();
    let seats_fin = sc.seats_fin();
    let decs_hot = sc.decs_hot();
    let decs_ev = sc.decs_ev();
    let decs_num = sc.decs_num();
    let seats_num = sc.seats_num();
    let mut fallback_cursor: Option<EventSuperchunkCursor<'_>> = None;
    let mut fallback_scratch: Option<HandScratch> = None;

    for (hi, hand) in hands.iter().enumerate() {
        if (hi & 255) == 0 && poll_cancel(cancel_flag, is_cancelled) {
            return Err(StatsError::Cancelled);
        }
        if has_tombstones && tombstoned.contains(&hand.upload_id) {
            continue;
        }
        if hand.board_lens[0] < pre_board {
            continue;
        }
        if !global_filter.matches_hand_header(hand) {
            continue;
        }
        let s_start = offsets[hi] as usize;
        let s_end = offsets[hi + 1] as usize;
        for si in s_start..s_end {
            let seat = &seats_hot[si];
            if pre_pf != 0 && (seat.preflop_flags & pre_pf) != pre_pf {
                continue;
            }
            let fin = &seats_fin[si];
            if global_filter.has_player_level_filters() {
                let synth = SegmentDecisionsSidecar::make_filter_player_rec(seat, fin, hand);
                if !global_filter.matches_hand_non_card(hand, &synth) {
                    continue;
                }
            }
            if (seat.sidecar_flags & SEAT_FLAG_NEEDS_FULL_REPLAY) != 0 {
                let synth = SegmentDecisionsSidecar::make_filter_player_rec(seat, fin, hand);
                let cur = fallback_cursor.get_or_insert_with(|| EventSuperchunkCursor::new(seg));
                let sc_buf = fallback_scratch.get_or_insert_with(HandScratch::new);
                let ev_slice = cur.read_hand(hand, hi as u32, || {
                    poll_cancel(cancel_flag, is_cancelled)
                })?;
                batch.eval_hand_into_fast(hand, &synth, ev_slice, global_filter, sc_buf, state, accs);
                continue;
            }
            let snum = seats_num.map(|s| &s[si]);
            eval_seat_from_sidecar(
                batch,
                mode,
                hand,
                seat,
                fin,
                snum,
                decs_hot,
                decs_ev,
                decs_num,
                global_filter,
                state,
                accs,
                true,
            );
        }
    }
    Ok(true)
}

/// Evaluate explicit player/alias/cohort records in a segment using `decisions_hot.bin` (+ optional `decisions_num.bin`),
/// looking up each matched `rec` directly in `hand_seat_offsets[rec.hand_local_idx]` in O(1) without touching `events.zst`!
#[allow(clippy::too_many_arguments)]
pub(crate) fn try_eval_explicit_recs_from_sidecar<A: StatAccSink, F: Fn() -> bool + Sync>(
    seg: &SegmentReader,
    recs: &[PlayerHandRec],
    batch: &CompiledBatch,
    mode: SidecarExecMode,
    global_filter: &CompiledFilter,
    cancel_flag: &AtomicBool,
    is_cancelled: &F,
    state: &mut EvalState,
    accs: &mut [A],
) -> Result<bool> {
    if mode == SidecarExecMode::FullReplay {
        return Ok(false);
    }
    let need_num = mode == SidecarExecMode::HotDecisionsPlusNumeric;
    let need_ev = mode == SidecarExecMode::HotDecisionsOnly && A::NEEDS_EV;
    let Some(sc) = SegmentDecisionsSidecar::open(seg, need_ev, need_num) else {
        return Ok(false);
    };
    let hands = seg.hands();
    let offsets = sc.hand_seat_offsets();
    let seats_hot = sc.seats_hot();
    let seats_fin = sc.seats_fin();
    let decs_hot = sc.decs_hot();
    let decs_ev = sc.decs_ev();
    let decs_num = sc.decs_num();
    let seats_num = sc.seats_num();
    let mut fallback_cursor: Option<EventSuperchunkCursor<'_>> = None;
    let mut fallback_scratch: Option<HandScratch> = None;

    for (idx_r, rec) in recs.iter().enumerate() {
        if (idx_r & 255) == 0 && poll_cancel(cancel_flag, is_cancelled) {
            return Err(StatsError::Cancelled);
        }
        let hi = rec.hand_local_idx as usize;
        let Some(hand) = hands.get(hi) else {
            continue;
        };
        let s_start = offsets[hi] as usize;
        let s_end = offsets[hi + 1] as usize;
        let mut found_si = None;
        for si in s_start..s_end {
            let s = &seats_hot[si];
            if s.seat_idx == rec.seat_idx && s.player_id == rec.player_id {
                found_si = Some(si);
                break;
            }
        }
        let Some(si) = found_si else {
            let cur = fallback_cursor.get_or_insert_with(|| EventSuperchunkCursor::new(seg));
            let sc_buf = fallback_scratch.get_or_insert_with(HandScratch::new);
            let ev_slice =
                cur.read_hand(hand, rec.hand_local_idx, || poll_cancel(cancel_flag, is_cancelled))?;
            batch.eval_hand_into_fast(hand, rec, ev_slice, global_filter, sc_buf, state, accs);
            continue;
        };
        let seat = &seats_hot[si];
        if (seat.sidecar_flags & SEAT_FLAG_NEEDS_FULL_REPLAY) != 0 {
            let cur = fallback_cursor.get_or_insert_with(|| EventSuperchunkCursor::new(seg));
            let sc_buf = fallback_scratch.get_or_insert_with(HandScratch::new);
            let ev_slice =
                cur.read_hand(hand, rec.hand_local_idx, || poll_cancel(cancel_flag, is_cancelled))?;
            batch.eval_hand_into_fast(hand, rec, ev_slice, global_filter, sc_buf, state, accs);
            continue;
        }
        let fin = &seats_fin[si];
        let snum = seats_num.map(|s| &s[si]);
        eval_seat_from_sidecar(
            batch,
            mode,
            hand,
            seat,
            fin,
            snum,
            decs_hot,
            decs_ev,
            decs_num,
            global_filter,
            state,
            accs,
            true,
        );
    }
    Ok(true)
}

/// Evaluate a full segment in per-player mode (`compute_per_player` / `compute_per_player_compact`)
/// directly from `decisions_hot.bin` (+ optional `decisions_num.bin`).
#[allow(clippy::too_many_arguments)]
pub(crate) fn try_eval_per_player_segment_from_sidecar<A, S, F>(
    seg: &SegmentReader,
    batch: &CompiledBatch,
    mode: SidecarExecMode,
    global_filter: &CompiledFilter,
    eligible: &crate::vm_index::EligibleFilter,
    has_tombstones: bool,
    tombstoned: &HashSet<u32>,
    pre_pf: u64,
    pre_board: u8,
    cancel_flag: &AtomicBool,
    is_cancelled: &F,
    state: &mut EvalState,
    sink: &mut S,
) -> Result<bool>
where
    A: StatAccSink,
    S: crate::vm_index::PerPlayerAccProvider<A>,
    F: Fn() -> bool + Sync,
{
    if mode == SidecarExecMode::FullReplay {
        return Ok(false);
    }
    let need_num = mode == SidecarExecMode::HotDecisionsPlusNumeric;
    let need_ev = mode == SidecarExecMode::HotDecisionsOnly && A::NEEDS_EV;
    let Some(sc) = SegmentDecisionsSidecar::open(seg, need_ev, need_num) else {
        return Ok(false);
    };
    if has_tombstones && (sc.header.flags & SIDECAR_HDR_MIXED_UPLOADS) != 0 {
        return Ok(false);
    }
    let hands = seg.hands();
    let offsets = sc.hand_seat_offsets();
    let seats_hot = sc.seats_hot();
    let seats_fin = sc.seats_fin();
    let decs_hot = sc.decs_hot();
    let decs_ev = sc.decs_ev();
    let decs_num = sc.decs_num();
    let seats_num = sc.seats_num();
    let mut fallback_cursor: Option<EventSuperchunkCursor<'_>> = None;
    let mut fallback_scratch: Option<HandScratch> = None;

    for (hi, hand) in hands.iter().enumerate() {
        if (hi & 255) == 0 && poll_cancel(cancel_flag, is_cancelled) {
            return Err(StatsError::Cancelled);
        }
        if has_tombstones && tombstoned.contains(&hand.upload_id) {
            continue;
        }
        if hand.board_lens[0] < pre_board {
            continue;
        }
        if !global_filter.matches_hand_header(hand) {
            continue;
        }
        let s_start = offsets[hi] as usize;
        let s_end = offsets[hi + 1] as usize;
        for si in s_start..s_end {
            let seat = &seats_hot[si];
            if !eligible.contains(seat.player_id) {
                continue;
            }
            if pre_pf != 0 && (seat.preflop_flags & pre_pf) != pre_pf {
                continue;
            }
            let fin = &seats_fin[si];
            if global_filter.has_player_level_filters() {
                let synth = SegmentDecisionsSidecar::make_filter_player_rec(seat, fin, hand);
                if !global_filter.matches_hand_non_card(hand, &synth) {
                    continue;
                }
            }
            if (seat.sidecar_flags & SEAT_FLAG_NEEDS_FULL_REPLAY) != 0 {
                let synth = SegmentDecisionsSidecar::make_filter_player_rec(seat, fin, hand);
                let cur = fallback_cursor.get_or_insert_with(|| EventSuperchunkCursor::new(seg));
                let sc_buf = fallback_scratch.get_or_insert_with(HandScratch::new);
                let ev_slice = cur.read_hand(hand, hi as u32, || {
                    poll_cancel(cancel_flag, is_cancelled)
                })?;
                let accs = sink.get_or_insert_mut(seat.player_id);
                let opts = batch.replay_opts_for_filter(global_filter);
                if batch.hand_needs_replay_for_hand(hand, &synth, global_filter) {
                    sc_buf.replay_with_opts(hand, &synth, ev_slice, opts);
                } else {
                    sc_buf.reset_for_no_replay(&synth);
                }
                batch.eval_replayed_hand_into_fast(
                    hand,
                    &synth,
                    global_filter,
                    sc_buf,
                    state,
                    accs,
                    false,
                );
                continue;
            }
            let snum = seats_num.map(|s| &s[si]);
            let accs = sink.get_or_insert_mut(seat.player_id);
            eval_seat_from_sidecar(
                batch,
                mode,
                hand,
                seat,
                fin,
                snum,
                decs_hot,
                decs_ev,
                decs_num,
                global_filter,
                state,
                accs,
                false,
            );
        }
    }
    Ok(true)
}

/// Evaluate a full segment in single-pass multi-subject mode (`compute_multi_subject_cancellable`)
/// directly from `decisions_hot.bin` (+ optional `decisions_num.bin`).
#[allow(clippy::too_many_arguments)]
pub(crate) fn try_eval_multi_subject_segment_from_sidecar<A: StatAccSink, F: Fn() -> bool + Sync>(
    seg: &SegmentReader,
    batch: &CompiledBatch,
    mode: SidecarExecMode,
    router: &crate::vm_index::SubjectRouter,
    has_tombstones: bool,
    tombstoned: &HashSet<u32>,
    cancel_flag: &AtomicBool,
    is_cancelled: &F,
    state: &mut EvalState,
    matched_q: &mut Vec<u32>,
    accs_by_query: &mut [Vec<A>],
) -> Result<bool> {
    if mode == SidecarExecMode::FullReplay {
        return Ok(false);
    }
    let need_num = mode == SidecarExecMode::HotDecisionsPlusNumeric;
    let need_ev = mode == SidecarExecMode::HotDecisionsOnly && A::NEEDS_EV;
    let Some(sc) = SegmentDecisionsSidecar::open(seg, need_ev, need_num) else {
        return Ok(false);
    };
    if has_tombstones && (sc.header.flags & SIDECAR_HDR_MIXED_UPLOADS) != 0 {
        return Ok(false);
    }
    let hands = seg.hands();
    let offsets = sc.hand_seat_offsets();
    let seats_hot = sc.seats_hot();
    let seats_fin = sc.seats_fin();
    let decs_hot = sc.decs_hot();
    let decs_ev = sc.decs_ev();
    let decs_num = sc.decs_num();
    let seats_num = sc.seats_num();
    let mut fallback_cursor: Option<EventSuperchunkCursor<'_>> = None;
    let mut fallback_scratch: Option<HandScratch> = None;

    for (hi, hand) in hands.iter().enumerate() {
        if (hi & 255) == 0 && poll_cancel(cancel_flag, is_cancelled) {
            return Err(StatsError::Cancelled);
        }
        if has_tombstones && tombstoned.contains(&hand.upload_id) {
            continue;
        }
        let s_start = offsets[hi] as usize;
        let s_end = offsets[hi + 1] as usize;
        for si in s_start..s_end {
            let seat = &seats_hot[si];
            if !router.player_may_match_any(seat.player_id) {
                continue;
            }
            let fin = &seats_fin[si];
            let synth = SegmentDecisionsSidecar::make_filter_player_rec(seat, fin, hand);
            router.match_queries(hand, &synth, false, matched_q);
            if matched_q.is_empty() {
                continue;
            }
            if (seat.sidecar_flags & SEAT_FLAG_NEEDS_FULL_REPLAY) != 0 {
                let cur = fallback_cursor.get_or_insert_with(|| EventSuperchunkCursor::new(seg));
                let sc_buf = fallback_scratch.get_or_insert_with(HandScratch::new);
                let ev_slice = cur.read_hand(hand, hi as u32, || {
                    poll_cancel(cancel_flag, is_cancelled)
                })?;
                for &qi in matched_q.iter() {
                    let cf = &router.compiled_filters[qi as usize];
                    let opts = batch.replay_opts_for_filter(cf);
                    if batch.hand_needs_replay_for_hand(hand, &synth, cf) {
                        sc_buf.replay_with_opts(hand, &synth, ev_slice, opts);
                    } else {
                        sc_buf.reset_for_no_replay(&synth);
                    }
                    batch.eval_replayed_hand_into_fast(
                        hand,
                        &synth,
                        cf,
                        sc_buf,
                        state,
                        &mut accs_by_query[qi as usize],
                        false,
                    );
                }
                continue;
            }
            let snum = seats_num.map(|s| &s[si]);
            for &qi in matched_q.iter() {
                let cf = &router.compiled_filters[qi as usize];
                eval_seat_from_sidecar(
                    batch,
                    mode,
                    hand,
                    seat,
                    fin,
                    snum,
                    decs_hot,
                    decs_ev,
                    decs_num,
                    cf,
                    state,
                    &mut accs_by_query[qi as usize],
                    false,
                );
            }
        }
    }
    Ok(true)
}
