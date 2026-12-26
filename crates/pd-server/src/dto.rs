use crate::error::{ApiError, ApiResult};
use pd_equity::classify::PostflopCategory;
use pd_model::{
    units_from_f64, BattleRoyaleStage, Currency, GameFormat, GameType, Position, Room, Street,
};
use pd_stats::{
    parse_combo_169_label, AllInMode, HandSet, QueryFilter, SizingBasis, StackBasis, StackFilter,
    StatResult, Subject,
};
use pd_storage::Database;
use serde::{Deserialize, Serialize};
use std::path::Path;

// ============================================================================
// Shared Request Specs (`SubjectSpec`, `FilterSpec`)
// ============================================================================

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SubjectSpec {
    #[default]
    All,
    Player {
        player_id: u64,
    },
    Alias {
        alias_id: i64,
    },
    Cohort {
        cohort_id: i64,
    },
    Room {
        rooms: Vec<String>,
    },
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StackFilterDto {
    pub basis: String,
    #[serde(default)]
    pub min_bb: Option<f64>,
    #[serde(default)]
    pub max_bb: Option<f64>,
    #[serde(default)]
    pub max_exclusive: bool,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FilterSpec {
    #[serde(default)]
    pub rooms: Vec<String>,
    #[serde(default)]
    pub game_types: Vec<String>,
    #[serde(default)]
    pub game_formats: Vec<String>,
    #[serde(default)]
    pub battle_royale_stages: Vec<String>,
    #[serde(default)]
    pub min_stage_x: Option<f64>,
    #[serde(default)]
    pub max_stage_x: Option<f64>,
    #[serde(default)]
    pub mystery_bounty_phase: Option<String>,
    #[serde(default)]
    pub min_bb: Option<f64>,
    #[serde(default)]
    pub max_bb: Option<f64>,
    #[serde(default)]
    pub min_level: Option<i16>,
    #[serde(default)]
    pub max_level: Option<i16>,
    #[serde(default)]
    pub min_buyin_cents: Option<i32>,
    #[serde(default)]
    pub max_buyin_cents: Option<i32>,
    #[serde(default)]
    pub only_unknown_buyin: bool,
    #[serde(default)]
    pub buyin_currencies: Vec<String>,
    #[serde(default)]
    pub min_timestamp_utc: Option<i64>,
    #[serde(default)]
    pub max_timestamp_utc: Option<i64>,
    #[serde(default)]
    pub min_table_max: Option<u8>,
    #[serde(default)]
    pub max_table_max: Option<u8>,
    #[serde(default)]
    pub min_players: Option<u8>,
    #[serde(default)]
    pub max_players: Option<u8>,
    #[serde(default)]
    pub positions: Vec<String>,
    #[serde(default)]
    pub stack_filters: Vec<StackFilterDto>,
    #[serde(default)]
    pub allin_mode: Option<String>,
    #[serde(default)]
    pub exclude_walks: bool,
    #[serde(default)]
    pub only_with_hole_cards: bool,
}

// ============================================================================
// Canonical Enum Converters
// ============================================================================

pub fn parse_room(s: &str) -> ApiResult<Room> {
    pd_storage::parse_room_str(s)
        .ok_or_else(|| ApiError::bad_request(format!("unknown room '{}'", s.trim().to_ascii_lowercase())))
}

pub fn h2n_room_id_to_room(h2n_room_id: i32) -> Room {
    match h2n_room_id {
        9 => Room::Winamax,
        10 => Room::PokerStars,
        11 => Room::PartyPoker,
        13 => Room::IPoker,
        14 => Room::Poker888,
        15 | 62 => Room::Wpn,
        16 => Room::GGPoker,
        21 | 39 | 40 | 80 => Room::Chico,
        33 => Room::Pokerdom,
        46 => Room::VBet,
        60 => Room::PPPoker,
        89 => Room::Suprema,
        90 => Room::XPoker,
        91 => Room::ClubGG,
        96 => Room::CoinPoker,
        101 => Room::WptGlobal,
        _ => Room::Unknown,
    }
}

pub fn game_type_str(g: GameType) -> &'static str {
    match g {
        GameType::Nlh => "nlh",
        GameType::Plo4 => "plo4",
        GameType::Plo5 => "plo5",
        GameType::Plo6 => "plo6",
        GameType::ShortDeck => "short_deck",
    }
}

pub fn game_type_display(g: GameType) -> &'static str {
    match g {
        GameType::Nlh => "NL Hold'em",
        GameType::Plo4 => "PLO4",
        GameType::Plo5 => "PLO5",
        GameType::Plo6 => "PLO6",
        GameType::ShortDeck => "Short Deck",
    }
}

