use bytemuck::{Pod, Zeroable};

/// Fixed-size `#[repr(C)]` binary record stored in `segments/seg_XXXXXX/hands.bin` (`mmap`-ready).
/// Size: 128 bytes, naturally aligned to 8 bytes.
#[repr(C)]
#[derive(Copy, Clone, Debug, Pod, Zeroable)]
pub struct HandRec {
    pub hand_uid: u64,
    pub dedup_key: u64,
    pub timestamp_utc: i64,
    pub sb_units: i64,
    pub bb_units: i64,
    pub ante_units: i64,
    pub straddle_units: i64,
    pub rake_units: i64,
    pub splash_units: i64,
    pub event_offset: u64,
    pub upload_id: u32,
    pub flags: u32,
    pub buyin_cents: i32,
    pub bounty_pool_cents: i32,
    pub event_count: u16,
    pub tournament_level: i16,
    pub room_id: u8,
    pub game_type: u8,
    pub format: u8,
    pub currency: u8,
    pub table_max: u8,
    pub n_players: u8,
    pub button_seat: u8,
    pub num_boards: u8,
    pub board_lens: [u8; 3],
    /// Buy-in currency (`Currency as u8`, occupies legacy zero `_pad0` byte without shifting 136-byte layout).
    pub buyin_currency: u8,
    /// Up to 3 boards x 5 cards (R4S `0..51`, `0xFF` = absent).
    pub boards: [u8; 15],
    pub _pad1: u8,
    /// Precomputed board texture bitflags for primary board (flop/turn/river).
    pub board_texture_bits: u32,
    /// Index into `raw_index.bin` within this segment.
    pub raw_entry_idx: u32,
}

const _: () = assert!(std::mem::size_of::<HandRec>() == 136);

impl HandRec {
    /// True when the tournament buy-in is genuinely known (either `buyin_cents > 0` or flagged `BUYIN_KNOWN`, e.g. true freeroll `$0`).
    #[inline]
    pub fn buyin_is_known(&self) -> bool {
        self.buyin_cents > 0 || (self.flags & crate::hand_flags::BUYIN_KNOWN) != 0
    }

    /// Tournament buy-in converted to approximate USD cents (`Currency::buyin_to_usd_cents`).
    #[inline]
    pub fn buyin_usd_cents(&self) -> i32 {
        crate::Currency::from_u8(self.buyin_currency).buyin_to_usd_cents(self.buyin_cents)
    }

    #[inline]
    pub fn battle_royale_stage(&self) -> Option<crate::BattleRoyaleStage> {
        if crate::GameFormat::from_u8(self.format) == crate::GameFormat::BattleRoyale {
            Some(crate::BattleRoyaleStage::from_table_max(self.table_max))
        } else {
            None
        }
    }

    /// Canonical active-bounty check across all formats.
    /// For `BattleRoyale`, bounties are active ONLY on the Mystery FT (`table_max >= 6`)
    /// or when an explicit `bounty_pool_cents > 0` is present — fixes legacy `.pddb`s
    /// where `HAS_PKO` was unconditionally stamped onto 5-max Rush / 2-4-max Flipout hands.
    #[inline]
    pub fn has_bounty(&self) -> bool {
        match crate::GameFormat::from_u8(self.format) {
            crate::GameFormat::Pko | crate::GameFormat::MysteryBounty => true,
            crate::GameFormat::BattleRoyale => self.table_max >= 6 || self.bounty_pool_cents > 0,
            _ => (self.flags & crate::hand_flags::HAS_PKO) != 0 || self.bounty_pool_cents > 0,
        }
    }
}

