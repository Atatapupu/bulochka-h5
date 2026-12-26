pub mod archive;
pub mod group_a;
pub mod group_b;
pub mod tournament_meta;

pub use group_b::common::{parse_blinds_paren_with_slice, slice_has_currency_marker};

use pd_model::{GameFormat, QuarantineReason, RawParsedHand, Room};
use std::sync::OnceLock;

/// Common interface implemented by every poker room parser.
pub trait RoomParser: Send + Sync {
    fn room(&self) -> Room;
    fn can_parse(&self, raw_hand: &str) -> bool;
    fn parse_hand(&self, raw_hand: &str) -> Result<RawParsedHand, QuarantineReason>;
}

/// Returns all registered room parsers across Group A and Group B in priority detection order.
pub fn all_parsers() -> Vec<Box<dyn RoomParser>> {
    let mut parsers = group_a::parsers();
    parsers.extend(group_b::parsers());
    parsers
}

fn static_parsers() -> &'static [Box<dyn RoomParser>] {
    static PARSERS: OnceLock<Vec<Box<dyn RoomParser>>> = OnceLock::new();
    PARSERS.get_or_init(all_parsers)
}

/// Detect canonical room slug (`"PokerStars"`, `"GGPoker"`, ...) from a raw hand snippet even when
/// full parsing later fails, falling back to `"unknown"` only if no room matches.
pub fn detect_room_hint(raw_hand: &str) -> &'static str {
    let trimmed = raw_hand.trim();
    if trimmed.is_empty() {
        return "unknown";
    }
    for p in static_parsers() {
        if p.can_parse(trimmed) {
            // The shared parser advertises PokerStars even when parsing a
            // malformed native ClawPoker export fails before reading seats.
            if p.room() == Room::PokerStars
                && trimmed.trim_start_matches('\u{FEFF}').starts_with("ClawPoker Hand #")
            {
                return Room::ClawPoker.as_str();
            }
            return p.room().as_str();
        }
    }
    "unknown"
}

/// Returns `true` when `source_path` carries explicit 888 BLAST file/folder naming (`_blast`, `blast.csv`, etc.).
#[inline]
pub fn has_blast_path_hint(source_path: &str) -> bool {
    let lower = source_path.to_ascii_lowercase();
    lower.contains("_blast")
        || lower.contains("-blast")
        || lower.contains("\\blast\\")
        || lower.contains("/blast/")
        || lower.contains("blast.csv")
        || lower.contains("blast.txt")
}

/// Returns `true` when an archived or direct [`archive::SourceRef`] carries explicit 888 BLAST naming.
#[inline]
pub fn has_blast_source_hint(src: &archive::SourceRef) -> bool {
    has_blast_path_hint(&src.container_path.to_string_lossy())
        || src.inner_path.as_deref().is_some_and(has_blast_path_hint)
}

/// Lightweight 1-byte source filename / path classification hint (zero per-hand heap alloc).
#[repr(u8)]
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
pub enum SourceFormatHint {
    #[default]
    None = 0,
    Blast888 = 1,
    FlipoutFree = 2,
    FlipAndGo = 3,
    BattleRoyale = 4,
    Satellite = 5,
    MysteryBounty = 6,
    Pko = 7,
    RocketDash = 8,
}

impl SourceFormatHint {
    #[inline]
    pub fn or(self, fallback: Self) -> Self {
        if self != Self::None {
            self
        } else {
            fallback
        }
    }
}