pub fn parse_game_type(s: &str) -> ApiResult<GameType> {
    match s.trim().to_ascii_lowercase().as_str() {
        "nlh" | "holdem" | "nlhe" => Ok(GameType::Nlh),
        "plo" | "plo4" => Ok(GameType::Plo4),
        "plo5" => Ok(GameType::Plo5),
        "plo6" => Ok(GameType::Plo6),
        "short_deck" | "shortdeck" | "6+" => Ok(GameType::ShortDeck),
        other => Err(ApiError::bad_request(format!("unknown game_type '{other}'"))),
    }
}

pub fn game_format_str(f: GameFormat) -> &'static str {
    match f {
        GameFormat::Cash => "cash",
        GameFormat::Mtt => "mtt",
        GameFormat::Pko => "pko",
        GameFormat::MysteryBounty => "mystery_bounty",
        GameFormat::BlastSpin => "blast_spin",
        GameFormat::Sng => "sng",
        GameFormat::SnapZoom => "snap_zoom",
        GameFormat::AllInOrFold => "allin_or_fold",
        GameFormat::Satellite => "satellite",
        GameFormat::Flipout => "flipout",
        GameFormat::BattleRoyale => "battle_royale",
        GameFormat::RocketDash => "rocket_dash",
    }
}

pub fn parse_game_format(s: &str) -> ApiResult<GameFormat> {
    match s.trim().to_ascii_lowercase().as_str() {
        "cash" => Ok(GameFormat::Cash),
        "mtt" => Ok(GameFormat::Mtt),
        "pko" => Ok(GameFormat::Pko),
        "mystery_bounty" | "mystery" => Ok(GameFormat::MysteryBounty),
        "blast_spin" | "blast" | "spin" => Ok(GameFormat::BlastSpin),
        "sng" => Ok(GameFormat::Sng),
        "snap_zoom" | "snap" | "zoom" => Ok(GameFormat::SnapZoom),
        "allin_or_fold" | "aof" => Ok(GameFormat::AllInOrFold),
        "satellite" | "sat" => Ok(GameFormat::Satellite),
        "flipout" => Ok(GameFormat::Flipout),
        "battle_royale" | "battleroyale" | "br" => Ok(GameFormat::BattleRoyale),
        "rocket_dash" | "rocketdash" | "rocket_dash_10bb" => Ok(GameFormat::RocketDash),
        other => Err(ApiError::bad_request(format!("unknown game_format '{other}'"))),
    }
}

pub fn parse_mystery_bounty_phase(s: &str) -> ApiResult<pd_model::MysteryBountyPhase> {
    match s.trim().to_ascii_lowercase().as_str() {
        "pre_bounty" | "pre" | "before_bounty" => Ok(pd_model::MysteryBountyPhase::PreBounty),
        "active" | "bounty_active" | "in_bounty" | "bounty" => {
            Ok(pd_model::MysteryBountyPhase::Active)
        }
        other => Err(ApiError::bad_request(format!(
            "unknown mystery_bounty_phase '{other}' (expected 'pre_bounty' or 'active')"
        ))),
    }
}

pub fn validate_stage_x_bounds(
    min_stage_x: Option<f64>,
    max_stage_x: Option<f64>,
) -> ApiResult<()> {
    if let Some(lo) = min_stage_x {
        if !lo.is_finite() || lo < 0.0 {
            return Err(ApiError::bad_request(
                "min_stage_x must be a finite number >= 0",
            ));
        }
    }
    if let Some(hi) = max_stage_x {
        if !hi.is_finite() || hi < 0.0 {
            return Err(ApiError::bad_request(
                "max_stage_x must be a finite number >= 0",
            ));
        }
    }
    if let (Some(lo), Some(hi)) = (min_stage_x, max_stage_x) {
        if lo > hi {
            return Err(ApiError::bad_request(
                "min_stage_x must be <= max_stage_x",
            ));
        }
    }
    Ok(())
}