/// Fixed-size `#[repr(C)]` EventV2 binary record stored in `segments/seg_XXXXXX/events.bin`.
/// Size: 96 bytes, naturally aligned to 8 bytes.
#[repr(C)]
#[derive(Copy, Clone, Debug, Pod, Zeroable)]
pub struct EventV2Rec {
    pub actor_seat: u8,
    pub street: u8,
    pub action: u8,
    pub action_num_on_street: u8,
    pub active_players_with_chips: u8,
    pub players_in_pot: u8,
    pub aggressor_seat: u8,
    pub board_idx: u8,
    pub flags: u32,
    pub time_ms: u32,
    pub amount: i64,
    pub total_street_bet: i64,
    pub effective_amount: i64,
    pub pot_before: i64,
    pub street_initial_pot: i64,
    pub prev_bet_increment: i64,
    pub own_stack_before: i64,
    pub eff_stack_at_decision: i64,
    pub eff_stack_vpiped: i64,
    pub actor_invested_before: i64,
}

const _: () = assert!(std::mem::size_of::<EventV2Rec>() == 96);

/// Fixed-size `#[repr(C)]` player projection record stored in `player_hands.bin` (sorted by `player_id`).
/// Size: 96 bytes, naturally aligned to 8 bytes.
#[repr(C)]
#[derive(Copy, Clone, Debug, Pod, Zeroable)]
pub struct PlayerHandRec {
    pub player_id: u64,
    pub hand_uid: u64,
    pub hand_local_idx: u32,
    pub upload_id: u32,
    pub starting_stack: i64,
    pub bounty_units: i64,
    pub net_units: i64,
    pub ev_net_units: i64,
    pub rake_units: i64,
    pub splash_units: i64,
    pub preflop_flags: u64,
    pub seat_idx: u8,
    pub seat_no: u8,
    pub position: u8,
    pub hole_len: u8,
    pub hole_cards: [u8; 6],
    pub flop_hand_class: u8,
    pub turn_hand_class: u8,
    pub river_hand_class: u8,
    pub _pad: [u8; 3],
}

const _: () = assert!(std::mem::size_of::<PlayerHandRec>() == 96);

/// CSR index entry per `player_id` inside a segment (`player_csr.idx`).
#[repr(C)]
#[derive(Copy, Clone, Debug, Pod, Zeroable)]
pub struct PlayerCsrEntry {
    pub player_id: u64,
    pub offset: u64,
    pub count: u32,
    pub _pad: u32,
}

const _: () = assert!(std::mem::size_of::<PlayerCsrEntry>() == 24);

/// Raw text block index entry inside a segment (`raw_index.bin`).
#[repr(C)]
#[derive(Copy, Clone, Debug, Pod, Zeroable)]
pub struct RawIndexEntry {
    pub block_offset: u64,
    pub block_compressed_len: u32,
    pub block_uncompressed_len: u32,
    pub in_block_offset: u32,
    pub raw_len: u32,
}

const _: () = assert!(std::mem::size_of::<RawIndexEntry>() == 24);

/// Binary segment header (`header.bin`).
#[repr(C)]
#[derive(Copy, Clone, Debug, Pod, Zeroable)]
pub struct SegmentHeader {
    pub magic: [u8; 8], // b"PDDBSEG1"
    pub version: u32,
    pub segment_id: u32,
    pub n_hands: u64,
    pub n_events: u64,
    pub n_player_hands: u64,
    pub n_unique_players: u64,
    pub min_timestamp_utc: i64,
    pub max_timestamp_utc: i64,
    pub min_bb_units: i64,
    pub max_bb_units: i64,
    pub room_mask: u32,
    pub game_mask: u32,
    pub format_mask: u32,
    pub upload_id: u32,
    /// 2048-bit Bloom filter over `player_id`s in this segment for O(1) segment pruning.
    pub player_bloom: [u64; 32],
}

pub const SEGMENT_MAGIC: [u8; 8] = *b"PDDBSEG1";
pub const SEGMENT_VERSION: u32 = 1;

