//! Compact per-player accumulator slabs, fast `u64` maps, eligible-player filters,
//! and multi-subject routing tables backing `StatEngine` VM 2.0.

use std::collections::{HashMap, HashSet};
use std::hash::{BuildHasherDefault, Hasher};

use pd_model::{HandRec, PlayerHandRec};
use pd_storage::Database;

use crate::query::{CompiledFilter, QueryFilter, Subject};
use crate::vm::StatAccumulator;

/// Fast non-cryptographic hasher for dense integer `player_id`s (eliminates SipHash overhead).
#[derive(Default)]
pub(crate) struct U64FastHasher(u64);

impl Hasher for U64FastHasher {
    #[inline]
    fn finish(&self) -> u64 {
        self.0
    }

    #[inline]
    fn write(&mut self, bytes: &[u8]) {
        let mut h = self.0;
        for &b in bytes {
            h = h.wrapping_mul(0x517c_c1b7_2722_0a95).wrapping_add(b as u64);
        }
        self.0 = h;
    }

    #[inline]
    fn write_u64(&mut self, i: u64) {
        self.0 = i.wrapping_mul(0x9E37_79B9_7F4A_7C15);
    }
}

pub(crate) type FastU64Map<V> = HashMap<u64, V, BuildHasherDefault<U64FastHasher>>;

/// Compute maximum `player_id` across all segments in O(S) without touching SQLite.
#[inline]
pub(crate) fn db_max_player_id_fast(db: &Database) -> usize {
    let mut max_pid = 0u64;
    for seg in db.segments() {
        if let Some(last) = seg.player_csr().last() {
            if last.player_id > max_pid {
                max_pid = last.player_id;
            }
        }
    }
    usize::try_from(max_pid).unwrap_or(usize::MAX)
}

/// Thread-count-scaled RAM cap per worker for dense player slabs (caps total RAM across all
/// worker threads at ~256 MiB even on 16–32 core machines).
#[inline]
pub(crate) fn dense_slab_budget_per_thread(n_threads: usize) -> usize {
    const TOTAL_BUDGET_BYTES: usize = 256 * 1024 * 1024;
    const MIN_PER_THREAD: usize = 8 * 1024 * 1024;
    const MAX_PER_THREAD: usize = 64 * 1024 * 1024;
    (TOTAL_BUDGET_BYTES / n_threads.max(1)).clamp(MIN_PER_THREAD, MAX_PER_THREAD)
}

// ============================================================================
// Eligible Player Filter (O(1) Bitset or FastU64Map)
// ============================================================================

pub(crate) enum EligibleFilter {
    All,
    Bitset {
        bits: Vec<u64>,
        max_pid: u64,
        overflow: HashSet<u64>,
    },
    Set(HashSet<u64>),
}

impl EligibleFilter {
    pub(crate) fn from_option(set: Option<HashSet<u64>>) -> Self {
        let Some(s) = set else {
            return Self::All;
        };
        let mut max_small = 0u64;
        for &pid in &s {
            if pid <= 8_000_000 && pid > max_small {
                max_small = pid;
            }
        }
        if max_small > 0 && ((max_small as usize) >> 3) <= 2 * 1024 * 1024 {
            let mut bits = vec![0u64; ((max_small as usize) >> 6) + 1];
            let mut overflow = HashSet::new();
            for pid in s {
                if pid <= max_small {
                    let p = pid as usize;
                    bits[p >> 6] |= 1u64 << (p & 63);
                } else {
                    overflow.insert(pid);
                }
            }
            Self::Bitset {
                bits,
                max_pid: max_small,
                overflow,
            }
        } else {
            Self::Set(s)
        }
    }

