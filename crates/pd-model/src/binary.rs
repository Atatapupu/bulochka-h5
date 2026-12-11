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
