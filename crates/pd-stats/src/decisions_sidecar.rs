//! Pre-replayed zero-copy columnar decision sidecars:
//! - Lean set (~1.01 GB / 1M hands, built by default in [`ensure_decisions_sidecars`]):
//!   - `seg_XXXXXX/decisions_hot.bin`: CSR hand offsets + `SeatHotRec` (32B) + `SeatFinRec` (24B) + `HotDecRec` (16B)
//!   - `seg_XXXXXX/decisions_ev.bin` (v2): `SeatEvRec` (32B: `starting_eff_stack` + `hero_net_invested_postflop[3]`) + `HotDecEvRec` (16B)
//!   - `seg_XXXXXX/decisions_lines.bin` (v2): `HandLineMeta` (64B) + `bet_sizes: [f64]` + `CompactLineToken` (8B) + `HotDecLineRec` (20B)
//! - Optional Full numeric extension (`include_numeric = true`):
//!   - `seg_XXXXXX/decisions_num.bin` (v2): `HandNumMeta` (40B) + `SeatNumRec` (40B) + `HotDecNumRec` (232B, all 41 H2N3 numeric fields)
//!
//! Design invariants:
//! - Crash-safe atomic writes (`<file>.tmp.<pid>.<seq>` -> flush -> `sync_data` -> `rename`).
//! - Graceful no-op (`Ok(None)` / `None`) on read-only databases or missing/stale sidecars.
//! - Versioned magic headers validated against `(segment_id, n_hands, n_events, n_player_hands, n_decisions)`
//!   on BOTH initial open AND cached `Arc<Mmap>` hits (guards against external cross-file replacement).
//! - Exact 2-bit `AllInMode::H2n15Bb` delta so BOTH `Strict` and `H2n15Bb` match `vm.rs` bit-for-bit.
//! - Any rare degenerate hand (`SEAT_FLAG_NEEDS_FULL_REPLAY`) or unindexed predicate cleanly falls back
//!   to `events.zst` via `EventSuperchunkCursor`.

use std::collections::HashSet;
use std::fs::{self, File};
use std::io::{BufWriter, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use bytemuck::{Pod, Zeroable};
use pd_model::{
    ev_flags, pf_flags, ratio_bp, ActionKind, EventV2Rec, HandRec, PlayerHandRec, Street,
    UNIT_SCALE,
};
use pd_storage::{Database, SegmentReader};
use rayon::prelude::*;

use crate::error::{Result, StatsError};
use crate::query::{canonical_hero_position, AllInMode, CompiledFilter};
use crate::vm::{
    action_to_idx, compute_dec_tags, compute_hand_tags, eval_cached_curr_line_by_end,
    eval_cached_prior_line, field_supported_by_dec_num_sidecar,
    field_supported_by_reconstruct_lines, poll_cancel, slice_block_events, stats_pool, ActionMask,
    CompiledBatch, CompiledPred, DecisionCtx, EvalState, EvalView, EventSuperchunkCursor,
    FastMulCmp, HandScratch, HotDecisionSlot, LineToken, MultiSeatScratch, NumericBand,
    NumericField, OppGroup, ReplayOpts, SidecarExecMode, StatAccSink, StatValueMode,
    DTAG_CALL_IS_ALLIN, DTAG_FACING_ALLIN, DTAG_IS_MODE_ALLIN, DTAG_NOT_CALL_IS_ALLIN,
    DTAG_NOT_FACING_ALLIN, DTAG_NOT_MODE_ALLIN, HOT_EVERY, HOT_EXACT_ACT, HOT_EXACT_OPP,
    HOT_HAS_FILTER, HOT_IS_MEAN, HTAG_ACTED_FLOP, HTAG_ACTED_PRE, HTAG_NOT_WALK, HTAG_PFR,
    HTAG_SAW_FLOP, HTAG_VPIP, HTAG_WENT_TO_SD, POOL_EVENT_SUPERCHUNK_BLOCKS, ZERO_PLAYER_HAND_REC,
};

pub const DECISIONS_HOT_FILENAME: &str = "decisions_hot.bin";
pub const DECISIONS_EV_FILENAME: &str = "decisions_ev.bin";
pub const DECISIONS_LINES_FILENAME: &str = "decisions_lines.bin";
pub const DECISIONS_NUM_FILENAME: &str = "decisions_num.bin";

pub const DEC_HOT_MAGIC: [u8; 8] = *b"PDDEC001";
pub const DEC_EV_MAGIC: [u8; 8] = *b"PDEV0001";
pub const DEC_LINES_MAGIC: [u8; 8] = *b"PDLIN001";
pub const DEC_NUM_MAGIC: [u8; 8] = *b"PDNUM001";
pub const DEC_SIDECAR_VERSION: u32 = 2;

pub const SIDECAR_HDR_MIXED_UPLOADS: u32 = 1 << 0;
pub const SIDECAR_HDR_HAS_NUM: u32 = 1 << 1;
pub const SIDECAR_HDR_HAS_EV: u32 = 1 << 2;
pub const SIDECAR_HDR_HAS_LINES: u32 = 1 << 3;

pub const SEAT_FLAG_NEEDS_FULL_REPLAY: u8 = 1 << 0;
pub const SEAT_FLAG_HERO_POSTED_STRADDLE: u8 = 1 << 1;
// Bits 2..3 = max_ev_street (0..3), bits 4..6 = folded_street (0..7)
pub const SEAT_FLAG_HERO_HAD_ALLIN: u8 = 1 << 7;

pub const H2N_DIFF_FACING_ALLIN: u8 = 1 << 0;
pub const H2N_DIFF_CALL_IS_ALLIN: u8 = 1 << 1;
pub const H2N_DIFF_IS_MODE_ALLIN: u8 = 1 << 2;
pub const H2N_DIFF_SINGLE_DEC: u8 = 1 << 3;
pub const H2N_DIFF_TO_CALL_GT0: u8 = 1 << 4;

// DecisionCtx boolean bit packing for `HotDecLineRec::bool_flags` (28 bits)
const DBOOL_AGGR_ALLIN: u32 = 1 << 0;
const DBOOL_AGGR_IS_PFA: u32 = 1 << 1;
const DBOOL_PFA_IN: u32 = 1 << 2;
const DBOOL_PFA_BEFORE: u32 = 1 << 3;
const DBOOL_PFA_ALLIN: u32 = 1 << 4;
const DBOOL_UNOPENED: u32 = 1 << 5;
const DBOOL_HAD_RAISE_ON_STREET: u32 = 1 << 6;
const DBOOL_IS_LAST_FOR_HERO: u32 = 1 << 7;
const DBOOL_IS_LAST_NONFOLD: u32 = 1 << 8;
const DBOOL_IS_IP_ALL: u32 = 1 << 9;
const DBOOL_IS_OOP_ALL: u32 = 1 << 10;
const DBOOL_IS_IP_VPIPED: u32 = 1 << 11;
const DBOOL_IS_OOP_VPIPED: u32 = 1 << 12;
const DBOOL_STRICT_ALLIN: u32 = 1 << 13;
const DBOOL_H2N_ALLIN: u32 = 1 << 14;
const DBOOL_EFF_ALLIN: u32 = 1 << 15;
const DBOOL_FULL_RAISE: u32 = 1 << 16;
const DBOOL_INCOMPLETE_ALLIN: u32 = 1 << 17;
const DBOOL_RAISE_AVAIL: u32 = 1 << 18;
const DBOOL_NAI_RAISE_AVAIL: u32 = 1 << 19;
const DBOOL_FULL_RAISE_AVAIL: u32 = 1 << 20;
const DBOOL_CALL_IS_ALLIN: u32 = 1 << 21;
const DBOOL_CALL_IS_H2N_ALLIN: u32 = 1 << 22;
const DBOOL_FACING_ALLIN: u32 = 1 << 23;
const DBOOL_FACING_H2N_ALLIN: u32 = 1 << 24;
const DBOOL_FACING_SHORT_ALLIN: u32 = 1 << 25;
const DBOOL_REL_POS_MIDDLE: u32 = 1 << 26;
const DBOOL_FACING_AGGR_IS_RAISE: u32 = 1 << 27;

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

/// Compact 32-byte per-seat EV record (`decisions_ev.bin` v2): carries `starting_eff_stack` and
/// postflop `hero_net_invested_at_street[1..=3]` (preflop `[0]` is identically 0), unlocking
/// Lean `StatAccumulator` (`NEEDS_EXTENDED = true`) queries without `decisions_num.bin`.
#[repr(C)]
#[derive(Copy, Clone, Debug, Pod, Zeroable)]
pub struct SeatEvRec {
    pub starting_eff_stack: i64,
    pub hero_net_invested_postflop: [i64; 3],
}
const _: () = assert!(std::mem::size_of::<SeatEvRec>() == 32);

impl SeatEvRec {
    #[inline(always)]
    pub fn hero_net_invested_at_street(&self) -> [i64; 4] {
        [
            0,
            self.hero_net_invested_postflop[0],
            self.hero_net_invested_postflop[1],
            self.hero_net_invested_postflop[2],
        ]
    }
}

/// Compact 16-byte per-decision EV record (`decisions_ev.bin` v2).
#[repr(C)]
#[derive(Copy, Clone, Debug, Pod, Zeroable)]
pub struct HotDecEvRec {
    pub ev_from_node_units: i64,
    pub net_from_node_units: i64,
}
const _: () = assert!(std::mem::size_of::<HotDecEvRec>() == 16);

#[repr(C)]
#[derive(Copy, Clone, Debug, Pod, Zeroable)]
pub struct DecLinesHeader {
    pub magic: [u8; 8],
    pub version: u32,
    pub segment_id: u32,
    pub n_hands: u64,
    pub n_events: u64,
    pub n_seats: u64,
    pub n_decisions: u64,
    pub n_tokens: u64,
    pub n_bet_sizes: u64,
}
const _: () = assert!(std::mem::size_of::<DecLinesHeader>() == 64);

/// One 64-byte cache-line per hand storing all shared hand-level replay state needed to hydrate
/// `HandScratch` with 100% bit-exact parity (zero Zstd `events.zst` decompression!).
#[repr(C)]
#[derive(Copy, Clone, Debug, Pod, Zeroable)]
pub struct HandLineMeta {
    pub tok_start: u32,
    pub bet_size_start: u32,
    pub st_tok_lens: [u8; 4],
    pub saw_turn_mask: u16,
    pub saw_river_mask: u16,
    pub seat_positions: [u8; 16],
    pub first_bettor: [u8; 4],
    pub nb_street: [u8; 4],
    pub aggr_count_street: [u8; 4],
    pub n_street_start: [u8; 4],
    pub n_active_start: [u8; 4],
    pub opener_seat: u8,
    pub pfa_seat: u8,
    pub pf_raises: u8,
    pub n_limpers_total: u8,
    pub flags: u8, // bits 0..1: open_first_in (0=None, 1=Some(false), 2=Some(true))
    pub _pad: [u8; 7],
}
const _: () = assert!(std::mem::size_of::<HandLineMeta>() == 64);

impl HandLineMeta {
    #[inline]
    pub const fn empty() -> Self {
        Self {
            tok_start: 0,
            bet_size_start: 0,
            st_tok_lens: [0; 4],
            saw_turn_mask: 0,
            saw_river_mask: 0,
            seat_positions: [0; 16],
            first_bettor: [0xFF; 4],
            nb_street: [0; 4],
            aggr_count_street: [0; 4],
            n_street_start: [0; 4],
            n_active_start: [0; 4],
            opener_seat: 0xFF,
            pfa_seat: 0xFF,
            pf_raises: 0,
            n_limpers_total: 0,
            flags: 0,
            _pad: [0; 7],
        }
    }

    #[inline(always)]
    pub fn open_first_in(&self) -> Option<bool> {
        match self.flags & 0x03 {
            1 => Some(false),
            2 => Some(true),
            _ => None,
        }
    }
}

/// Compact 8-byte non-sizing `LineToken` for 100% bit-exact `Pred::LineMatch` reconstruction.
#[repr(C)]
#[derive(Copy, Clone, Debug, Pod, Zeroable)]
pub struct CompactLineToken {
    pub actor_seat: u8,
    pub street: u8,
    pub action: u8,
    pub seat_nth: u8,
    pub flags: u16,
    pub _pad: u16,
}
const _: () = assert!(std::mem::size_of::<CompactLineToken>() == 8);

impl CompactLineToken {
    #[inline(always)]
    pub(crate) fn from_line_token(t: &LineToken) -> Self {
        Self {
            actor_seat: t.actor_seat,
            street: t.street,
            action: t.action,
            seat_nth: t.seat_nth,
            flags: t.flags,
            _pad: 0,
        }
    }

    #[inline(always)]
    pub(crate) fn to_line_token(self) -> LineToken {
        LineToken {
            actor_seat: self.actor_seat,
            street: self.street,
            action: self.action,
            seat_nth: self.seat_nth,
            flags: self.flags,
            ..LineToken::default()
        }
    }
}

/// Compact 20-byte per-decision structural record for Lean `HandScratch` reconstruction.
#[repr(C)]
#[derive(Copy, Clone, Debug, Pod, Zeroable)]
pub struct HotDecLineRec {
    pub bool_flags: u32,
    pub street_tok_end: u8,
    pub nth: u8,
    pub n_bets: u8,
    pub n_callers: u8,
    pub n_checked: u8,
    pub n_short: u8,
    pub n_limpers: u8,
    pub n_street: u8,
    pub n_street_active: u8,
    pub n_active_with_chips: u8,
    pub n_left: u8,
    pub hero_pf_raise_level: u8,
    pub aggr_and_opp_pos: u8,
    pub hero_prev_flags: u8,
    pub bet_size_off: u8,
    pub _pad: u8,
}
const _: () = assert!(std::mem::size_of::<HotDecLineRec>() == 20);

impl HotDecLineRec {
    #[inline]
    pub(crate) fn from_dec(d: &DecisionCtx, bet_size_off: u8) -> Self {
        let mut bf = 0u32;
        if d.aggr_allin {
            bf |= DBOOL_AGGR_ALLIN;
        }
        if d.aggr_is_pfa {
            bf |= DBOOL_AGGR_IS_PFA;
        }
        if d.pfa_in {
            bf |= DBOOL_PFA_IN;
        }
        if d.pfa_before {
            bf |= DBOOL_PFA_BEFORE;
        }
        if d.pfa_allin {
            bf |= DBOOL_PFA_ALLIN;
        }
        if d.unopened {
            bf |= DBOOL_UNOPENED;
        }
        if d.had_raise_on_street {
            bf |= DBOOL_HAD_RAISE_ON_STREET;
        }
        if d.is_last_for_hero_on_street {
            bf |= DBOOL_IS_LAST_FOR_HERO;
        }
        if d.is_last_nonfold_on_street {
            bf |= DBOOL_IS_LAST_NONFOLD;
        }
        if d.is_ip_all {
            bf |= DBOOL_IS_IP_ALL;
        }
        if d.is_oop_all {
            bf |= DBOOL_IS_OOP_ALL;
        }
        if d.is_ip_vpiped {
            bf |= DBOOL_IS_IP_VPIPED;
        }
        if d.is_oop_vpiped {
            bf |= DBOOL_IS_OOP_VPIPED;
        }
        if d.strict_allin {
            bf |= DBOOL_STRICT_ALLIN;
        }
        if d.h2n_allin {
            bf |= DBOOL_H2N_ALLIN;
        }
        if d.eff_allin {
            bf |= DBOOL_EFF_ALLIN;
        }
        if d.full_raise {
            bf |= DBOOL_FULL_RAISE;
        }
        if d.incomplete_allin {
            bf |= DBOOL_INCOMPLETE_ALLIN;
        }
        if d.raise_avail {
            bf |= DBOOL_RAISE_AVAIL;
        }
        if d.nai_raise_avail {
            bf |= DBOOL_NAI_RAISE_AVAIL;
        }
        if d.full_raise_avail {
            bf |= DBOOL_FULL_RAISE_AVAIL;
        }
        if d.call_is_allin {
            bf |= DBOOL_CALL_IS_ALLIN;
        }
        if d.call_is_h2n_allin {
            bf |= DBOOL_CALL_IS_H2N_ALLIN;
        }
        if d.facing_allin {
            bf |= DBOOL_FACING_ALLIN;
        }
        if d.facing_h2n_allin {
            bf |= DBOOL_FACING_H2N_ALLIN;
        }
        if d.facing_short_allin {
            bf |= DBOOL_FACING_SHORT_ALLIN;
        }
        if (d.ev_flags & ev_flags::REL_POS_MIDDLE) != 0 {
            bf |= DBOOL_REL_POS_MIDDLE;
        }
        if d.facing_aggr_is_raise {
            bf |= DBOOL_FACING_AGGR_IS_RAISE;
        }
        Self {
            bool_flags: bf,
            street_tok_end: d.street_tok_end.min(255) as u8,
            nth: d.nth,
            n_bets: d.n_bets,
            n_callers: d.n_callers,
            n_checked: d.n_checked,
            n_short: d.n_short,
            n_limpers: d.n_limpers,
            n_street: d.n_street,
            n_street_active: d.n_street_active,
            n_active_with_chips: d.n_active_with_chips,
            n_left: d.n_left,
            hero_pf_raise_level: d.hero_pf_raise_level,
            aggr_and_opp_pos: (d.aggr_pos & 0x0F) | ((d.hu_opp_pos & 0x0F) << 4),
            hero_prev_flags: d.hero_prev_flags,
            bet_size_off,
            _pad: 0,
        }
    }

    /// 0-ULP exact direct field reader for all `field_supported_by_reconstruct_lines` fields without
    /// constructing a 320-byte `DecisionCtx`.
    #[inline]
    #[allow(clippy::too_many_arguments)]
    pub fn read_field_lean(
        &self,
        field: NumericField,
        hand: &HandRec,
        fin: &SeatFinRec,
        starting_eff_stack: i64,
        meta: &HandLineMeta,
        st_u8: u8,
        ev_from_node_units: i64,
        bet_sizes: &[f64],
    ) -> f64 {
        let bb = hand.bb_units.max(1) as f64;
        match field {
            NumericField::OneBb => 1.0,
            NumericField::BbUnits => bb,
            NumericField::SbBb => hand.sb_units as f64 / bb,
            NumericField::AnteBb => hand.ante_units as f64 / bb,
            NumericField::StraddleBb => hand.straddle_units as f64 / bb,
            NumericField::NPlayers => hand.n_players as f64,
            NumericField::TableMax => hand.table_max as f64,
            NumericField::BuyinCents => {
                if hand.buyin_is_known() {
                    hand.buyin_usd_cents() as f64
                } else {
                    -1.0
                }
            }
            NumericField::StartingStackBb => fin.starting_stack as f64 / bb,
            NumericField::StartingEffStackBb => starting_eff_stack as f64 / bb,
            NumericField::NetBb => fin.net_units as f64 / bb,
            NumericField::EvNetBb => fin.ev_net_units as f64 / bb,
            NumericField::EvFromNodeBb => ev_from_node_units as f64 / bb,
            NumericField::NetCurrency => fin.net_units as f64 / UNIT_SCALE as f64,
            NumericField::EvNetCurrency => fin.ev_net_units as f64 / UNIT_SCALE as f64,
            NumericField::ActionNumOnStreet => self.nth as f64,
            NumericField::NBets => self.n_bets as f64,
            NumericField::NCallers => self.n_callers as f64,
            NumericField::NChecked => self.n_checked as f64,
            NumericField::NShortAllins => self.n_short as f64,
            NumericField::NLimpers => self.n_limpers as f64,
            NumericField::PreflopRaises => meta.pf_raises as f64,
            NumericField::HeroPreflopRaiseLevel => self.hero_pf_raise_level as f64,
            NumericField::NStreet => self.n_street as f64,
            NumericField::NStreetActive => self.n_street_active as f64,
            NumericField::NActiveWithChips => self.n_active_with_chips as f64,
            NumericField::NLeft => self.n_left as f64,
            NumericField::NFlop => meta.n_street_start[1] as f64,
            NumericField::NFlopActive => meta.n_active_start[1] as f64,
            NumericField::NTurn => meta.n_street_start[2] as f64,
            NumericField::NTurnActive => meta.n_active_start[2] as f64,
            NumericField::NRiver => meta.n_street_start[3] as f64,
            NumericField::NRiverActive => meta.n_active_start[3] as f64,
            NumericField::NbFlop => meta.nb_street[1] as f64,
            NumericField::NbTurn => meta.nb_street[2] as f64,
            NumericField::NbRiver => meta.nb_street[3] as f64,
            NumericField::StreetIdx => st_u8 as f64,
            NumericField::SizeToPotBp => {
                if self.bet_size_off != 0xFF {
                    (meta.bet_size_start as usize)
                        .checked_add(self.bet_size_off as usize)
                        .and_then(|idx| bet_sizes.get(idx))
                        .copied()
                        .unwrap_or(0.0)
                } else {
                    0.0
                }
            }
            _ => 0.0,
        }
    }

    #[inline]
    #[allow(clippy::too_many_arguments)]
    pub fn eval_band_expr_lean(
        &self,
        field: NumericField,
        divisor: Option<NumericField>,
        hand: &HandRec,
        fin: &SeatFinRec,
        starting_eff_stack: i64,
        meta: &HandLineMeta,
        st_u8: u8,
        ev_from_node_units: i64,
        bet_sizes: &[f64],
    ) -> f64 {
        let v = self.read_field_lean(
            field,
            hand,
            fin,
            starting_eff_stack,
            meta,
            st_u8,
            ev_from_node_units,
            bet_sizes,
        );
        if let Some(div) = divisor {
            let d = self.read_field_lean(
                div,
                hand,
                fin,
                starting_eff_stack,
                meta,
                st_u8,
                ev_from_node_units,
                bet_sizes,
            );
            if d == 0.0 {
                f64::NAN
            } else {
                v / d
            }
        } else {
            v
        }
    }
}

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
pub struct HandNumMeta {
    pub open_to_units: i64,
    pub street_initial_pot: [i64; 4],
}
const _: () = assert!(std::mem::size_of::<HandNumMeta>() == 40);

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
    pub remaining_after: i64,
    pub pot_before: i64,
    pub street_initial_pot: i64,
    pub to_call: i64,
    pub amount: i64,
    pub effective_amount: i64,
    pub total_street_bet: i64,
    pub effective_total_street_bet: i64,
    pub facing_bet_before: i64,
    pub prev_bet_increment: i64,
    pub aggr_bet_eff: i64,
    pub aggr_pot_before: i64,
    pub facing_aggr_bet_eff: i64,
    pub facing_aggr_pot_before: i64,
    pub facing_aggr_prev_bet: i64,
    pub facing_aggr_total_bet: i64,
    pub facing_aggr_to_call: i64,
    pub facing_aggr_eff_new_bet: i64,
    pub actor_net_invested_before: i64,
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
const _: () = assert!(std::mem::size_of::<HotDecNumRec>() == 232);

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
            if d == 0.0 {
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
        SidecarExecMode::HandTagsOnly => {
            !A::NEEDS_EXTENDED
                || dir.join(DECISIONS_EV_FILENAME).exists()
                || dir.join(DECISIONS_NUM_FILENAME).exists()
        }
        SidecarExecMode::HotDecisionsOnly => {
            (!A::NEEDS_EV && !A::NEEDS_EXTENDED)
                || dir.join(DECISIONS_EV_FILENAME).exists()
                || dir.join(DECISIONS_NUM_FILENAME).exists()
        }
        SidecarExecMode::HotDecisionsPlusNumeric => dir.join(DECISIONS_NUM_FILENAME).exists(),
        SidecarExecMode::ReconstructFromLines => {
            dir.join(DECISIONS_LINES_FILENAME).exists()
                && (dir.join(DECISIONS_EV_FILENAME).exists()
                    || dir.join(DECISIONS_NUM_FILENAME).exists())
        }
        SidecarExecMode::ReconstructFromLinesPlusNum => {
            dir.join(DECISIONS_LINES_FILENAME).exists()
                && dir.join(DECISIONS_NUM_FILENAME).exists()
        }
        SidecarExecMode::FullReplay => false,
    }
}