pub fn parse_battle_royale_stage(s: &str) -> ApiResult<BattleRoyaleStage> {
    match s.trim().to_ascii_lowercase().as_str() {
        "rush" => Ok(BattleRoyaleStage::Rush),
        "flipout" | "shootout" => Ok(BattleRoyaleStage::Flipout),
        "mystery_ft" | "mystery" | "ft" | "final_table" => Ok(BattleRoyaleStage::MysteryFt),
        other => Err(ApiError::bad_request(format!(
            "unknown battle_royale_stage '{other}'"
        ))),
    }
}

pub fn parse_currency(s: &str) -> ApiResult<Currency> {
    Currency::from_str_ci(s).ok_or_else(|| {
        ApiError::bad_request(format!(
            "unknown currency '{}' (expected usd, cny, eur, gbp, usdt, cad, brl, rub, chips, or other)",
            s.trim().to_ascii_lowercase()
        ))
    })
}

pub fn currency_str(c: Currency) -> &'static str {
    match c {
        Currency::Chips => "chips",
        Currency::Usd => "usd",
        Currency::Eur => "eur",
        Currency::Gbp => "gbp",
        Currency::Usdt => "usdt",
        Currency::Cny => "cny",
        Currency::Cad => "cad",
        Currency::Brl => "brl",
        Currency::Rub => "rub",
        Currency::Other => "other",
    }
}

pub fn currency_symbol(c: Currency) -> &'static str {
    match c {
        Currency::Chips => "",
        Currency::Usd | Currency::Cad => "$",
        Currency::Eur => "€",
        Currency::Gbp => "£",
        Currency::Usdt => "₮",
        Currency::Cny => "¥",
        Currency::Brl => "R$",
        Currency::Rub => "₽",
        Currency::Other => "",
    }
}

pub fn parse_position(s: &str) -> ApiResult<Position> {
    match s.trim().to_ascii_uppercase().as_str() {
        "SB" => Ok(Position::Sb),
        "BB" => Ok(Position::Bb),
        "EP" => Ok(Position::Ep),
        "EP1" | "UTG" => Ok(Position::Utg),
        "EP2" | "UTG+1" | "UTG1" => Ok(Position::Utg1),
        "MP" | "UTG+2" | "UTG2" => Ok(Position::Utg2),
        "LJ" | "MP1" => Ok(Position::Lj),
        "HJ" | "MP2" => Ok(Position::Hj),
        "CO" => Ok(Position::Co),
        "BTN" | "BU" => Ok(Position::Btn),
        "UNK" | "UNKNOWN" => Ok(Position::Unknown),
        other => Err(ApiError::bad_request(format!("unknown position '{other}'"))),
    }
}

pub fn street_str(s: Street) -> &'static str {
    match s {
        Street::Preflop => "preflop",
        Street::Flop => "flop",
        Street::Turn => "turn",
        Street::River => "river",
        Street::Showdown => "showdown",
        Street::Meta => "meta",
    }
}

pub fn sizing_basis_str(b: SizingBasis) -> &'static str {
    match b {
        SizingBasis::AmountToPot => "amount_to_pot",
        SizingBasis::AmountToInitialPot => "amount_to_initial_pot",
        SizingBasis::AmountToPrevAction => "amount_to_prev_action",
        SizingBasis::PlPotPct => "pl_pot_pct",
        SizingBasis::InBB => "in_bb",
    }
}

pub fn parse_sizing_basis(s: &str) -> ApiResult<SizingBasis> {
    match s.trim().to_ascii_lowercase().as_str() {
        "amount_to_pot" | "pot" | "pct_pot" => Ok(SizingBasis::AmountToPot),
        "amount_to_initial_pot" | "init_pot" | "pct_init" => Ok(SizingBasis::AmountToInitialPot),
        "amount_to_prev_action" | "prev" | "x_prev" => Ok(SizingBasis::AmountToPrevAction),
        "pl_pot_pct" => Ok(SizingBasis::PlPotPct),
        "in_bb" | "bb" => Ok(SizingBasis::InBB),
        other => Err(ApiError::bad_request(format!(
            "unknown sizing_basis '{other}'"
        ))),
    }
}

