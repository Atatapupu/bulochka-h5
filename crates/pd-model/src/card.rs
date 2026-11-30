use serde::{Deserialize, Serialize};
use std::fmt;

/// Compact card encoding: `0..51` in R4S format `(rank << 2) | suit`, where:
/// - `rank`: `0..12` = `2, 3, 4, 5, 6, 7, 8, 9, T, J, Q, K, A`
/// - `suit`: `0..3` = `c, d, h, s` (clubs, diamonds, hearts, spades)
/// - `0xFF` = unknown / absent card.
#[repr(transparent)]
#[derive(Copy, Clone, Eq, PartialEq, Hash, Ord, PartialOrd, Serialize, Deserialize)]
pub struct Card(pub u8);

pub const NO_CARD: Card = Card(0xFF);

pub const RANK_CHARS: [u8; 13] = *b"23456789TJQKA";
pub const SUIT_CHARS: [u8; 4] = *b"cdhs";

impl Card {
    pub const NONE: Card = NO_CARD;

    #[inline]
    pub const fn from_r4s(rank: u8, suit: u8) -> Option<Self> {
        if rank < 13 && suit < 4 {
            Some(Self((rank << 2) | suit))
        } else {
            None
        }
    }

    #[inline]
    pub const fn is_valid(self) -> bool {
        self.0 < 52
    }

    #[inline]
    pub const fn rank(self) -> u8 {
        self.0 >> 2
    }

    #[inline]
    pub const fn suit(self) -> u8 {
        self.0 & 3
    }

    /// Convert to `equity_c11.c` W7 encoding (`rank + 13 * suit`).
    #[inline]
    pub const fn to_w7(self) -> u8 {
        if self.0 >= 52 {
            0xFF
        } else {
            self.rank() + 13 * self.suit()
        }
    }

    /// Convert from `equity_c11.c` W7 encoding (`rank + 13 * suit`).
    #[inline]
    pub const fn from_w7(w7: u8) -> Self {
        if w7 >= 52 {
            NO_CARD
        } else {
            let rank = w7 % 13;
            let suit = w7 / 13;
            Self((rank << 2) | suit)
        }
    }

    /// Parse standard 2-char (e.g. `"Ah"`, `"Tc"`, `"2s"`) or `"10h"` or iPoker XML `"H9"` / `"C10"` / `"SA"`.
    pub fn parse(s: &str) -> Option<Self> {
        let b = s.trim().as_bytes();
        if b.len() < 2 || b.len() > 3 {
            return None;
        }
        // Standard: rank first, suit last ("Ah", "Ts", "10d")
        if let Some(suit) = parse_suit_byte(*b.last()?) {
            let rank_part = &b[..b.len() - 1];
            if let Some(rank) = parse_rank_bytes(rank_part) {
                return Self::from_r4s(rank, suit);
            }
        }
        // iPoker XML style: suit first, rank after ("H9", "C10", "SA", "DJ")
        if let Some(suit) = parse_suit_byte(b[0]) {
            let rank_part = &b[1..];
            if let Some(rank) = parse_rank_bytes(rank_part) {
                return Self::from_r4s(rank, suit);
            }
        }
        None
    }

    /// Canonical 13x13 hand matrix index `0..168` for 2-card NLH hands.
    /// Diagonal (0, 14, ..., 168) = AA..22; upper triangle = suited; lower triangle = offsuit.
    /// Row 0 = Ace, Row 12 = Deuce.
    #[inline]
    pub const fn matrix_169_index(a: Card, b: Card) -> Option<u8> {
        if !a.is_valid() || !b.is_valid() || a.0 == b.0 {
            return None;
        }
        let ra = 12 - a.rank(); // 0 = A, 12 = 2
        let rb = 12 - b.rank();
        let (hi, lo) = if ra <= rb { (ra, rb) } else { (rb, ra) };
        if hi == lo {
            Some(hi * 13 + hi)
        } else if a.suit() == b.suit() {
            Some(hi * 13 + lo) // upper triangle = suited
        } else {
            Some(lo * 13 + hi) // lower triangle = offsuit
        }
    }
}

#[inline]
fn parse_suit_byte(b: u8) -> Option<u8> {
    match b.to_ascii_lowercase() {
        b'c' => Some(0),
        b'd' => Some(1),
        b'h' => Some(2),
        b's' => Some(3),
        _ => None,
    }
}

#[inline]
fn parse_rank_bytes(b: &[u8]) -> Option<u8> {
    match b {
        [b'2'] => Some(0),
        [b'3'] => Some(1),
        [b'4'] => Some(2),
        [b'5'] => Some(3),
        [b'6'] => Some(4),
        [b'7'] => Some(5),
        [b'8'] => Some(6),
        [b'9'] => Some(7),
        [b'T'] | [b't'] | [b'1', b'0'] => Some(8),
        [b'J'] | [b'j'] => Some(9),
        [b'Q'] | [b'q'] => Some(10),
        [b'K'] | [b'k'] => Some(11),
        [b'A'] | [b'a'] => Some(12),
        _ => None,
    }
}