/// Zero-copy cached mmap view of a segment's `decisions_hot.bin` (+ optional `ev`/`lines`/`num`).
pub(crate) struct SegmentDecisionsSidecar {
    hot_mmap: std::sync::Arc<pd_storage::Mmap>,
    ev_mmap: Option<std::sync::Arc<pd_storage::Mmap>>,
    lines_mmap: Option<std::sync::Arc<pd_storage::Mmap>>,
    num_mmap: Option<std::sync::Arc<pd_storage::Mmap>>,
    pub header: DecHotHeader,
    pub lines_header: Option<DecLinesHeader>,
}

impl SegmentDecisionsSidecar {
    #[inline]
    fn validate_ev_bytes(
        em: &[u8],
        seg_hdr: &pd_model::SegmentHeader,
        hdr: &DecHotHeader,
        n_seats: usize,
        n_decs: usize,
    ) -> bool {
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
        let Some(seats_ev_bytes) = n_seats.checked_mul(std::mem::size_of::<SeatEvRec>()) else {
            return false;
        };
        let Some(decs_ev_bytes) = n_decs.checked_mul(std::mem::size_of::<HotDecEvRec>()) else {
            return false;
        };
        let Some(expected) = std::mem::size_of::<DecEvHeader>()
            .checked_add(seats_ev_bytes)
            .and_then(|v| v.checked_add(decs_ev_bytes))
        else {
            return false;
        };
        em.len() >= expected
    }

    #[inline]
    fn validate_lines_bytes(
        lm: &[u8],
        seg_hdr: &pd_model::SegmentHeader,
        hdr: &DecHotHeader,
        n_hands: usize,
        n_decs: usize,
    ) -> Option<DecLinesHeader> {
        if lm.len() < std::mem::size_of::<DecLinesHeader>() {
            return None;
        }
        let lh: DecLinesHeader =
            *bytemuck::from_bytes(&lm[..std::mem::size_of::<DecLinesHeader>()]);
        if lh.magic != DEC_LINES_MAGIC
            || lh.version != DEC_SIDECAR_VERSION
            || lh.segment_id != seg_hdr.segment_id
            || lh.n_hands != seg_hdr.n_hands
            || lh.n_events != seg_hdr.n_events
            || lh.n_seats != seg_hdr.n_player_hands
            || lh.n_decisions != hdr.n_decisions
        {
            return None;
        }
        let n_tokens = usize::try_from(lh.n_tokens).ok()?;
        let n_bet_sizes = usize::try_from(lh.n_bet_sizes).ok()?;
        let hands_bytes = n_hands.checked_mul(std::mem::size_of::<HandLineMeta>())?;
        let bet_bytes = n_bet_sizes.checked_mul(std::mem::size_of::<f64>())?;
        let tok_bytes = n_tokens.checked_mul(std::mem::size_of::<CompactLineToken>())?;
        let dec_bytes = n_decs.checked_mul(std::mem::size_of::<HotDecLineRec>())?;
        let expected = std::mem::size_of::<DecLinesHeader>()
            .checked_add(hands_bytes)?
            .checked_add(bet_bytes)?
            .checked_add(tok_bytes)?
            .checked_add(dec_bytes)?;
        if lm.len() >= expected {
            Some(lh)
        } else {
            None
        }
    }

    #[inline]
    fn validate_num_bytes(
        nm: &[u8],
        seg_hdr: &pd_model::SegmentHeader,
        hdr: &DecHotHeader,
        n_hands: usize,
        n_seats: usize,
        n_decs: usize,
    ) -> bool {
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
        let Some(hands_num_bytes) = n_hands.checked_mul(std::mem::size_of::<HandNumMeta>()) else {
            return false;
        };
        let Some(seats_num_bytes) = n_seats.checked_mul(std::mem::size_of::<SeatNumRec>()) else {
            return false;
        };
        let Some(decs_num_bytes) = n_decs.checked_mul(std::mem::size_of::<HotDecNumRec>()) else {
            return false;
        };
        let Some(expected) = std::mem::size_of::<DecNumHeader>()
            .checked_add(hands_num_bytes)
            .and_then(|v| v.checked_add(seats_num_bytes))
            .and_then(|v| v.checked_add(decs_num_bytes))
        else {
            return false;
        };
        nm.len() >= expected
    }

    pub(crate) fn open(
        seg: &SegmentReader,
        need_ev: bool,
        need_lines: bool,
        need_num: bool,
    ) -> Option<Self> {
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
            let Some(offsets_end) = n_hands
                .checked_add(1)
                .and_then(|c| c.checked_mul(std::mem::size_of::<u32>()))
                .and_then(|b| std::mem::size_of::<DecHotHeader>().checked_add(b))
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
        let n_hands = usize::try_from(hdr.n_hands).ok()?;
        let n_seats = usize::try_from(hdr.n_seats).ok()?;
        let n_decs = usize::try_from(hdr.n_decisions).ok()?;

        // Always re-validate cross-file header invariants OUTSIDE `get_or_open_cached_mmap`
        // (O(1) RAM check prevents stale cached mmaps from mismatching across files).
        let open_num = |seg: &SegmentReader| -> Option<std::sync::Arc<pd_storage::Mmap>> {
            let nm = seg.get_or_open_cached_mmap(DECISIONS_NUM_FILENAME, |m| {
                Self::validate_num_bytes(m, seg_hdr, &hdr, n_hands, n_seats, n_decs)
            })?;
            Self::validate_num_bytes(&nm, seg_hdr, &hdr, n_hands, n_seats, n_decs).then_some(nm)
        };

        let open_ev = |seg: &SegmentReader| -> Option<std::sync::Arc<pd_storage::Mmap>> {
            let em = seg.get_or_open_cached_mmap(DECISIONS_EV_FILENAME, |m| {
                Self::validate_ev_bytes(m, seg_hdr, &hdr, n_seats, n_decs)
            })?;
            Self::validate_ev_bytes(&em, seg_hdr, &hdr, n_seats, n_decs).then_some(em)
        };

        let open_lines = |seg: &SegmentReader| -> Option<(std::sync::Arc<pd_storage::Mmap>, DecLinesHeader)> {
            let lm = seg.get_or_open_cached_mmap(DECISIONS_LINES_FILENAME, |m| {
                Self::validate_lines_bytes(m, seg_hdr, &hdr, n_hands, n_decs).is_some()
            })?;
            let lh = Self::validate_lines_bytes(&lm, seg_hdr, &hdr, n_hands, n_decs)?;
            Some((lm, lh))
        };

        let mut ev_mmap = None;
        let mut lines_mmap = None;
        let mut lines_header = None;
        let mut num_mmap = None;

        if need_lines {
            let (lm, lh) = open_lines(seg)?;
            lines_mmap = Some(lm);
            lines_header = Some(lh);
        }
        if need_num {
            num_mmap = Some(open_num(seg)?);
        } else if need_ev {
            if let Some(em) = open_ev(seg) {
                ev_mmap = Some(em);
            } else {
                num_mmap = Some(open_num(seg)?);
            }
        }

        Some(Self {
            hot_mmap,
            ev_mmap,
            lines_mmap,
            num_mmap,
            header: hdr,
            lines_header,
        })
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
    pub fn seats_ev(&self) -> Option<&[SeatEvRec]> {
        let em = self.ev_mmap.as_ref()?;
        let start = std::mem::size_of::<DecEvHeader>();
        let len = (self.header.n_seats as usize) * std::mem::size_of::<SeatEvRec>();
        Some(bytemuck::cast_slice(&em[start..start + len]))
    }

    #[inline]
    pub fn decs_ev(&self) -> Option<&[HotDecEvRec]> {
        let em = self.ev_mmap.as_ref()?;
        let start = std::mem::size_of::<DecEvHeader>()
            + (self.header.n_seats as usize) * std::mem::size_of::<SeatEvRec>();
        let len = (self.header.n_decisions as usize) * std::mem::size_of::<HotDecEvRec>();
        Some(bytemuck::cast_slice(&em[start..start + len]))
    }

    #[inline]
    pub fn hands_line_meta(&self) -> Option<&[HandLineMeta]> {
        let lm = self.lines_mmap.as_ref()?;
        let start = std::mem::size_of::<DecLinesHeader>();
        let len = (self.header.n_hands as usize) * std::mem::size_of::<HandLineMeta>();
        Some(bytemuck::cast_slice(&lm[start..start + len]))
    }

    #[inline]
    pub fn bet_sizes(&self) -> Option<&[f64]> {
        let lm = self.lines_mmap.as_ref()?;
        let lh = self.lines_header.as_ref()?;
        let start = std::mem::size_of::<DecLinesHeader>()
            + (self.header.n_hands as usize) * std::mem::size_of::<HandLineMeta>();
        let len = (lh.n_bet_sizes as usize) * std::mem::size_of::<f64>();
        Some(bytemuck::cast_slice(&lm[start..start + len]))
    }

    #[inline]
    pub fn line_tokens(&self) -> Option<&[CompactLineToken]> {
        let lm = self.lines_mmap.as_ref()?;
        let lh = self.lines_header.as_ref()?;
        let start = std::mem::size_of::<DecLinesHeader>()
            + (self.header.n_hands as usize) * std::mem::size_of::<HandLineMeta>()
            + (lh.n_bet_sizes as usize) * std::mem::size_of::<f64>();
        let len = (lh.n_tokens as usize) * std::mem::size_of::<CompactLineToken>();
        Some(bytemuck::cast_slice(&lm[start..start + len]))
    }

    #[inline]
    pub fn decs_lines(&self) -> Option<&[HotDecLineRec]> {
        let lm = self.lines_mmap.as_ref()?;
        let lh = self.lines_header.as_ref()?;
        let start = std::mem::size_of::<DecLinesHeader>()
            + (self.header.n_hands as usize) * std::mem::size_of::<HandLineMeta>()
            + (lh.n_bet_sizes as usize) * std::mem::size_of::<f64>()
            + (lh.n_tokens as usize) * std::mem::size_of::<CompactLineToken>();
        let len = (self.header.n_decisions as usize) * std::mem::size_of::<HotDecLineRec>();
        Some(bytemuck::cast_slice(&lm[start..start + len]))
    }

    #[inline]
    pub fn hands_num(&self) -> Option<&[HandNumMeta]> {
        let nm = self.num_mmap.as_ref()?;
        let start = std::mem::size_of::<DecNumHeader>();
        let len = (self.header.n_hands as usize) * std::mem::size_of::<HandNumMeta>();
        Some(bytemuck::cast_slice(&nm[start..start + len]))
    }

    #[inline]
    pub fn seats_num(&self) -> Option<&[SeatNumRec]> {
        let nm = self.num_mmap.as_ref()?;
        let start = std::mem::size_of::<DecNumHeader>()
            + (self.header.n_hands as usize) * std::mem::size_of::<HandNumMeta>();
        let len = (self.header.n_seats as usize) * std::mem::size_of::<SeatNumRec>();
        Some(bytemuck::cast_slice(&nm[start..start + len]))
    }

    #[inline]
    pub fn decs_num(&self) -> Option<&[HotDecNumRec]> {
        let nm = self.num_mmap.as_ref()?;
        let start = std::mem::size_of::<DecNumHeader>()
            + (self.header.n_hands as usize) * std::mem::size_of::<HandNumMeta>()
            + (self.header.n_seats as usize) * std::mem::size_of::<SeatNumRec>();
        let len = (self.header.n_decisions as usize) * std::mem::size_of::<HotDecNumRec>();
        Some(bytemuck::cast_slice(&nm[start..start + len]))
    }

    /// Reconstruct a synthetic `PlayerHandRec` containing every field tested by `CompiledFilter::matches_hand_non_card`
    /// and `CompiledBatch::eval_replayed_hand_into_fast`.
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
    pub lines_bytes: u64,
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
        if matches!(
            e.kind(),
            std::io::ErrorKind::ReadOnlyFilesystem
                | std::io::ErrorKind::PermissionDenied
                | std::io::ErrorKind::AlreadyExists
        ) || e.raw_os_error() == Some(32)
        {
            return Ok(None);
        }
        return Err(StatsError::Storage(pd_storage::StorageError::Io(e)));
    }
    Ok(Some(bytes))
}

