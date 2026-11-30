use crate::group_b::common::{parse_ps_like_hand, table_has_prefix, PsLikeOptions};
use crate::RoomParser;
use pd_model::{QuarantineReason, RawParsedHand, Room};

/// Chico Network parser (H2N4 `Chico Hand #...` and PlanetConverter/H2N3 `Table 'CHC_...'`).
///
/// Key invariant (`OPEN-GAPS` `chico-call-as-raise`):
/// Normalizes 1v1 all-in calls that Chico logs as `raises X to Y [and is all-in]` followed by
/// `Uncalled bet (X) returned` into canonical `ActionKind::Call` with zero chip imbalance.
pub struct ChicoParser;

impl RoomParser for ChicoParser {
    fn room(&self) -> Room {
        Room::Chico
    }

    fn can_parse(&self, raw_hand: &str) -> bool {
        let trimmed = raw_hand.trim_start_matches('\u{feff}');
        let first = match trimmed.lines().find(|l| !l.trim().is_empty()) {
            Some(l) => l.trim(),
            None => return false,
        };
        if first.starts_with("Chico Hand #") || first.starts_with("Chico Network Hand #") {
            return true;
        }
        if (first.starts_with("PokerStars Hand #")
            || first.starts_with("PokerStars Game #")
            || first.starts_with("Poker Hand #"))
            && table_has_prefix(trimmed, "CHC_")
        {
            return true;
        }
        false
    }

    fn parse_hand(&self, raw_hand: &str) -> Result<RawParsedHand, QuarantineReason> {
        parse_ps_like_hand(
            raw_hand.trim_start_matches('\u{feff}'),
            Room::Chico,
            PsLikeOptions {
                normalize_hu_allin_raise: true,
                infer_missing_uncalled: true,
            },
        )
    }
}