/// Detect canonical format hint from an archive entry filename or file path.
/// Uses strictly the basename for tournament-brand matching so parent folder names
/// never leak across sibling files, plus explicit 888 BLAST and `__mystery`/`__knockout` markers.
pub fn detect_source_format_hint(source_path: &str) -> SourceFormatHint {
    if source_path.is_empty() {
        return SourceFormatHint::None;
    }
    let trimmed_path = source_path.trim_end_matches(['/', '\\']);
    if trimmed_path.is_empty() {
        return SourceFormatHint::None;
    }
    let fname_raw = trimmed_path
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(trimmed_path);
    let fname = fname_raw.to_ascii_lowercase();
    let parent_lo = trimmed_path
        .len()
        .checked_sub(fname_raw.len())
        .map(|cut| {
            trimmed_path[..cut]
                .trim_end_matches(['/', '\\'])
                .rsplit(['/', '\\'])
                .next()
                .unwrap_or("")
                .to_ascii_lowercase()
        })
        .unwrap_or_default();

    if fname.contains("flipout") || fname.contains("cash drop") || fname.contains("cash_drop") {
        return SourceFormatHint::FlipoutFree;
    }
    if fname.contains("flip & go") || fname.contains("flip&go") || fname.contains("flip_and_go") {
        return SourceFormatHint::FlipAndGo;
    }
    if fname.contains("battle royale") || fname.contains("battle_royale") {
        return SourceFormatHint::BattleRoyale;
    }
    if tournament_meta::has_satellite_marker(&fname, fname_raw) {
        return SourceFormatHint::Satellite;
    }
    if fname.contains("rocket dash") || fname.contains("rocket_dash") {
        return SourceFormatHint::RocketDash;
    }
    if fname.contains("mystery")
        || fname.contains("myster¥")
        || fname.contains("myster￥")
        || tournament_meta::has_word_ci(&fname, "enigma")
        || tournament_meta::has_word_ci(&fname, "cryptic")
        || fname.contains("wonderbox")
        || fname.contains("golden vault")
        || fname.contains("golden_vault")
        || fname.contains("secret ko")
        || fname.contains("secret_ko")
        || ((fname.contains("sunday showdown")
            || fname.contains("mini showdown")
            || fname.contains("saturday showdown")
            || fname.contains("sunday snowdown"))
            && !fname.contains("-nlh")
            && !fname.contains("nlh "))
        || fname.contains("__mystery")
        || parent_lo.ends_with("__mystery")
    {
        return SourceFormatHint::MysteryBounty;
    }
    if fname.contains("bounty")
        || fname.contains("bounties")
        || fname.contains("knockout")
        || fname.contains("pko")
        || fname.contains("thursday snowdown")
        || fname.contains("sunday heater")
        || fname.contains("daily heater")
        || fname.contains("mini heater")
        || fname.contains("deepstack heater")
        || fname.contains("friday night fight")
        || fname.contains("thursday throwdown")
        || fname.contains("friday fisticuffs")
        || fname.contains("tuesday takedown")
        || tournament_meta::has_ko_word(&fname)
        || fname_raw.contains("Баунти")
        || fname_raw.contains("баунти")
        || fname.contains("__knockout")
        || parent_lo.ends_with("__knockout")
    {
        return SourceFormatHint::Pko;
    }
    if has_blast_path_hint(source_path) {
        return SourceFormatHint::Blast888;
    }
    SourceFormatHint::None
}

/// Detect canonical source hint for an archived or direct [`archive::SourceRef`],
/// prioritizing inner archive entry filenames over container paths.
#[inline]
pub fn detect_source_ref_format_hint(src: &archive::SourceRef) -> SourceFormatHint {
    let inner = src
        .inner_path
        .as_deref()
        .map(detect_source_format_hint)
        .unwrap_or(SourceFormatHint::None);
    if inner != SourceFormatHint::None {
        return inner;
    }
    detect_source_format_hint(&src.container_path.to_string_lossy())
}

