use crate::error::{Result, StatsError};
use pd_model::{
    hand_flags, pf_flags, BattleRoyaleStage, Currency, GameFormat, GameType, HandRec,
    PlayerHandRec, Position, Room, SegmentHeader, Units,
};

#[inline]
pub fn canonical_table_position_parts(
    raw_position: u8,
    n_players: u8,
    hand_flags: u32,
    preflop_flags: u64,
) -> u8 {
    if n_players <= 2 {
        return raw_position;
    }
    let has_dead_sb = (hand_flags & hand_flags::HAS_DEAD_SB) != 0
        || (preflop_flags & pf_flags::DEAD_SB_HAND) != 0;
    let m = if has_dead_sb {
        n_players.saturating_sub(2)
    } else {
        n_players.saturating_sub(3)
    };
    match (m, Position::from_u8(raw_position)) {
        (4, Position::Utg) => Position::Utg2 as u8,
        (5, Position::Utg) => Position::Utg1 as u8,
        (5, Position::Utg1) => Position::Utg2 as u8,
        _ => raw_position,
    }
}

#[inline]
fn is_short_deck_btn_blind_hand(hand: &HandRec, player: &PlayerHandRec) -> bool {
    hand.game_type == GameType::ShortDeck as u8
        && hand.sb_units == 0
        && (player.preflop_flags & pf_flags::SB_ON_BTN) == 0
}

#[inline]
fn canonical_sd_btn_blind_position(raw_position: u8, n_players: u8) -> u8 {
    let m = n_players.saturating_sub(1);
    match (m, Position::from_u8(raw_position)) {
        (4, Position::Utg) => Position::Utg2 as u8,
        (5, Position::Utg) => Position::Utg1 as u8,
        (5, Position::Utg1) => Position::Utg2 as u8,
        _ => raw_position,
    }
}

/// Normalize `PlayerHandRec::position` backwards from BTN for 7/8-max tables (`m = 4` -> `UTG+2`,
/// `m = 5` -> `UTG+1, UTG+2`) while preserving `BTN` on HU tables for visual table rendering.
#[inline]
pub fn canonical_table_position(hand: &HandRec, player: &PlayerHandRec) -> u8 {
    if is_short_deck_btn_blind_hand(hand, player) {
        return canonical_sd_btn_blind_position(player.position, hand.n_players);
    }
    canonical_table_position_parts(
        player.position,
        hand.n_players,
        hand.flags,
        player.preflop_flags,
    )
}

/// Normalize `PlayerHandRec::position` to canonical `hh888` seat naming:
/// - HU (`n_players == 2`): button / SB poster is labeled `Position::Sb` (excluded from `OPEN_LIMP_NO_SB`, counted in `RFI_SB`).
/// - Short Deck button-blind (`sb_units == 0`, no `SB_ON_BTN`): keeps `BTN` / `CO` without mapping `BTN -> SB`.
/// - 7/8-max (and 6/7-max dead-SB): non-blind seats are named backwards from BTN (`CO, HJ, LJ, UTG+2, UTG+1, UTG`),
///   so `m = 4` maps `Utg -> Utg2` and `m = 5` maps `Utg -> Utg1, Utg1 -> Utg2`.
#[inline]
pub fn canonical_hero_position(hand: &HandRec, player: &PlayerHandRec) -> u8 {
    if is_short_deck_btn_blind_hand(hand, player) {
        return canonical_sd_btn_blind_position(player.position, hand.n_players);
    }
    let pos = player.position;
    if hand.n_players == 2 && pos == Position::Btn as u8 {
        return Position::Sb as u8;
    }
    canonical_table_position(hand, player)
}
use pd_storage::{AliasRecord, CohortRecord, Database};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;

/// One player member inside an alias, with optional UTC timestamp window `[min, max]`.
#[derive(Clone, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub struct AliasMember {
    pub player_id: u64,
    #[serde(default)]
    pub min_timestamp_utc: Option<i64>,
    #[serde(default)]
    pub max_timestamp_utc: Option<i64>,
}

impl AliasMember {
    pub const fn unbounded(player_id: u64) -> Self {
        Self {
            player_id,
            min_timestamp_utc: None,
            max_timestamp_utc: None,
        }
    }

    pub const fn with_range(
        player_id: u64,
        min_timestamp_utc: Option<i64>,
        max_timestamp_utc: Option<i64>,
    ) -> Self {
        Self {
            player_id,
            min_timestamp_utc,
            max_timestamp_utc,
        }
    }

    #[inline]
    pub fn matches_timestamp(&self, ts: i64) -> bool {
        if let Some(lo) = self.min_timestamp_utc {
            if ts < lo {
                return false;
            }
        }
        if let Some(hi) = self.max_timestamp_utc {
            if ts > hi {
                return false;
            }
        }
        true
    }
}

/// Who the query is computed for: a single player, an alias (multiple accounts with optional date windows),
/// a cohort of `player_id`s, all players in a room filter, or every player in the database.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum Subject {
    SinglePlayer(u64),
    Alias {
        name: String,
        members: Vec<AliasMember>,
    },
    Cohort {
        name: Option<String>,
        player_ids: Vec<u64>,
    },
    RoomFilter(Vec<Room>),
    AllPlayers,
}

impl Subject {
    pub const fn player(player_id: u64) -> Self {
        Self::SinglePlayer(player_id)
    }

    pub fn alias(name: impl Into<String>, members: Vec<AliasMember>) -> Self {
        Self::Alias {
            name: name.into(),
            members,
        }
    }

    pub fn cohort(name: Option<String>, player_ids: Vec<u64>) -> Self {
        Self::Cohort { name, player_ids }
    }

    pub fn room(room: Room) -> Self {
        Self::RoomFilter(vec![room])
    }

    pub fn rooms(rooms: Vec<Room>) -> Self {
        Self::RoomFilter(rooms)
    }