    #[inline(always)]
    pub(crate) fn contains(&self, pid: u64) -> bool {
        match self {
            Self::All => true,
            Self::Bitset {
                bits,
                max_pid,
                overflow,
            } => {
                if pid <= *max_pid {
                    let p = pid as usize;
                    (bits[p >> 6] & (1u64 << (p & 63))) != 0
                } else {
                    overflow.contains(&pid)
                }
            }
            Self::Set(s) => s.contains(&pid),
        }
    }
}

// ============================================================================
// 32-Byte Compact Per-Player Frequency/Count Accumulators & Result Container
// ============================================================================

#[derive(Copy, Clone, Debug, Default)]
pub(crate) struct CompactFreqAcc {
    pub actions: u64,
    pub opps: u64,
    pub ev_from_node_bb_total: f64,
    pub net_bb_total: f64,
}

impl CompactFreqAcc {
    #[inline(always)]
    pub(crate) fn merge(&mut self, other: &Self) {
        self.actions += other.actions;
        self.opps += other.opps;
        self.ev_from_node_bb_total += other.ev_from_node_bb_total;
        self.net_bb_total += other.net_bb_total;
    }

    #[inline]
    pub(crate) fn to_cell(self, is_count: bool) -> CompactStatCell {
        let (pct, value) = if self.opps > 0 {
            if is_count {
                (None, Some(self.actions as f64))
            } else {
                let p = (self.actions as f64) * 100.0 / (self.opps as f64);
                (Some(p), Some(p))
            }
        } else {
            (None, None)
        };
        CompactStatCell {
            value,
            pct,
            actions: self.actions,
            opps: self.opps,
            ev_from_node_bb_total: self.ev_from_node_bb_total,
            net_bb_total: self.net_bb_total,
        }
    }
}

#[derive(Copy, Clone, Debug, PartialEq)]
pub struct CompactStatCell {
    pub value: Option<f64>,
    pub pct: Option<f64>,
    pub actions: u64,
    pub opps: u64,
    pub ev_from_node_bb_total: f64,
    pub net_bb_total: f64,
}

pub(crate) struct FlatCompactAccMap {
    pub index: FastU64Map<u32>,
    pub pids: Vec<u64>,
    pub arena: Vec<CompactFreqAcc>,
    pub n_stats: usize,
}

impl FlatCompactAccMap {
    pub(crate) fn new(n_stats: usize) -> Self {
        Self {
            index: FastU64Map::default(),
            pids: Vec::new(),
            arena: Vec::new(),
            n_stats,
        }
    }

    #[inline]
    pub(crate) fn is_empty(&self) -> bool {
        self.pids.is_empty()
    }

    #[inline]
    pub(crate) fn get_or_insert_mut(&mut self, pid: u64) -> &mut [CompactFreqAcc] {
        let n = self.n_stats;
        if let Some(&idx) = self.index.get(&pid) {
            let off = (idx as usize) * n;
            return &mut self.arena[off..off + n];
        }
        let idx = self.pids.len() as u32;
        self.index.insert(pid, idx);
        self.pids.push(pid);
        let off = self.arena.len();
        self.arena.resize(off + n, CompactFreqAcc::default());
        &mut self.arena[off..off + n]
    }

    pub(crate) fn merge_from(&mut self, other: &Self) {
        let n = self.n_stats;
        for (i, &pid) in other.pids.iter().enumerate() {
            let src = &other.arena[i * n..(i + 1) * n];
            let dst = self.get_or_insert_mut(pid);
            for (d, s) in dst.iter_mut().zip(src.iter()) {
                d.merge(s);
            }
        }
    }
}

pub(crate) struct DenseCompactAccs {
    pub data: Vec<CompactFreqAcc>,
    pub touched: Vec<u64>,
    pub max_pid: usize,
    pub n_stats: usize,
    pub overflow: FlatCompactAccMap,
}

impl DenseCompactAccs {
    pub(crate) fn new(max_pid: usize, n_stats: usize) -> Self {
        Self {
            data: vec![CompactFreqAcc::default(); (max_pid + 1) * n_stats],
            touched: vec![0u64; (max_pid >> 6) + 1],
            max_pid,
            n_stats,
            overflow: FlatCompactAccMap::new(n_stats),
        }
    }