pub fn parse_hand_set(s: &str) -> ApiResult<HandSet> {
    match s.trim().to_ascii_lowercase().as_str() {
        "action" | "actions" => Ok(HandSet::Action),
        "miss" | "missed" => Ok(HandSet::Miss),
        "opportunity" | "opp" | "opps" => Ok(HandSet::Opportunity),
        other => Err(ApiError::bad_request(format!("unknown hand_set '{other}'"))),
    }
}

pub fn hand_set_str(s: HandSet) -> &'static str {
    match s {
        HandSet::Action => "action",
        HandSet::Miss => "miss",
        HandSet::Opportunity => "opportunity",
    }
}

pub fn parse_postflop_category(s: &str) -> ApiResult<PostflopCategory> {
    match s.trim().to_ascii_lowercase().as_str() {
        "air" => Ok(PostflopCategory::Air),
        "draw" => Ok(PostflopCategory::Draw),
        "weak" => Ok(PostflopCategory::Weak),
        "medium" => Ok(PostflopCategory::Medium),
        "strong" => Ok(PostflopCategory::Strong),
        "monster" => Ok(PostflopCategory::Monster),
        other => Err(ApiError::bad_request(format!(
            "unknown postflop_category '{other}'"
        ))),
    }
}

pub fn postflop_category_str(c: PostflopCategory) -> &'static str {
    match c {
        PostflopCategory::Air => "air",
        PostflopCategory::Draw => "draw",
        PostflopCategory::Weak => "weak",
        PostflopCategory::Medium => "medium",
        PostflopCategory::Strong => "strong",
        PostflopCategory::Monster => "monster",
    }
}

pub fn parse_stack_basis(s: &str) -> ApiResult<StackBasis> {
    match s.trim().to_ascii_lowercase().as_str() {
        "own_stack" | "own" => Ok(StackBasis::OwnStack),
        "eff_stack_at_decision" | "eff_stack" | "eff" => Ok(StackBasis::EffStackAtDecision),
        "eff_stack_vpiped" | "vpiped" => Ok(StackBasis::EffStackVpiped),
        "pairwise_postflop" | "pairwise" => Ok(StackBasis::PairwisePostflop),
        "starting_own_stack" => Ok(StackBasis::StartingOwnStack),
        "starting_eff_stack" => Ok(StackBasis::StartingEffStack),
        other => Err(ApiError::bad_request(format!("unknown stack basis '{other}'"))),
    }
}

pub fn parse_allin_mode(s: &str) -> ApiResult<AllInMode> {
    match s.trim().to_ascii_lowercase().as_str() {
        "strict" => Ok(AllInMode::Strict),
        "h2n_15bb" | "h2n" | "15bb" => Ok(AllInMode::H2n15Bb),
        other => Err(ApiError::bad_request(format!("unknown allin_mode '{other}'"))),
    }
}

pub fn resolve_subject(db: &Database, spec: &SubjectSpec) -> ApiResult<(Subject, String)> {
    resolve_subject_with_alias_lookup(db, spec, |alias_id| Ok(db.get_alias(alias_id)?))
}

/// Resolves `SubjectSpec` using shared `GlobalConfigStore` for Aliases first (so aliases work
/// identically across all `.pddb` databases and restarts), falling back to legacy per-DB aliases.
pub fn resolve_subject_global(
    state: &crate::state::AppState,
    db: &Database,
    spec: &SubjectSpec,
) -> ApiResult<(Subject, String)> {
    resolve_subject_with_alias_lookup(db, spec, |alias_id| {
        if let Some(rec) = state.get_global_alias(alias_id)? {
            return Ok(Some(rec));
        }
        Ok(db.get_alias(alias_id)?)
    })
}