/// Standard 48-byte header shared by all per-segment columnar sidecar files (`seg_XXXXXX/*.bin`).
/// Naturally 8-byte aligned so payload columns starting at byte 48 are `bytemuck::cast_slice`-ready.
/// Validates magic, format version, segment identity, and exact record counts against `header.bin`.
#[repr(C)]
#[derive(Copy, Clone, Debug, Eq, PartialEq, Pod, Zeroable)]
pub struct SidecarHeader {
    pub magic: [u8; 8],
    pub version: u32,
    pub segment_id: u32,
    pub n_hands: u64,
    pub n_events: u64,
    pub n_player_hands: u64,
    pub flags: u32,
    pub reserved: u32,
}

const _: () = assert!(std::mem::size_of::<SidecarHeader>() == 48);

impl SidecarHeader {
    #[inline]
    pub fn from_segment_header(
        seg: &SegmentHeader,
        magic: [u8; 8],
        version: u32,
        flags: u32,
    ) -> Self {
        Self {
            magic,
            version,
            segment_id: seg.segment_id,
            n_hands: seg.n_hands,
            n_events: seg.n_events,
            n_player_hands: seg.n_player_hands,
            flags,
            reserved: 0,
        }
    }

    #[inline]
    pub fn matches_segment(
        &self,
        seg: &SegmentHeader,
        expected_magic: [u8; 8],
        expected_version: u32,
    ) -> bool {
        self.magic == expected_magic
            && self.version == expected_version
            && self.segment_id == seg.segment_id
            && self.n_hands == seg.n_hands
            && self.n_events == seg.n_events
            && self.n_player_hands == seg.n_player_hands
    }
}

/// Bitflags packed into the high byte of [`SeatPacked`] for O(1) hot-loop checks
/// without touching `preflop_flags` or decompressing `player_hands.zst`.
pub mod seat_hot_flags {
    pub const SAW_FLOP: u8 = 1 << 0;
    pub const HAS_HOLE: u8 = 1 << 1;
    pub const WENT_TO_SD: u8 = 1 << 2;
    pub const WON_ANY_POT: u8 = 1 << 3;
    pub const WON_AT_SD: u8 = 1 << 4;
    pub const VPIP: u8 = 1 << 5;
    pub const PFR: u8 = 1 << 6;
    pub const WWSF_WON: u8 = 1 << 7;
}

/// Compact 4-byte packed seat descriptor stored in Section A of `hand_seats_hot.bin`:
/// - bits `0..8`: `seat_idx` (`u8`)
/// - bits `8..16`: `position` (`u8`, preserving `STRADDLE_POS_BIT`)
/// - bits `16..24`: `hole_len` (`u8`)
/// - bits `24..32`: `flags` (`u8`, see [`seat_hot_flags`])
#[repr(transparent)]
#[derive(Copy, Clone, Debug, Eq, PartialEq, Pod, Zeroable)]
pub struct SeatPacked(pub u32);

const _: () = assert!(std::mem::size_of::<SeatPacked>() == 4);

impl SeatPacked {
    #[inline]
    pub const fn new(seat_idx: u8, position: u8, hole_len: u8, flags: u8) -> Self {
        Self(
            (seat_idx as u32)
                | ((position as u32) << 8)
                | ((hole_len as u32) << 16)
                | ((flags as u32) << 24),
        )
    }

    #[inline]
    pub const fn from_player_hand(rec: &PlayerHandRec) -> Self {
        let pf = rec.preflop_flags;
        let mut flags = 0u8;
        if (pf & crate::pf_flags::SAW_FLOP) != 0 {
            flags |= seat_hot_flags::SAW_FLOP;
        }
        if rec.hole_len > 0 || (pf & crate::pf_flags::HAS_HOLE_CARDS) != 0 {
            flags |= seat_hot_flags::HAS_HOLE;
        }
        if (pf & crate::pf_flags::WENT_TO_SD) != 0 {
            flags |= seat_hot_flags::WENT_TO_SD;
        }
        if (pf & crate::pf_flags::WON_ANY_POT) != 0 {
            flags |= seat_hot_flags::WON_ANY_POT;
        }
        if (pf & crate::pf_flags::WON_AT_SD) != 0 {
            flags |= seat_hot_flags::WON_AT_SD;
        }
        if (pf & crate::pf_flags::VPIP) != 0 {
            flags |= seat_hot_flags::VPIP;
        }
        if (pf & crate::pf_flags::PFR) != 0 {
            flags |= seat_hot_flags::PFR;
        }
        if (pf & crate::pf_flags::WWSF_WON) != 0 {
            flags |= seat_hot_flags::WWSF_WON;
        }
        Self::new(rec.seat_idx, rec.position, rec.hole_len, flags)
    }