    /// Resolve a persisted `AliasRecord` (`meta.sqlite`) into a `Subject::Alias`.
    /// Accepts `members_json` as either `[1, 2, 3]` or `[{"player_id": 1, "min_timestamp_utc": ..., "max_timestamp_utc": ...}]`
    /// or `[{"room_id": 1, "name": "Hero", "min_timestamp_utc": ..., "max_timestamp_utc": ...}]`.
    pub fn from_alias_record(db: &Database, rec: &AliasRecord) -> Result<Self> {
        let arr = pd_storage::parse_alias_members_array(&rec.name, &rec.members_json)
            .map_err(|e| StatsError::InvalidQuery(e.to_string()))?;
        let mut pairs: Vec<(u8, String)> = Vec::new();
        for item in &arr {
            let Some(obj) = item.as_object() else {
                continue;
            };
            let name_opt = pd_storage::resolve_alias_member_name(obj);
            if let (Some(room), Some(name)) = (pd_storage::resolve_alias_member_room(obj), name_opt) {
                pairs.push((room as u8, name.to_string()));
            }
        }
        let pid_map = if pairs.is_empty() {
            std::collections::HashMap::new()
        } else {
            db.resolve_players_batch(&pairs)?
        };
        let mut members = Vec::with_capacity(arr.len());
        for item in arr {
            if let Some(pid) = item.as_u64() {
                members.push(AliasMember::unbounded(pid));
            } else if let Some(obj) = item.as_object() {
                let min_ts = obj
                    .get("min_timestamp_utc")
                    .or_else(|| obj.get("from_ts"))
                    .and_then(|v| v.as_i64());
                let max_ts = obj
                    .get("max_timestamp_utc")
                    .or_else(|| obj.get("to_ts"))
                    .and_then(|v| v.as_i64());
                // Prefer portable `(room, name)` lookup against the ACTIVE database so global
                // aliases work reliably across any `.pddb` (where numeric `player_id` differs!).
                // Fall back to numeric `player_id` ONLY for legacy entries lacking `(room, name)`.
                let resolved_by_name = if let (Some(room), Some(name)) = (
                    pd_storage::resolve_alias_member_room(obj),
                    pd_storage::resolve_alias_member_name(obj),
                ) {
                    Some(pid_map.get(&(room as u8, name.to_ascii_lowercase())).copied())
                } else {
                    None
                };
                if let Some(pid_opt) = resolved_by_name {
                    if let Some(pid) = pid_opt {
                        members.push(AliasMember::with_range(pid, min_ts, max_ts));
                    }
                } else if let Some(pid) = obj.get("player_id").and_then(|v| v.as_u64()) {
                    members.push(AliasMember::with_range(pid, min_ts, max_ts));
                }
            }
        }
        Ok(Self::Alias {
            name: rec.name.clone(),
            members,
        })
    }

    /// Resolve a persisted `CohortRecord` (`meta.sqlite`) into a `Subject::Cohort`.
    pub fn from_cohort_record(rec: &CohortRecord) -> Result<Self> {
        let player_ids: Vec<u64> = serde_json::from_str(&rec.members_json)?;
        Ok(Self::Cohort {
            name: Some(rec.name.clone()),
            player_ids,
        })
    }

    /// Deduplicated explicit player targets with optional timestamp bounds, if the subject enumerates players.
    /// Merges duplicate/overlapping date windows for the same `player_id` so multi-member aliases never double-count!
    pub fn explicit_members(&self) -> Option<Vec<AliasMember>> {
        match self {
            Self::SinglePlayer(pid) => Some(vec![AliasMember::unbounded(*pid)]),
            Self::Alias { members, .. } => {
                let mut by_pid: std::collections::BTreeMap<u64, Vec<(i64, i64)>> =
                    std::collections::BTreeMap::new();
                for m in members {
                    let lo = m.min_timestamp_utc.unwrap_or(i64::MIN);
                    let hi = m.max_timestamp_utc.unwrap_or(i64::MAX);
                    if lo <= hi {
                        by_pid.entry(m.player_id).or_default().push((lo, hi));
                    }
                }
                let mut out = Vec::with_capacity(members.len());
                for (pid, mut ranges) in by_pid {
                    ranges.sort_unstable();
                    let mut merged: Vec<(i64, i64)> = Vec::with_capacity(ranges.len());
                    for (lo, hi) in ranges {
                        if let Some(last) = merged.last_mut() {
                            if lo <= last.1.saturating_add(1) {
                                last.1 = last.1.max(hi);
                                continue;
                            }
                        }
                        merged.push((lo, hi));
                    }
                    for (lo, hi) in merged {
                        out.push(AliasMember::with_range(
                            pid,
                            if lo == i64::MIN { None } else { Some(lo) },
                            if hi == i64::MAX { None } else { Some(hi) },
                        ));
                    }
                }
                Some(out)
            }
            Self::Cohort { player_ids, .. } => {
                let mut seen = HashSet::with_capacity(player_ids.len());
                let mut out = Vec::with_capacity(player_ids.len());
                for &pid in player_ids {
                    if seen.insert(pid) {
                        out.push(AliasMember::unbounded(pid));
                    }
                }
                Some(out)
            }
            Self::RoomFilter(_) | Self::AllPlayers => None,
        }
    }
}

/// The 4 canonical poker stack definitions (+ hand-start variants).
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub enum StackBasis {
    /// Player's own remaining stack at the decision moment (or starting stack on hand scope).
    OwnStack,
    /// Effective stack strictly at decision without lookahead: `min(own, max(live behind/aggressor))`.
    EffStackAtDecision,
    /// Effective stack among players who already put chips in voluntarily (`3B+CC` spots).
    EffStackVpiped,
    /// Pairwise postflop effective stack against the active opponent / aggressor.
    PairwisePostflop,
    /// Player's starting stack at beginning of hand (before posts).
    StartingOwnStack,
    /// Effective starting stack at beginning of hand: `min(own_start, max_other_start)`.
    StartingEffStack,
}

/// All-in classification mode: strict zero-remainder vs Hand2Note `<= 1.5 bb` remainder.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub enum AllInMode {
    /// Strictly `remaining == 0` (or covers all live opponents).
    #[default]
    Strict,
    /// Hand2Note mode: `remaining <= 1.5 bb` (or covers all live opponents).
    H2n15Bb,
}