    #[inline]
    pub(crate) fn get_or_insert_mut(&mut self, pid: u64) -> &mut [CompactFreqAcc] {
        let p = pid as usize;
        if p <= self.max_pid {
            self.touched[p >> 6] |= 1u64 << (p & 63);
            let off = p * self.n_stats;
            &mut self.data[off..off + self.n_stats]
        } else {
            self.overflow.get_or_insert_mut(pid)
        }
    }

    pub(crate) fn merge_from(&mut self, other: &Self) {
        let n = self.n_stats;
        for (wi, &word) in other.touched.iter().enumerate() {
            if word == 0 {
                continue;
            }
            self.touched[wi] |= word;
            let mut w = word;
            let base = wi << 6;
            while w != 0 {
                let b = w.trailing_zeros() as usize;
                w &= w - 1;
                let off = (base + b) * n;
                for k in 0..n {
                    self.data[off + k].merge(&other.data[off + k]);
                }
            }
        }
        if !other.overflow.is_empty() {
            for (i, &pid) in other.overflow.pids.iter().enumerate() {
                let src = &other.overflow.arena[i * n..(i + 1) * n];
                let dst = self.overflow.get_or_insert_mut(pid);
                for (d, s) in dst.iter_mut().zip(src.iter()) {
                    d.merge(s);
                }
            }
        }
    }
}

pub(crate) struct ShardedCompactAccs {
    pub shards: Vec<FlatCompactAccMap>,
    pub n_stats: usize,
}

const COMPACT_SHARDS: usize = 16;

impl ShardedCompactAccs {
    pub(crate) fn new(n_stats: usize) -> Self {
        Self {
            shards: (0..COMPACT_SHARDS)
                .map(|_| FlatCompactAccMap::new(n_stats))
                .collect(),
            n_stats,
        }
    }

    #[inline]
    pub(crate) fn get_or_insert_mut(&mut self, pid: u64) -> &mut [CompactFreqAcc] {
        let sh = ((pid.wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 60) as usize) & (COMPACT_SHARDS - 1);
        self.shards[sh].get_or_insert_mut(pid)
    }

    pub(crate) fn merge_from(&mut self, other: &Self) {
        for (d, s) in self.shards.iter_mut().zip(other.shards.iter()) {
            d.merge_from(s);
        }
    }
}

pub(crate) enum CompactAccSink {
    Dense(DenseCompactAccs),
    Sharded(ShardedCompactAccs),
}

impl CompactAccSink {
    pub(crate) fn new(use_dense: bool, max_pid: usize, n_stats: usize) -> Self {
        if use_dense {
            Self::Dense(DenseCompactAccs::new(max_pid, n_stats))
        } else {
            Self::Sharded(ShardedCompactAccs::new(n_stats))
        }
    }

    #[inline]
    pub(crate) fn get_or_insert_mut(&mut self, pid: u64) -> &mut [CompactFreqAcc] {
        match self {
            Self::Dense(d) => d.get_or_insert_mut(pid),
            Self::Sharded(s) => s.get_or_insert_mut(pid),
        }
    }

    pub(crate) fn merge_from(&mut self, other: &Self) {
        match (self, other) {
            (Self::Dense(d), Self::Dense(o)) => d.merge_from(o),
            (Self::Sharded(s), Self::Sharded(o)) => s.merge_from(o),
            _ => unreachable!("mismatched CompactAccSink variants"),
        }
    }

