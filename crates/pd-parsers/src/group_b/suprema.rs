use crate::group_b::common::{parse_ps_like_hand, table_has_prefix, PsLikeOptions};
use crate::RoomParser;
use pd_model::{QuarantineReason, RawParsedHand, Room};

/// Suprema (`SPMA_` / `Suprema Hand #...`) + universal H2N4 PS-dialect fallback parser.
///
/// Must be registered LAST in `group_b::parsers()` so explicit room parsers match first, while
/// Suprema (`SPMA_`) and any other H2N4 `<RoomName> Hand #...` export (Pokerdom, PartyPoker,
/// PPPoker, etc.) still parse cleanly into canonical `RawParsedHand` with full accounting verification.
pub struct SupremaAndH2n4Parser;

impl RoomParser for SupremaAndH2n4Parser {
    fn room(&self) -> Room {
        Room::Suprema
    }

    fn can_parse(&self, raw_hand: &str) -> bool {
        let trimmed = raw_hand.trim_start_matches('\u{feff}');
        let first = match trimmed.lines().find(|l| !l.trim().is_empty()) {
            Some(l) => l.trim(),
            None => return false,
        };
        if first.starts_with("Suprema Hand #") || first.starts_with("SupremaPoker Hand #") {
            return true;
        }
        if (first.starts_with("PokerStars Hand #")
            || first.starts_with("PokerStars Game #")
            || first.starts_with("Poker Hand #"))
            && table_has_prefix(trimmed, "SPMA_")
        {
            return true;
        }
        // Universal H2N4 fallback: `<Room> Hand #<id>:` or `<Room> Game #<id>:` plus `Table '` and `Seat ` lines
        if (first.contains(" Hand #") || first.contains(" Game #"))
            && first.contains(':')
            && trimmed.contains("Table '")
            && trimmed.contains("Seat ")
        {
            return true;
        }
        false
    }

    fn parse_hand(&self, raw_hand: &str) -> Result<RawParsedHand, QuarantineReason> {
        let trimmed = raw_hand.trim_start_matches('\u{feff}');
        let first = trimmed
            .lines()
            .find(|l| !l.trim().is_empty())
            .map(str::trim)
            .unwrap_or("");

        let room = if first.starts_with("Suprema")
            || table_has_prefix(trimmed, "SPMA_")
            || table_has_prefix(trimmed, "SUP_")
        {
            Room::Suprema
        } else {
            Room::Unknown
        };

        parse_ps_like_hand(
            trimmed,
            room,
            PsLikeOptions {
                normalize_hu_allin_raise: false,
                infer_missing_uncalled: true,
            },
        )
    }
}
