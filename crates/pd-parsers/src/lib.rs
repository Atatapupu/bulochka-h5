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
    if fname.contains("satellite")
        || fname.contains("mega to ")
        || fname.contains("mega_to")
        || fname.contains("sat to ")
        || fname.contains("sat_to")
        || tournament_meta::has_step_digit(&fname)
        || fname_raw.contains("Сателлит")
        || fname_raw.contains("сателлит")
    {
        return SourceFormatHint::Satellite;
    }
    if fname.contains("mystery")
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
            if matches!(
                *format,
                GameFormat::Mtt
                    | GameFormat::Sng
                    | GameFormat::Pko
                    | GameFormat::MysteryBounty
            ) {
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
    }
}