    pub(crate) fn into_result(
        self,
        stat_slot_for_req: Vec<usize>,
        is_count_slot: Vec<bool>,
    ) -> CompactPerPlayerResult {
        match self {
            Self::Dense(d) => {
                let mut overflow = FastU64Map::default();
                for (i, &pid) in d.overflow.pids.iter().enumerate() {
                    overflow.insert(pid, i);
                }
                let count = d
                    .touched
                    .iter()
                    .map(|w| w.count_ones() as usize)
                    .sum::<usize>()
                    + overflow.len();
                CompactPerPlayerResult {
                    n_stats: d.n_stats,
                    stat_slot_for_req,
                    is_count_slot,
                    total_players: count,
                    inner: CompactPerPlayerStorage::Dense {
                        data: d.data,
                        remaining: d.touched,
                        max_pid: d.max_pid,
                        overflow,
                        overflow_arena: d.overflow.arena,
                    },
                }
            }
            Self::Sharded(s) => {
                let total_players: usize = s.shards.iter().map(|m| m.pids.len()).sum();
                let n = s.n_stats;
                let mut index = FastU64Map::default();
                index.reserve(total_players);
                let mut arena = Vec::with_capacity(total_players * n);
                let mut next_idx = 0usize;
                for sh in s.shards {
                    for (i, pid) in sh.pids.into_iter().enumerate() {
                        index.insert(pid, next_idx);
                        next_idx += 1;
                        arena.extend_from_slice(&sh.arena[i * n..(i + 1) * n]);
                    }
                }
                CompactPerPlayerResult {
                    n_stats: n,
                    stat_slot_for_req,
                    is_count_slot,
                    total_players,
                    inner: CompactPerPlayerStorage::Sparse { index, arena },
                }
            }
        }
    }
}

pub(crate) trait PerPlayerAccProvider<A> {
    fn get_or_insert_mut(&mut self, pid: u64) -> &mut [A];
}

impl PerPlayerAccProvider<CompactFreqAcc> for CompactAccSink {
    #[inline]
    fn get_or_insert_mut(&mut self, pid: u64) -> &mut [CompactFreqAcc] {
        CompactAccSink::get_or_insert_mut(self, pid)
    }
}

enum CompactPerPlayerStorage {
    Dense {
        data: Vec<CompactFreqAcc>,
        remaining: Vec<u64>,
        max_pid: usize,
        overflow: FastU64Map<usize>,
        overflow_arena: Vec<CompactFreqAcc>,
    },
    Sparse {
        index: FastU64Map<usize>,
        arena: Vec<CompactFreqAcc>,
    },
}

pub struct CompactPerPlayerResult {
    n_stats: usize,
    stat_slot_for_req: Vec<usize>,
    is_count_slot: Vec<bool>,
    total_players: usize,
    inner: CompactPerPlayerStorage,
}

impl CompactPerPlayerResult {
    pub(crate) fn empty(stat_slot_for_req: Vec<usize>, is_count_slot: Vec<bool>, n_stats: usize) -> Self {
        Self {
            n_stats,
            stat_slot_for_req,
            is_count_slot,
            total_players: 0,
            inner: CompactPerPlayerStorage::Sparse {
                index: FastU64Map::default(),
                arena: Vec::new(),
            },
        }
    }

    pub fn len(&self) -> usize {
        self.total_players
    }

    pub fn is_empty(&self) -> bool {
        self.total_players == 0
    }

    pub fn player_ids(&self) -> Vec<u64> {
        let mut out = Vec::with_capacity(self.total_players);
        match &self.inner {
            CompactPerPlayerStorage::Dense {
                remaining,
                overflow,
                ..
            } => {
                for (wi, &word) in remaining.iter().enumerate() {
                    let mut w = word;
                    let base = wi << 6;
                    while w != 0 {
                        let b = w.trailing_zeros() as usize;
                        w &= w - 1;
                        out.push((base + b) as u64);
                    }
                }
                out.extend(overflow.keys().copied());
            }
            CompactPerPlayerStorage::Sparse { index, .. } => {
                out.extend(index.keys().copied());
            }
        }
        out
    }

