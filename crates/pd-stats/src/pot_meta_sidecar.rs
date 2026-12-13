//! Zero-event exact columnar metadata sidecar (`seg_XXXXXX/pot_meta.bin`) for Pot Reports.
//!
//! Precomputes the 100% deterministic, query-independent output of `analyze_hand_shared`
//! for every hand in a segment so repeat Pot Report scans (Pool, Hero, Alias, Cohort,
//! uncached pot-hands ranking, and stage-X filters) skip `events.zst` Zstd decompression
//! completely with **zero loss of accuracy** (bit-exact `i64` units).
//!
//! Safety guarantees:
//! - Versioned 48-byte header validates magic, version, `segment_id`, `n_hands`,
//!   `n_player_hands`, `n_events`, and exact byte length; stale or truncated files are
//!   ignored cleanly.
//! - Writes use a unique temp file (`pot_meta.bin.tmp.<pid>.<seq>`) + `sync_data()` +
//!   atomic `rename`. Read-only directories or I/O errors degrade cleanly to `None`
//!   (event superchunk fallback).
//! - Any rare hand with `actor_seat >= 16` or `table_stack_sum` outside `i64` sets
//!   `META_FLAG_FALLBACK` so the caller transparently falls back to `analyze_hand` on
//!   `events.zst` for that hand.