/// Build Lean (`decisions_hot.bin` + `decisions_ev.bin` v2 + `decisions_lines.bin` v2) and
/// optionally Full (`decisions_num.bin` v2) sidecars for a single segment.
/// Returns `Ok(None)` cleanly if the directory is read-only.
pub fn build_segment_decisions_sidecar(
    seg: &SegmentReader,
    include_numeric: bool,
    cancel_flag: &AtomicBool,
    is_cancelled: &(dyn Fn() -> bool + Sync),
) -> Result<Option<(u64, u64, u64, u64, u64, u64)>> {
    let hdr = seg.header();
    if hdr.n_hands == 0 {
        return Ok(Some((0, 0, 0, 0, 0, 0)));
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
    let mut seats_ev: Vec<SeatEvRec> = Vec::with_capacity(n_seats);
    let mut seats_num: Vec<SeatNumRec> = if include_numeric {
        Vec::with_capacity(n_seats)
    } else {
        Vec::new()
    };
    let mut hands_meta: Vec<HandLineMeta> = vec![HandLineMeta::empty(); n_hands];
    let mut hands_num: Vec<HandNumMeta> = if include_numeric {
        vec![HandNumMeta::zeroed(); n_hands]
    } else {
        Vec::new()
    };
    let mut tokens: Vec<CompactLineToken> = Vec::with_capacity(n_hands * 8);
    let mut bet_sizes: Vec<f64> = Vec::with_capacity(n_seats);
    let mut decs_hot: Vec<HotDecRec> = Vec::with_capacity(n_seats * 2);
    let mut decs_ev: Vec<HotDecEvRec> = Vec::with_capacity(n_seats * 2);
    let mut decs_lines: Vec<HotDecLineRec> = Vec::with_capacity(n_seats * 2);
    let mut decs_num: Vec<HotDecNumRec> = if include_numeric {
        Vec::with_capacity(n_seats * 2)
    } else {
        Vec::new()
    };

    // Bit 0..3 = street_tokens[0..4], bit 4 = all_tokens, bit 6 = include fold tokens (skip bit 5 token-sizing)
    let replay_opts = ReplayOpts {
        line_mask: 0x5F,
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
         hand_bet_size_start: usize,
         hand_overflow: &mut bool,
         seats_hot: &mut Vec<SeatHotRec>,
         seats_fin: &mut Vec<SeatFinRec>,
         seats_ev: &mut Vec<SeatEvRec>,
         seats_num: &mut Vec<SeatNumRec>,
         decs_hot: &mut Vec<HotDecRec>,
         decs_ev: &mut Vec<HotDecEvRec>,
         decs_lines: &mut Vec<HotDecLineRec>,
         decs_num: &mut Vec<HotDecNumRec>,
         bet_sizes: &mut Vec<f64>| {
            let dec_start = decs_hot.len() as u32;
            let dec_count = scratch.decisions.len().min(u16::MAX as usize) as u16;
            let hand_tags = compute_hand_tags(rec, scratch);
            let mut sflags = ((max_ev_street & 0x03) << 2) | ((folded_street & 0x07) << 4);
            if needs_full || scratch.decisions.len() > u16::MAX as usize || rec.seat_idx >= 16 {
                sflags |= SEAT_FLAG_NEEDS_FULL_REPLAY;
            }
            if scratch.hero_posted_straddle {
                sflags |= SEAT_FLAG_HERO_POSTED_STRADDLE;
            }
            if scratch.hero_had_allin {
                sflags |= SEAT_FLAG_HERO_HAD_ALLIN;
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
                let bet_size_off = if dec.pot_before > 0
                    && (dec.effective_amount > 0 || dec.amount > 0)
                {
                    let rel = bet_sizes.len() - hand_bet_size_start;
                    if rel < 255 && bet_sizes.len() < u32::MAX as usize {
                        let num = if dec.effective_amount > 0 {
                            dec.effective_amount
                        } else {
                            dec.amount
                        };
                        let sz_bp = (num as f64) * 10_000.0 / (dec.pot_before as f64);
                        bet_sizes.push(sz_bp);
                        rel as u8
                    } else {
                        *hand_overflow = true;
                        0xFF
                    }
                } else {
                    0xFF
                };
                if dec.street_tok_end > 255 {
                    *hand_overflow = true;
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
                decs_lines.push(HotDecLineRec::from_dec(dec, bet_size_off));
                if include_numeric {
                    decs_num.push(HotDecNumRec {
                        own_stack_before: dec.own_stack_before,
                        eff_stack_at_decision: dec.eff_stack_at_decision,
                        eff_stack_vpiped: dec.eff_stack_vpiped,
                        pairwise_eff_stack: dec.pairwise_eff_stack,
                        own_total_street: dec.own_total_street,
                        eff_total_street: dec.eff_total_street,
                        eff_total_street_vpiped: dec.eff_total_street_vpiped,
                        remaining_after: dec.remaining_after,
                        pot_before: dec.pot_before,
                        street_initial_pot: dec.street_initial_pot,
                        to_call: dec.to_call,
                        amount: dec.amount,
                        effective_amount: dec.effective_amount,
                        total_street_bet: dec.total_street_bet,
                        effective_total_street_bet: dec.effective_total_street_bet,
                        facing_bet_before: dec.facing_bet_before,
                        prev_bet_increment: dec.prev_bet_increment,
                        aggr_bet_eff: dec.aggr_bet_eff,
                        aggr_pot_before: dec.aggr_pot_before,
                        facing_aggr_bet_eff: dec.facing_aggr_bet_eff,
                        facing_aggr_pot_before: dec.facing_aggr_pot_before,
                        facing_aggr_prev_bet: dec.facing_aggr_prev_bet,
                        facing_aggr_total_bet: dec.facing_aggr_total_bet,
                        facing_aggr_to_call: dec.facing_aggr_to_call,
                        facing_aggr_eff_new_bet: dec.facing_aggr_eff_new_bet,
                        actor_net_invested_before: dec.actor_net_invested_before,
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
            seats_ev.push(SeatEvRec {
                starting_eff_stack: scratch.starting_eff_stack,
                hero_net_invested_postflop: [
                    scratch.hero_net_invested_at_street[1],
                    scratch.hero_net_invested_at_street[2],
                    scratch.hero_net_invested_at_street[3],
                ],
            });
            if include_numeric {
                seats_num.push(SeatNumRec {
                    starting_eff_stack: scratch.starting_eff_stack,
                    hero_net_invested_at_street: scratch.hero_net_invested_at_street,
                });
            }
        };

    let capture_hand_meta =
        |sc: &HandScratch,
         bet_size_start: usize,
         saw_turn_mask: u16,
         saw_river_mask: u16,
         tokens: &mut Vec<CompactLineToken>,
         hand_overflow: &mut bool|
         -> (HandLineMeta, HandNumMeta) {
            let tok_start = tokens.len();
            let mut st_lens = [0u8; 4];
            let mut lens_ok = tok_start <= u32::MAX as usize && bet_size_start <= u32::MAX as usize;
            for st in 0..4usize {
                let sl = sc.street_tokens[st].len();
                if sl > 255 {
                    lens_ok = false;
                } else {
                    st_lens[st] = sl as u8;
                }
            }
            let total_new = sc.street_tokens.iter().map(Vec::len).sum::<usize>();
            if !lens_ok || tok_start.saturating_add(total_new) > u32::MAX as usize {
                *hand_overflow = true;
                st_lens = [0; 4];
            } else {
                for st in 0..4usize {
                    for tok in &sc.street_tokens[st] {
                        tokens.push(CompactLineToken::from_line_token(tok));
                    }
                }
            }
            let ofi_bits = match sc.open_first_in {
                None => 0u8,
                Some(false) => 1u8,
                Some(true) => 2u8,
            };
            let meta = HandLineMeta {
                tok_start: tok_start.min(u32::MAX as usize) as u32,
                bet_size_start: bet_size_start.min(u32::MAX as usize) as u32,
                st_tok_lens: st_lens,
                saw_turn_mask,
                saw_river_mask,
                seat_positions: sc.seat_positions,
                first_bettor: sc.first_bettor,
                nb_street: sc.nb_street,
                aggr_count_street: sc.aggr_count_street,
                n_street_start: sc.n_street_start,
                n_active_start: sc.n_active_start,
                opener_seat: sc.opener_seat,
                pfa_seat: sc.pfa_seat,
                pf_raises: sc.pf_raises,
                n_limpers_total: sc.n_limpers_total,
                flags: ofi_bits,
                _pad: [0; 7],
            };
            let hnum = HandNumMeta {
                open_to_units: sc.open_to_units,
                street_initial_pot: sc.street_initial_pot,
            };
            (meta, hnum)
        };

    let mut next_hi = 0usize;
    let process_empty_event_hand =
        |hi: usize,
         single: &mut HandScratch,
         hands_meta: &mut [HandLineMeta],
         hands_num: &mut [HandNumMeta],
         tokens: &mut Vec<CompactLineToken>,
         seats_hot: &mut Vec<SeatHotRec>,
         seats_fin: &mut Vec<SeatFinRec>,
         seats_ev: &mut Vec<SeatEvRec>,
         seats_num: &mut Vec<SeatNumRec>,
         decs_hot: &mut Vec<HotDecRec>,
         decs_ev: &mut Vec<HotDecEvRec>,
         decs_lines: &mut Vec<HotDecLineRec>,
         decs_num: &mut Vec<HotDecNumRec>,
         bet_sizes: &mut Vec<f64>| {
            let s_start = hand_seat_offsets[hi] as usize;
            let s_end = hand_seat_offsets[hi + 1] as usize;
            if s_start == s_end {
                return;
            }
            let hand = &hands[hi];
            let targets = &hand_order_players[s_start..s_end];
            let hand_seat_vec_start = seats_hot.len();
            let hand_bet_size_start = bet_sizes.len();
            let mut hand_overflow = false;
            let mut saw_turn_mask = 0u16;
            let mut saw_river_mask = 0u16;
            for rec in targets {
                single.replay_with_opts(hand, rec, &[], replay_opts);
                if (rec.seat_idx as usize) < 16 {
                    if single.saw_turn {
                        saw_turn_mask |= 1u16 << rec.seat_idx;
                    }
                    if single.saw_river {
                        saw_river_mask |= 1u16 << rec.seat_idx;
                    }
                }
                push_seat_from_scratch(
                    hand,
                    rec,
                    single,
                    false,
                    0,
                    7,
                    hand_bet_size_start,
                    &mut hand_overflow,
                    seats_hot,
                    seats_fin,
                    seats_ev,
                    seats_num,
                    decs_hot,
                    decs_ev,
                    decs_lines,
                    decs_num,
                    bet_sizes,
                );
            }
            let (meta, hnum) = capture_hand_meta(
                single,
                hand_bet_size_start,
                saw_turn_mask,
                saw_river_mask,
                tokens,
                &mut hand_overflow,
            );
            hands_meta[hi] = meta;
            if include_numeric {
                hands_num[hi] = hnum;
            }
            if hand_overflow {
                for sh in &mut seats_hot[hand_seat_vec_start..] {
                    sh.sidecar_flags |= SEAT_FLAG_NEEDS_FULL_REPLAY;
                }
            }
        };

    let mut super_start = 0usize;
    let total_blocks = if is_v2 { n_blocks } else { 1 };
    while super_start < total_blocks {
        if poll_cancel(cancel_flag, is_cancelled) {
            return Err(StatsError::Cancelled);
        }
        let (chunk_end, super_base_off, super_raw_len) = if is_v2 {
            if let Some((ce, base, raw_len)) = seg.read_event_superchunk_raw(
                super_start,
                POOL_EVENT_SUPERCHUNK_BLOCKS,
                &mut ev_raw_buf,
            )? {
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
            while next_hi < h_start.min(n_hands) {
                process_empty_event_hand(
                    next_hi,
                    &mut single,
                    &mut hands_meta,
                    &mut hands_num,
                    &mut tokens,
                    &mut seats_hot,
                    &mut seats_fin,
                    &mut seats_ev,
                    &mut seats_num,
                    &mut decs_hot,
                    &mut decs_ev,
                    &mut decs_lines,
                    &mut decs_num,
                    &mut bet_sizes,
                );
                next_hi += 1;
            }
            let mut blk_loaded = false;
            let mut base_ev_off = 0u64;
            let mut ev_len = 0usize;

            for hi in h_start..h_end.min(n_hands) {
                if hi < next_hi {
                    continue;
                }
                next_hi = hi + 1;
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

                // Match `replay_events_core` (`vm.rs:7877-7884`) exactly on `invalid_legacy_street`
                // and `SYNTHESIZED_FOLD` (non-stopping only when `allin[s] || ev.own_stack_before == 0`).
                let mut cur_street = 0u8;
                let mut max_ev_st = 0u8;
                let mut seat_folded_st = [7u8; 16];
                let mut allin_mask = 0u16;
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
                    let seat_i = ev.actor_seat as usize;
                    if seat_i < 16 {
                        if ev.action == ActionKind::Fold as u8 {
                            let is_synth_allin_fold = (ev.flags & ev_flags::SYNTHESIZED_FOLD) != 0
                                && ((allin_mask & (1u16 << seat_i)) != 0
                                    || ev.own_stack_before == 0);
                            if !is_synth_allin_fold && seat_folded_st[seat_i] == 7 {
                                seat_folded_st[seat_i] = st_u8;
                            }
                        } else if ev.action != ActionKind::UncalledReturn as u8 {
                            if (ev.flags & (ev_flags::STRICT_ALLIN | ev_flags::ALLIN_ON_POST)) != 0
                                || ev.action == ActionKind::AllIn as u8
                                || ev.own_stack_before.saturating_sub(ev.amount) == 0
                            {
                                allin_mask |= 1u16 << seat_i;
                            }
                        }
                    }
                }

                let hand_seat_vec_start = seats_hot.len();
                let hand_bet_size_start = bet_sizes.len();
                let mut hand_overflow = false;

                if targets.len() >= 2
                    && multi.replay_hand_multi_seat(hand, targets, ev_slice, replay_opts)
                {
                    let mut saw_turn_mask = 0u16;
                    let mut saw_river_mask = 0u16;
                    for rec in targets {
                        let fst = if (rec.seat_idx as usize) < 16 {
                            seat_folded_st[rec.seat_idx as usize]
                        } else {
                            7
                        };
                        multi.with_seat_scratch(rec.seat_idx, true, |sc| {
                            if (rec.seat_idx as usize) < 16 {
                                if sc.saw_turn {
                                    saw_turn_mask |= 1u16 << rec.seat_idx;
                                }
                                if sc.saw_river {
                                    saw_river_mask |= 1u16 << rec.seat_idx;
                                }
                            }
                            push_seat_from_scratch(
                                hand,
                                rec,
                                sc,
                                false,
                                max_ev_st,
                                fst,
                                hand_bet_size_start,
                                &mut hand_overflow,
                                &mut seats_hot,
                                &mut seats_fin,
                                &mut seats_ev,
                                &mut seats_num,
                                &mut decs_hot,
                                &mut decs_ev,
                                &mut decs_lines,
                                &mut decs_num,
                                &mut bet_sizes,
                            );
                        });
                    }
                    let (meta, hnum) = capture_hand_meta(
                        &multi.scratch,
                        hand_bet_size_start,
                        saw_turn_mask,
                        saw_river_mask,
                        &mut tokens,
                        &mut hand_overflow,
                    );
                    hands_meta[hi] = meta;
                    if include_numeric {
                        hands_num[hi] = hnum;
                    }
                } else {
                    // Multi-seat replay rejected a multi-player hand with events (e.g. 0-chip blind
                    // anchor mismatch, seat >= 16, inconsistent DEAD_SB_HAND): mark seats for exact fallback.
                    let force_fallback = targets.len() >= 2 && !ev_slice.is_empty();
                    let mut saw_turn_mask = 0u16;
                    let mut saw_river_mask = 0u16;
                    for rec in targets {
                        let fst = if (rec.seat_idx as usize) < 16 {
                            seat_folded_st[rec.seat_idx as usize]
                        } else {
                            7
                        };
                        single.replay_with_opts(hand, rec, ev_slice, replay_opts);
                        if (rec.seat_idx as usize) < 16 {
                            if single.saw_turn {
                                saw_turn_mask |= 1u16 << rec.seat_idx;
                            }
                            if single.saw_river {
                                saw_river_mask |= 1u16 << rec.seat_idx;
                            }
                        }
                        push_seat_from_scratch(
                            hand,
                            rec,
                            &single,
                            force_fallback,
                            max_ev_st,
                            fst,
                            hand_bet_size_start,
                            &mut hand_overflow,
                            &mut seats_hot,
                            &mut seats_fin,
                            &mut seats_ev,
                            &mut seats_num,
                            &mut decs_hot,
                            &mut decs_ev,
                            &mut decs_lines,
                            &mut decs_num,
                            &mut bet_sizes,
                        );
                    }
                    if !force_fallback {
                        let (meta, hnum) = capture_hand_meta(
                            &single,
                            hand_bet_size_start,
                            saw_turn_mask,
                            saw_river_mask,
                            &mut tokens,
                            &mut hand_overflow,
                        );
                        hands_meta[hi] = meta;
                        if include_numeric {
                            hands_num[hi] = hnum;
                        }
                    }
                }

                if hand_overflow {
                    for sh in &mut seats_hot[hand_seat_vec_start..] {
                        sh.sidecar_flags |= SEAT_FLAG_NEEDS_FULL_REPLAY;
                    }
                }
            }
        }
        super_start = chunk_end;
    }
    // Process any trailing 0-event hands beyond the last event block (incl. 0-block v2 segments).
    while next_hi < n_hands {
        process_empty_event_hand(
            next_hi,
            &mut single,
            &mut hands_meta,
            &mut hands_num,
            &mut tokens,
            &mut seats_hot,
            &mut seats_fin,
            &mut seats_ev,
            &mut seats_num,
            &mut decs_hot,
            &mut decs_ev,
            &mut decs_lines,
            &mut decs_num,
            &mut bet_sizes,
        );
        next_hi += 1;
    }
    if seats_hot.len() != n_seats || (n_seats as u64) != hdr.n_player_hands {
        return Ok(None);
    }

    let n_decisions = decs_hot.len() as u64;
    let mut num_bytes = 0u64;
    let mut hdr_flags = if has_mixed_uploads {
        SIDECAR_HDR_MIXED_UPLOADS
    } else {
        0
    };

    // Reuse existing valid v2 Lean files (hot + ev + lines) when upgrading Lean -> Full or during
    // concurrent builds so active Windows mmap handles are never overwritten (`ERROR_SHARING_VIOLATION`).
    let existing_lean = SegmentDecisionsSidecar::open(seg, true, true, false).filter(|sc| {
        sc.header.n_decisions == n_decisions
            && (sc.header.flags & SIDECAR_HDR_MIXED_UPLOADS)
                == (hdr_flags & SIDECAR_HDR_MIXED_UPLOADS)
            && sc.ev_mmap.is_some()
            && sc.lines_mmap.is_some()
    });

    // 3a. Write `decisions_ev.bin` v2 (SeatEvRec 32B/seat + HotDecEvRec 16B/dec) if not already valid
    let ev_bytes = if let Some(ref sc) = existing_lean {
        sc.ev_mmap.as_ref().map_or(0, |m| m.len() as u64)
    } else {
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
            bw.write_all(bytemuck::cast_slice(&seats_ev))?;
            bw.write_all(bytemuck::cast_slice(&decs_ev))?;
            Ok(())
        })?;
        let Some(eb) = ev_written else {
            return Ok(None);
        };
        eb
    };
    hdr_flags |= SIDECAR_HDR_HAS_EV;

    // 3b. Write `decisions_lines.bin` v2 if not already valid
    let lines_bytes = if let Some(ref sc) = existing_lean {
        sc.lines_mmap.as_ref().map_or(0, |m| m.len() as u64)
    } else {
        let lines_hdr = DecLinesHeader {
            magic: DEC_LINES_MAGIC,
            version: DEC_SIDECAR_VERSION,
            segment_id: hdr.segment_id,
            n_hands: hdr.n_hands,
            n_events: hdr.n_events,
            n_seats: n_seats as u64,
            n_decisions,
            n_tokens: tokens.len() as u64,
            n_bet_sizes: bet_sizes.len() as u64,
        };
        let lines_written = write_file_atomic(seg.dir(), DECISIONS_LINES_FILENAME, |bw| {
            bw.write_all(bytemuck::bytes_of(&lines_hdr))?;
            bw.write_all(bytemuck::cast_slice(&hands_meta))?;
            bw.write_all(bytemuck::cast_slice(&bet_sizes))?;
            bw.write_all(bytemuck::cast_slice(&tokens))?;
            bw.write_all(bytemuck::cast_slice(&decs_lines))?;
            Ok(())
        })?;
        let Some(lb) = lines_written else {
            return Ok(None);
        };
        lb
    };
    hdr_flags |= SIDECAR_HDR_HAS_LINES;

    // 3c. Optionally write `decisions_num.bin` v2 (HandNumMeta + SeatNumRec + HotDecNumRec)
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
            bw.write_all(bytemuck::cast_slice(&hands_num))?;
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

    // 3d. Write `decisions_hot.bin` v2 LAST if not already valid
    let hot_bytes = if let Some(ref sc) = existing_lean {
        sc.hot_mmap.len() as u64
    } else {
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
        let Some(hb) = hot_written else {
            return Ok(None);
        };
        hb
    };

    Ok(Some((
        n_seats as u64,
        n_decisions,
        hot_bytes,
        ev_bytes,
        lines_bytes,
        num_bytes,
    )))
}

/// Build missing Lean sidecars (`decisions_hot.bin` + `decisions_ev.bin` v2 + `decisions_lines.bin` v2,
/// ~1.01 GB / 1M hands) across all live segments in parallel.
/// Use [`ensure_decisions_sidecars_cancellable`] with `include_numeric = true` to also persist
/// `decisions_num.bin` v2 for H2N3 sizing-band / decision-stack-filter popups.
/// Safe and non-destructive: returns `Ok` cleanly on read-only databases.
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
            if let Some(sc) =
                SegmentDecisionsSidecar::open(seg, true, true, include_numeric)
            {
                stats.segments_existing += 1;
                stats.total_hands += sc.header.n_hands;
                stats.total_seats += sc.header.n_seats;
                stats.total_decisions += sc.header.n_decisions;
                stats.hot_bytes += sc.hot_mmap.len() as u64;
                if let Some(ref em) = sc.ev_mmap {
                    stats.ev_bytes += em.len() as u64;
                }
                if let Some(ref lm) = sc.lines_mmap {
                    stats.lines_bytes += lm.len() as u64;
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
            .map(|seg| -> Result<(u8, u64, u64, u64, u64, u64, u64, u64)> {
                if poll_cancel(&cancel_flag, is_cancelled) {
                    return Err(StatsError::Cancelled);
                }
                if let Some(sc) =
                    SegmentDecisionsSidecar::open(seg, !include_numeric, true, include_numeric)
                {
                    let ev_b = sc
                        .ev_mmap
                        .as_ref()
                        .map_or_else(
                            || {
                                fs::metadata(seg.dir().join(DECISIONS_EV_FILENAME))
                                    .map(|m| m.len())
                                    .unwrap_or(0)
                            },
                            |m| m.len() as u64,
                        );
                    return Ok((
                        0,
                        sc.header.n_hands,
                        sc.header.n_seats,
                        sc.header.n_decisions,
                        sc.hot_mmap.len() as u64,
                        ev_b,
                        sc.lines_mmap.as_ref().map_or(0, |m| m.len() as u64),
                        sc.num_mmap.as_ref().map_or(0, |m| m.len() as u64),
                    ));
                }
                match build_segment_decisions_sidecar(
                    seg,
                    include_numeric,
                    &cancel_flag,
                    is_cancelled,
                )? {
                    Some((seats, decs, hb, eb, lb, nb)) => {
                        Ok((1, seg.header().n_hands, seats, decs, hb, eb, lb, nb))
                    }
                    None => Ok((2, 0, 0, 0, 0, 0, 0, 0)),
                }
            })
            .collect()
    });

    for (kind, hands, seats, decs, hb, eb, lb, nb) in results? {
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
        stats.lines_bytes += lb;
        stats.num_bytes += nb;
    }
    Ok(stats)
}

// ============================================================================
// Direct Zero-Copy Sidecar Evaluation Core (100% Bit-Exact with vm.rs!)
// ============================================================================

#[inline]
fn compute_masked_hero_inv_at_street(
    batch: &CompiledBatch,
    hand: &HandRec,
    seat: &SeatHotRec,
    global_filter: &CompiledFilter,
    seat_ev: Option<&SeatEvRec>,
    seat_num: Option<&SeatNumRec>,
) -> [i64; 4] {
    let probe_rec = PlayerHandRec {
        position: seat.position,
        preflop_flags: seat.preflop_flags,
        ..ZERO_PLAYER_HAND_REC
    };
    if !batch.hand_needs_replay_for_hand(hand, &probe_rec, global_filter) {
        return [0i64; 4];
    }
    let mut h_inv = seat_ev
        .map(SeatEvRec::hero_net_invested_at_street)
        .or_else(|| seat_num.map(|sn| sn.hero_net_invested_at_street))
        .unwrap_or([0i64; 4]);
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
        for slot in &mut h_inv[(stop_st as usize + 1)..4] {
            *slot = 0;
        }
    }
    h_inv
}

/// Evaluate a single seat directly from mmap `decisions_hot.bin` (+ `decisions_ev.bin` v2 / `decisions_num.bin` v2).
/// Matches `CompiledBatch::eval_replayed_hand_into_fast` bit-for-bit!
#[inline]
#[allow(clippy::too_many_arguments)]
pub(crate) fn eval_seat_from_sidecar<A: StatAccSink>(
    batch: &CompiledBatch,
    mode: SidecarExecMode,
    hand: &HandRec,
    seat: &SeatHotRec,
    fin: &SeatFinRec,
    seat_ev: Option<&SeatEvRec>,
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
        let h_inv = compute_masked_hero_inv_at_street(
            batch,
            hand,
            seat,
            global_filter,
            seat_ev,
            seat_num,
        );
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
    let starting_eff = seat_ev
        .map(|se| se.starting_eff_stack)
        .or_else(|| seat_num.map(|sn| sn.starting_eff_stack))
        .unwrap_or(0);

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
        let mut node_ev_cached: Option<(f64, f64)> = None;
        let get_node_ev = |cache: &mut Option<(f64, f64)>| -> (f64, f64) {
            if !A::NEEDS_EV {
                return (0.0, 0.0);
            }
            *cache.get_or_insert_with(|| {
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
            })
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
                        let (ev_node_bb, net_node_bb) = get_node_ev(&mut node_ev_cached);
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
                    let (ev_node_bb, net_node_bb) = get_node_ev(&mut node_ev_cached);
                    acc.record_action(
                        net_bb, ev_net_bb, ev_node_bb, net_node_bb, &st_ev, net_cur, ev_cur,
                        won_any, went_sd, won_sd, lost_sd,
                    );
                }
            }
        };

        if let Some(dn) = dn_opt {
            for fi in &bucket.field_indices {
                if (dec_tags & fi.common_req_dec_tags) != fi.common_req_dec_tags {
                    continue;
                }
                let val = dn.eval_band_expr(
                    fi.field,
                    fi.divisor,
                    hand,
                    fin.starting_stack,
                    starting_eff,
                    st_u8,
                );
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
                if (dec_tags & mi.common_req_dec_tags) != mi.common_req_dec_tags {
                    continue;
                }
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
            if (dec_tags & sg.common_req_dec_tags) != sg.common_req_dec_tags
                || tok_nf < sg.min_nonfold_toks
                || tok_nf > sg.max_nonfold_toks
            {
                continue;
            }
            eval_gf(&sg.groups, &sg.fallback, true, state);
        }
    }
}

// ============================================================================
// Tier 3 / 5: Zero-Copy Lazy Reconstructor from `decisions_lines.bin` (+ optional `num`)
// ============================================================================

/// Tracks per-hand lazy hydration state across seats of the same hand.
/// Avoids unpacking `HandLineMeta` or `CompactLineToken` unless a seat actually enters
/// a line-match or bytecode fallback predicate!
struct HandHydrationState {
    hi: usize,
    meta_hydrated: bool,
    tokens_hydrated: bool,
}

impl HandHydrationState {
    #[inline]
    fn new() -> Self {
        Self {
            hi: usize::MAX,
            meta_hydrated: false,
            tokens_hydrated: false,
        }
    }

    #[inline]
    fn reset_for_hand(&mut self, hi: usize) {
        if self.hi != hi {
            self.hi = hi;
            self.meta_hydrated = false;
            self.tokens_hydrated = false;
        }
    }
}

struct SeatLazy<'a> {
    batch: &'a CompiledBatch,
    hand: &'a HandRec,
    explicit_rec: Option<&'a PlayerHandRec>,
    synth_storage: Option<PlayerHandRec>,
    seat: &'a SeatHotRec,
    fin: &'a SeatFinRec,
    meta: &'a HandLineMeta,
    hand_num: Option<&'a HandNumMeta>,
    seat_ev: Option<&'a SeatEvRec>,
    seat_num: Option<&'a SeatNumRec>,
    decs_hot: &'a [HotDecRec],
    decs_ev: Option<&'a [HotDecEvRec]>,
    decs_num: Option<&'a [HotDecNumRec]>,
    line_tokens: &'a [CompactLineToken],
    bet_sizes: &'a [f64],
    line_mask: u8,
    max_st: u8,
    d_start: usize,
    d_end: usize,
    starting_eff: i64,
    inv_bb: f64,
    global_filter: &'a CompiledFilter,
    h_state: &'a mut HandHydrationState,
    scratch: &'a mut HandScratch,
    seat_scratch_hydrated: bool,
    seat_hero_lines_hydrated: bool,
    st_ev_cached: Option<[f64; 4]>,
}