    #[inline]
    pub fn take_player_cells(&mut self, pid: u64, out_cells: &mut Vec<CompactStatCell>) -> bool {
        let n = self.n_stats;
        let slice: &[CompactFreqAcc] = match &mut self.inner {
            CompactPerPlayerStorage::Dense {
                data,
                remaining,
                max_pid,
                overflow,
                overflow_arena,
            } => {
                let p = pid as usize;
                if p <= *max_pid {
                    let mask = 1u64 << (p & 63);
                    let w = &mut remaining[p >> 6];
                    if (*w & mask) == 0 {
                        return false;
                    }
                    *w &= !mask;
                    &data[p * n..(p + 1) * n]
                } else if let Some(idx) = overflow.remove(&pid) {
                    &overflow_arena[idx * n..(idx + 1) * n]
                } else {
                    return false;
                }
            }
            CompactPerPlayerStorage::Sparse { index, arena } => {
                if let Some(idx) = index.remove(&pid) {
                    &arena[idx * n..(idx + 1) * n]
                } else {
                    return false;
                }
            }
        };
        out_cells.clear();
        for &slot in &self.stat_slot_for_req {
            out_cells.push(slice[slot].to_cell(self.is_count_slot[slot]));
        }
        true
    }

    pub fn for_each_remaining<F: FnMut(u64, &[CompactStatCell])>(&mut self, mut f: F) {
        let n = self.n_stats;
        let mut buf = Vec::with_capacity(self.stat_slot_for_req.len());
        match &mut self.inner {
            CompactPerPlayerStorage::Dense {
                data,
                remaining,
                overflow,
                overflow_arena,
                ..
            } => {
                for (wi, word) in remaining.iter_mut().enumerate() {
                    let mut w = *word;
                    if w == 0 {
                        continue;
                    }
                    *word = 0;
                    let base = wi << 6;
                    while w != 0 {
                        let b = w.trailing_zeros() as usize;
                        w &= w - 1;
                        let p = base + b;
                        let slice = &data[p * n..(p + 1) * n];
                        buf.clear();
                        for &slot in &self.stat_slot_for_req {
                            buf.push(slice[slot].to_cell(self.is_count_slot[slot]));
                        }
                        f(p as u64, &buf);
                    }
                }
                for (pid, idx) in overflow.drain() {
                    let slice = &overflow_arena[idx * n..(idx + 1) * n];
                    buf.clear();
                    for &slot in &self.stat_slot_for_req {
                        buf.push(slice[slot].to_cell(self.is_count_slot[slot]));
                    }
                    f(pid, &buf);
                }
            }
            CompactPerPlayerStorage::Sparse { index, arena } => {
                for (pid, idx) in index.drain() {
                    let slice = &arena[idx * n..(idx + 1) * n];
                    buf.clear();
                    for &slot in &self.stat_slot_for_req {
                        buf.push(slice[slot].to_cell(self.is_count_slot[slot]));
                    }
                    f(pid, &buf);
                }
            }
        }
    }
}

// ============================================================================
// Full StatAccumulator Dense/Sharded Per-Player Slabs (Zero-SipHash, O(1) Lookup)
// ============================================================================

pub(crate) struct FlatPlayerAccMap {
    pub index: FastU64Map<u32>,
    pub pids: Vec<u64>,
    pub arena: Vec<StatAccumulator>,
    pub n_stats: usize,
}

impl FlatPlayerAccMap {
    pub(crate) fn new(n_stats: usize) -> Self {
        Self {
            index: FastU64Map::default(),
            pids: Vec::new(),
            arena: Vec::new(),
            n_stats,
        }
    }

    #[inline]
    pub(crate) fn is_empty(&self) -> bool {
        self.pids.is_empty()
    }

