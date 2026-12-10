//! Group A room parsers: 888poker, CoinPoker, GGPoker, and PokerStars (+ Zoom + ClawPoker).

pub mod coinpoker;
pub mod ggpoker;
pub mod p888;
pub mod pokerstars;
pub mod ps_common;

#[cfg(test)]
mod tests;

use crate::RoomParser;

/// Returns all Group A room parsers in detection priority order.
/// Specific rooms (`888`, `CoinPoker`, `GGPoker`) run before `PokerStars` so H2N3/H2N4
/// converted files (`Table 'GG ...'`, `Table 'CPR_...'`) are claimed by their true room,
/// and `PokerStars` yields Group B table prefixes (`WPN_`, `IP_`, `CHC_`, `WPT_`, `WPTG_`, `PKNG_`, `CGG_`, `SPMA_`, `PPP_`, `PDOM_`, `XPK_`, `VBET_`).
pub fn parsers() -> Vec<Box<dyn RoomParser>> {
    vec![
        Box::new(p888::P888Parser),
        Box::new(coinpoker::CoinPokerParser),
        Box::new(ggpoker::GGPokerParser::new()),
        Box::new(pokerstars::PokerStarsParser),
    ]
}
