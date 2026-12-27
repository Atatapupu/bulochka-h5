use crate::group_b::common::{parse_ps_like_hand, table_has_prefix, PsLikeOptions};
use crate::RoomParser;
use pd_model::{QuarantineReason, RawParsedHand, Room};

/// Unified parser for PokerStars-dialect H2N3/H2N4 exports and explicit `<Room> Hand #` headers
/// (`PPPoker`, `Pokerdom`, `XPoker`, `VBet`) across all supported formats (Cash, MTT, PKO, Spin, SNG).
pub struct PsLikeRoomParser {
    room: Room,
    table_prefix: &'static str,
    explicit_header: &'static str,
}

impl PsLikeRoomParser {
    pub const fn new(
        room: Room,
        table_prefix: &'static str,
        explicit_header: &'static str,
    ) -> Self {
        Self {
            room,
            table_prefix,
            explicit_header,
        }
    }
}

impl RoomParser for PsLikeRoomParser {
    fn room(&self) -> Room {
        self.room
    }

    fn can_parse(&self, raw_hand: &str) -> bool {
        let trimmed = raw_hand.trim_start_matches('\u{feff}');
        let first = match trimmed.lines().find(|line| !line.trim().is_empty()) {
            Some(line) => line.trim(),
            None => return false,
        };
        if first.starts_with(self.explicit_header) {
            return true;
        }
        (first.starts_with("PokerStars Hand #")
            || first.starts_with("PokerStars Game #")
            || first.starts_with("Poker Hand #"))
            && table_has_prefix(trimmed, self.table_prefix)
    }

    fn parse_hand(&self, raw_hand: &str) -> Result<RawParsedHand, QuarantineReason> {
        parse_ps_like_hand(
            raw_hand.trim_start_matches('\u{feff}'),
            self.room,
            PsLikeOptions {
                normalize_hu_allin_raise: false,
                infer_missing_uncalled: true,
            },
        )
    }
}

pub const PPPOKER: PsLikeRoomParser =
    PsLikeRoomParser::new(Room::PPPoker, "PPP_", "PPPoker Hand #");
pub const POKERDOM: PsLikeRoomParser =
    PsLikeRoomParser::new(Room::Pokerdom, "PDOM_", "Pokerdom Hand #");
pub const XPOKER: PsLikeRoomParser =
    PsLikeRoomParser::new(Room::XPoker, "XPK_", "XPoker Hand #");
pub const VBET: PsLikeRoomParser =
    PsLikeRoomParser::new(Room::VBet, "VBET_", "VBet Hand #");
pub const AUTOPILOTPOKER: PsLikeRoomParser =
    PsLikeRoomParser::new(Room::AutopilotPoker, "Autopilot-", "AutopilotPoker Hand #");