pub(crate) const ALL_TOURNEY_FORMAT_MASK: u32 = (1u32 << (GameFormat::Mtt as u32))
    | (1u32 << (GameFormat::Pko as u32))
    | (1u32 << (GameFormat::MysteryBounty as u32))
    | (1u32 << (GameFormat::BlastSpin as u32))
    | (1u32 << (GameFormat::Sng as u32))
    | (1u32 << (GameFormat::Satellite as u32))
    | (1u32 << (GameFormat::Flipout as u32))
    | (1u32 << (GameFormat::BattleRoyale as u32))
    | (1u32 << (GameFormat::RocketDash as u32));

/// Stack window filter in big blinds using any of the canonical stack definitions.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StackFilter {
    pub basis: StackBasis,
    #[serde(default)]
    pub min_bb: Option<f64>,
    #[serde(default)]
    pub max_bb: Option<f64>,
    /// If true, upper bound is half-open (`< max_bb`); default false (`<= max_bb`).
    #[serde(default)]
    pub max_exclusive: bool,
}

impl StackFilter {
    pub fn between(basis: StackBasis, min_bb: Option<f64>, max_bb: Option<f64>) -> Self {
        Self {
            basis,
            min_bb,
            max_bb,
            max_exclusive: false,
        }
    }

    pub fn half_open(basis: StackBasis, min_bb: f64, max_bb: f64) -> Self {
        Self {
            basis,
            min_bb: Some(min_bb),
            max_bb: Some(max_bb),
            max_exclusive: true,
        }
    }

    #[inline]
    pub fn matches_bb(&self, stack_bb: f64) -> bool {
        if let Some(lo) = self.min_bb {
            if stack_bb < lo {
                return false;
            }
        }
        if let Some(hi) = self.max_bb {
            if self.max_exclusive {
                if stack_bb >= hi {
                    return false;
                }
            } else if stack_bb > hi {
                return false;
            }
        }
        true
    }
}

/// Global or per-stat query filter.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct QueryFilter {
    #[serde(default)]
    pub rooms: Vec<Room>,
    #[serde(default)]
    pub game_types: Vec<GameType>,
    #[serde(default)]
    pub game_formats: Vec<GameFormat>,
    /// Stakes range on `HandRec::bb_units` (in `1/10_000` units).
    #[serde(default)]
    pub min_bb_units: Option<Units>,
    #[serde(default)]
    pub max_bb_units: Option<Units>,
    /// Tournament blind level range on `HandRec::tournament_level` (matches only tournaments with `tournament_level > 0`).
    #[serde(default)]
    pub min_tournament_level: Option<i16>,
    #[serde(default)]
    pub max_tournament_level: Option<i16>,
    /// Tournament buy-in range in USD-equivalent cents (`HandRec::buyin_usd_cents()`).
    #[serde(default)]
    pub min_buyin_cents: Option<i32>,
    #[serde(default)]
    pub max_buyin_cents: Option<i32>,
    /// Match ONLY tournament hands whose buy-in is unknown (`!hand.buyin_is_known()`).
    #[serde(default)]
    pub only_unknown_buyin: bool,
    /// Optional currency filter: matches tournament `hand.buyin_currency`, falling back to
    /// `hand.currency` on non-tournament cash hands when `buyin_currency == Chips`.
    #[serde(default)]
    pub buyin_currencies: Vec<Currency>,
    /// UTC epoch seconds inclusive `[min, max]`.
    #[serde(default)]
    pub min_timestamp_utc: Option<i64>,
    #[serde(default)]
    pub max_timestamp_utc: Option<i64>,
    /// Table max seats (`HandRec::table_max`).
    #[serde(default)]
    pub min_table_max: Option<u8>,
    #[serde(default)]
    pub max_table_max: Option<u8>,
    /// Dealt players count (`HandRec::n_players`).
    #[serde(default)]
    pub min_players: Option<u8>,
    #[serde(default)]
    pub max_players: Option<u8>,
    /// Hero position filter (empty = all positions).
    #[serde(default)]
    pub positions: Vec<Position>,
    /// Stack filters supporting all 4 stack definitions (evaluated at hand or decision level as appropriate).
    #[serde(default)]
    pub stack_filters: Vec<StackFilter>,
    /// All-in mode toggle (`Strict` vs `H2n15Bb`).
    #[serde(default)]
    pub allin_mode: AllInMode,
    /// Exclude BB walks globally if true.
    #[serde(default)]
    pub exclude_walks: bool,
    /// Require hero hole cards to be known.
    #[serde(default)]
    pub only_with_hole_cards: bool,
    /// Board texture bitmask filters (`pd_equity::classify::board_bits`).
    #[serde(default)]
    pub board_texture_all: u32,
    #[serde(default)]
    pub board_texture_any: u32,
    #[serde(default)]
    pub board_texture_none: u32,
    /// Hand flag filters (`pd_model::hand_flags`).
    #[serde(default)]
    pub hand_flags_all: u32,
    #[serde(default)]
    pub hand_flags_none: u32,
    /// Battle Royale stage filter (`rush` / `flipout` / `mystery_ft`).
    #[serde(default)]
    pub battle_royale_stages: Vec<BattleRoyaleStage>,
    /// Optional tournament stage window `avg_table_stack / S0` (`min_stage_x`, `max_stage_x`).
    /// Evaluated lazily only when at least one bound is `Some`.
    #[serde(default)]
    pub min_stage_x: Option<f64>,
    #[serde(default)]
    pub max_stage_x: Option<f64>,
    /// Optional Mystery Bounty phase filter (`pre_bounty` / `active`).
    #[serde(default)]
    pub mystery_bounty_phase: Option<pd_model::MysteryBountyPhase>,
}

impl QueryFilter {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_room(mut self, room: Room) -> Self {
        if !self.rooms.contains(&room) {
            self.rooms.push(room);
        }
        self
    }

    pub fn with_game_type(mut self, game_type: GameType) -> Self {
        if !self.game_types.contains(&game_type) {
            self.game_types.push(game_type);
        }
        self
    }

    pub fn with_game_format(mut self, fmt: GameFormat) -> Self {
        if !self.game_formats.contains(&fmt) {
            self.game_formats.push(fmt);
        }
        self
    }

