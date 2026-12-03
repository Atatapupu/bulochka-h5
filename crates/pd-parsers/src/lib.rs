pub mod archive;
pub mod group_a;
pub mod group_b;

use pd_model::{QuarantineReason, RawParsedHand, Room};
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
            return p.room().as_str();
        }
    }
    "unknown"
}

/// Auto-detect room and parse a single raw hand text block into `RawParsedHand`.
pub fn parse_hand_auto(raw_hand: &str) -> Result<RawParsedHand, QuarantineReason> {
    let trimmed = raw_hand.trim();
    if trimmed.is_empty() {
        return Err(QuarantineReason::ParseError("empty hand text".into()));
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