/// Apply a pre-computed [`SourceFormatHint`] to raw tournament format & buy-in fields.
#[inline]
pub(crate) fn apply_source_hint_fields(
    hint: SourceFormatHint,
    room: Room,
    format: &mut GameFormat,
    buyin_cents: &mut i32,
    bounty_pool_cents: &mut i32,
    buyin_currency: &mut pd_model::Currency,
    buyin_known: &mut bool,
) {
    if hint == SourceFormatHint::None || !format.is_tournament() {
        return;
    }
    match hint {
        SourceFormatHint::None => {}
        SourceFormatHint::Blast888 => {
            if room == Room::Poker888 && *format == GameFormat::Mtt {
                *format = GameFormat::BlastSpin;
            }
        }
        SourceFormatHint::FlipoutFree => {
            // A GG-native header with its own paid buy-in wins over the file name
            // (H2N3-stripped files carry a fake header from another room and stay zeroed).
            if room == Room::GGPoker && *buyin_known && *buyin_cents > 0 {
                return;
            }
            *format = GameFormat::Flipout;
            *buyin_cents = 0;
            *bounty_pool_cents = 0;
            *buyin_known = true;
            if *buyin_currency == pd_model::Currency::Chips {
                *buyin_currency = pd_model::Currency::Usd;
            }
        }
        SourceFormatHint::FlipAndGo => {
            if *format == GameFormat::Mtt {
                *format = GameFormat::Flipout;
            }
        }
        SourceFormatHint::BattleRoyale => {
            if room == Room::GGPoker
                && matches!(
                    *format,
                    GameFormat::Mtt
                        | GameFormat::Sng
                        | GameFormat::Pko
                        | GameFormat::MysteryBounty
                )
            {
                *format = GameFormat::BattleRoyale;
            }
        }
        SourceFormatHint::Satellite => {
            if matches!(
                *format,
                GameFormat::Mtt | GameFormat::Pko | GameFormat::MysteryBounty
            ) {
                *format = GameFormat::Satellite;
            }
        }
        SourceFormatHint::MysteryBounty => {
            if matches!(*format, GameFormat::Mtt | GameFormat::Pko) {
                *format = GameFormat::MysteryBounty;
            }
        }
        SourceFormatHint::Pko => {
            if *format == GameFormat::Mtt {
                *format = GameFormat::Pko;
            }
        }
        SourceFormatHint::RocketDash => {
            if matches!(
                *format,
                GameFormat::Mtt | GameFormat::Pko | GameFormat::MysteryBounty
            ) {
                *format = GameFormat::RocketDash;
            }
        }
    }
}

/// Apply a pre-computed [`SourceFormatHint`] to a parsed tournament hand without touching Cash/Zoom/AoF.
#[inline]
pub fn apply_source_hint_kind(hint: SourceFormatHint, hand: &mut RawParsedHand) {
    apply_source_hint_fields(
        hint,
        hand.room,
        &mut hand.format,
        &mut hand.buyin_cents,
        &mut hand.bounty_pool_cents,
        &mut hand.buyin_currency,
        &mut hand.buyin_known,
    );
}

/// Promote datamined 888poker BLAST files/folders and GGPoker Mystery/Knockout/Flipout files
/// when header lacks an explicit tag or had title stripped by H2N3 converters.
#[inline]
pub fn apply_source_format_hint(source_path: &str, hand: &mut RawParsedHand) {
    apply_source_hint_kind(detect_source_format_hint(source_path), hand);
}

/// Auto-detect room and parse a single raw hand text block into `RawParsedHand`.
pub fn parse_hand_auto(raw_hand: &str) -> Result<RawParsedHand, QuarantineReason> {
    let trimmed = raw_hand.trim();
    if trimmed.is_empty() {
        return Err(QuarantineReason::ParseError("empty hand text".into()));
    }
    if trimmed.contains("PD_ERR_TRUNCATED_HAND_EXCEEDS_512K") {
        return Err(QuarantineReason::ParseError(
            "hand block exceeded 512 KiB safety limit and was truncated".into(),
        ));
    }
    for p in static_parsers() {
        if p.can_parse(trimmed) {
            return p.parse_hand(trimmed);
        }
    }
    let head: String = trimmed.lines().take(2).collect::<Vec<_>>().join(" | ");
    Err(QuarantineReason::ParseError(format!(
        "unrecognized hand format: {head}"
    )))
}

#[cfg(test)]
mod hint_tests {
    use super::*;

    #[test]
    fn clawpoker_quarantine_keeps_the_native_room_even_without_seats() {
        let hand = "\u{FEFF}ClawPoker Hand #123: Hold'em No Limit ($1/$2 USD)\nTable 'North' 6-max";
        assert!(parse_hand_auto(hand).is_err());
        assert_eq!(detect_room_hint(hand), "clawpoker");
        assert_eq!(detect_room_hint(&hand.replace("ClawPoker", "PokerStars")), "pokerstars");
    }