    #[inline]
    pub(crate) fn get_or_insert_mut(&mut self, pid: u64) -> &mut [StatAccumulator] {
        let n = self.n_stats;
        if let Some(&idx) = self.index.get(&pid) {
            let off = (idx as usize) * n;
            return &mut self.arena[off..off + n];
        }
        let idx = self.pids.len() as u32;
        self.index.insert(pid, idx);
        self.pids.push(pid);
        let off = self.arena.len();
        self.arena.resize(off + n, StatAccumulator::default());
        &mut self.arena[off..off + n]
    }

    pub(crate) fn merge_from(&mut self, other: &Self) {
        let n = self.n_stats;
        for (i, &pid) in other.pids.iter().enumerate() {
            let src = &other.arena[i * n..(i + 1) * n];
            let dst = self.get_or_insert_mut(pid);
            for (d, s) in dst.iter_mut().zip(src.iter()) {
                d.merge(s);
            }
        }
    }
}

pub(crate) struct DensePlayerAccs {
    pub data: Vec<StatAccumulator>,
    pub touched: Vec<u64>,
    pub max_pid: usize,
    pub n_stats: usize,
    pub overflow: FlatPlayerAccMap,
}

impl DensePlayerAccs {
    pub(crate) fn new(max_pid: usize, n_stats: usize) -> Self {
        Self {
            data: vec![StatAccumulator::default(); (max_pid + 1) * n_stats],
            touched: vec![0u64; (max_pid >> 6) + 1],
            max_pid,
            n_stats,
            overflow: FlatPlayerAccMap::new(n_stats),
        }
    }

    #[inline]
    pub(crate) fn get_or_insert_mut(&mut self, pid: u64) -> &mut [StatAccumulator] {
        let p = pid as usize;
        if p <= self.max_pid {
            self.touched[p >> 6] |= 1u64 << (p & 63);
            let off = p * self.n_stats;
            &mut self.data[off..off + self.n_stats]
        } else {
            self.overflow.get_or_insert_mut(pid)
        }
    }

    pub(crate) fn merge_from(&mut self, other: &Self) {
        let n = self.n_stats;
        for (wi, &word) in other.touched.iter().enumerate() {
            if word == 0 {
                continue;
            }
            self.touched[wi] |= word;
            let mut w = word;
            let base = wi << 6;
            while w != 0 {
                let b = w.trailing_zeros() as usize;
                w &= w - 1;
                let off = (base + b) * n;
                for k in 0..n {
                    self.data[off + k].merge(&other.data[off + k]);
                }
            }
        }
        if !other.overflow.is_empty() {
            for (i, &pid) in other.overflow.pids.iter().enumerate() {
                let src = &other.overflow.arena[i * n..(i + 1) * n];
                let dst = self.overflow.get_or_insert_mut(pid);
                for (d, s) in dst.iter_mut().zip(src.iter()) {
                    d.merge(s);
                }
            }
        }
    }
}

pub(crate) struct ShardedPlayerAccs {
    pub shards: Vec<FlatPlayerAccMap>,
    pub n_stats: usize,
}

impl ShardedPlayerAccs {
    pub(crate) fn new(n_stats: usize) -> Self {
        Self {
            shards: (0..COMPACT_SHARDS)
                .map(|_| FlatPlayerAccMap::new(n_stats))
                .collect(),
            n_stats,
        }
    }

    #[inline]
    pub(crate) fn get_or_insert_mut(&mut self, pid: u64) -> &mut [StatAccumulator] {
        let sh = ((pid.wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 60) as usize) & (COMPACT_SHARDS - 1);
        self.shards[sh].get_or_insert_mut(pid)
    }

    pub(crate) fn merge_from(&mut self, other: &Self) {
        for (d, s) in self.shards.iter_mut().zip(other.shards.iter()) {
            d.merge_from(s);
        }
    }
}

pub(crate) enum PlayerAccSink {
    Dense(DensePlayerAccs),
    Sharded(ShardedPlayerAccs),
}