    #[inline]
    pub const fn seat_idx(self) -> u8 {
        (self.0 & 0xFF) as u8
    }

    #[inline]
    pub const fn position(self) -> u8 {
        ((self.0 >> 8) & 0xFF) as u8
    }

    #[inline]
    pub const fn hole_len(self) -> u8 {
        ((self.0 >> 16) & 0xFF) as u8
    }

    #[inline]
    pub const fn flags(self) -> u8 {
        ((self.0 >> 24) & 0xFF) as u8
    }

    #[inline]
    pub const fn saw_flop(self) -> bool {
        (self.flags() & seat_hot_flags::SAW_FLOP) != 0
    }

    #[inline]
    pub const fn has_hole(self) -> bool {
        (self.flags() & seat_hot_flags::HAS_HOLE) != 0
    }

    #[inline]
    pub const fn went_to_sd(self) -> bool {
        (self.flags() & seat_hot_flags::WENT_TO_SD) != 0
    }

    #[inline]
    pub const fn won_any_pot(self) -> bool {
        (self.flags() & seat_hot_flags::WON_ANY_POT) != 0
    }

    #[inline]
    pub const fn won_at_sd(self) -> bool {
        (self.flags() & seat_hot_flags::WON_AT_SD) != 0
    }

    #[inline]
    pub const fn vpip(self) -> bool {
        (self.flags() & seat_hot_flags::VPIP) != 0
    }

    #[inline]
    pub const fn pfr(self) -> bool {
        (self.flags() & seat_hot_flags::PFR) != 0
    }

    #[inline]
    pub const fn wwsf_won(self) -> bool {
        (self.flags() & seat_hot_flags::WWSF_WON) != 0
    }
}

/// 24-byte financial/stack seat record stored in Section B of `hand_seats_hot.bin`.
/// Naturally 8-byte aligned; paged in only when queries inspect financial/graph/stack fields.
#[repr(C)]
#[derive(Copy, Clone, Debug, Eq, PartialEq, Pod, Zeroable)]
pub struct SeatFinRec {
    pub net_units: i64,
    pub ev_net_units: i64,
    pub starting_stack: i64,
}

const _: () = assert!(std::mem::size_of::<SeatFinRec>() == 24);

impl SeatFinRec {
    #[inline]
    pub const fn from_player_hand(rec: &PlayerHandRec) -> Self {
        Self {
            net_units: rec.net_units,
            ev_net_units: rec.ev_net_units,
            starting_stack: rec.starting_stack,
        }
    }
}

impl SegmentHeader {
    #[inline]
    pub fn bloom_insert(&mut self, player_id: u64) {
        let h1 = player_id.wrapping_mul(0x9E37_79B9_7F4A_7C15);
        let h2 = (player_id ^ (player_id >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        for k in 0..3u64 {
            let bit = (h1.wrapping_add(k.wrapping_mul(h2)) >> 53) as usize & 2047;
            self.player_bloom[bit >> 6] |= 1u64 << (bit & 63);
        }
    }

    #[inline]
    pub fn bloom_may_contain(&self, player_id: u64) -> bool {
        let h1 = player_id.wrapping_mul(0x9E37_79B9_7F4A_7C15);
        let h2 = (player_id ^ (player_id >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        for k in 0..3u64 {
            let bit = (h1.wrapping_add(k.wrapping_mul(h2)) >> 53) as usize & 2047;
            if (self.player_bloom[bit >> 6] & (1u64 << (bit & 63))) == 0 {
                return false;
            }
        }
        true
    }
}