    pub fn with_battle_royale_stage(mut self, stage: BattleRoyaleStage) -> Self {
        if !self.battle_royale_stages.contains(&stage) {
            self.battle_royale_stages.push(stage);
        }
        self
    }

    pub fn with_stage_x_range(
        mut self,
        min_stage_x: Option<f64>,
        max_stage_x: Option<f64>,
    ) -> Self {
        self.min_stage_x = min_stage_x;
        self.max_stage_x = max_stage_x;
        self
    }

    pub fn with_mystery_bounty_phase(
        mut self,
        phase: Option<pd_model::MysteryBountyPhase>,
    ) -> Self {
        self.mystery_bounty_phase = phase;
        self
    }

    #[inline]
    pub fn has_stage_x_filter(&self) -> bool {
        self.min_stage_x.is_some() || self.max_stage_x.is_some()
    }

    pub fn with_bb_range(mut self, min_bb_units: Option<Units>, max_bb_units: Option<Units>) -> Self {
        self.min_bb_units = min_bb_units;
        self.max_bb_units = max_bb_units;
        self
    }

    pub fn with_tournament_level_range(
        mut self,
        min_lvl: Option<i16>,
        max_lvl: Option<i16>,
    ) -> Self {
        self.min_tournament_level = min_lvl;
        self.max_tournament_level = max_lvl;
        self
    }

    pub fn with_buyin_range(
        mut self,
        min_buyin_cents: Option<i32>,
        max_buyin_cents: Option<i32>,
    ) -> Self {
        self.min_buyin_cents = min_buyin_cents;
        self.max_buyin_cents = max_buyin_cents;
        self
    }

    pub fn with_only_unknown_buyin(mut self, only_unknown: bool) -> Self {
        self.only_unknown_buyin = only_unknown;
        self
    }

    pub fn with_buyin_currency(mut self, cur: Currency) -> Self {
        if !self.buyin_currencies.contains(&cur) {
            self.buyin_currencies.push(cur);
        }
        self
    }

    pub fn with_timestamp_range(mut self, min_ts: Option<i64>, max_ts: Option<i64>) -> Self {
        self.min_timestamp_utc = min_ts;
        self.max_timestamp_utc = max_ts;
        self
    }

    pub fn with_table_max(mut self, min: Option<u8>, max: Option<u8>) -> Self {
        self.min_table_max = min;
        self.max_table_max = max;
        self
    }

    pub fn with_players_range(mut self, min: Option<u8>, max: Option<u8>) -> Self {
        self.min_players = min;
        self.max_players = max;
        self
    }

    pub fn with_position(mut self, pos: Position) -> Self {
        if !self.positions.contains(&pos) {
            self.positions.push(pos);
        }
        self
    }

    pub fn with_stack_filter(mut self, sf: StackFilter) -> Self {
        self.stack_filters.push(sf);
        self
    }

    pub fn with_allin_mode(mut self, mode: AllInMode) -> Self {
        self.allin_mode = mode;
        self
    }

    /// True when no hand/player/position/board/flag/stack/walk/hole-card filter is active
    /// (allowing unfiltered per-player summary lookups like `player_summary` for summary endpoints).
    #[inline]
    pub fn is_unfiltered_for_summary(&self) -> bool {
        self.rooms.is_empty()
            && self.game_types.is_empty()
            && self.game_formats.is_empty()
            && self.min_bb_units.is_none()
            && self.max_bb_units.is_none()
            && self.min_tournament_level.is_none()
            && self.max_tournament_level.is_none()
            && self.min_buyin_cents.is_none()
            && self.max_buyin_cents.is_none()
            && !self.only_unknown_buyin
            && self.buyin_currencies.is_empty()
            && self.min_timestamp_utc.is_none()
            && self.max_timestamp_utc.is_none()
            && self.min_table_max.is_none()
            && self.max_table_max.is_none()
            && self.min_players.is_none()
            && self.max_players.is_none()
            && self.positions.is_empty()
            && self.stack_filters.is_empty()
            && !self.exclude_walks
            && !self.only_with_hole_cards
            && self.board_texture_all == 0
            && self.board_texture_any == 0
            && self.board_texture_none == 0
            && self.hand_flags_all == 0
            && self.hand_flags_none == 0
            && self.battle_royale_stages.is_empty()
            && self.min_stage_x.is_none()
            && self.max_stage_x.is_none()
            && self.mystery_bounty_phase.is_none()
    }