impl PlayerAccSink {
    pub(crate) fn new(use_dense: bool, max_pid: usize, n_stats: usize) -> Self {
        if use_dense {
            Self::Dense(DensePlayerAccs::new(max_pid, n_stats))
        } else {
            Self::Sharded(ShardedPlayerAccs::new(n_stats))
        }
    }

    #[inline]
    pub(crate) fn get_or_insert_mut(&mut self, pid: u64) -> &mut [StatAccumulator] {
        match self {
            Self::Dense(d) => d.get_or_insert_mut(pid),
            Self::Sharded(s) => s.get_or_insert_mut(pid),
        }
    }
}

impl PerPlayerAccProvider<StatAccumulator> for PlayerAccSink {
    #[inline]
    fn get_or_insert_mut(&mut self, pid: u64) -> &mut [StatAccumulator] {
        PlayerAccSink::get_or_insert_mut(self, pid)
    }
}

impl PlayerAccSink {

    pub(crate) fn merge_from(&mut self, other: &Self) {
        match (self, other) {
            (Self::Dense(d), Self::Dense(o)) => d.merge_from(o),
            (Self::Sharded(s), Self::Sharded(o)) => s.merge_from(o),
            _ => unreachable!("mismatched PlayerAccSink variants"),
        }
    }

    pub(crate) fn into_entries(self) -> Vec<(u64, Vec<StatAccumulator>)> {
        match self {
            Self::Dense(d) => {
                let n = d.n_stats;
                let mut out = Vec::new();
                for (wi, &word) in d.touched.iter().enumerate() {
                    let mut w = word;
                    let base = wi << 6;
                    while w != 0 {
                        let b = w.trailing_zeros() as usize;
                        w &= w - 1;
                        let p = base + b;
                        out.push((p as u64, d.data[p * n..(p + 1) * n].to_vec()));
                    }
                }
                for (i, pid) in d.overflow.pids.into_iter().enumerate() {
                    out.push((pid, d.overflow.arena[i * n..(i + 1) * n].to_vec()));
                }
                out
            }
            Self::Sharded(s) => {
                let n = s.n_stats;
                let total: usize = s.shards.iter().map(|m| m.pids.len()).sum();
                let mut out = Vec::with_capacity(total);
                for sh in s.shards {
                    for (i, pid) in sh.pids.into_iter().enumerate() {
                        out.push((pid, sh.arena[i * n..(i + 1) * n].to_vec()));
                    }
                }
                out
            }
        }
    }
}

// ============================================================================
// Single-Pass Multi-Subject Query Router (for Research Compare / Spot Maps)
// ============================================================================

/// One subject + filter slice for [`crate::StatEngine::compute_multi_subject_cancellable`].
pub struct MultiSubjectQuery<'a> {
    pub subject: &'a Subject,
    pub filter: &'a QueryFilter,
}

#[derive(Copy, Clone, Debug)]
struct PlayerSubjectEntry {
    query_idx: u32,
    min_ts: Option<i64>,
    max_ts: Option<i64>,
}

/// Routes each `(hand, seat)` in O(1) to the exact subset of `MultiSubjectQuery` indices it matches.
pub(crate) struct SubjectRouter {
    pub compiled_filters: Vec<CompiledFilter>,
    /// Query indices whose subject is `AllPlayers` or `RoomFilter` (filtered via `compiled_filters[q]`).
    pub pool_queries: Vec<u32>,
    /// `player_id -> Vec<(query_idx, min_ts, max_ts)>` for `SinglePlayer`, `Alias`, `Cohort` queries.
    player_routes: FastU64Map<Vec<PlayerSubjectEntry>>,
    pub has_pool_query: bool,
    pub any_only_with_hole_cards: bool,
    pub any_decision_stack_filter: bool,
    pub any_needs_starting_eff_stack: bool,
    #[allow(dead_code)]
    pub all_same_allin_mode: bool,
}