impl<'a> SeatLazy<'a> {
    #[inline]
    fn ensure_hand_meta(&mut self) {
        if self.h_state.meta_hydrated {
            return;
        }
        let meta = self.meta;
        self.scratch.seat_positions = meta.seat_positions;
        self.scratch.first_bettor = meta.first_bettor;
        self.scratch.nb_street = meta.nb_street;
        self.scratch.aggr_count_street = meta.aggr_count_street;
        self.scratch.n_street_start = meta.n_street_start;
        self.scratch.n_active_start = meta.n_active_start;
        self.scratch.opener_seat = meta.opener_seat;
        self.scratch.pfa_seat = meta.pfa_seat;
        self.scratch.pf_raises = meta.pf_raises;
        self.scratch.n_limpers_total = meta.n_limpers_total;
        self.scratch.open_first_in = meta.open_first_in();
        if let Some(hn) = self.hand_num {
            self.scratch.open_to_units = hn.open_to_units;
            self.scratch.street_initial_pot = hn.street_initial_pot;
        } else {
            self.scratch.open_to_units = 0;
            self.scratch.street_initial_pot = [0; 4];
        }
        self.h_state.meta_hydrated = true;
    }

    #[inline]
    fn ensure_hand_tokens(&mut self) {
        self.ensure_hand_meta();
        if self.h_state.tokens_hydrated {
            return;
        }
        if self.line_mask != 0 {
            let meta = self.meta;
            let l0 = meta.st_tok_lens[0] as usize;
            let l1 = meta.st_tok_lens[1] as usize;
            let l2 = meta.st_tok_lens[2] as usize;
            let l3 = meta.st_tok_lens[3] as usize;
            let base = meta.tok_start as usize;
            let total = l0 + l1 + l2 + l3;
            let hand_toks = self
                .line_tokens
                .get(base..base.saturating_add(total))
                .unwrap_or(&[]);
            if (self.line_mask & (1u8 << 4)) != 0 {
                self.scratch.all_tokens.clear();
                self.scratch
                    .all_tokens
                    .extend(hand_toks.iter().map(|t| t.to_line_token()));
            }
            let mut cursor = 0usize;
            for st in 0..4usize {
                let len = meta.st_tok_lens[st] as usize;
                if (self.line_mask & (1u8 << st)) != 0 {
                    self.scratch.street_tokens[st].clear();
                    if let Some(slice) = hand_toks.get(cursor..cursor + len) {
                        self.scratch.street_tokens[st]
                            .extend(slice.iter().map(|t| t.to_line_token()));
                    }
                }
                cursor += len;
            }
        }
        self.h_state.tokens_hydrated = true;
    }