    /// Precompiled fast masks for tight inner-loop filtering.
    pub fn compile(&self, subject: &Subject) -> CompiledFilter {
        let mut room_mask = 0u32;
        for &r in &self.rooms {
            let bit = r as u8;
            if bit < 32 {
                room_mask |= 1u32 << bit;
            }
        }
        let mut impossible = false;
        if let Subject::RoomFilter(subj_rooms) = subject {
            let mut sm = 0u32;
            for &r in subj_rooms {
                let bit = r as u8;
                if bit < 32 {
                    sm |= 1u32 << bit;
                }
            }
            if room_mask == 0 {
                room_mask = sm;
            } else if sm != 0 {
                room_mask &= sm;
                if room_mask == 0 {
                    impossible = true;
                }
            }
        }

        let mut game_mask = 0u32;
        for &g in &self.game_types {
            let bit = g as u8;
            if bit < 32 {
                game_mask |= 1u32 << bit;
            }
        }

        let mut format_mask = 0u32;
        for &f in &self.game_formats {
            let bit = f as u8;
            if bit < 32 {
                format_mask |= 1u32 << bit;
            }
        }

        let mut br_stage_mask = 0u8;
        for &st in &self.battle_royale_stages {
            br_stage_mask |= st.bit();
        }

        let mut buyin_currency_mask = 0u16;
        for &c in &self.buyin_currencies {
            buyin_currency_mask |= c.mask_bit();
        }

        let mut pos_mask = 0u16;
        for &p in &self.positions {
            let bit = p as u8;
            if bit < 16 {
                pos_mask |= 1u16 << bit;
            }
        }

        let mut hand_stack_filters = Vec::new();
        let mut decision_stack_filters = Vec::new();
        for sf in &self.stack_filters {
            match sf.basis {
                StackBasis::StartingOwnStack => hand_stack_filters.push(sf.clone()),
                _ => decision_stack_filters.push(sf.clone()),
            }
        }

        let mut impossible_stage_x = false;
        if let Some(lo) = self.min_stage_x {
            if !lo.is_finite() || lo < 0.0 {
                impossible_stage_x = true;
            }
        }
        if let Some(hi) = self.max_stage_x {
            if !hi.is_finite() || hi < 0.0 {
                impossible_stage_x = true;
            }
        }
        if let (Some(lo), Some(hi)) = (self.min_stage_x, self.max_stage_x) {
            if lo > hi {
                impossible_stage_x = true;
            }
        }

        CompiledFilter {
            impossible: impossible || impossible_stage_x,
            room_mask,
            game_mask,
            format_mask,
            br_stage_mask,
            pos_mask,
            min_bb_units: self.min_bb_units,
            max_bb_units: self.max_bb_units,
            min_tournament_level: self.min_tournament_level,
            max_tournament_level: self.max_tournament_level,
            has_level_filter: self.min_tournament_level.is_some()
                || self.max_tournament_level.is_some(),
            min_buyin_cents: self.min_buyin_cents,
            max_buyin_cents: self.max_buyin_cents,
            only_unknown_buyin: self.only_unknown_buyin,
            buyin_currency_mask,
            has_buyin_filter: self.only_unknown_buyin
                || self.min_buyin_cents.is_some()
                || self.max_buyin_cents.is_some(),
            min_timestamp_utc: self.min_timestamp_utc,
            max_timestamp_utc: self.max_timestamp_utc,
            min_table_max: self.min_table_max,
            max_table_max: self.max_table_max,
            min_players: self.min_players,
            max_players: self.max_players,
            allin_mode: self.allin_mode,
            exclude_walks: self.exclude_walks,
            only_with_hole_cards: self.only_with_hole_cards,
            board_texture_all: self.board_texture_all,
            board_texture_any: self.board_texture_any,
            board_texture_none: self.board_texture_none,
            hand_flags_all: self.hand_flags_all,
            hand_flags_none: self.hand_flags_none,
            hand_stack_filters,
            decision_stack_filters,
            has_any_stack_filter: !self.stack_filters.is_empty(),
            all_stack_filters: self.stack_filters.clone(),
            min_stage_x: self.min_stage_x,
            max_stage_x: self.max_stage_x,
            has_stage_x_filter: self.has_stage_x_filter(),
            mystery_bounty_phase: self.mystery_bounty_phase,
        }
    }

    /// O(1) segment-header pruning check before scanning any hands in a segment.
    #[inline]
    pub fn segment_may_match(&self, hdr: &SegmentHeader, subject: &Subject) -> bool {
        self.compile(subject).segment_may_match(hdr)
    }

    /// Hand-level predicate check (excludes decision-moment stacks, which are checked per decision).
    #[inline]
    pub fn matches_hand(&self, hand: &HandRec, player: &PlayerHandRec) -> bool {
        self.compile(&Subject::AllPlayers).matches_hand(hand, player)
    }
}

/// Fast bitmask-compiled version of `QueryFilter` used inside the VM hot loop.
#[derive(Clone, Debug)]
pub struct CompiledFilter {
    /// True when subject and query filters are provably disjoint (e.g. Room(GG) ∩ Room(PS)).
    pub impossible: bool,
    pub room_mask: u32,
    pub game_mask: u32,
    pub format_mask: u32,
    pub br_stage_mask: u8,
    pub pos_mask: u16,
    pub min_bb_units: Option<Units>,
    pub max_bb_units: Option<Units>,
    pub min_tournament_level: Option<i16>,
    pub max_tournament_level: Option<i16>,
    pub has_level_filter: bool,
    pub min_buyin_cents: Option<i32>,
    pub max_buyin_cents: Option<i32>,
    pub only_unknown_buyin: bool,
    pub buyin_currency_mask: u16,
    pub has_buyin_filter: bool,
    pub min_timestamp_utc: Option<i64>,
    pub max_timestamp_utc: Option<i64>,
    pub min_table_max: Option<u8>,
    pub max_table_max: Option<u8>,
    pub min_players: Option<u8>,
    pub max_players: Option<u8>,
    pub allin_mode: AllInMode,
    pub exclude_walks: bool,
    pub only_with_hole_cards: bool,
    pub board_texture_all: u32,
    pub board_texture_any: u32,
    pub board_texture_none: u32,
    pub hand_flags_all: u32,
    pub hand_flags_none: u32,
    pub hand_stack_filters: Vec<StackFilter>,
    pub decision_stack_filters: Vec<StackFilter>,
    pub has_any_stack_filter: bool,
    pub all_stack_filters: Vec<StackFilter>,
    pub min_stage_x: Option<f64>,
    pub max_stage_x: Option<f64>,
    pub has_stage_x_filter: bool,
    pub mystery_bounty_phase: Option<pd_model::MysteryBountyPhase>,
}

impl CompiledFilter {
    #[inline]
    pub fn segment_may_match(&self, hdr: &SegmentHeader) -> bool {
        if self.impossible || hdr.n_hands == 0 {
            return false;
        }
        if self.room_mask != 0 && (hdr.room_mask & self.room_mask) == 0 {
            return false;
        }
        if self.game_mask != 0 && (hdr.game_mask & self.game_mask) == 0 {
            return false;
        }
        if self.format_mask != 0 && (hdr.format_mask & self.format_mask) == 0 {
            return false;
        }
        if self.br_stage_mask != 0
            && hdr.format_mask != 0
            && (hdr.format_mask & (1u32 << (GameFormat::BattleRoyale as u32))) == 0
        {
            return false;
        }
        if self.has_stage_x_filter
            && hdr.format_mask != 0
            && (hdr.format_mask & ALL_TOURNEY_FORMAT_MASK) == 0
        {
            return false;
        }
        if self.mystery_bounty_phase.is_some()
            && hdr.format_mask != 0
            && (hdr.format_mask & (1u32 << (GameFormat::MysteryBounty as u32))) == 0
        {
            return false;
        }
        if (self.has_buyin_filter || self.has_level_filter)
            && hdr.format_mask != 0
            && (hdr.format_mask & ALL_TOURNEY_FORMAT_MASK) == 0
        {
            return false;
        }
        if let Some(min_ts) = self.min_timestamp_utc {
            if hdr.max_timestamp_utc < min_ts {
                return false;
            }
        }
        if let Some(max_ts) = self.max_timestamp_utc {
            if hdr.min_timestamp_utc > max_ts {
                return false;
            }
        }
        if let Some(min_bb) = self.min_bb_units {
            if hdr.max_bb_units < min_bb {
                return false;
            }
        }
        if let Some(max_bb) = self.max_bb_units {
            if hdr.min_bb_units > max_bb {
                return false;
            }
        }
        true
    }