fn resolve_subject_with_alias_lookup<F>(
    db: &Database,
    spec: &SubjectSpec,
    lookup_alias: F,
) -> ApiResult<(Subject, String)>
where
    F: FnOnce(i64) -> ApiResult<Option<pd_storage::AliasRecord>>,
{
    match spec {
        SubjectSpec::All => Ok((Subject::AllPlayers, "All Players".to_string())),
        SubjectSpec::Player { player_id } => {
            let label = match db.player_name_owned(*player_id) {
                Some((room, name)) => format!("{name} ({})", room.as_str()),
                None => format!("Player #{player_id}"),
            };
            Ok((Subject::SinglePlayer(*player_id), label))
        }
        SubjectSpec::Alias { alias_id } => {
            let rec = lookup_alias(*alias_id)?
                .ok_or_else(|| ApiError::not_found(format!("alias {alias_id} not found")))?;
            let label = format!("Alias: {}", rec.name);
            let subj = Subject::from_alias_record(db, &rec)?;
            Ok((subj, label))
        }
        SubjectSpec::Cohort { cohort_id } => {
            let rec = db
                .get_cohort(*cohort_id)?
                .ok_or_else(|| ApiError::not_found(format!("cohort {cohort_id} not found")))?;
            let label = format!("Cohort: {}", rec.name);
            let subj = Subject::from_cohort_record(&rec)?;
            Ok((subj, label))
        }
        SubjectSpec::Room { rooms } => {
            let mut parsed = Vec::with_capacity(rooms.len());
            for r in rooms {
                parsed.push(parse_room(r)?);
            }
            let label = if parsed.is_empty() {
                "All Rooms".to_string()
            } else {
                parsed
                    .iter()
                    .map(|r| r.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            };
            let subj = if parsed.is_empty() {
                Subject::AllPlayers
            } else {
                Subject::RoomFilter(parsed)
            };
            Ok((subj, label))
        }
    }
}

pub fn build_query_filter(spec: Option<&FilterSpec>) -> ApiResult<QueryFilter> {
    let Some(f) = spec else {
        return Ok(QueryFilter::new());
    };
    let mut q = QueryFilter::new();
    for r in &f.rooms {
        q = q.with_room(parse_room(r)?);
    }
    for g in &f.game_types {
        q = q.with_game_type(parse_game_type(g)?);
    }
    for fm in &f.game_formats {
        q = q.with_game_format(parse_game_format(fm)?);
    }
    for st in &f.battle_royale_stages {
        q = q.with_battle_royale_stage(parse_battle_royale_stage(st)?);
    }
    validate_stage_x_bounds(f.min_stage_x, f.max_stage_x)?;
    q.min_stage_x = f.min_stage_x;
    q.max_stage_x = f.max_stage_x;
    if let Some(ref ph) = f.mystery_bounty_phase {
        let trimmed = ph.trim();
        if !trimmed.is_empty() {
            q.mystery_bounty_phase = Some(parse_mystery_bounty_phase(trimmed)?);
        }
    }
    q.min_bb_units = f.min_bb.map(units_from_f64);
    q.max_bb_units = f.max_bb.map(units_from_f64);
    q.min_tournament_level = f.min_level;
    q.max_tournament_level = f.max_level;
    q.min_buyin_cents = f.min_buyin_cents;
    q.max_buyin_cents = f.max_buyin_cents;
    q.only_unknown_buyin = f.only_unknown_buyin;
    for c in &f.buyin_currencies {
        q = q.with_buyin_currency(parse_currency(c)?);
    }
    q.min_timestamp_utc = f.min_timestamp_utc;
    q.max_timestamp_utc = f.max_timestamp_utc;
    q.min_table_max = f.min_table_max;
    q.max_table_max = f.max_table_max;
    q.min_players = f.min_players;
    q.max_players = f.max_players;
    for p in &f.positions {
        q = q.with_position(parse_position(p)?);
    }
    for sf in &f.stack_filters {
        q = q.with_stack_filter(StackFilter {
            basis: parse_stack_basis(&sf.basis)?,
            min_bb: sf.min_bb,
            max_bb: sf.max_bb,
            max_exclusive: sf.max_exclusive,
        });
    }
    if let Some(ref mode) = f.allin_mode {
        q = q.with_allin_mode(parse_allin_mode(mode)?);
    }
    q.exclude_walks = f.exclude_walks;
    q.only_with_hole_cards = f.only_with_hole_cards;
    Ok(q)
}

pub fn resolve_combo_opt(combo_169: Option<u8>, combo_label: Option<&str>) -> ApiResult<Option<u8>> {
    if let Some(idx) = combo_169 {
        if idx >= 169 {
            return Err(ApiError::bad_request(format!(
                "combo_169 must be in 0..=168, got {idx}"
            )));
        }
        return Ok(Some(idx));
    }
    if let Some(lbl) = combo_label.filter(|s| !s.trim().is_empty()) {
        let idx = parse_combo_169_label(lbl)
            .ok_or_else(|| ApiError::bad_request(format!("invalid combo_label '{lbl}'")))?;
        return Ok(Some(idx));
    }
    Ok(None)
}

/// Resolves single or multi-hand 13x13 range selection (`combo_169` / `combo_label` / `combo_169s` / `combo_labels`)
/// into `(single_opt, bitmask_opt)` for O(1) drilldown filtering.
pub fn resolve_combo_mask(
    combo_169: Option<u8>,
    combo_label: Option<&str>,
    combo_169s: Option<&[u8]>,
    combo_labels: Option<&[String]>,
) -> ApiResult<(Option<u8>, Option<[u64; 3]>)> {
    let mut mask = [0u64; 3];
    let mut count = 0usize;
    let mut last_idx = 0u8;

    let mut add_idx = |idx: u8| {
        let word = (idx / 64) as usize;
        let bit = 1u64 << (idx % 64);
        if (mask[word] & bit) == 0 {
            mask[word] |= bit;
            count += 1;
            last_idx = idx;
        }
    };

    if let Some(idx) = resolve_combo_opt(combo_169, combo_label)? {
        add_idx(idx);
    }
    if let Some(list) = combo_169s {
        for &idx in list {
            if idx >= 169 {
                return Err(ApiError::bad_request(format!(
                    "combo_169s entry must be in 0..=168, got {idx}"
                )));
            }
            add_idx(idx);
        }
    }
    if let Some(labels) = combo_labels {
        for raw in labels {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                continue;
            }
            let idx = parse_combo_169_label(trimmed).ok_or_else(|| {
                ApiError::bad_request(format!("invalid combo_labels entry '{trimmed}'"))
            })?;
            add_idx(idx);
        }
    }

    if count == 0 {
        Ok((None, None))
    } else if count == 1 {
        Ok((Some(last_idx), Some(mask)))
    } else {
        Ok((None, Some(mask)))
    }
}