    #[inline]
    fn ensure_seat_scratch(&mut self) {
        if self.seat_scratch_hydrated {
            return;
        }
        let ht = self.seat.hand_tags;
        self.scratch.acted_pre = (ht & HTAG_ACTED_PRE) != 0;
        self.scratch.acted_flop = (ht & HTAG_ACTED_FLOP) != 0;
        self.scratch.vpip = (ht & HTAG_VPIP) != 0;
        self.scratch.pfr = (ht & HTAG_PFR) != 0;
        self.scratch.saw_flop = (ht & HTAG_SAW_FLOP) != 0;
        self.scratch.went_to_sd = (ht & HTAG_WENT_TO_SD) != 0;
        self.scratch.is_walk = (ht & HTAG_NOT_WALK) == 0;
        let sbit = 1u16 << (self.seat.seat_idx & 15);
        self.scratch.saw_turn = (self.meta.saw_turn_mask & sbit) != 0;
        self.scratch.saw_river = (self.meta.saw_river_mask & sbit) != 0;
        self.scratch.hero_posted_straddle =
            (self.seat.sidecar_flags & SEAT_FLAG_HERO_POSTED_STRADDLE) != 0;
        self.scratch.hero_had_allin = (self.seat.sidecar_flags & SEAT_FLAG_HERO_HAD_ALLIN) != 0;
        self.scratch.starting_eff_stack = self.starting_eff;
        self.scratch.hero_net_invested_at_street = compute_masked_hero_inv_at_street(
            self.batch,
            self.hand,
            self.seat,
            self.global_filter,
            self.seat_ev,
            self.seat_num,
        );
        if self.d_start < self.d_end {
            if let Some(dn0) = self.decs_num.and_then(|s| s.get(self.d_start)) {
                self.scratch.first_dec_own_stack = dn0.own_stack_before;
                self.scratch.first_dec_eff_stack = dn0.eff_stack_at_decision;
                self.scratch.first_dec_eff_vpip = dn0.eff_stack_vpiped;
                self.scratch.first_dec_pairwise = dn0.pairwise_eff_stack;
            } else {
                self.scratch.first_dec_own_stack = self.fin.starting_stack;
                self.scratch.first_dec_eff_stack = self.fin.starting_stack;
                self.scratch.first_dec_eff_vpip = self.fin.starting_stack;
                self.scratch.first_dec_pairwise = self.fin.starting_stack;
            }
        } else {
            self.scratch.first_dec_own_stack = self.fin.starting_stack;
            self.scratch.first_dec_eff_stack = self.fin.starting_stack;
            self.scratch.first_dec_eff_vpip = self.fin.starting_stack;
            self.scratch.first_dec_pairwise = self.fin.starting_stack;
        }
        self.seat_scratch_hydrated = true;
    }

    #[inline]
    fn ensure_seat_hero_lines(&mut self) {
        if self.seat_hero_lines_hydrated {
            return;
        }
        self.scratch.hero_street_len = [0; 4];
        for di in self.d_start..self.d_end {
            let dh = &self.decs_hot[di];
            let st_u8 = dh.street_u8();
            if st_u8 > self.max_st {
                break;
            }
            let st_i = st_u8 as usize;
            let hl = self.scratch.hero_street_len[st_i] as usize;
            if hl < 8 {
                self.scratch.hero_street_actions[st_i][hl] = dh.action() as u8;
                self.scratch.hero_street_len[st_i] = (hl + 1) as u8;
            }
        }
        self.seat_hero_lines_hydrated = true;
    }

    #[inline]
    fn get_st_ev<A: StatAccSink>(&mut self) -> [f64; 4] {
        if !A::NEEDS_EXTENDED {
            return [0.0; 4];
        }
        if let Some(v) = self.st_ev_cached {
            return v;
        }
        let h_inv = if self.seat_scratch_hydrated {
            self.scratch.hero_net_invested_at_street
        } else {
            compute_masked_hero_inv_at_street(
                self.batch,
                self.hand,
                self.seat,
                self.global_filter,
                self.seat_ev,
                self.seat_num,
            )
        };
        let ev_net = self.fin.ev_net_units;
        let inv_bb = self.inv_bb;
        let v = [
            ((ev_net + h_inv[0]) as f64) * inv_bb,
            ((ev_net + h_inv[1]) as f64) * inv_bb,
            ((ev_net + h_inv[2]) as f64) * inv_bb,
            ((ev_net + h_inv[3]) as f64) * inv_bb,
        ];
        self.st_ev_cached = Some(v);
        v
    }

    #[inline]
    fn node_ev_units(&self, di: usize, dn_opt: Option<&HotDecNumRec>) -> (i64, i64) {
        if let Some(ev) = self.decs_ev.and_then(|s| s.get(di)) {
            (ev.ev_from_node_units, ev.net_from_node_units)
        } else if let Some(dn) = dn_opt {
            (dn.ev_from_node_units, dn.net_from_node_units)
        } else {
            (0, 0)
        }
    }

    #[inline]
    fn build_dec_ctx(
        &self,
        di: usize,
        dh: &HotDecRec,
        dl: &HotDecLineRec,
        dn_opt: Option<&HotDecNumRec>,
    ) -> DecisionCtx {
        let st_u8 = dh.street_u8();
        let st_i = st_u8 as usize;
        let act = dh.action();
        let bf = dl.bool_flags;
        let (ev_node, net_node) = self.node_ev_units(di, dn_opt);
        let sz_cached = if dl.bet_size_off != 0xFF {
            (self.meta.bet_size_start as usize)
                .checked_add(dl.bet_size_off as usize)
                .and_then(|idx| self.bet_sizes.get(idx))
                .copied()
                .unwrap_or(0.0)
        } else {
            0.0
        };
        if let Some(dn) = dn_opt {
            DecisionCtx {
                event_idx: 0,
                street: Street::from_u8(st_u8),
                action: act,
                ev_flags: if (bf & DBOOL_REL_POS_MIDDLE) != 0 {
                    ev_flags::REL_POS_MIDDLE
                } else {
                    0
                },
                nth: dl.nth,
                n_bets: dl.n_bets,
                n_callers: dl.n_callers,
                n_checked: dl.n_checked,
                n_short: dl.n_short,
                n_limpers: dl.n_limpers,
                n_street: dl.n_street,
                n_street_active: dl.n_street_active,
                n_active_with_chips: dl.n_active_with_chips,
                n_left: dl.n_left,
                hero_pf_raise_level: dl.hero_pf_raise_level,
                aggr_pos: dl.aggr_and_opp_pos & 0x0F,
                hu_opp_pos: dl.aggr_and_opp_pos >> 4,
                aggr_allin: (bf & DBOOL_AGGR_ALLIN) != 0,
                aggr_is_pfa: (bf & DBOOL_AGGR_IS_PFA) != 0,
                pfa_in: (bf & DBOOL_PFA_IN) != 0,
                pfa_before: (bf & DBOOL_PFA_BEFORE) != 0,
                pfa_allin: (bf & DBOOL_PFA_ALLIN) != 0,
                unopened: (bf & DBOOL_UNOPENED) != 0,
                had_raise_on_street: (bf & DBOOL_HAD_RAISE_ON_STREET) != 0,
                is_last_for_hero_on_street: (bf & DBOOL_IS_LAST_FOR_HERO) != 0,
                is_last_nonfold_on_street: (bf & DBOOL_IS_LAST_NONFOLD) != 0,
                is_ip_all: (bf & DBOOL_IS_IP_ALL) != 0,
                is_oop_all: (bf & DBOOL_IS_OOP_ALL) != 0,
                is_ip_vpiped: (bf & DBOOL_IS_IP_VPIPED) != 0,
                is_oop_vpiped: (bf & DBOOL_IS_OOP_VPIPED) != 0,
                strict_allin: (bf & DBOOL_STRICT_ALLIN) != 0,
                h2n_allin: (bf & DBOOL_H2N_ALLIN) != 0,
                eff_allin: (bf & DBOOL_EFF_ALLIN) != 0,
                full_raise: (bf & DBOOL_FULL_RAISE) != 0,
                incomplete_allin: (bf & DBOOL_INCOMPLETE_ALLIN) != 0,
                raise_avail: (bf & DBOOL_RAISE_AVAIL) != 0,
                nai_raise_avail: (bf & DBOOL_NAI_RAISE_AVAIL) != 0,
                full_raise_avail: (bf & DBOOL_FULL_RAISE_AVAIL) != 0,
                call_is_allin: (bf & DBOOL_CALL_IS_ALLIN) != 0,
                call_is_h2n_allin: (bf & DBOOL_CALL_IS_H2N_ALLIN) != 0,
                facing_allin: (bf & DBOOL_FACING_ALLIN) != 0,
                facing_h2n_allin: (bf & DBOOL_FACING_H2N_ALLIN) != 0,
                facing_short_allin: (bf & DBOOL_FACING_SHORT_ALLIN) != 0,
                hero_prev_flags: dl.hero_prev_flags,
                street_nonfold_tok_end: dh.tok_nf,
                street_tok_end: dl.street_tok_end as usize,
                all_tok_end: {
                    let l0 = self.meta.st_tok_lens[0] as usize;
                    let l1 = self.meta.st_tok_lens[1] as usize;
                    let l2 = self.meta.st_tok_lens[2] as usize;
                    let prefix = match st_i {
                        0 => 0,
                        1 => l0,
                        2 => l0 + l1,
                        _ => l0 + l1 + l2,
                    };
                    prefix + dl.street_tok_end as usize
                },
                time_ms: 0,
                own_stack_before: dn.own_stack_before,
                eff_stack_at_decision: dn.eff_stack_at_decision,
                eff_stack_vpiped: dn.eff_stack_vpiped,
                pairwise_eff_stack: dn.pairwise_eff_stack,
                own_total_street: dn.own_total_street,
                eff_total_street: dn.eff_total_street,
                eff_total_street_vpiped: dn.eff_total_street_vpiped,
                remaining_after: dn.remaining_after,
                pot_before: dn.pot_before,
                street_initial_pot: dn.street_initial_pot,
                to_call: dn.to_call,
                amount: dn.amount,
                effective_amount: dn.effective_amount,
                total_street_bet: dn.total_street_bet,
                effective_total_street_bet: dn.effective_total_street_bet,
                facing_bet_before: dn.facing_bet_before,
                prev_bet_increment: dn.prev_bet_increment,
                aggr_bet_eff: dn.aggr_bet_eff,
                aggr_pot_before: dn.aggr_pot_before,
                facing_aggr_bet_eff: dn.facing_aggr_bet_eff,
                facing_aggr_pot_before: dn.facing_aggr_pot_before,
                facing_aggr_prev_bet: dn.facing_aggr_prev_bet,
                facing_aggr_total_bet: dn.facing_aggr_total_bet,
                facing_aggr_to_call: dn.facing_aggr_to_call,
                facing_aggr_eff_new_bet: dn.facing_aggr_eff_new_bet,
                facing_aggr_is_raise: (bf & DBOOL_FACING_AGGR_IS_RAISE) != 0,
                actor_net_invested_before: dn.actor_net_invested_before,
                ev_from_node_units: ev_node,
                net_from_node_units: net_node,
                size_to_pot_bp_cached: sz_cached,
            }
        } else {
            DecisionCtx {
                event_idx: 0,
                street: Street::from_u8(st_u8),
                action: act,
                ev_flags: if (bf & DBOOL_REL_POS_MIDDLE) != 0 {
                    ev_flags::REL_POS_MIDDLE
                } else {
                    0
                },
                nth: dl.nth,
                n_bets: dl.n_bets,
                n_callers: dl.n_callers,
                n_checked: dl.n_checked,
                n_short: dl.n_short,
                n_limpers: dl.n_limpers,
                n_street: dl.n_street,
                n_street_active: dl.n_street_active,
                n_active_with_chips: dl.n_active_with_chips,
                n_left: dl.n_left,
                hero_pf_raise_level: dl.hero_pf_raise_level,
                aggr_pos: dl.aggr_and_opp_pos & 0x0F,
                hu_opp_pos: dl.aggr_and_opp_pos >> 4,
                aggr_allin: (bf & DBOOL_AGGR_ALLIN) != 0,
                aggr_is_pfa: (bf & DBOOL_AGGR_IS_PFA) != 0,
                pfa_in: (bf & DBOOL_PFA_IN) != 0,
                pfa_before: (bf & DBOOL_PFA_BEFORE) != 0,
                pfa_allin: (bf & DBOOL_PFA_ALLIN) != 0,
                unopened: (bf & DBOOL_UNOPENED) != 0,
                had_raise_on_street: (bf & DBOOL_HAD_RAISE_ON_STREET) != 0,
                is_last_for_hero_on_street: (bf & DBOOL_IS_LAST_FOR_HERO) != 0,
                is_last_nonfold_on_street: (bf & DBOOL_IS_LAST_NONFOLD) != 0,
                is_ip_all: (bf & DBOOL_IS_IP_ALL) != 0,
                is_oop_all: (bf & DBOOL_IS_OOP_ALL) != 0,
                is_ip_vpiped: (bf & DBOOL_IS_IP_VPIPED) != 0,
                is_oop_vpiped: (bf & DBOOL_IS_OOP_VPIPED) != 0,
                strict_allin: (bf & DBOOL_STRICT_ALLIN) != 0,
                h2n_allin: (bf & DBOOL_H2N_ALLIN) != 0,
                eff_allin: (bf & DBOOL_EFF_ALLIN) != 0,
                full_raise: (bf & DBOOL_FULL_RAISE) != 0,
                incomplete_allin: (bf & DBOOL_INCOMPLETE_ALLIN) != 0,
                raise_avail: (bf & DBOOL_RAISE_AVAIL) != 0,
                nai_raise_avail: (bf & DBOOL_NAI_RAISE_AVAIL) != 0,
                full_raise_avail: (bf & DBOOL_FULL_RAISE_AVAIL) != 0,
                call_is_allin: (bf & DBOOL_CALL_IS_ALLIN) != 0,
                call_is_h2n_allin: (bf & DBOOL_CALL_IS_H2N_ALLIN) != 0,
                facing_allin: (bf & DBOOL_FACING_ALLIN) != 0,
                facing_h2n_allin: (bf & DBOOL_FACING_H2N_ALLIN) != 0,
                facing_short_allin: (bf & DBOOL_FACING_SHORT_ALLIN) != 0,
                hero_prev_flags: dl.hero_prev_flags,
                street_nonfold_tok_end: dh.tok_nf,
                street_tok_end: dl.street_tok_end as usize,
                all_tok_end: {
                    let l0 = self.meta.st_tok_lens[0] as usize;
                    let l1 = self.meta.st_tok_lens[1] as usize;
                    let l2 = self.meta.st_tok_lens[2] as usize;
                    let prefix = match st_i {
                        0 => 0,
                        1 => l0,
                        2 => l0 + l1,
                        _ => l0 + l1 + l2,
                    };
                    prefix + dl.street_tok_end as usize
                },
                time_ms: 0,
                own_stack_before: 0,
                eff_stack_at_decision: 0,
                eff_stack_vpiped: 0,
                pairwise_eff_stack: 0,
                own_total_street: 0,
                eff_total_street: 0,
                eff_total_street_vpiped: 0,
                remaining_after: 0,
                pot_before: 0,
                street_initial_pot: 0,
                to_call: if dh.facing_bet() { 1 } else { 0 },
                amount: 0,
                effective_amount: 0,
                total_street_bet: 0,
                effective_total_street_bet: 0,
                facing_bet_before: 0,
                prev_bet_increment: 0,
                aggr_bet_eff: 0,
                aggr_pot_before: 0,
                facing_aggr_bet_eff: 0,
                facing_aggr_pot_before: 0,
                facing_aggr_prev_bet: 0,
                facing_aggr_total_bet: 0,
                facing_aggr_to_call: 0,
                facing_aggr_eff_new_bet: 0,
                facing_aggr_is_raise: (bf & DBOOL_FACING_AGGR_IS_RAISE) != 0,
                actor_net_invested_before: 0,
                ev_from_node_units: ev_node,
                net_from_node_units: net_node,
                size_to_pot_bp_cached: sz_cached,
            }
        }
    }