    #[inline]
    pub fn has_player_level_filters(&self) -> bool {
        self.pos_mask != 0
            || self.exclude_walks
            || self.only_with_hole_cards
            || !self.hand_stack_filters.is_empty()
    }

    #[inline]
    pub fn has_decision_stack_filter(&self) -> bool {
        !self.decision_stack_filters.is_empty()
    }

    #[inline]
    pub(crate) fn needs_starting_eff_stack(&self) -> bool {
        self.decision_stack_filters
            .iter()
            .any(|sf| sf.basis == StackBasis::StartingEffStack)
    }

    #[inline]
    fn matches_buyin_filter(&self, hand: &HandRec) -> bool {
        if self.only_unknown_buyin {
            return GameFormat::from_u8(hand.format).is_tournament() && !hand.buyin_is_known();
        }
        if !GameFormat::from_u8(hand.format).is_tournament() || !hand.buyin_is_known() {
            return false;
        }
        let usd = hand.buyin_usd_cents();
        if let Some(min_bi) = self.min_buyin_cents {
            if usd < min_bi {
                return false;
            }
        }
        if let Some(max_bi) = self.max_buyin_cents {
            if usd > max_bi {
                return false;
            }
        }
        true
    }

    #[inline]
    fn matches_level_filter(&self, hand: &HandRec) -> bool {
        if !GameFormat::from_u8(hand.format).is_tournament() || hand.tournament_level <= 0 {
            return false;
        }
        if let Some(min_lvl) = self.min_tournament_level {
            if hand.tournament_level < min_lvl {
                return false;
            }
        }
        if let Some(max_lvl) = self.max_tournament_level {
            if hand.tournament_level > max_lvl {
                return false;
            }
        }
        true
    }

    /// Hand-header-only predicate check (room, game, format, stakes, time, table/player counts, board & hand flags).
    #[inline]
    pub fn matches_hand_header(&self, hand: &HandRec) -> bool {
        if self.impossible {
            return false;
        }
        if self.room_mask != 0 && (self.room_mask & (1u32 << (hand.room_id & 31))) == 0 {
            return false;
        }
        if self.game_mask != 0 && (self.game_mask & (1u32 << (hand.game_type & 31))) == 0 {
            return false;
        }
        if self.format_mask != 0 && (self.format_mask & (1u32 << (hand.format & 31))) == 0 {
            return false;
        }
        if self.has_stage_x_filter && !GameFormat::from_u8(hand.format).is_tournament() {
            return false;
        }
        if self.mystery_bounty_phase.is_some() && hand.format != GameFormat::MysteryBounty as u8 {
            return false;
        }
        if let Some(min_bb) = self.min_bb_units {
            if hand.bb_units < min_bb {
                return false;
            }
        }
        if let Some(max_bb) = self.max_bb_units {
            if hand.bb_units > max_bb {
                return false;
            }
        }
        if self.has_buyin_filter && !self.matches_buyin_filter(hand) {
            return false;
        }
        if self.buyin_currency_mask != 0 {
            let eff_cur = if hand.buyin_currency != Currency::Chips as u8
                || GameFormat::from_u8(hand.format).is_tournament()
            {
                hand.buyin_currency
            } else {
                hand.currency
            };
            if (self.buyin_currency_mask & Currency::from_u8(eff_cur).mask_bit()) == 0 {
                return false;
            }
        }
        if self.has_level_filter && !self.matches_level_filter(hand) {
            return false;
        }
        if let Some(min_ts) = self.min_timestamp_utc {
            if hand.timestamp_utc < min_ts {
                return false;
            }
        }
        if let Some(max_ts) = self.max_timestamp_utc {
            if hand.timestamp_utc > max_ts {
                return false;
            }
        }
        if let Some(min_tm) = self.min_table_max {
            if hand.table_max < min_tm {
                return false;
            }
        }
        if let Some(max_tm) = self.max_table_max {
            if hand.table_max > max_tm {
                return false;
            }
        }
        if let Some(min_p) = self.min_players {
            if hand.n_players < min_p {
                return false;
            }
        }
        if let Some(max_p) = self.max_players {
            if hand.n_players > max_p {
                return false;
            }
        }
        if self.board_texture_all != 0
            && (hand.board_texture_bits & self.board_texture_all) != self.board_texture_all
        {
            return false;
        }
        if self.board_texture_any != 0 && (hand.board_texture_bits & self.board_texture_any) == 0 {
            return false;
        }
        if self.board_texture_none != 0 && (hand.board_texture_bits & self.board_texture_none) != 0
        {
            return false;
        }
        if self.hand_flags_all != 0 && (hand.flags & self.hand_flags_all) != self.hand_flags_all {
            return false;
        }
        if self.hand_flags_none != 0 && (hand.flags & self.hand_flags_none) != 0 {
            return false;
        }
        if self.br_stage_mask != 0 {
            let Some(st) = hand.battle_royale_stage() else {
                return false;
            };
            if (self.br_stage_mask & st.bit()) == 0 {
                return false;
            }
        }
        true
    }

    /// Hand flags that can change post-ingest via `ev_overlay.log` / `card_overlay.log`.
    pub const EV_OVERLAY_MUTABLE_HAND_FLAGS: u32 = hand_flags::HAS_ALLIN_EQUITY
        | hand_flags::ALLIN_EV_CONFLICTING_POT
        | hand_flags::HAS_EXPOSED_CARDS;