impl SubjectRouter {
    pub(crate) fn build(queries: &[MultiSubjectQuery<'_>]) -> Self {
        let mut compiled_filters = Vec::with_capacity(queries.len());
        let mut pool_queries = Vec::new();
        let mut player_routes: FastU64Map<Vec<PlayerSubjectEntry>> = FastU64Map::default();
        let mut any_only_with_hole_cards = false;
        let mut any_decision_stack_filter = false;
        let mut any_needs_starting_eff_stack = false;
        let first_mode = queries.first().map(|q| q.filter.allin_mode);
        let mut all_same_allin_mode = true;

        for (qi, q) in queries.iter().enumerate() {
            let cf = q.filter.compile(q.subject);
            any_only_with_hole_cards |= cf.only_with_hole_cards;
            any_decision_stack_filter |= cf.has_decision_stack_filter();
            any_needs_starting_eff_stack |= cf.needs_starting_eff_stack();
            if first_mode.is_some_and(|m| m != q.filter.allin_mode) {
                all_same_allin_mode = false;
            }
            compiled_filters.push(cf);

            match q.subject.explicit_members() {
                Some(members) => {
                    for m in members {
                        player_routes
                            .entry(m.player_id)
                            .or_default()
                            .push(PlayerSubjectEntry {
                                query_idx: qi as u32,
                                min_ts: m.min_timestamp_utc,
                                max_ts: m.max_timestamp_utc,
                            });
                    }
                }
                None => {
                    pool_queries.push(qi as u32);
                }
            }
        }

        let has_pool_query = !pool_queries.is_empty();
        Self {
            compiled_filters,
            pool_queries,
            player_routes,
            has_pool_query,
            any_only_with_hole_cards,
            any_decision_stack_filter,
            any_needs_starting_eff_stack,
            all_same_allin_mode,
        }
    }

    #[inline]
    pub(crate) fn segment_may_match_any(&self, hdr: &pd_model::SegmentHeader) -> bool {
        if self.compiled_filters.iter().all(|f| !f.segment_may_match(hdr)) {
            return false;
        }
        if self.has_pool_query {
            return true;
        }
        self.player_routes
            .keys()
            .any(|&pid| hdr.bloom_may_contain(pid))
    }

    #[inline]
    pub(crate) fn player_may_match_any(&self, player_id: u64) -> bool {
        self.has_pool_query || self.player_routes.contains_key(&player_id)
    }

    /// Appends every distinct `query_idx` matching `(hand, rec)` into `out` (cleared first).
    /// When `apply_overlays` is true and overlays haven't been applied yet, checks `matches_hand_non_card`;
    /// otherwise checks full `matches_hand`.
    #[inline]
    pub(crate) fn match_queries(
        &self,
        hand: &HandRec,
        rec: &PlayerHandRec,
        non_card_only: bool,
        out: &mut Vec<u32>,
    ) {
        out.clear();
        for &qi in &self.pool_queries {
            let cf = &self.compiled_filters[qi as usize];
            let ok = if non_card_only {
                cf.matches_hand_non_card(hand, rec)
            } else {
                cf.matches_hand(hand, rec)
            };
            if ok {
                out.push(qi);
            }
        }
        if let Some(entries) = self.player_routes.get(&rec.player_id) {
            let mut last_pushed = u32::MAX;
            for e in entries {
                if e.query_idx == last_pushed {
                    continue;
                }
                if let Some(lo) = e.min_ts {
                    if hand.timestamp_utc < lo {
                        continue;
                    }
                }
                if let Some(hi) = e.max_ts {
                    if hand.timestamp_utc > hi {
                        continue;
                    }
                }
                let cf = &self.compiled_filters[e.query_idx as usize];
                let ok = if non_card_only {
                    cf.matches_hand_non_card(hand, rec)
                } else {
                    cf.matches_hand(hand, rec)
                };
                if ok {
                    out.push(e.query_idx);
                    last_pushed = e.query_idx;
                }
            }
        }
    }
}