    #[inline]
    fn eval_hand_per_stat_filter(&mut self, pf: &CompiledFilter, bb: f64) -> bool {
        let player = if let Some(r) = self.explicit_rec {
            r
        } else {
            self.synth_storage
                .get_or_insert_with(|| SegmentDecisionsSidecar::make_filter_player_rec(self.seat, self.fin, self.hand))
        };
        if !pf.matches_hand(self.hand, player) {
            return false;
        }
        if !pf.has_any_stack_filter {
            return true;
        }
        let (f_own, f_eff, f_vpip, f_pw) = if self.d_start < self.d_end {
            if let Some(dn0) = self.decs_num.and_then(|s| s.get(self.d_start)) {
                (
                    dn0.own_stack_before,
                    dn0.eff_stack_at_decision,
                    dn0.eff_stack_vpiped,
                    dn0.pairwise_eff_stack,
                )
            } else {
                (
                    self.fin.starting_stack,
                    self.fin.starting_stack,
                    self.fin.starting_stack,
                    self.fin.starting_stack,
                )
            }
        } else {
            (
                self.fin.starting_stack,
                self.fin.starting_stack,
                self.fin.starting_stack,
                self.fin.starting_stack,
            )
        };
        pf.matches_hand_level_stacks(
            f_own as f64 / bb,
            f_eff as f64 / bb,
            f_vpip as f64 / bb,
            f_pw as f64 / bb,
            self.fin.starting_stack as f64 / bb,
            self.starting_eff as f64 / bb,
        )
    }

    #[inline]
    fn eval_hand_pred(
        &mut self,
        pred: &CompiledPred,
        state: &mut EvalState,
        fired_epoch: u32,
    ) -> bool {
        self.ensure_hand_meta();
        self.ensure_seat_scratch();
        if self.batch.uses_hero_street_line {
            self.ensure_seat_hero_lines();
        }
        if pred.uses_lines {
            self.ensure_hand_tokens();
        }
        let player = if let Some(r) = self.explicit_rec {
            r
        } else {
            self.synth_storage
                .get_or_insert_with(|| SegmentDecisionsSidecar::make_filter_player_rec(self.seat, self.fin, self.hand))
        };
        let view = EvalView {
            hand: self.hand,
            player,
            scratch: self.scratch,
            dec: None,
            allin_mode: self.global_filter.allin_mode,
        };
        pred.eval_with_cache(
            &view,
            self.batch.cached_lines.as_slice(),
            &mut state.line_cache,
            fired_epoch,
        )
    }

    #[inline]
    fn read_hand_field(&mut self, field: NumericField) -> f64 {
        self.ensure_hand_meta();
        self.ensure_seat_scratch();
        let player = if let Some(r) = self.explicit_rec {
            r
        } else {
            self.synth_storage
                .get_or_insert_with(|| SegmentDecisionsSidecar::make_filter_player_rec(self.seat, self.fin, self.hand))
        };
        let view = EvalView {
            hand: self.hand,
            player,
            scratch: self.scratch,
            dec: None,
            allin_mode: self.global_filter.allin_mode,
        };
        view.read_field(field)
    }

    #[inline]
    fn eval_prior_line(&mut self, line_id: u16, state: &mut EvalState, fired_epoch: u32) -> bool {
        self.ensure_hand_tokens();
        eval_cached_prior_line(
            line_id,
            self.batch.cached_lines.as_slice(),
            &mut state.line_cache,
            fired_epoch,
            self.scratch,
            self.seat.seat_idx,
            self.global_filter.allin_mode,
        )
    }

    #[inline]
    fn eval_curr_line(
        &mut self,
        line_id: u16,
        st_u8: u8,
        street_tok_end: usize,
        state: &mut EvalState,
        dec_epoch: u32,
    ) -> bool {
        self.ensure_hand_tokens();
        eval_cached_curr_line_by_end(
            line_id,
            self.batch.cached_curr_lines.as_slice(),
            &mut state.curr_line_cache,
            dec_epoch,
            st_u8,
            street_tok_end,
            self.scratch,
            self.seat.seat_idx,
            self.global_filter.allin_mode,
        )
    }

    #[inline]
    fn eval_dec_per_stat_filter(
        &mut self,
        pf: &CompiledFilter,
        dn_opt: Option<&HotDecNumRec>,
        bb: f64,
    ) -> bool {
        let player = if let Some(r) = self.explicit_rec {
            r
        } else {
            self.synth_storage
                .get_or_insert_with(|| SegmentDecisionsSidecar::make_filter_player_rec(self.seat, self.fin, self.hand))
        };
        if !pf.matches_hand(self.hand, player) {
            return false;
        }
        if !pf.has_decision_stack_filter() {
            return true;
        }
        let (own_s, eff_s, vpip_s, pw_s) = if let Some(dn) = dn_opt {
            (
                dn.own_stack_before,
                dn.eff_stack_at_decision,
                dn.eff_stack_vpiped,
                dn.pairwise_eff_stack,
            )
        } else {
            (0, 0, 0, 0)
        };
        pf.matches_decision_stacks(
            own_s as f64 / bb,
            eff_s as f64 / bb,
            vpip_s as f64 / bb,
            pw_s as f64 / bb,
            self.fin.starting_stack as f64 / bb,
            self.starting_eff as f64 / bb,
        )
    }

    #[inline]
    #[allow(clippy::too_many_arguments)]
    fn eval_dec_band_expr(
        &mut self,
        di: usize,
        dh: &HotDecRec,
        dl: &HotDecLineRec,
        dn_opt: Option<&HotDecNumRec>,
        dec_slot: &mut Option<DecisionCtx>,
        field: NumericField,
        divisor: Option<NumericField>,
        sup_num: bool,
        sup_lines: bool,
    ) -> f64 {
        let st_u8 = dh.street_u8();
        if sup_num {
            if let Some(dn) = dn_opt {
                return dn.eval_band_expr(
                    field,
                    divisor,
                    self.hand,
                    self.fin.starting_stack,
                    self.starting_eff,
                    st_u8,
                );
            }
        }
        if sup_lines {
            let ev_units = if field == NumericField::EvFromNodeBb
                || divisor == Some(NumericField::EvFromNodeBb)
            {
                self.node_ev_units(di, dn_opt).0
            } else {
                0
            };
            return dl.eval_band_expr_lean(
                field,
                divisor,
                self.hand,
                self.fin,
                self.starting_eff,
                self.meta,
                st_u8,
                ev_units,
                self.bet_sizes,
            );
        }
        self.ensure_hand_meta();
        self.ensure_seat_scratch();
        if dec_slot.is_none() {
            *dec_slot = Some(self.build_dec_ctx(di, dh, dl, dn_opt));
        }
        let player = if let Some(r) = self.explicit_rec {
            r
        } else {
            self.synth_storage
                .get_or_insert_with(|| SegmentDecisionsSidecar::make_filter_player_rec(self.seat, self.fin, self.hand))
        };
        let view = EvalView {
            hand: self.hand,
            player,
            scratch: self.scratch,
            dec: dec_slot.as_ref(),
            allin_mode: self.global_filter.allin_mode,
        };
        NumericBand::eval_expr(field, divisor, &view)
    }

    #[inline]
    #[allow(clippy::too_many_arguments)]
    fn eval_dec_field(
        &mut self,
        di: usize,
        dh: &HotDecRec,
        dl: &HotDecLineRec,
        dn_opt: Option<&HotDecNumRec>,
        dec_slot: &mut Option<DecisionCtx>,
        field: NumericField,
    ) -> f64 {
        let st_u8 = dh.street_u8();
        if let Some(dn) = dn_opt {
            if field_supported_by_dec_num_sidecar(field) {
                return dn.read_field(
                    field,
                    self.hand,
                    self.fin.starting_stack,
                    self.starting_eff,
                    st_u8,
                );
            }
        }
        if field_supported_by_reconstruct_lines(field) {
            let ev_units = if field == NumericField::EvFromNodeBb {
                self.node_ev_units(di, dn_opt).0
            } else {
                0
            };
            return dl.read_field_lean(
                field,
                self.hand,
                self.fin,
                self.starting_eff,
                self.meta,
                st_u8,
                ev_units,
                self.bet_sizes,
            );
        }
        self.ensure_hand_meta();
        self.ensure_seat_scratch();
        if dec_slot.is_none() {
            *dec_slot = Some(self.build_dec_ctx(di, dh, dl, dn_opt));
        }
        let player = if let Some(r) = self.explicit_rec {
            r
        } else {
            self.synth_storage
                .get_or_insert_with(|| SegmentDecisionsSidecar::make_filter_player_rec(self.seat, self.fin, self.hand))
        };
        let view = EvalView {
            hand: self.hand,
            player,
            scratch: self.scratch,
            dec: dec_slot.as_ref(),
            allin_mode: self.global_filter.allin_mode,
        };
        view.read_field(field)
    }

    #[inline]
    #[allow(clippy::too_many_arguments)]
    fn matches_dec_band(
        &mut self,
        di: usize,
        dh: &HotDecRec,
        dl: &HotDecLineRec,
        dn_opt: Option<&HotDecNumRec>,
        dec_slot: &mut Option<DecisionCtx>,
        band: NumericBand,
    ) -> bool {
        let sup_num = field_supported_by_dec_num_sidecar(band.field)
            && band
                .divisor
                .map_or(true, field_supported_by_dec_num_sidecar);
        let sup_lines = field_supported_by_reconstruct_lines(band.field)
            && band
                .divisor
                .map_or(true, field_supported_by_reconstruct_lines);
        let v = self.eval_dec_band_expr(
            di, dh, dl, dn_opt, dec_slot, band.field, band.divisor, sup_num, sup_lines,
        );
        v >= f64::from_bits(band.low_bits) && v <= f64::from_bits(band.high_bits)
    }

    #[inline]
    #[allow(clippy::too_many_arguments)]
    fn matches_dec_fast_cmp(
        &mut self,
        di: usize,
        dh: &HotDecRec,
        dl: &HotDecLineRec,
        dn_opt: Option<&HotDecNumRec>,
        dec_slot: &mut Option<DecisionCtx>,
        fc: FastMulCmp,
    ) -> bool {
        let lv = self.eval_dec_field(di, dh, dl, dn_opt, dec_slot, fc.lhs);
        let rv = self.eval_dec_field(di, dh, dl, dn_opt, dec_slot, fc.rhs);
        if lv.is_nan() || rv.is_nan() {
            return false;
        }
        let factor = f64::from_bits(fc.factor_bits);
        if fc.strict_gt {
            lv > factor * rv
        } else {
            lv >= factor * rv
        }
    }

    #[inline]
    #[allow(clippy::too_many_arguments)]
    fn eval_dec_pred(
        &mut self,
        di: usize,
        dh: &HotDecRec,
        dl: &HotDecLineRec,
        dn_opt: Option<&HotDecNumRec>,
        dec_slot: &mut Option<DecisionCtx>,
        pred: &CompiledPred,
        state: &mut EvalState,
        fired_epoch: u32,
    ) -> bool {
        self.ensure_hand_meta();
        self.ensure_seat_scratch();
        if self.batch.uses_hero_street_line {
            self.ensure_seat_hero_lines();
        }
        if pred.uses_lines {
            self.ensure_hand_tokens();
        }
        if dec_slot.is_none() {
            *dec_slot = Some(self.build_dec_ctx(di, dh, dl, dn_opt));
        }
        let player = if let Some(r) = self.explicit_rec {
            r
        } else {
            self.synth_storage
                .get_or_insert_with(|| SegmentDecisionsSidecar::make_filter_player_rec(self.seat, self.fin, self.hand))
        };
        let view = EvalView {
            hand: self.hand,
            player,
            scratch: self.scratch,
            dec: dec_slot.as_ref(),
            allin_mode: self.global_filter.allin_mode,
        };
        pred.eval_with_cache(
            &view,
            self.batch.cached_lines.as_slice(),
            &mut state.line_cache,
            fired_epoch,
        )
    }
}

