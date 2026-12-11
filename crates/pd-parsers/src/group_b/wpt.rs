use crate::group_b::common::{parse_ps_like_hand, table_has_prefix, PsLikeOptions};
use crate::RoomParser;
use pd_model::{QuarantineReason, RawParsedHand, Room};

/// WPT Global parser (Cash + MTT).
///
/// Detects explicit WPT headers (`WPT ... Hand #`, headers containing `WPT` like `WPT Passport`)
/// and `Table 'WPT_...'` / `Table 'WPTG_...'` / `Table 'PKNG_...'` table names even when the header says
/// `PokerStars Hand #` or `Poker Hand #`.
pub struct WptParser;

impl RoomParser for WptParser {
    fn room(&self) -> Room {
        Room::WptGlobal
    }

    fn can_parse(&self, raw_hand: &str) -> bool {
        let trimmed = raw_hand.trim_start_matches('\u{feff}');
        let first = match trimmed.lines().find(|l| !l.trim().is_empty()) {
            Some(l) => l.trim(),
            None => return false,
        };
        if (first.starts_with("WPT ") && (first.contains(" Hand #") || first.contains(" Game #")))
            || first.starts_with("WPTGlobal Hand #")
            || first.starts_with("WPT Global Hand #")
            || first.starts_with("WPTG Hand #")
        {
            return true;
        }
        // `Table 'WPT_...'` / `Table 'WPTG_...'` (MTT / H2N3) or `Table 'PKNG_...'` (WPT Global Cash `WPT ALL.txt`)
        if table_has_prefix(trimmed, "WPT_")
            || table_has_prefix(trimmed, "WPTG_")
            || table_has_prefix(trimmed, "PKNG_")
        {
            return true;
        }
        // PS-like header mentioning `WPT` in tournament/room title (only if not another room's table prefix)
        if (first.starts_with("PokerStars Hand #") || first.starts_with("Poker Hand #"))
            && (first.contains(" WPT ") || first.contains("WPT Global"))
            && !table_has_prefix(trimmed, "CHC_")
            && !table_has_prefix(trimmed, "WPN_")
            && !table_has_prefix(trimmed, "IP_")
            && !table_has_prefix(trimmed, "SPMA_")
            && !table_has_prefix(trimmed, "CGG_")
            && !table_has_prefix(trimmed, "PPP_")
            && !table_has_prefix(trimmed, "PDOM_")
            && !table_has_prefix(trimmed, "XPK_")
            && !table_has_prefix(trimmed, "VBET_")
        {
            return true;
        }
        false
    }

    fn parse_hand(&self, raw_hand: &str) -> Result<RawParsedHand, QuarantineReason> {
        parse_ps_like_hand(
            raw_hand.trim_start_matches('\u{feff}'),
            Room::WptGlobal,
            PsLikeOptions {
                normalize_hu_allin_raise: false,
                infer_missing_uncalled: true,
            },
        )
    }
}