// ============================================================================
// Common Response DTOs
// ============================================================================

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct StatSummaryDto {
    pub stat_id: String,
    pub actions: u64,
    pub opps: u64,
    pub value: Option<f64>,
    pub pct: Option<f64>,
    pub display: String,
    pub no_data: bool,
    pub net_bb_total: f64,
    pub ev_net_bb_total: Option<f64>,
    pub ev_from_node_bb_total: Option<f64>,
    pub ev_from_node_bb_per_action: Option<f64>,
    pub net_from_node_bb_total: f64,
    pub net_from_node_bb_per_action: Option<f64>,
    pub bb_per_100: Option<f64>,
    pub ev_bb_per_100: Option<f64>,
    pub won_any_pot: u64,
    pub went_to_sd: u64,
    pub won_at_sd: u64,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub ev_pending: bool,
}

impl StatSummaryDto {
    pub fn from_result(r: &StatResult, metric: &str, decimals: usize) -> Self {
        let no_data = r.value.is_none() || (r.opps == 0 && r.pct.is_some());
        let display = if no_data {
            "--".to_string()
        } else if let Some(v) = r.value {
            match metric {
                "count" => format!("{:.0}", v),
                "bb_per_100" | "ev_bb_per_100" | "ev_bb_per_case" | "raw_number" => {
                    format!("{v:.decimals$}")
                }
                _ => {
                    if r.pct.is_some() {
                        format!("{v:.decimals$}%")
                    } else {
                        format!("{v:.decimals$}")
                    }
                }
            }
        } else {
            "--".to_string()
        };

        let ev_from_node_bb_per_action = if !r.ev_pending && r.actions > 0 {
            Some(r.ev_from_node_bb_total / (r.actions as f64))
        } else {
            None
        };
        let net_from_node_bb_per_action = if r.actions > 0 {
            Some(r.net_from_node_bb_total / (r.actions as f64))
        } else {
            None
        };
        let bb_per_100 = if r.actions > 0 {
            Some((r.net_bb_total / (r.actions as f64)) * 100.0)
        } else {
            None
        };
        let ev_bb_per_100 = if !r.ev_pending && r.actions > 0 {
            Some((r.ev_net_bb_total / (r.actions as f64)) * 100.0)
        } else {
            None
        };

        Self {
            stat_id: r.id.clone(),
            actions: r.actions,
            opps: r.opps,
            value: if no_data { None } else { r.value },
            pct: if no_data { None } else { r.pct },
            display,
            no_data,
            net_bb_total: r.net_bb_total,
            ev_net_bb_total: (!r.ev_pending).then_some(r.ev_net_bb_total),
            ev_from_node_bb_total: (!r.ev_pending).then_some(r.ev_from_node_bb_total),
            ev_from_node_bb_per_action,
            net_from_node_bb_total: r.net_from_node_bb_total,
            net_from_node_bb_per_action,
            bb_per_100,
            ev_bb_per_100,
            won_any_pot: r.won_any_pot_cases,
            went_to_sd: r.went_to_sd_cases,
            won_at_sd: r.won_at_sd_cases,
            ev_pending: r.ev_pending,
        }
    }
}