    #[inline]
    pub fn matches_hand(&self, hand: &HandRec, player: &PlayerHandRec) -> bool {
        self.matches_hand_non_card(hand, player)
            && (!self.only_with_hole_cards || player.hole_len > 0)
    }

    /// All hand- and pre-overlay player-level filter checks EXCEPT `only_with_hole_cards`
    /// (so card-overlay scans can still skip non-matching hands before overlay lookup & event reads).
    #[inline]
    pub fn matches_hand_non_card(&self, hand: &HandRec, player: &PlayerHandRec) -> bool {
        self.matches_hand_non_card_inner(hand, player, true)
    }

    /// Pre-overlay check excluding both `only_with_hole_cards` AND `EV_OVERLAY_MUTABLE_HAND_FLAGS`,
    /// which must be verified post-overlay via [`CompiledFilter::matches_overlay_hand_flags`].
    #[inline]
    pub fn matches_hand_pre_overlay(&self, hand: &HandRec, player: &PlayerHandRec) -> bool {
        self.matches_hand_non_card_inner(hand, player, false)
    }

    /// Post-overlay check for hand flags that can be added or cleared by `ev_overlay.log`.
    #[inline]
    pub fn matches_overlay_hand_flags(&self, flags: u32) -> bool {
        let req_all = self.hand_flags_all & Self::EV_OVERLAY_MUTABLE_HAND_FLAGS;
        if req_all != 0 && (flags & req_all) != req_all {
            return false;
        }
        let req_none = self.hand_flags_none & Self::EV_OVERLAY_MUTABLE_HAND_FLAGS;
        if req_none != 0 && (flags & req_none) != 0 {
            return false;
        }
        true
    }

    #[inline]
    fn matches_hand_non_card_inner(
        &self,
        hand: &HandRec,
        player: &PlayerHandRec,
        check_mutable_flags: bool,
    ) -> bool {
        if self.impossible {
            return false;
        }
        if self.room_mask != 0 && (self.room_mask & (1u32 << (hand.room_id & 31))) == 0 {
            return false;
        }
        if self.game_mask != 0 && (self.game_mask & (1u32 << (hand.game_type & 31))) == 0 {
            return false;
        }
        if self.format_mask != 0 && (self.format_mask & (1u32 << (hand.format & 31))) == 0 {
            return false;
        }
        if self.has_stage_x_filter && !GameFormat::from_u8(hand.format).is_tournament() {
            return false;
        }
        if self.mystery_bounty_phase.is_some() && hand.format != GameFormat::MysteryBounty as u8 {
            return false;
        }
        if self.pos_mask != 0
            && (self.pos_mask & (1u16 << (canonical_hero_position(hand, player) & 15))) == 0
        {
            return false;
        }
        if let Some(min_bb) = self.min_bb_units {
            if hand.bb_units < min_bb {
                return false;
            }
        }
        if let Some(max_bb) = self.max_bb_units {
            if hand.bb_units > max_bb {
                return false;
            }
        }
        if self.has_buyin_filter && !self.matches_buyin_filter(hand) {
            return false;
        }
        if self.buyin_currency_mask != 0 {
            let eff_cur = if hand.buyin_currency != Currency::Chips as u8
                || GameFormat::from_u8(hand.format).is_tournament()
            {
                hand.buyin_currency
            } else {
                hand.currency
            };
            if (self.buyin_currency_mask & Currency::from_u8(eff_cur).mask_bit()) == 0 {
                return false;
            }
        }
        if self.has_level_filter && !self.matches_level_filter(hand) {
            return false;
        }
        if let Some(min_ts) = self.min_timestamp_utc {
            if hand.timestamp_utc < min_ts {
                return false;
            }
        }
        if let Some(max_ts) = self.max_timestamp_utc {
            if hand.timestamp_utc > max_ts {
                return false;
            }
        }
        if let Some(min_tm) = self.min_table_max {
            if hand.table_max < min_tm {
                return false;
            }
        }
        if let Some(max_tm) = self.max_table_max {
            if hand.table_max > max_tm {
                return false;
            }
        }
        if let Some(min_p) = self.min_players {
            if hand.n_players < min_p {
                return false;
            }
        }
        if let Some(max_p) = self.max_players {
            if hand.n_players > max_p {
                return false;
            }
        }
        if self.exclude_walks && (player.preflop_flags & pf_flags::BB_WALK) != 0 {
            return false;
        }
        if self.board_texture_all != 0
            && (hand.board_texture_bits & self.board_texture_all) != self.board_texture_all
        {
            return false;
        }
        if self.board_texture_any != 0 && (hand.board_texture_bits & self.board_texture_any) == 0 {
            return false;
        }
        if self.board_texture_none != 0 && (hand.board_texture_bits & self.board_texture_none) != 0
        {
            return false;
        }
        let hf_mask = if check_mutable_flags {
            u32::MAX
        } else {
            !Self::EV_OVERLAY_MUTABLE_HAND_FLAGS
        };
        let req_all = self.hand_flags_all & hf_mask;
        if req_all != 0 && (hand.flags & req_all) != req_all {
            return false;
        }
        let req_none = self.hand_flags_none & hf_mask;
        if req_none != 0 && (hand.flags & req_none) != 0 {
            return false;
        }
        if self.br_stage_mask != 0 {
            let Some(st) = hand.battle_royale_stage() else {
                return false;
            };
            if (self.br_stage_mask & st.bit()) == 0 {
                return false;
            }
        }
        if !self.hand_stack_filters.is_empty() && hand.bb_units > 0 {
            let start_bb = player.starting_stack as f64 / hand.bb_units as f64;
            for sf in &self.hand_stack_filters {
                if !sf.matches_bb(start_bb) {
                    return false;
                }
            }
        }
        let _ = hand_flags::HAS_PKO; // keep import explicit for doc parity
        true
    }