/// Zero-copy lazy Tier 3 / Tier 5 evaluator directly over `decisions_hot` + `decisions_lines` + `decisions_ev`
/// (+ optional `decisions_num`).
///
/// Key breakthroughs vs eager `hydrate_seat_and_eval_reconstruct`:
/// - **Zero `Vec<DecisionCtx>` allocation/writes**: dispatches directly on `HotDecRec::dec_tags`, `HotDecLineRec`,
///   and `HotDecNumRec`, lazily constructing at most one stack `DecisionCtx` only when an unindexed bytecode
///   predicate or non-direct numeric field actually fires.
/// - **Zero `compute_hand_tags` / `compute_dec_tags` recomputation**: reads precomputed tags directly.
/// - **Lazy `HandLineMeta`, lazy `CompactLineToken` unpacking** (ONLY when a decision reaches a `LineMatch`
///   or bytecode pred with `uses_lines == true`), lazy `hero_street_actions`, lazy `st_ev` / `node_ev`,
///   and lazy `PlayerHandRec` synthesis!
#[inline]
#[allow(clippy::too_many_arguments)]
fn eval_seat_reconstruct_fast<A: StatAccSink>(
    batch: &CompiledBatch,
    hand: &HandRec,
    explicit_rec: Option<&PlayerHandRec>,
    seat: &SeatHotRec,
    fin: &SeatFinRec,
    meta: &HandLineMeta,
    hand_num: Option<&HandNumMeta>,
    seat_ev: Option<&SeatEvRec>,
    seat_num: Option<&SeatNumRec>,
    decs_hot: &[HotDecRec],
    decs_lines: &[HotDecLineRec],
    decs_ev: Option<&[HotDecEvRec]>,
    decs_num: Option<&[HotDecNumRec]>,
    line_tokens: &[CompactLineToken],
    bet_sizes: &[f64],
    line_mask: u8,
    max_st: u8,
    global_filter: &CompiledFilter,
    h_state: &mut HandHydrationState,
    scratch: &mut HandScratch,
    state: &mut EvalState,
    accs: &mut [A],
    use_group_opps: bool,
) {
    let d_start = (seat.dec_start as usize).min(decs_hot.len());
    let d_end = d_start
        .saturating_add(seat.dec_count as usize)
        .min(decs_hot.len())
        .min(decs_lines.len());

    let has_dec_to_eval = batch.has_any_dec_stat
        && d_start < d_end
        && (global_filter.has_decision_stack_filter()
            || batch.any_per_stat_dec_stack_filter
            || (batch.needs_replay
                && hand.board_lens[0] >= batch.replay_min_board_len
                && (seat.preflop_flags & batch.replay_req_pf_flags) == batch.replay_req_pf_flags
                && (batch.replay_pos_mask == u16::MAX
                    || (batch.replay_pos_mask & (1u16 << (decs_hot[d_start].hero_pos & 15)))
                        != 0)));

    if batch.hand_hot.is_empty() && !has_dec_to_eval {
        return;
    }

    let fired_epoch = state.next_hand_epoch();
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
    let (net_cur, ev_cur, won_any, went_sd, won_sd, lost_sd) = if A::NEEDS_EXTENDED {
        (
            (fin.net_units as f64) * (1.0 / UNIT_SCALE as f64),
            (fin.ev_net_units as f64) * (1.0 / UNIT_SCALE as f64),
            u64::from((seat.preflop_flags & pf_flags::WON_ANY_POT) != 0),
            u64::from((seat.preflop_flags & pf_flags::WENT_TO_SD) != 0),
            u64::from((seat.preflop_flags & pf_flags::WON_AT_SD) != 0),
            u64::from((seat.preflop_flags & pf_flags::LOST_AT_SD) != 0),
        )
    } else {
        (0.0, 0.0, 0, 0, 0, 0)
    };
    let starting_eff = seat_ev
        .map(|se| se.starting_eff_stack)
        .or_else(|| seat_num.map(|sn| sn.starting_eff_stack))
        .unwrap_or(0);

    let mut lazy = SeatLazy {
        batch,
        hand,
        explicit_rec,
        synth_storage: None,
        seat,
        fin,
        meta,
        hand_num,
        seat_ev,
        seat_num,
        decs_hot,
        decs_ev,
        decs_num,
        line_tokens,
        bet_sizes,
        line_mask,
        max_st,
        d_start,
        d_end,
        starting_eff,
        inv_bb,
        global_filter,
        h_state,
        scratch,
        seat_scratch_hydrated: false,
        seat_hero_lines_hydrated: false,
        st_ev_cached: None,
    };

    // 1. Hand-scope stats (direct on `seat.hand_tags` when exact; lazy EvalView only on bytecode/filter/mean)
    if !batch.hand_hot.is_empty() {
        let stack_ok = !global_filter.has_any_stack_filter || {
            let (f_own, f_eff, f_vpip, f_pw) = if d_start < d_end {
                if let Some(dn0) = decs_num.and_then(|s| s.get(d_start)) {
                    (
                        dn0.own_stack_before,
                        dn0.eff_stack_at_decision,
                        dn0.eff_stack_vpiped,
                        dn0.pairwise_eff_stack,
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
            let htags = seat.hand_tags;
            for &hh in &batch.hand_hot {
                if (htags & hh.req_opp_tags) != hh.req_opp_tags {
                    continue;
                }
                let slot = hh.slot;
                if (hh.flags & (1 << 2)) != 0 {
                    if let Some(pf) = &batch.stats[slot].per_stat_filter {
                        if !lazy.eval_hand_per_stat_filter(pf, bb) {
                            continue;
                        }
                    }
                }
                if (hh.flags & (1 << 0)) == 0
                    && !lazy.eval_hand_pred(&batch.stats[slot].opp, state, fired_epoch)
                {
                    continue;
                }
                accs[slot].add_opps(1);
                let matched = if (hh.flags & (1 << 3)) != 0 {
                    let v = if (hh.flags & (1 << 4)) != 0 {
                        (fin.net_units as f64) / bb
                    } else if (hh.flags & (1 << 5)) != 0 {
                        (fin.ev_net_units as f64) / bb
                    } else if let StatValueMode::Mean { field, .. } = batch.stats[slot].def.value_mode
                    {
                        lazy.read_hand_field(field)
                    } else {
                        0.0
                    };
                    accs[slot].add_value(v);
                    true
                } else if (hh.flags & (1 << 1)) != 0 {
                    (htags & hh.req_act_tags) == hh.req_act_tags
                } else {
                    lazy.eval_hand_pred(&batch.stats[slot].act, state, fired_epoch)
                };
                if matched {
                    let st_ev = lazy.get_st_ev::<A>();
                    accs[slot].record_action(
                        net_bb, ev_net_bb, ev_net_bb, net_bb, &st_ev, net_cur, ev_cur, won_any,
                        went_sd, won_sd, lost_sd,
                    );
                }
            }
        }
    }

    if !has_dec_to_eval {
        return;
    }

    // 2. Decision-scope stats via 3D [street][facing][hero_pos] + FieldBandIndex + MulCmpIndex + OppGroup!
    let opp_mark = fired_epoch.wrapping_mul(2);
    let act_mark = opp_mark | 1;
    let members_arena = batch.group_members_arena.as_slice();
    let allin_mode = global_filter.allin_mode;
    let has_dec_stack_filter = global_filter.has_decision_stack_filter();

    for di in d_start..d_end {
        let dh = &decs_hot[di];
        let st_u8 = dh.street_u8();
        if st_u8 > max_st {
            break;
        }
        let bucket = &batch.street_pos_hot[st_u8 as usize][usize::from(dh.facing_bet())]
            [(dh.hero_pos & 15) as usize];
        if bucket.is_empty {
            continue;
        }
        let dn_opt = decs_num.and_then(|s| s.get(di));
        if has_dec_stack_filter {
            let (own_s, eff_s, vpip_s, pw_s) = if let Some(dn) = dn_opt {
                (
                    dn.own_stack_before,
                    dn.eff_stack_at_decision,
                    dn.eff_stack_vpiped,
                    dn.pairwise_eff_stack,
                )
            } else {
                (0, 0, 0, 0)
            };
            if !global_filter.matches_decision_stacks(
                own_s as f64 / bb,
                eff_s as f64 / bb,
                vpip_s as f64 / bb,
                pw_s as f64 / bb,
                fin.starting_stack as f64 / bb,
                starting_eff as f64 / bb,
            ) {
                continue;
            }
        }

        let dec_epoch = state.next_dec_epoch();
        let dec_tags = dh.dec_tags(allin_mode);
        let tok_nf = dh.tok_nf;
        let act = dh.action();
        let act_bit = ActionMask::from_action(act).0;
        let act_idx = action_to_idx(act);
        let single_dec = dh.single_dec_on_street();
        let dl = &decs_lines[di];
        let mut dec_slot: Option<DecisionCtx> = None;
        let mut node_ev_cached: Option<(f64, f64)> = None;

        let mut eval_gf = |groups: &[OppGroup],
                           fallback: &[HotDecisionSlot],
                           skip_lines: bool,
                           skip_fast_cmp: bool,
                           lazy: &mut SeatLazy<'_>,
                           dec_slot: &mut Option<DecisionCtx>,
                           node_ev_cached: &mut Option<(f64, f64)>,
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
                if !skip_lines {
                    if g.req_line_id != u16::MAX
                        && !lazy.eval_prior_line(g.req_line_id, state, fired_epoch)
                    {
                        continue;
                    }
                    if g.req_curr_line_id != u16::MAX
                        && !lazy.eval_curr_line(
                            g.req_curr_line_id,
                            st_u8,
                            dl.street_tok_end as usize,
                            state,
                            dec_epoch,
                        )
                    {
                        continue;
                    }
                }
                if !skip_fast_cmp {
                    if let Some(fc) = g.fast_cmp {
                        if !lazy.matches_dec_fast_cmp(di, dh, dl, dn_opt, dec_slot, fc) {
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
                            if !lazy.matches_dec_band(di, dh, dl, dn_opt, dec_slot, ab) {
                                continue;
                            }
                        }
                        if !m.exact_act
                            && !lazy.eval_dec_pred(
                                di,
                                dh,
                                dl,
                                dn_opt,
                                dec_slot,
                                &batch.stats[m.slot].act,
                                state,
                                fired_epoch,
                            )
                        {
                            continue;
                        }
                        if !fast_single {
                            state.group_fired_act[gid] |= 1u32 << k;
                        }
                        let st_ev = lazy.get_st_ev::<A>();
                        let (ev_node_bb, net_node_bb) = if A::NEEDS_EV {
                            *node_ev_cached.get_or_insert_with(|| {
                                let (ev_u, net_u) = lazy.node_ev_units(di, dn_opt);
                                ((ev_u as f64) * inv_bb, (net_u as f64) * inv_bb)
                            })
                        } else {
                            (0.0, 0.0)
                        };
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
                if !skip_lines {
                    if h.req_line_id != u16::MAX
                        && !lazy.eval_prior_line(h.req_line_id, state, fired_epoch)
                    {
                        continue;
                    }
                    if h.req_curr_line_id != u16::MAX
                        && !lazy.eval_curr_line(
                            h.req_curr_line_id,
                            st_u8,
                            dl.street_tok_end as usize,
                            state,
                            dec_epoch,
                        )
                    {
                        continue;
                    }
                }
                if !skip_fast_cmp {
                    if let Some(fc) = h.fast_cmp {
                        if !lazy.matches_dec_fast_cmp(di, dh, dl, dn_opt, dec_slot, fc) {
                            continue;
                        }
                    }
                }
                if (h.flags & HOT_HAS_FILTER) != 0 {
                    if let Some(pf) = &batch.stats[slot].per_stat_filter {
                        if !lazy.eval_dec_per_stat_filter(pf, dn_opt, bb) {
                            continue;
                        }
                    }
                }
                if (h.flags & HOT_EXACT_OPP) == 0
                    && !lazy.eval_dec_pred(
                        di,
                        dh,
                        dl,
                        dn_opt,
                        dec_slot,
                        &batch.stats[slot].opp,
                        state,
                        fired_epoch,
                    )
                {
                    continue;
                }
                let already_opp = !is_every && state.fired[slot] == opp_mark;
                if !already_opp {
                    accs[slot].add_opps(1);
                    if !is_every {
                        state.fired[slot] = opp_mark;
                    }
                }
                let matched_action = if (h.flags & HOT_IS_MEAN) != 0 {
                    if !already_opp {
                        if let StatValueMode::Mean { field, .. } = batch.stats[slot].def.value_mode
                        {
                            let v = lazy.eval_dec_field(di, dh, dl, dn_opt, dec_slot, field);
                            accs[slot].add_value(v);
                        }
                    }
                    true
                } else if h.req_act_mask != 0 && (h.req_act_mask & act_bit) == 0 {
                    false
                } else if (dec_tags & h.req_act_tags) != h.req_act_tags {
                    false
                } else if let Some(ab) = h.act_band {
                    if !lazy.matches_dec_band(di, dh, dl, dn_opt, dec_slot, ab) {
                        false
                    } else if (h.flags & HOT_EXACT_ACT) != 0 {
                        true
                    } else {
                        lazy.eval_dec_pred(
                            di,
                            dh,
                            dl,
                            dn_opt,
                            dec_slot,
                            &batch.stats[slot].act,
                            state,
                            fired_epoch,
                        )
                    }
                } else if (h.flags & HOT_EXACT_ACT) != 0 {
                    true
                } else {
                    lazy.eval_dec_pred(
                        di,
                        dh,
                        dl,
                        dn_opt,
                        dec_slot,
                        &batch.stats[slot].act,
                        state,
                        fired_epoch,
                    )
                };
                if matched_action {
                    if !is_every {
                        state.fired[slot] = act_mark;
                    }
                    let st_ev = lazy.get_st_ev::<A>();
                    let (ev_node_bb, net_node_bb) = if A::NEEDS_EV {
                        *node_ev_cached.get_or_insert_with(|| {
                            let (ev_u, net_u) = lazy.node_ev_units(di, dn_opt);
                            ((ev_u as f64) * inv_bb, (net_u as f64) * inv_bb)
                        })
                    } else {
                        (0.0, 0.0)
                    };
                    accs[slot].record_action(
                        net_bb, ev_net_bb, ev_node_bb, net_node_bb, &st_ev, net_cur, ev_cur,
                        won_any, went_sd, won_sd, lost_sd,
                    );
                }
            }
        };

        // 2a. O(log B + K) FieldBandIndex dispatch with common_req_dec_tags guard & direct field reads!
        for fi in &bucket.field_indices {
            if (dec_tags & fi.common_req_dec_tags) != fi.common_req_dec_tags {
                continue;
            }
            let val = lazy.eval_dec_band_expr(
                di,
                dh,
                dl,
                dn_opt,
                &mut dec_slot,
                fi.field,
                fi.divisor,
                fi.supported_by_dec_num,
                fi.supported_by_dec_lines,
            );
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
                    eval_gf(
                        &b.groups,
                        &b.fallback,
                        false,
                        false,
                        &mut lazy,
                        &mut dec_slot,
                        &mut node_ev_cached,
                        state,
                    );
                }
            }
        }

        // 2b. Monotone MulCmpIndex dispatch with common_req_dec_tags guard & direct field reads!
        for mi in &bucket.mul_cmp_indices {
            if (dec_tags & mi.common_req_dec_tags) != mi.common_req_dec_tags {
                continue;
            }
            let (lv, rv) = if mi.supported_by_dec_num && dn_opt.is_some() {
                let dn = dn_opt.unwrap();
                (
                    dn.read_field(mi.lhs, hand, fin.starting_stack, starting_eff, st_u8),
                    dn.read_field(mi.rhs, hand, fin.starting_stack, starting_eff, st_u8),
                )
            } else if mi.supported_by_dec_lines {
                let ev_units = if mi.lhs == NumericField::EvFromNodeBb
                    || mi.rhs == NumericField::EvFromNodeBb
                {
                    lazy.node_ev_units(di, dn_opt).0
                } else {
                    0
                };
                (
                    dl.read_field_lean(
                        mi.lhs, hand, fin, starting_eff, meta, st_u8, ev_units, bet_sizes,
                    ),
                    dl.read_field_lean(
                        mi.rhs, hand, fin, starting_eff, meta, st_u8, ev_units, bet_sizes,
                    ),
                )
            } else {
                (
                    lazy.eval_dec_field(di, dh, dl, dn_opt, &mut dec_slot, mi.lhs),
                    lazy.eval_dec_field(di, dh, dl, dn_opt, &mut dec_slot, mi.rhs),
                )
            };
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
                eval_gf(
                    &e.groups,
                    &e.fallback,
                    false,
                    true,
                    &mut lazy,
                    &mut dec_slot,
                    &mut node_ev_cached,
                    state,
                );
            }
        }

        // 2c. Unbanded stats grouped by `(req_line_id, req_curr_line_id)` with common_req_dec_tags + tok_nf pre-check!
        for sg in &bucket.unbanded_lines {
            if (dec_tags & sg.common_req_dec_tags) != sg.common_req_dec_tags
                || tok_nf < sg.min_nonfold_toks
                || tok_nf > sg.max_nonfold_toks
            {
                continue;
            }
            if sg.req_line_id != u16::MAX
                && !lazy.eval_prior_line(sg.req_line_id, state, fired_epoch)
            {
                continue;
            }
            if sg.req_curr_line_id != u16::MAX
                && !lazy.eval_curr_line(
                    sg.req_curr_line_id,
                    st_u8,
                    dl.street_tok_end as usize,
                    state,
                    dec_epoch,
                )
            {
                continue;
            }
            eval_gf(
                &sg.groups,
                &sg.fallback,
                true,
                true,
                &mut lazy,
                &mut dec_slot,
                &mut node_ev_cached,
                state,
            );
        }
    }
}

#[inline]
fn open_sidecar_for_mode<A: StatAccSink>(
    seg: &SegmentReader,
    mode: SidecarExecMode,
    any_stack_filter: bool,
) -> Option<SegmentDecisionsSidecar> {
    if mode == SidecarExecMode::FullReplay {
        return None;
    }
    let need_num = matches!(
        mode,
        SidecarExecMode::HotDecisionsPlusNumeric | SidecarExecMode::ReconstructFromLinesPlusNum
    );
    let need_lines = mode.is_reconstruct();
    let need_ev = !need_num
        && (need_lines
            || A::NEEDS_EXTENDED
            || any_stack_filter
            || (A::NEEDS_EV && mode != SidecarExecMode::HandTagsOnly));
    SegmentDecisionsSidecar::open(seg, need_ev, need_lines, need_num)
}

/// Open a segment's sidecar once (including tombstone safety check) so callers in `vm.rs`
/// can fan out sub-segment hand/record chunks across Rayon workers without reopening mmaps.
#[inline]
pub(crate) fn open_sidecar_for_segment<A: StatAccSink>(
    seg: &SegmentReader,
    mode: SidecarExecMode,
    any_stack_filter: bool,
    has_tombstones: bool,
) -> Option<SegmentDecisionsSidecar> {
    let sc = open_sidecar_for_mode::<A>(seg, mode, any_stack_filter)?;
    if has_tombstones && (sc.header.flags & SIDECAR_HDR_MIXED_UPLOADS) != 0 {
        return None;
    }
    Some(sc)
}