/// Format unix UTC seconds as `"YYYY-MM-DD HH:MM:SS UTC"` without external chrono dep.
pub fn format_utc_timestamp(ts: i64) -> String {
    if ts <= 0 {
        return "--".to_string();
    }
    let days = ts.div_euclid(86_400);
    let secs_of_day = ts.rem_euclid(86_400);
    let hour = secs_of_day / 3_600;
    let min = (secs_of_day % 3_600) / 60;
    let sec = secs_of_day % 60;

    // Howard Hinnant civil_from_days algorithm (exact proleptic Gregorian)
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = y + if m <= 2 { 1 } else { 0 };
    format!("{year:04}-{m:02}-{d:02} {hour:02}:{min:02}:{sec:02} UTC")
}

/// Strip Windows verbatim / UNC extended-length path prefix (`\\?\` or `\\?\UNC\`) for clean display and API output.
pub fn strip_windows_unc_prefix_str(raw: &str) -> String {
    if let Some(rest) = raw.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{rest}")
    } else if let Some(rest) = raw.strip_prefix(r"\\?\") {
        rest.to_string()
    } else if let Some(rest) = raw.strip_prefix("//?/UNC/") {
        format!("//{rest}")
    } else if let Some(rest) = raw.strip_prefix("//?/") {
        rest.to_string()
    } else {
        raw.to_string()
    }
}

/// Strip Windows verbatim `\\?\` prefix from a `Path` returning a clean `PathBuf`.
pub fn strip_windows_unc_prefix(path: &Path) -> std::path::PathBuf {
    std::path::PathBuf::from(strip_windows_unc_prefix_str(&path.to_string_lossy()))
}

/// Strip stray NUL (`\0`) bytes that occasionally appear in H2N3 XML/binary labels.
pub use pd_h2n::{strip_nul, strip_nul_in_place};

pub fn db_display_name(path: &Path) -> String {
    let cleaned = strip_windows_unc_prefix(path);
    cleaned
        .file_name()
        .and_then(|n| n.to_str())
        .map(String::from)
        .unwrap_or_else(|| strip_windows_unc_prefix_str(&cleaned.display().to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn additional_rooms_have_canonical_api_and_h2n_identities() {
        for (slug, alias, h2n_id, room) in [
            ("pppoker", "ppp", 60, Room::PPPoker),
            ("pokerdom", "pdom", 33, Room::Pokerdom),
            ("xpoker", "xpk", 90, Room::XPoker),
            ("vbet", "vbet", 46, Room::VBet),
        ] {
            assert!(matches!(parse_room(slug), Ok(found) if found == room));
            assert!(matches!(parse_room(alias), Ok(found) if found == room));
            assert_eq!(h2n_room_id_to_room(h2n_id), room);
            assert_eq!(Room::from_u8(room as u8), room);
            assert_eq!(room.as_str(), slug);
        }
    }
}