use super::{analyze_hand_shared, HandPotShared};
use pd_model::{EventV2Rec, HandRec, Units};
use pd_storage::SegmentReader;
use std::fs::{self, File};
use std::io::{BufWriter, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

pub(super) const POT_META_FILENAME: &str = "pot_meta.bin";
const POT_META_MAGIC: [u8; 8] = *b"PDPOTM01";
const POT_META_VERSION: u32 = 1;
const HEADER_BYTES: usize = 48;
const HAND_META_BYTES: usize = 64;

pub(super) const META_FLAG_HAS_POSTFLOP_DEC: u8 = 1 << 0;
pub(super) const META_FLAG_FALLBACK: u8 = 1 << 1;

static TMP_SEQ: AtomicU64 = AtomicU64::new(1);

/// Compact 64-byte (1 cache line) per-hand deterministic pot metadata.
#[derive(Clone, Copy, Debug)]
pub(super) struct PotHandMeta {
    pub final_pot_units: Units,
    pub table_stack_sum: i64,
    pub top1_pf_stack: Units,
    pub top2_pf_stack: Units,
    pub seen_stack_mask: u16,
    pub pf_allin_mask: u16,
    pub pf_folded_mask: u16,
    pub pf_nonfold_seats_mask: u16,
    pub has_inv_mask: u16,
    pub diff_pf_inv_mask: u16,
    pub has_eff_mask: u16,
    pub table_stack_cnt: u8,
    pub pf_raises: u8,
    pub pf_limps: u8,
    pub sb_seat: u8,
    pub bb_seat: u8,
    pub flop_players_from_ev: u8,
    pub top1_pf_seat: u8,
    pub meta_flags: u8,
    pub seat_folded_2b: u32,
    pub vals_offset: u32,
}

#[derive(Clone, Copy, Debug)]
pub(super) struct PotSeatVals {
    pub inv_excl_ante: Units,
    pub inv_preflop: Units,
    pub first_eff_stack: Units,
    pub folded_street: u8,
}

pub(super) struct PotMetaSegment {
    pub hands: Vec<PotHandMeta>,
    pub vals: Vec<i64>,
}

impl PotHandMeta {
    fn encode_into(&self, out: &mut [u8; HAND_META_BYTES]) {
        out[0..8].copy_from_slice(&self.final_pot_units.to_le_bytes());
        out[8..16].copy_from_slice(&self.table_stack_sum.to_le_bytes());
        out[16..24].copy_from_slice(&self.top1_pf_stack.to_le_bytes());
        out[24..32].copy_from_slice(&self.top2_pf_stack.to_le_bytes());
        out[32..34].copy_from_slice(&self.seen_stack_mask.to_le_bytes());
        out[34..36].copy_from_slice(&self.pf_allin_mask.to_le_bytes());
        out[36..38].copy_from_slice(&self.pf_folded_mask.to_le_bytes());
        out[38..40].copy_from_slice(&self.pf_nonfold_seats_mask.to_le_bytes());
        out[40..42].copy_from_slice(&self.has_inv_mask.to_le_bytes());
        out[42..44].copy_from_slice(&self.diff_pf_inv_mask.to_le_bytes());
        out[44..46].copy_from_slice(&self.has_eff_mask.to_le_bytes());
        out[46] = self.table_stack_cnt;
        out[47] = self.pf_raises;
        out[48] = self.pf_limps;
        out[49] = self.sb_seat;
        out[50] = self.bb_seat;
        out[51] = self.flop_players_from_ev;
        out[52] = self.top1_pf_seat;
        out[53] = self.meta_flags;
        out[54] = 0;
        out[55] = 0;
        out[56..60].copy_from_slice(&self.seat_folded_2b.to_le_bytes());
        out[60..64].copy_from_slice(&self.vals_offset.to_le_bytes());
    }

    #[inline]
    fn decode_from(b: &[u8]) -> Self {
        Self {
            final_pot_units: i64::from_le_bytes(b[0..8].try_into().unwrap()),
            table_stack_sum: i64::from_le_bytes(b[8..16].try_into().unwrap()),
            top1_pf_stack: i64::from_le_bytes(b[16..24].try_into().unwrap()),
            top2_pf_stack: i64::from_le_bytes(b[24..32].try_into().unwrap()),
            seen_stack_mask: u16::from_le_bytes(b[32..34].try_into().unwrap()),
            pf_allin_mask: u16::from_le_bytes(b[34..36].try_into().unwrap()),
            pf_folded_mask: u16::from_le_bytes(b[36..38].try_into().unwrap()),
            pf_nonfold_seats_mask: u16::from_le_bytes(b[38..40].try_into().unwrap()),
            has_inv_mask: u16::from_le_bytes(b[40..42].try_into().unwrap()),
            diff_pf_inv_mask: u16::from_le_bytes(b[42..44].try_into().unwrap()),
            has_eff_mask: u16::from_le_bytes(b[44..46].try_into().unwrap()),
            table_stack_cnt: b[46],
            pf_raises: b[47],
            pf_limps: b[48],
            sb_seat: b[49],
            bb_seat: b[50],
            flop_players_from_ev: b[51],
            top1_pf_seat: b[52],
            meta_flags: b[53],
            seat_folded_2b: u32::from_le_bytes(b[56..60].try_into().unwrap()),
            vals_offset: u32::from_le_bytes(b[60..64].try_into().unwrap()),
        }
    }

    #[inline]
    pub fn needs_fallback(&self) -> bool {
        (self.meta_flags & META_FLAG_FALLBACK) != 0
    }

    #[inline]
    pub fn has_postflop_decision(&self) -> bool {
        (self.meta_flags & META_FLAG_HAS_POSTFLOP_DEC) != 0
    }

    pub fn from_shared(
        shared: &HandPotShared,
        had_seat_ge_16: bool,
        vals: &mut Vec<i64>,
    ) -> Option<Self> {
        let vals_offset = u32::try_from(vals.len()).ok()?;
        let (table_stack_sum, sum_overflow) = match i64::try_from(shared.table_stack_sum) {
            Ok(v) => (v, false),
            Err(_) => (0, true),
        };
        let mut meta_flags = 0u8;
        if shared.has_postflop_decision {
            meta_flags |= META_FLAG_HAS_POSTFLOP_DEC;
        }
        if had_seat_ge_16 || sum_overflow {
            meta_flags |= META_FLAG_FALLBACK;
        }

        let mut has_inv_mask = 0u16;
        let mut diff_pf_inv_mask = 0u16;
        let mut has_eff_mask = 0u16;
        let mut seat_folded_2b = 0u32;

        for s in 0..16usize {
            let bit = 1u16 << s;
            let inv_ex = shared.seat_inv_excl_ante[s];
            let inv_pf = shared.seat_inv_preflop[s];
            if inv_ex != 0 || inv_pf != 0 {
                has_inv_mask |= bit;
                if inv_pf != inv_ex {
                    diff_pf_inv_mask |= bit;
                }
            }
            if shared.seat_first_eff_stack[s] != 0 {
                has_eff_mask |= bit;
            }
            let f_code = shared.seat_folded_street[s].min(3) as u32;
            seat_folded_2b |= f_code << (s * 2);
        }

        if (meta_flags & META_FLAG_FALLBACK) == 0 {
            let mut m = has_inv_mask;
            while m != 0 {
                let s = m.trailing_zeros() as usize;
                vals.push(shared.seat_inv_excl_ante[s]);
                m &= m - 1;
            }
            let mut m = diff_pf_inv_mask;
            while m != 0 {
                let s = m.trailing_zeros() as usize;
                vals.push(shared.seat_inv_preflop[s]);
                m &= m - 1;
            }
            let mut m = has_eff_mask;
            while m != 0 {
                let s = m.trailing_zeros() as usize;
                vals.push(shared.seat_first_eff_stack[s]);
                m &= m - 1;
            }
        }

        Some(Self {
            final_pot_units: shared.pot.max(shared.first_collect_pot),
            table_stack_sum,
            top1_pf_stack: shared.top1_pf_stack,
            top2_pf_stack: shared.top2_pf_stack,
            seen_stack_mask: shared.seen_stack_mask,
            pf_allin_mask: shared.pf_allin_mask,
            pf_folded_mask: shared.pf_folded_mask,
            pf_nonfold_seats_mask: shared.pf_nonfold_seats_mask,
            has_inv_mask,
            diff_pf_inv_mask,
            has_eff_mask,
            table_stack_cnt: shared.table_stack_cnt,
            pf_raises: shared.pf_raises,
            pf_limps: shared.pf_limps,
            sb_seat: shared.sb_seat,
            bb_seat: shared.bb_seat,
            flop_players_from_ev: shared.flop_players_from_ev,
            top1_pf_seat: shared.top1_pf_seat,
            meta_flags,
            seat_folded_2b,
            vals_offset,
        })
    }
}

impl PotMetaSegment {
    #[inline]
    pub fn hand(&self, h_idx: usize) -> Option<&PotHandMeta> {
        self.hands.get(h_idx)
    }

    #[inline]
    pub fn seat_vals(&self, m: &PotHandMeta, seat_idx: u8) -> Option<PotSeatVals> {
        if seat_idx >= 16 || m.needs_fallback() {
            return None;
        }
        let bit = 1u16 << seat_idx;
        let before = bit - 1;
        let base = m.vals_offset as usize;
        let inv_cnt = m.has_inv_mask.count_ones() as usize;
        let diff_cnt = m.diff_pf_inv_mask.count_ones() as usize;
        let eff_cnt = m.has_eff_mask.count_ones() as usize;
        if base.saturating_add(inv_cnt + diff_cnt + eff_cnt) > self.vals.len() {
            return None;
        }
        let inv_excl_ante = if (m.has_inv_mask & bit) != 0 {
            let idx = base + (m.has_inv_mask & before).count_ones() as usize;
            self.vals[idx]
        } else {
            0
        };
        let diff_base = base + inv_cnt;
        let inv_preflop = if (m.diff_pf_inv_mask & bit) != 0 {
            let idx = diff_base + (m.diff_pf_inv_mask & before).count_ones() as usize;
            self.vals[idx]
        } else {
            inv_excl_ante
        };
        let eff_base = diff_base + diff_cnt;
        let first_eff_stack = if (m.has_eff_mask & bit) != 0 {
            let idx = eff_base + (m.has_eff_mask & before).count_ones() as usize;
            self.vals[idx]
        } else {
            0
        };
        let f_code = ((m.seat_folded_2b >> (seat_idx * 2)) & 3) as u8;
        let folded_street = if f_code >= 3 { 0xFF } else { f_code };
        Some(PotSeatVals {
            inv_excl_ante,
            inv_preflop,
            first_eff_stack,
            folded_street,
        })
    }

    #[allow(dead_code)]
    pub fn byte_len(&self) -> usize {
        HEADER_BYTES + self.hands.len() * HAND_META_BYTES + self.vals.len() * 8
    }
}

#[inline]
pub(super) fn pot_meta_path(seg: &SegmentReader) -> PathBuf {
    seg.dir().join(POT_META_FILENAME)
}

/// Load and validate `seg_XXXXXX/pot_meta.bin` if present and matching the segment header.
/// Stage B: can swap the file read directly to WS1's `seg.open_sidecar_mmap(...)` for zero-copy!
pub(super) fn load_pot_meta(seg: &SegmentReader) -> Option<PotMetaSegment> {
    let path = pot_meta_path(seg);
    let raw = fs::read(&path).ok()?;
    parse_pot_meta_bytes(seg, &raw)
}

fn parse_pot_meta_bytes(seg: &SegmentReader, raw: &[u8]) -> Option<PotMetaSegment> {
    if raw.len() < HEADER_BYTES {
        return None;
    }
    if raw[0..8] != POT_META_MAGIC {
        return None;
    }
    let version = u32::from_le_bytes(raw[8..12].try_into().ok()?);
    if version != POT_META_VERSION {
        return None;
    }
    let hdr = seg.header();
    let seg_id = u32::from_le_bytes(raw[12..16].try_into().ok()?);
    let n_hands = u32::from_le_bytes(raw[16..20].try_into().ok()?);
    let n_player_hands = u32::from_le_bytes(raw[20..24].try_into().ok()?);
    let n_events = u64::from_le_bytes(raw[24..32].try_into().ok()?);
    let n_vals = u32::from_le_bytes(raw[32..36].try_into().ok()?) as usize;

    if seg_id != hdr.segment_id
        || n_hands as u64 != hdr.n_hands
        || n_player_hands as u64 != hdr.n_player_hands
        || n_events != hdr.n_events
    {
        return None;
    }
    let hands_bytes = (n_hands as usize).checked_mul(HAND_META_BYTES)?;
    let vals_bytes = n_vals.checked_mul(8)?;
    let expected_len = HEADER_BYTES.checked_add(hands_bytes)?.checked_add(vals_bytes)?;
    if raw.len() != expected_len {
        return None;
    }

    let mut hands = Vec::with_capacity(n_hands as usize);
    let hands_slice = &raw[HEADER_BYTES..HEADER_BYTES + hands_bytes];
    for chunk in hands_slice.chunks_exact(HAND_META_BYTES) {
        hands.push(PotHandMeta::decode_from(chunk));
    }

    let mut vals = Vec::with_capacity(n_vals);
    let vals_slice = &raw[HEADER_BYTES + hands_bytes..];
    for chunk in vals_slice.chunks_exact(8) {
        vals.push(i64::from_le_bytes(chunk.try_into().unwrap()));
    }

    Some(PotMetaSegment { hands, vals })
}

/// Build `PotMetaSegment` in memory by streaming all event blocks of `seg` once using
/// 64-block v2 event superchunks (`read_event_superchunk_raw` + `decompress_event_block_from_superchunk`).
pub(super) fn build_pot_meta_in_memory(seg: &SegmentReader) -> Option<PotMetaSegment> {
    let hdr = seg.header();
    let hands: &[HandRec] = seg.hands();
    let n_hands = hands.len();
    if n_hands as u64 != hdr.n_hands {
        return None;
    }
    let mut out_hands: Vec<PotHandMeta> = Vec::with_capacity(n_hands);
    let mut vals: Vec<i64> = Vec::with_capacity(n_hands.saturating_mul(6));

    if !seg.is_v2() {
        for hand in hands {
            let events = seg.hand_events(hand);
            let had_ge_16 = events.iter().any(|ev| ev.actor_seat >= 16);
            let shared = analyze_hand_shared(hand, events);
            out_hands.push(PotHandMeta::from_shared(&shared, had_ge_16, &mut vals)?);
        }
        return Some(PotMetaSegment {
            hands: out_hands,
            vals,
        });
    }

    let n_blocks = seg.event_block_count();
    let mut comp_buf: Vec<u8> = Vec::new();
    let mut ev_buf: Vec<EventV2Rec> = Vec::new();
    let mut blk_idx = 0usize;
    let mut next_expected_hand = 0usize;

    while blk_idx < n_blocks {
        let super_opt = seg
            .read_event_superchunk_raw(blk_idx, crate::vm::POOL_EVENT_SUPERCHUNK_BLOCKS, &mut comp_buf)
            .ok()?;
        let (end_blk, base_file_off, comp_len) = match super_opt {
            Some((end_b, boff, len)) if end_b > blk_idx => (end_b, boff, len),
            _ => ((blk_idx + 1).min(n_blocks), 0, 0),
        };
        let comp_slice = &comp_buf[..comp_len];
        for b in blk_idx..end_blk {
            let loaded = if comp_len > 0 {
                seg.decompress_event_block_from_superchunk(b, base_file_off, comp_slice, &mut ev_buf)
                    .ok()?
            } else {
                seg.read_event_block_into(b, &mut ev_buf).ok()?
            };
            let Some((h_start, h_end, base_ev_off, ev_len)) = loaded else {
                continue;
            };
            if h_start != next_expected_hand {
                return None;
            }
            let block_evs = &ev_buf[..ev_len];
            for h_idx in h_start..h_end {
                let hand = &hands[h_idx];
                let events: &[EventV2Rec] = if hand.event_count == 0 {
                    &[]
                } else {
                    let rs = hand.event_offset.saturating_sub(base_ev_off) as usize;
                    let re = rs.saturating_add(hand.event_count as usize);
                    block_evs.get(rs..re).unwrap_or(&[])
                };
                let had_ge_16 = events.iter().any(|ev| ev.actor_seat >= 16);
                let shared = analyze_hand_shared(hand, events);
                out_hands.push(PotHandMeta::from_shared(&shared, had_ge_16, &mut vals)?);
            }
            next_expected_hand = h_end;
        }
        blk_idx = end_blk;
    }

    // Handle trailing empty hands if segment had zero-event tail beyond last event block.
    for hand in &hands[next_expected_hand..] {
        let shared = analyze_hand_shared(hand, &[]);
        out_hands.push(PotHandMeta::from_shared(&shared, false, &mut vals)?);
    }

    if out_hands.len() != n_hands {
        return None;
    }

    Some(PotMetaSegment {
        hands: out_hands,
        vals,
    })
}

/// Atomically write `meta` to `seg_XXXXXX/pot_meta.bin` via `tmp -> sync_data -> rename`.
/// Returns `true` if persisted, `false` cleanly on read-only FS or any I/O error.
pub(super) fn write_pot_meta_atomic(seg: &SegmentReader, meta: &PotMetaSegment) -> bool {
    let hdr = seg.header();
    let Ok(n_hands_u32) = u32::try_from(meta.hands.len()) else {
        return false;
    };
    let Ok(n_ph_u32) = u32::try_from(hdr.n_player_hands) else {
        return false;
    };
    let Ok(n_vals_u32) = u32::try_from(meta.vals.len()) else {
        return false;
    };

    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp_path = seg
        .dir()
        .join(format!("{POT_META_FILENAME}.tmp.{}.{seq}", std::process::id()));
    let final_path = pot_meta_path(seg);

    let write_res = (|| -> std::io::Result<()> {
        let file = File::create(&tmp_path)?;
        let mut w = BufWriter::with_capacity(256 * 1024, file);

        let mut header = [0u8; HEADER_BYTES];
        header[0..8].copy_from_slice(&POT_META_MAGIC);
        header[8..12].copy_from_slice(&POT_META_VERSION.to_le_bytes());
        header[12..16].copy_from_slice(&hdr.segment_id.to_le_bytes());
        header[16..20].copy_from_slice(&n_hands_u32.to_le_bytes());
        header[20..24].copy_from_slice(&n_ph_u32.to_le_bytes());
        header[24..32].copy_from_slice(&hdr.n_events.to_le_bytes());
        header[32..36].copy_from_slice(&n_vals_u32.to_le_bytes());
        w.write_all(&header)?;

        let mut rec_buf = [0u8; HAND_META_BYTES];
        for h in &meta.hands {
            h.encode_into(&mut rec_buf);
            w.write_all(&rec_buf)?;
        }
        for &v in &meta.vals {
            w.write_all(&v.to_le_bytes())?;
        }
        w.flush()?;
        let file = w.into_inner().map_err(|e| e.into_error())?;
        let _ = file.sync_data();
        Ok(())
    })();

    if write_res.is_err() {
        let _ = fs::remove_file(&tmp_path);
        return false;
    }
    if fs::rename(&tmp_path, &final_path).is_err() {
        let _ = fs::remove_file(&tmp_path);
        return false;
    }
    true
}

/// Load existing `pot_meta.bin` or (if `allow_build` is true) build and atomically persist it.
pub(super) fn load_or_build_pot_meta(
    seg: &SegmentReader,
    allow_build: bool,
) -> Option<PotMetaSegment> {
    if let Some(existing) = load_pot_meta(seg) {
        return Some(existing);
    }
    if !allow_build {
        return None;
    }
    let built = build_pot_meta_in_memory(seg)?;
    let _ = write_pot_meta_atomic(seg, &built);
    Some(built)
}