/// Evaluate a `[h_start..h_end)` hand range of a segment in Pool mode using an already-opened sidecar.
#[allow(clippy::too_many_arguments)]
pub(crate) fn eval_pool_segment_range_with_sidecar<A: StatAccSink, F: Fn() -> bool + Sync>(
    seg: &SegmentReader,
    sc: &SegmentDecisionsSidecar,
    h_start: usize,
    h_end: usize,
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
    hand_scratch: &mut HandScratch,
    fallback_scratch: &mut HandScratch,
    accs: &mut [A],
) -> Result<()> {
    let hands = seg.hands();
    let hi_end = h_end.min(hands.len());
    if h_start >= hi_end {
        return Ok(());
    }
    let offsets = sc.hand_seat_offsets();
    let seats_hot = sc.seats_hot();
    let seats_fin = sc.seats_fin();
    let seats_ev = sc.seats_ev();
    let seats_num = sc.seats_num();
    let decs_hot = sc.decs_hot();
    let decs_ev = sc.decs_ev();
    let decs_num = sc.decs_num();
    let is_reconstruct = mode.is_reconstruct();
    let hands_meta = sc.hands_line_meta();
    let hands_num = sc.hands_num();
    let line_tokens = sc.line_tokens();
    let bet_sizes = sc.bet_sizes();
    let decs_lines = sc.decs_lines();
    let opts = batch.replay_opts_for_filter(global_filter);
    let line_mask = opts.line_mask;
    let max_st = opts.max_street;
    let has_player_filters = global_filter.has_player_level_filters();

    let mut h_state = HandHydrationState::new();
    let mut fallback_cursor: Option<EventSuperchunkCursor<'_>> = None;

    for hi in h_start..hi_end {
        if (hi & 255) == 0 && poll_cancel(cancel_flag, is_cancelled) {
            return Err(StatsError::Cancelled);
        }
        let hand = &hands[hi];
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
        if is_reconstruct {
            h_state.reset_for_hand(hi);
        }

        for si in s_start..s_end {
            let seat = &seats_hot[si];
            if pre_pf != 0 && (seat.preflop_flags & pre_pf) != pre_pf {
                continue;
            }
            let fin = &seats_fin[si];
            let needs_fallback = (seat.sidecar_flags & SEAT_FLAG_NEEDS_FULL_REPLAY) != 0;
            let synth_opt = if has_player_filters || needs_fallback {
                Some(SegmentDecisionsSidecar::make_filter_player_rec(
                    seat, fin, hand,
                ))
            } else {
                None
            };
            if has_player_filters {
                let synth = synth_opt.as_ref().unwrap();
                if !global_filter.matches_hand_non_card(hand, synth) {
                    continue;
                }
            }
            if needs_fallback {
                let synth = synth_opt.as_ref().unwrap();
                let cur = fallback_cursor.get_or_insert_with(|| EventSuperchunkCursor::new(seg));
                let ev_slice = cur.read_hand(hand, hi as u32, || {
                    poll_cancel(cancel_flag, is_cancelled)
                })?;
                batch.eval_hand_into_fast(
                    hand,
                    synth,
                    ev_slice,
                    global_filter,
                    fallback_scratch,
                    state,
                    accs,
                );
                continue;
            }
            let sev = seats_ev.map(|s| &s[si]);
            let snum = seats_num.map(|s| &s[si]);
            if is_reconstruct {
                eval_seat_reconstruct_fast(
                    batch,
                    hand,
                    synth_opt.as_ref(),
                    seat,
                    fin,
                    &hands_meta.unwrap()[hi],
                    hands_num.map(|h| &h[hi]),
                    sev,
                    snum,
                    decs_hot,
                    decs_lines.unwrap(),
                    decs_ev,
                    decs_num,
                    line_tokens.unwrap(),
                    bet_sizes.unwrap(),
                    line_mask,
                    max_st,
                    global_filter,
                    &mut h_state,
                    hand_scratch,
                    state,
                    accs,
                    true,
                );
            } else {
                eval_seat_from_sidecar(
                    batch,
                    mode,
                    hand,
                    seat,
                    fin,
                    sev,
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
    }
    Ok(())
}

/// Evaluate a full segment in Pool mode directly from sidecars (`hot` + `ev` + optional `lines`/`num`).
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
    let Some(sc) = open_sidecar_for_segment::<A>(
        seg,
        mode,
        global_filter.has_any_stack_filter,
        has_tombstones,
    ) else {
        return Ok(false);
    };
    let mut hand_scratch = HandScratch::new();
    let mut fallback_scratch = HandScratch::new();
    eval_pool_segment_range_with_sidecar(
        seg,
        &sc,
        0,
        seg.hands().len(),
        batch,
        mode,
        global_filter,
        has_tombstones,
        tombstoned,
        pre_pf,
        pre_board,
        cancel_flag,
        is_cancelled,
        state,
        &mut hand_scratch,
        &mut fallback_scratch,
        accs,
    )?;
    Ok(true)
}

/// Evaluate a slice of explicit player/alias/cohort records in a segment using an already-opened sidecar.
#[allow(clippy::too_many_arguments)]
pub(crate) fn eval_explicit_recs_slice_with_sidecar<A: StatAccSink, F: Fn() -> bool + Sync>(
    seg: &SegmentReader,
    sc: &SegmentDecisionsSidecar,
    recs: &[PlayerHandRec],
    batch: &CompiledBatch,
    mode: SidecarExecMode,
    global_filter: &CompiledFilter,
    cancel_flag: &AtomicBool,
    is_cancelled: &F,
    state: &mut EvalState,
    hand_scratch: &mut HandScratch,
    fallback_scratch: &mut HandScratch,
    accs: &mut [A],
) -> Result<()> {
    let hands = seg.hands();
    let offsets = sc.hand_seat_offsets();
    let seats_hot = sc.seats_hot();
    let seats_fin = sc.seats_fin();
    let seats_ev = sc.seats_ev();
    let seats_num = sc.seats_num();
    let decs_hot = sc.decs_hot();
    let decs_ev = sc.decs_ev();
    let decs_num = sc.decs_num();
    let is_reconstruct = mode.is_reconstruct();
    let hands_meta = sc.hands_line_meta();
    let hands_num = sc.hands_num();
    let line_tokens = sc.line_tokens();
    let bet_sizes = sc.bet_sizes();
    let decs_lines = sc.decs_lines();
    let opts = batch.replay_opts_for_filter(global_filter);
    let line_mask = opts.line_mask;
    let max_st = opts.max_street;

    let mut h_state = HandHydrationState::new();
    let mut fallback_cursor: Option<EventSuperchunkCursor<'_>> = None;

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
            let ev_slice =
                cur.read_hand(hand, rec.hand_local_idx, || poll_cancel(cancel_flag, is_cancelled))?;
            batch.eval_hand_into_fast(
                hand,
                rec,
                ev_slice,
                global_filter,
                fallback_scratch,
                state,
                accs,
            );
            continue;
        };
        let seat = &seats_hot[si];
        if (seat.sidecar_flags & SEAT_FLAG_NEEDS_FULL_REPLAY) != 0 {
            let cur = fallback_cursor.get_or_insert_with(|| EventSuperchunkCursor::new(seg));
            let ev_slice =
                cur.read_hand(hand, rec.hand_local_idx, || poll_cancel(cancel_flag, is_cancelled))?;
            batch.eval_hand_into_fast(
                hand,
                rec,
                ev_slice,
                global_filter,
                fallback_scratch,
                state,
                accs,
            );
            continue;
        }
        let fin = &seats_fin[si];
        let sev = seats_ev.map(|s| &s[si]);
        let snum = seats_num.map(|s| &s[si]);
        if is_reconstruct {
            let meta = &hands_meta.unwrap()[hi];
            h_state.reset_for_hand(hi);
            eval_seat_reconstruct_fast(
                batch,
                hand,
                Some(rec),
                seat,
                fin,
                meta,
                hands_num.map(|h| &h[hi]),
                sev,
                snum,
                decs_hot,
                decs_lines.unwrap(),
                decs_ev,
                decs_num,
                line_tokens.unwrap(),
                bet_sizes.unwrap(),
                line_mask,
                max_st,
                global_filter,
                &mut h_state,
                hand_scratch,
                state,
                accs,
                true,
            );
        } else {
            eval_seat_from_sidecar(
                batch,
                mode,
                hand,
                seat,
                fin,
                sev,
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
    Ok(())
}

/// Evaluate explicit player/alias/cohort records in a segment using sidecars, looking up each matched
/// `rec` directly in `hand_seat_offsets[rec.hand_local_idx]` in O(1) without touching `events.zst`!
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
    let Some(sc) =
        open_sidecar_for_segment::<A>(seg, mode, global_filter.has_any_stack_filter, false)
    else {
        return Ok(false);
    };
    let mut hand_scratch = HandScratch::new();
    let mut fallback_scratch = HandScratch::new();
    eval_explicit_recs_slice_with_sidecar(
        seg,
        &sc,
        recs,
        batch,
        mode,
        global_filter,
        cancel_flag,
        is_cancelled,
        state,
        &mut hand_scratch,
        &mut fallback_scratch,
        accs,
    )?;
    Ok(true)
}

/// Evaluate a `[h_start..h_end)` hand range in per-player mode (`compute_per_player` / `compute_per_player_compact`)
/// using an already-opened sidecar.
#[allow(clippy::too_many_arguments)]
pub(crate) fn eval_per_player_segment_range_with_sidecar<A, S, F>(
    seg: &SegmentReader,
    sc: &SegmentDecisionsSidecar,
    h_start: usize,
    h_end: usize,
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
    hand_scratch: &mut HandScratch,
    fallback_scratch: &mut HandScratch,
    sink: &mut S,
) -> Result<()>
where
    A: StatAccSink,
    S: crate::vm_index::PerPlayerAccProvider<A>,
    F: Fn() -> bool + Sync,
{
    let hands = seg.hands();
    let hi_end = h_end.min(hands.len());
    if h_start >= hi_end {
        return Ok(());
    }
    let offsets = sc.hand_seat_offsets();
    let seats_hot = sc.seats_hot();
    let seats_fin = sc.seats_fin();
    let seats_ev = sc.seats_ev();
    let seats_num = sc.seats_num();
    let decs_hot = sc.decs_hot();
    let decs_ev = sc.decs_ev();
    let decs_num = sc.decs_num();
    let is_reconstruct = mode.is_reconstruct();
    let hands_meta = sc.hands_line_meta();
    let hands_num = sc.hands_num();
    let line_tokens = sc.line_tokens();
    let bet_sizes = sc.bet_sizes();
    let decs_lines = sc.decs_lines();
    let opts = batch.replay_opts_for_filter(global_filter);
    let line_mask = opts.line_mask;
    let max_st = opts.max_street;
    let has_player_filters = global_filter.has_player_level_filters();

    let mut h_state = HandHydrationState::new();
    let mut fallback_cursor: Option<EventSuperchunkCursor<'_>> = None;

    for hi in h_start..hi_end {
        if (hi & 255) == 0 && poll_cancel(cancel_flag, is_cancelled) {
            return Err(StatsError::Cancelled);
        }
        let hand = &hands[hi];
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
        if is_reconstruct {
            h_state.reset_for_hand(hi);
        }

        for si in s_start..s_end {
            let seat = &seats_hot[si];
            if !eligible.contains(seat.player_id) {
                continue;
            }
            if pre_pf != 0 && (seat.preflop_flags & pre_pf) != pre_pf {
                continue;
            }
            let fin = &seats_fin[si];
            let needs_fallback = (seat.sidecar_flags & SEAT_FLAG_NEEDS_FULL_REPLAY) != 0;
            let synth_opt = if has_player_filters || needs_fallback {
                Some(SegmentDecisionsSidecar::make_filter_player_rec(
                    seat, fin, hand,
                ))
            } else {
                None
            };
            if has_player_filters {
                let synth = synth_opt.as_ref().unwrap();
                if !global_filter.matches_hand_non_card(hand, synth) {
                    continue;
                }
            }
            if needs_fallback {
                let synth = synth_opt.as_ref().unwrap();
                let cur = fallback_cursor.get_or_insert_with(|| EventSuperchunkCursor::new(seg));
                let ev_slice = cur.read_hand(hand, hi as u32, || {
                    poll_cancel(cancel_flag, is_cancelled)
                })?;
                let accs = sink.get_or_insert_mut(seat.player_id);
                if batch.hand_needs_replay_for_hand(hand, synth, global_filter) {
                    fallback_scratch.replay_with_opts(hand, synth, ev_slice, opts);
                } else {
                    fallback_scratch.reset_for_no_replay(synth);
                }
                batch.eval_replayed_hand_into_fast(
                    hand,
                    synth,
                    global_filter,
                    fallback_scratch,
                    state,
                    accs,
                    false,
                );
                continue;
            }
            let sev = seats_ev.map(|s| &s[si]);
            let snum = seats_num.map(|s| &s[si]);
            let accs = sink.get_or_insert_mut(seat.player_id);
            if is_reconstruct {
                eval_seat_reconstruct_fast(
                    batch,
                    hand,
                    synth_opt.as_ref(),
                    seat,
                    fin,
                    &hands_meta.unwrap()[hi],
                    hands_num.map(|h| &h[hi]),
                    sev,
                    snum,
                    decs_hot,
                    decs_lines.unwrap(),
                    decs_ev,
                    decs_num,
                    line_tokens.unwrap(),
                    bet_sizes.unwrap(),
                    line_mask,
                    max_st,
                    global_filter,
                    &mut h_state,
                    hand_scratch,
                    state,
                    accs,
                    false,
                );
            } else {
                eval_seat_from_sidecar(
                    batch,
                    mode,
                    hand,
                    seat,
                    fin,
                    sev,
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
    }
    Ok(())
}

/// Evaluate a full segment in per-player mode (`compute_per_player` / `compute_per_player_compact`)
/// directly from sidecars.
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
    let Some(sc) = open_sidecar_for_segment::<A>(
        seg,
        mode,
        global_filter.has_any_stack_filter,
        has_tombstones,
    ) else {
        return Ok(false);
    };
    let mut hand_scratch = HandScratch::new();
    let mut fallback_scratch = HandScratch::new();
    eval_per_player_segment_range_with_sidecar(
        seg,
        &sc,
        0,
        seg.hands().len(),
        batch,
        mode,
        global_filter,
        eligible,
        has_tombstones,
        tombstoned,
        pre_pf,
        pre_board,
        cancel_flag,
        is_cancelled,
        state,
        &mut hand_scratch,
        &mut fallback_scratch,
        sink,
    )?;
    Ok(true)
}

/// Evaluate a full segment in single-pass multi-subject mode (`compute_multi_subject_cancellable`)
/// directly from sidecars.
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
    let any_stack = router.compiled_filters.iter().any(|cf| cf.has_any_stack_filter);
    let Some(sc) = open_sidecar_for_segment::<A>(seg, mode, any_stack, has_tombstones) else {
        return Ok(false);
    };
    let hands = seg.hands();
    let offsets = sc.hand_seat_offsets();
    let seats_hot = sc.seats_hot();
    let seats_fin = sc.seats_fin();
    let seats_ev = sc.seats_ev();
    let seats_num = sc.seats_num();
    let decs_hot = sc.decs_hot();
    let decs_ev = sc.decs_ev();
    let decs_num = sc.decs_num();
    let is_reconstruct = mode.is_reconstruct();
    let hands_meta = sc.hands_line_meta();
    let hands_num = sc.hands_num();
    let line_tokens = sc.line_tokens();
    let bet_sizes = sc.bet_sizes();
    let decs_lines = sc.decs_lines();
    let line_mask = batch.replay_opts.line_mask;

    let mut h_state = HandHydrationState::new();
    let mut hand_scratch = HandScratch::new();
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
        if is_reconstruct {
            h_state.reset_for_hand(hi);
        }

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
            let sev = seats_ev.map(|s| &s[si]);
            let snum = seats_num.map(|s| &s[si]);
            if is_reconstruct {
                let meta = &hands_meta.unwrap()[hi];
                for &qi in matched_q.iter() {
                    let cf = &router.compiled_filters[qi as usize];
                    let max_st = batch.replay_opts_for_filter(cf).max_street;
                    eval_seat_reconstruct_fast(
                        batch,
                        hand,
                        Some(&synth),
                        seat,
                        fin,
                        meta,
                        hands_num.map(|h| &h[hi]),
                        sev,
                        snum,
                        decs_hot,
                        decs_lines.unwrap(),
                        decs_ev,
                        decs_num,
                        line_tokens.unwrap(),
                        bet_sizes.unwrap(),
                        line_mask,
                        max_st,
                        cf,
                        &mut h_state,
                        &mut hand_scratch,
                        state,
                        &mut accs_by_query[qi as usize],
                        false,
                    );
                }
            } else {
                for &qi in matched_q.iter() {
                    let cf = &router.compiled_filters[qi as usize];
                    eval_seat_from_sidecar(
                        batch,
                        mode,
                        hand,
                        seat,
                        fin,
                        sev,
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
    }
    Ok(true)
}

/// Diagnostic helper used by parity tests to verify the exact sidecar execution tier selected for a stat batch.
#[doc(hidden)]
pub fn debug_classify_sidecar_mode(
    registry: &crate::vm::StatRegistry,
    filter: &crate::query::QueryFilter,
    stat_ids: &[&str],
    min_max_street: u8,
    extended: bool,
) -> &'static str {
    let mut plain_defs = Vec::new();
    let mut seen = HashSet::new();
    for &id in stat_ids {
        if let Ok(deps) = registry.resolve_plain_dependencies(id) {
            for dep in deps {
                let key = dep.to_ascii_lowercase();
                if seen.insert(key) {
                    if let Some(crate::vm::StatDef::Plain(p)) = registry.get(&dep) {
                        plain_defs.push(p.clone());
                    }
                }
            }
        }
    }
    let batch = CompiledBatch::compile_with_min_street(&plain_defs, min_max_street);
    let cf = filter.compile(&crate::query::Subject::AllPlayers);
    let mode = if extended {
        batch.sidecar_mode::<crate::vm::StatAccumulator>(&cf, false)
    } else {
        batch.sidecar_mode::<crate::vm::CoreStatAcc>(&cf, false)
    };
    match mode {
        SidecarExecMode::HandTagsOnly => "hand_tags_only",
        SidecarExecMode::HotDecisionsOnly => "hot_decisions_only",
        SidecarExecMode::HotDecisionsPlusNumeric => "hot_decisions_plus_numeric",
        SidecarExecMode::ReconstructFromLines => "reconstruct_from_lines",
        SidecarExecMode::ReconstructFromLinesPlusNum => "reconstruct_from_lines_plus_num",
        SidecarExecMode::FullReplay => "full_replay",
    }
}