    #[test]
    fn detect_source_format_hint_ignores_ancestor_folders() {
        assert_eq!(
            detect_source_format_hint(r"C:\Temp\Баунти_тест\GGMasters_150.txt"),
            SourceFormatHint::None
        );
        assert_eq!(
            detect_source_format_hint(r"C:\Temp\Сателлиты\Main_Event.txt"),
            SourceFormatHint::None
        );
        assert_eq!(
            detect_source_format_hint(r"C:\Temp\gg_field\$1050__Mystery\Subdir\Inner_Event.txt"),
            SourceFormatHint::None
        );
        assert_eq!(
            detect_source_format_hint(r"C:\Temp\gg_field\$1050__Mystery\20250101_tour.txt"),
            SourceFormatHint::MysteryBounty
        );
        assert_eq!(
            detect_source_format_hint(r"C:\Temp\gg_field\Баунти_Турнир_15.txt"),
            SourceFormatHint::Pko
        );
        assert_eq!(
            detect_source_format_hint(r"E:\db\wpt\5.5-33$\NLH - T599093 - $11 Rocket Dash 10BB, Bounty.txt"),
            SourceFormatHint::RocketDash
        );
        assert_eq!(
            detect_source_format_hint(r"E:\db\wpt\5.5-33$\NLH - T596168 - ¥188 WPT® MYSTER¥ Millions Day 2.txt"),
            SourceFormatHint::MysteryBounty
        );
    }

    #[test]
    fn v50122_wpt_rocket_dash_mystery_yen_and_bounty_elim_flag() {
        assert_eq!(
            tournament_meta::detect_tournament_format_canonical(
                Room::WptGlobal,
                "$11 Rocket Dash 10BB, Bounty Hold'em No Limit",
                "",
                true,
                0,
            ),
            GameFormat::RocketDash
        );
        assert_eq!(
            tournament_meta::detect_tournament_format_canonical(
                Room::WptGlobal,
                "¥188 MYSTER¥ Millions Day 2 Hold'em No Limit",
                "",
                false,
                0,
            ),
            GameFormat::MysteryBounty
        );
        assert_eq!(
            tournament_meta::detect_tournament_format_canonical(
                Room::WptGlobal,
                "￥188 MYSTER￥ Millions Day 1 Hold'em No Limit",
                "",
                false,
                0,
            ),
            GameFormat::MysteryBounty
        );
        assert_eq!(
            tournament_meta::detect_tournament_format_canonical(
                Room::WptGlobal,
                "$5.50 Hyper Dash Hold'em No Limit",
                "",
                false,
                0,
            ),
            GameFormat::Mtt
        );

        let chat_only = "PokerStars Hand #1: Tournament #1, $11 Hold'em No Limit\nAlice said, \"bob wins the $100 bounty for eliminating charlie\"\n";
        assert!(!pd_model::raw_text_has_bounty_elim_award(chat_only));
        let real_elim = "PokerStars Hand #2: Tournament #596516, $110 Daily Crown Friday Main Event Hold'em No Limit\nbenjamin881 wins the $100.00 bounty for eliminating uniq\n";
        assert!(pd_model::raw_text_has_bounty_elim_award(real_elim));

        let existing = pd_model::HandRec {
            hand_uid: 2,
            dedup_key: 2,
            timestamp_utc: 1_700_000_000,
            sb_units: 100,
            bb_units: 200,
            ante_units: 0,
            straddle_units: 0,
            rake_units: 0,
            splash_units: 0,
            event_offset: 0,
            upload_id: 2,
            flags: pd_model::hand_flags::BUYIN_KNOWN,
            buyin_cents: 11_000,
            bounty_pool_cents: 0,
            event_count: 0,
            tournament_level: 1,
            room_id: Room::WptGlobal as u8,
            game_type: pd_model::GameType::Nlh as u8,
            format: GameFormat::Mtt as u8,
            currency: pd_model::Currency::Chips as u8,
            table_max: 6,
            n_players: 6,
            button_seat: 1,
            num_boards: 1,
            board_lens: [0, 0, 0],
            buyin_currency: pd_model::Currency::Usd as u8,
            boards: [0xFF; 15],
            board_texture_bits: 0,
            raw_entry_idx: 0,
            _pad1: 0,
        };
        let reclassified = tournament_meta::reclassify_raw_header_with_source(
            Room::WptGlobal,
            Some(r"E:\db\wpt"),
            real_elim,
            &existing,
        )
        .expect("reclassify must promote erased Mystery title with bounty elim line");
        assert_eq!(reclassified.0, GameFormat::MysteryBounty as u8);
        assert_ne!(reclassified.4 & pd_model::hand_flags::HAS_BOUNTY_ELIM, 0);
        assert_ne!(reclassified.4 & pd_model::hand_flags::HAS_PKO, 0);
    }
}