    #[inline]
    pub fn matches_decision_stacks(
        &self,
        own_bb: f64,
        eff_dec_bb: f64,
        eff_vpip_bb: f64,
        pairwise_bb: f64,
        start_own_bb: f64,
        start_eff_bb: f64,
    ) -> bool {
        if self.decision_stack_filters.is_empty() {
            return true;
        }
        for sf in &self.decision_stack_filters {
            let val = match sf.basis {
                StackBasis::OwnStack => own_bb,
                StackBasis::EffStackAtDecision => eff_dec_bb,
                StackBasis::EffStackVpiped => eff_vpip_bb,
                StackBasis::PairwisePostflop => pairwise_bb,
                StackBasis::StartingOwnStack => start_own_bb,
                StackBasis::StartingEffStack => start_eff_bb,
            };
            if !sf.matches_bb(val) {
                return false;
            }
        }
        true
    }

    #[inline]
    pub fn matches_hand_level_stacks(
        &self,
        first_own_bb: f64,
        first_eff_dec_bb: f64,
        first_eff_vpip_bb: f64,
        first_pairwise_bb: f64,
        start_own_bb: f64,
        start_eff_bb: f64,
    ) -> bool {
        if !self.has_any_stack_filter {
            return true;
        }
        for sf in &self.all_stack_filters {
            let val = match sf.basis {
                StackBasis::OwnStack => first_own_bb,
                StackBasis::EffStackAtDecision => first_eff_dec_bb,
                StackBasis::EffStackVpiped => first_eff_vpip_bb,
                StackBasis::PairwisePostflop => first_pairwise_bb,
                StackBasis::StartingOwnStack => start_own_bb,
                StackBasis::StartingEffStack => start_eff_bb,
            };
            if !sf.matches_bb(val) {
                return false;
            }
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn query_filter_rejects_unknown_fields() {
        let bad = serde_json::from_str::<QueryFilter>(r#"{"game_type": 0}"#);
        let err = bad.expect_err("unknown field 'game_type' must be rejected");
        assert!(
            err.to_string().contains("game_type"),
            "unexpected error for unknown query field: {err}"
        );

        let bad_sf = serde_json::from_str::<QueryFilter>(
            r#"{"stack_filters": [{"basis": "OwnStack", "foo": 1}]}"#,
        );
        assert!(bad_sf.is_err(), "unknown field inside stack_filters must fail");

        let ok: QueryFilter = serde_json::from_str(r#"{"game_types": ["Nlh"]}"#)
            .expect("valid game_types array must parse");
        assert_eq!(ok.game_types, vec![GameType::Nlh]);
    }

    #[test]
    fn buyin_currencies_filter_matches_tournaments_and_cash_and_deserializes_aliases() {
        let parsed: QueryFilter =
            serde_json::from_str(r#"{"buyin_currencies": ["usd", "CNY", "Eur", "¥"]}"#)
                .expect("currency aliases must parse");
        assert_eq!(
            parsed.buyin_currencies,
            vec![Currency::Usd, Currency::Cny, Currency::Eur, Currency::Cny]
        );
        assert!(!parsed.is_unfiltered_for_summary());

        let base_hand = |fmt: GameFormat, bi_cur: Currency, hand_cur: Currency, bi_cents: i32| {
            let mut h: HandRec = unsafe { std::mem::zeroed() };
            h.format = fmt as u8;
            h.buyin_currency = bi_cur as u8;
            h.currency = hand_cur as u8;
            h.buyin_cents = bi_cents;
            h.flags = if bi_cents > 0 { hand_flags::BUYIN_KNOWN } else { 0 };
            h
        };
        let p: PlayerHandRec = unsafe { std::mem::zeroed() };

        let usd_mtt = base_hand(GameFormat::Mtt, Currency::Usd, Currency::Chips, 2200);
        let cny_mtt = base_hand(GameFormat::Mtt, Currency::Cny, Currency::Chips, 18800);
        let unk_mtt = base_hand(GameFormat::Mtt, Currency::Chips, Currency::Usd, 0);
        let usd_cash = base_hand(GameFormat::Cash, Currency::Chips, Currency::Usd, 0);
        let eur_cash = base_hand(GameFormat::Cash, Currency::Chips, Currency::Eur, 0);

        let cf_cny = QueryFilter::new()
            .with_buyin_currency(Currency::Cny)
            .compile(&Subject::AllPlayers);
        assert!(!cf_cny.matches_hand(&usd_mtt, &p));
        assert!(cf_cny.matches_hand(&cny_mtt, &p));
        assert!(!cf_cny.matches_hand(&unk_mtt, &p));
        assert!(!cf_cny.matches_hand(&usd_cash, &p));
        assert!(!cf_cny.matches_hand(&eur_cash, &p));

        let cf_usd = QueryFilter::new()
            .with_buyin_currency(Currency::Usd)
            .compile(&Subject::AllPlayers);
        assert!(cf_usd.matches_hand(&usd_mtt, &p));
        assert!(!cf_usd.matches_hand(&cny_mtt, &p));
        assert!(!cf_usd.matches_hand(&unk_mtt, &p));
        assert!(cf_usd.matches_hand(&usd_cash, &p));
        assert!(!cf_usd.matches_hand(&eur_cash, &p));

        let cf_chips = QueryFilter::new()
            .with_buyin_currency(Currency::Chips)
            .compile(&Subject::AllPlayers);
        assert!(cf_chips.matches_hand(&unk_mtt, &p));
        assert!(!cf_chips.matches_hand(&usd_cash, &p));

        let cf_eur = QueryFilter::new()
            .with_buyin_currency(Currency::Eur)
            .compile(&Subject::AllPlayers);
        assert!(cf_eur.matches_hand(&eur_cash, &p));
        assert!(!cf_eur.matches_hand(&usd_cash, &p));

        // Verify ¥188 CNY converts to ~$26.11 and passes min_buyin_cents=2000 while ¥22 fails.
        let cny_22 = base_hand(GameFormat::Mtt, Currency::Cny, Currency::Chips, 2200);
        let cf_min20 = QueryFilter::new()
            .with_buyin_range(Some(2000), None)
            .compile(&Subject::AllPlayers);
        assert!(cf_min20.matches_hand(&cny_mtt, &p));
        assert!(!cf_min20.matches_hand(&cny_22, &p));
    }
}