impl Default for Card {
    fn default() -> Self {
        NO_CARD
    }
}

impl fmt::Display for Card {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if !self.is_valid() {
            return f.write_str("??");
        }
        let r = RANK_CHARS[self.rank() as usize] as char;
        let s = SUIT_CHARS[self.suit() as usize] as char;
        write!(f, "{r}{s}")
    }
}

impl fmt::Debug for Card {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
}

/// Up to 6 hole cards (NLH=2, PLO4=4, PLO5=5, PLO6=6, 1-card show=1).
#[repr(C)]
#[derive(Copy, Clone, Eq, PartialEq, Default, Debug, Serialize, Deserialize)]
pub struct HoleCards {
    pub cards: [Card; 6],
    pub len: u8,
}

impl HoleCards {
    pub const EMPTY: Self = Self {
        cards: [NO_CARD; 6],
        len: 0,
    };

    pub fn from_slice(src: &[Card]) -> Self {
        let mut out = Self::EMPTY;
        let n = src.len().min(6);
        out.cards[..n].copy_from_slice(&src[..n]);
        out.len = n as u8;
        out
    }

    pub fn as_slice(&self) -> &[Card] {
        &self.cards[..(self.len as usize).min(6)]
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    pub fn parse_tokens(s: &str) -> Self {
        // Restrict scanning strictly to the first `[...]` bracket pair if present,
        // so trailing English words (e.g. `showed [As Kd] ... (pot not awarded as player cashed out)`)
        // are never misread as cards like `"as"` -> `As`.
        let slice = if let Some(open) = s.find('[') {
            let after = &s[open + 1..];
            if let Some(close) = after.find(']') {
                &after[..close]
            } else {
                after
            }
        } else {
            s
        };
        let mut out = Self::EMPTY;
        let mut idx = 0usize;
        for tok in slice.split(|c: char| c.is_whitespace() || c == ',' || c == '[' || c == ']') {
            if tok.is_empty() {
                continue;
            }
            if let Some(c) = Card::parse(tok) {
                if idx < 6 {
                    out.cards[idx] = c;
                    idx += 1;
                }
            }
        }
        out.len = idx as u8;
        out
    }

    /// Strict bracketed card parser (`[Ah Kd]`): returns `EMPTY` if no `[...]` pair is present,
    /// preventing prose words like `"as"` or `"ad"` on fold/summary lines from misparsing as cards.
    pub fn parse_bracketed(s: &str) -> Self {
        let Some(open) = s.find('[') else {
            return Self::EMPTY;
        };
        let after = &s[open + 1..];
        let Some(close) = after.find(']') else {
            return Self::EMPTY;
        };
        Self::parse_tokens(&after[..close])
    }
}

/// Up to 3 runout boards (normal=1, RIT twice=2, RIT thrice=3, ClubGG 2x BOARD=2).
#[repr(C)]
#[derive(Copy, Clone, Eq, PartialEq, Default, Debug, Serialize, Deserialize)]
pub struct BoardSet {
    pub boards: [[Card; 5]; 3],
    pub lens: [u8; 3],
    pub num_boards: u8,
}

impl BoardSet {
    pub const EMPTY: Self = Self {
        boards: [[NO_CARD; 5]; 3],
        lens: [0; 3],
        num_boards: 0,
    };

    pub fn push_card(&mut self, board_idx: usize, card: Card) {
        if board_idx >= 3 || !card.is_valid() {
            return;
        }
        let len = self.lens[board_idx] as usize;
        if len < 5 {
            self.boards[board_idx][len] = card;
            self.lens[board_idx] = (len + 1) as u8;
            if self.num_boards <= board_idx as u8 {
                self.num_boards = (board_idx + 1) as u8;
            }
        }
    }

    pub fn set_board(&mut self, board_idx: usize, cards: &[Card]) {
        if board_idx >= 3 {
            return;
        }
        let n = cards.len().min(5);
        self.boards[board_idx] = [NO_CARD; 5];
        self.boards[board_idx][..n].copy_from_slice(&cards[..n]);
        self.lens[board_idx] = n as u8;
        if n > 0 && self.num_boards <= board_idx as u8 {
            self.num_boards = (board_idx + 1) as u8;
        }
    }

    pub fn board(&self, idx: usize) -> &[Card] {
        if idx >= 3 {
            &[]
        } else {
            &self.boards[idx][..(self.lens[idx] as usize).min(5)]
        }
    }
}
