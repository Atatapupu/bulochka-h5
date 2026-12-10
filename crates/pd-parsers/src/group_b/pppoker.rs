use crate::group_b::common::{parse_ps_like_hand, table_has_prefix, PsLikeOptions};
use crate::RoomParser;
use pd_model::{QuarantineReason, RawParsedHand, Room};

/// PPPoker H2N exports in PokerStars-compatible form.
pub struct PPPokerParser;

impl RoomParser for PPPokerParser {
    fn room(&self) -> Room {
        Room::PPPoker
    }

    fn can_parse(&self, raw_hand: &str) -> bool {
        let trimmed = raw_hand.trim_start_matches('\u{feff}');
        let first = match trimmed.lines().find(|line| !line.trim().is_empty()) {
            Some(line) => line.trim(),
            None => return false,
        };
        if first.starts_with("PPPoker Hand #") {
            return true;
        }
        (first.starts_with("PokerStars Hand #")
            || first.starts_with("PokerStars Game #")
            || first.starts_with("Poker Hand #"))
            && table_has_prefix(trimmed, "PPP_")
    }

    fn parse_hand(&self, raw_hand: &str) -> Result<RawParsedHand, QuarantineReason> {
        parse_ps_like_hand(
            raw_hand.trim_start_matches('\u{feff}'),
            Room::PPPoker,
            PsLikeOptions {
                normalize_hu_allin_raise: false,
                infer_missing_uncalled: true,
            },
        )
    }
}
