use crate::allin_ev::{eval_short_deck_r4s, straight_high_short_deck};
use crate::ffi::{eval_cards, score_category};
use crate::plo::eval_omaha_best_combo;
use pd_model::{CanonicalHand, Card, GameType, Street};
use serde::{Deserialize, Serialize};

/// 16-level semantic poker hand class.
#[repr(u8)]
#[derive(Copy, Clone, Eq, PartialEq, Ord, PartialOrd, Hash, Debug, Serialize, Deserialize)]
pub enum HandClass {
    Air = 0,
    AirOneOver = 1,
    AirTwoOver = 2,
    Underpair = 3,
    WeakPair = 4,
    ThirdPair = 5,
    SecondPair = 6,
    TopPairWeakKicker = 7,
    TopPairStrongKicker = 8,
    Overpair = 9,
    TwoPair = 10,
    Trips = 11,
    Set = 12,
    Straight = 13,
    Flush = 14,
    FullHousePlus = 15,
}

impl HandClass {
    #[inline]
    pub const fn from_u8(v: u8) -> Option<Self> {
        match v {
            0 => Some(Self::Air),
            1 => Some(Self::AirOneOver),
            2 => Some(Self::AirTwoOver),
            3 => Some(Self::Underpair),
            4 => Some(Self::WeakPair),
            5 => Some(Self::ThirdPair),
            6 => Some(Self::SecondPair),
            7 => Some(Self::TopPairWeakKicker),
            8 => Some(Self::TopPairStrongKicker),
            9 => Some(Self::Overpair),
            10 => Some(Self::TwoPair),
            11 => Some(Self::Trips),
            12 => Some(Self::Set),
            13 => Some(Self::Straight),
            14 => Some(Self::Flush),
            15 => Some(Self::FullHousePlus),
            _ => None,
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Air => "air",
            Self::AirOneOver => "air_1_over",
            Self::AirTwoOver => "air_2_over",
            Self::Underpair => "underpair",
            Self::WeakPair => "weak_pair",
            Self::ThirdPair => "third_pair",
            Self::SecondPair => "second_pair",
            Self::TopPairWeakKicker => "top_pair_weak",
            Self::TopPairStrongKicker => "top_pair_strong",
            Self::Overpair => "overpair",
            Self::TwoPair => "two_pair",
            Self::Trips => "trips",
            Self::Set => "set",
            Self::Straight => "straight",
            Self::Flush => "flush",
            Self::FullHousePlus => "full_house_plus",
        }
    }

    pub const fn label_ru(self) -> &'static str {
        match self {
            Self::Air => "воздух",
            Self::AirOneOver => "воздух+1 оверкарта",
            Self::AirTwoOver => "воздух+2 оверкарты",
            Self::Underpair => "андерпара",
            Self::WeakPair => "слабая пара",
            Self::ThirdPair => "третья пара",
            Self::SecondPair => "вторая пара / покет ниже топа",
            Self::TopPairWeakKicker => "топ-пара слабый кикер",
            Self::TopPairStrongKicker => "топ-пара сильный кикер",
            Self::Overpair => "оверпара",
            Self::TwoPair => "две пары",
            Self::Trips => "трипс",
            Self::Set => "сет",
            Self::Straight => "стрит",
            Self::Flush => "флеш",
            Self::FullHousePlus => "фулл+",
        }
    }

    /// Map 16-level `HandClass` + draw presence to the 6 canonical postflop strength categories.
    #[inline]
    pub const fn to_category(self, has_draw: bool) -> PostflopCategory {
        match self as u8 {
            10..=15 => PostflopCategory::Monster,
            8..=9 => PostflopCategory::Strong,
            6..=7 => PostflopCategory::Medium,
            3..=5 => PostflopCategory::Weak,
            _ => {
                if has_draw {
                    PostflopCategory::Draw
                } else {
                    PostflopCategory::Air
                }
            }
        }
    }
}

/// 6 canonical postflop hand strength categories (`Monster / Strong / Medium / Weak / Draw / Air`).
#[repr(u8)]
#[derive(Copy, Clone, Eq, PartialEq, Ord, PartialOrd, Hash, Debug, Serialize, Deserialize)]
pub enum PostflopCategory {
    Air = 0,
    Draw = 1,
    Weak = 2,
    Medium = 3,
    Strong = 4,
    Monster = 5,
}

impl PostflopCategory {
    #[inline]
    pub const fn from_u8(v: u8) -> Option<Self> {
        match v {
            0 => Some(Self::Air),
            1 => Some(Self::Draw),
            2 => Some(Self::Weak),
            3 => Some(Self::Medium),
            4 => Some(Self::Strong),
            5 => Some(Self::Monster),
            _ => None,
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Air => "Air",
            Self::Draw => "Draw",
            Self::Weak => "Weak",
            Self::Medium => "Medium",
            Self::Strong => "Strong",
            Self::Monster => "Monster",
        }
    }
}

/// Compact bit layout for `PlayerHandRec::{flop,turn,river}_hand_class: u8`.
///
/// - `0x00`: unclassified / `NO_DATA` (matches default zero-initialized `PlayerHandRec`).
/// - Bit 7 (`0x80`): `IS_CLASSIFIED` (1 = valid classified street hand).
/// - Bits 0..3 (`0x0F`): exact `HandClass` (`0..=15`).
/// - Bit 4 (`0x10`): Flush Draw (`fd`).
/// - Bit 5 (`0x20`): Strong Straight Draw (`straight_ranks >= 2`, OESD / double gutshot).
/// - Bit 6 (`0x40`): Gutshot (`straight_ranks == 1`).
pub mod hand_class_bits {
    pub const NONE: u8 = 0x00;
    pub const CLASS_MASK: u8 = 0x0F;
    pub const HAS_FD: u8 = 1 << 4;
    pub const HAS_OESD: u8 = 1 << 5;
    pub const HAS_GUTSHOT: u8 = 1 << 6;
    pub const IS_CLASSIFIED: u8 = 1 << 7;
    pub const DRAW_MASK: u8 = HAS_FD | HAS_OESD | HAS_GUTSHOT;
}

/// Pack 16-level `HandClass` + draw bits into a single `u8` for `PlayerHandRec`.
#[inline]
pub const fn pack_hand_class(cls: HandClass, fd: bool, oesd: bool, gutshot: bool) -> u8 {
    let mut b = hand_class_bits::IS_CLASSIFIED | ((cls as u8) & hand_class_bits::CLASS_MASK);
    if fd {
        b |= hand_class_bits::HAS_FD;
    }
    if oesd {
        b |= hand_class_bits::HAS_OESD;
    }
    if gutshot {
        b |= hand_class_bits::HAS_GUTSHOT;
    }
    b
}

/// Unpack 16-level `HandClass` from a `PlayerHandRec` byte (`None` if unclassified / `NO_DATA`).
#[inline]
pub const fn unpack_hand_class(raw: u8) -> Option<HandClass> {
    if (raw & hand_class_bits::IS_CLASSIFIED) == 0 {
        return None;
    }
    HandClass::from_u8(raw & hand_class_bits::CLASS_MASK)
}

/// Unpack the 6-level `PostflopCategory` directly from a `PlayerHandRec` byte in O(1).
#[inline]
pub const fn unpack_postflop_category(raw: u8) -> Option<PostflopCategory> {
    let Some(cls) = unpack_hand_class(raw) else {
        return None;
    };
    let has_draw = (raw & hand_class_bits::DRAW_MASK) != 0;
    Some(cls.to_category(has_draw))
}

/// Unpack `(has_fd, has_oesd, has_gutshot)` draw flags from a `PlayerHandRec` byte.
#[inline]
pub const fn unpack_draws(raw: u8) -> (bool, bool, bool) {
    if (raw & hand_class_bits::IS_CLASSIFIED) == 0 {
        return (false, false, false);
    }
    (
        (raw & hand_class_bits::HAS_FD) != 0,
        (raw & hand_class_bits::HAS_OESD) != 0,
        (raw & hand_class_bits::HAS_GUTSHOT) != 0,
    )
}

/// Full semantic hand features on a 3..=5 card board (matches `poker.mjs` `handFeatures`).
#[derive(Copy, Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct HandFeatures {
    pub hand_class: HandClass,
    pub category: PostflopCategory,
    /// Formal 5-card evaluator category (`0..=8`: HighCard..StraightFlush).
    pub made_cat: u8,
    pub overcards: u8,
    pub pocket: bool,
    pub suited: bool,
    pub hole_hi: u8,
    pub hole_lo: u8,
    pub fd: bool,
    pub nut_fd: bool,
    pub bdfd: bool,
    pub straight_ranks: u8,
    pub nut_blocker: bool,
    pub board_plays: bool,
    /// Pre-packed byte for `PlayerHandRec::{flop,turn,river}_hand_class`.
    pub packed: u8,
}

#[inline]
fn straight_high(mask: u16) -> i8 {
    let mut hi = 12i8;
    while hi >= 4 {
        let need = 0x1Fu16 << (hi - 4);
        if (mask & need) == need {
            return hi;
        }
        hi -= 1;
    }
    if (mask & 0x100F) == 0x100F {
        return 3; // A-2-3-4-5 wheel
    }
    -1
}

/// Classify a 2-card NLH hand on a 3..=5 card board (exact parity with `poker.mjs` `handFeatures`).
pub fn classify_nlh_hand(hole: [Card; 2], board: &[Card]) -> Option<HandFeatures> {
    if board.len() < 3 || board.len() > 5 {
        return None;
    }
    if !hole[0].is_valid() || !hole[1].is_valid() || board.iter().any(|c| !c.is_valid()) {
        return None;
    }

    let mut all = [Card::NONE; 7];
    all[0] = hole[0];
    all[1] = hole[1];
    all[2..2 + board.len()].copy_from_slice(board);
    let sc = eval_cards(&all[..2 + board.len()]);
    let cat = score_category(sc);

    let mut b_cnt = [0u8; 13];
    let mut b_suit_cnt = [0u8; 4];
    let mut b_suit_mask = [0u16; 4];
    let mut b_rank_mask = 0u16;
    for &c in board {
        let r = c.rank() as usize;
        let s = c.suit() as usize;
        b_cnt[r] += 1;
        b_suit_cnt[s] += 1;
        b_suit_mask[s] |= 1u16 << r;
        b_rank_mask |= 1u16 << r;
    }

    let mut b_ranks = [0u8; 5];
    let mut n_b_ranks = 0usize;
    for r in (0..13u8).rev() {
        if b_cnt[r as usize] > 0 {
            b_ranks[n_b_ranks] = r;
            n_b_ranks += 1;
        }
    }
    let b1 = b_ranks[0];
    let b2 = if n_b_ranks > 1 { b_ranks[1] as i8 } else { -1 };
    let b3 = if n_b_ranks > 2 { b_ranks[2] as i8 } else { -1 };
    let b_min = b_ranks[n_b_ranks - 1];

    let r1 = hole[0].rank();
    let r2 = hole[1].rank();
    let s1 = hole[0].suit();
    let s2 = hole[1].suit();
    let pocket = r1 == r2;
    let hi = r1.max(r2);
    let lo = r1.min(r2);
    let overcards = u8::from(r1 > b1) + u8::from(r2 > b1);
    let kicker_strong = |k: u8| k >= 9; // J..A

    let board_plays = board.len() == 5 && eval_cards(board) == sc;

    let hand_class = if cat >= 6 && !board_plays {
        HandClass::FullHousePlus
    } else if cat == 5 && !board_plays {
        HandClass::Flush
    } else if cat == 4 && !board_plays {
        HandClass::Straight
    } else if pocket && b_cnt[r1 as usize] >= 1 {
        HandClass::Set
    } else if !pocket && (b_cnt[r1 as usize] >= 2 || b_cnt[r2 as usize] >= 2) {
        HandClass::Trips
    } else if !pocket && b_cnt[r1 as usize] >= 1 && b_cnt[r2 as usize] >= 1 {
        HandClass::TwoPair
    } else if pocket {
        if r1 > b1 {
            HandClass::Overpair
        } else if r1 < b_min {
            HandClass::Underpair
        } else if (r1 as i8) > b2 {
            HandClass::SecondPair
        } else if (r1 as i8) > b3 {
            HandClass::ThirdPair
        } else {
            HandClass::WeakPair
        }
    } else if b_cnt[r1 as usize] >= 1 || b_cnt[r2 as usize] >= 1 {
        let (pr, kick) = if b_cnt[r1 as usize] >= 1 {
            (r1, r2)
        } else {
            (r2, r1)
        };
        if pr == b1 {
            if kicker_strong(kick) {
                HandClass::TopPairStrongKicker
            } else {
                HandClass::TopPairWeakKicker
            }
        } else if (pr as i8) == b2 {
            HandClass::SecondPair
        } else if (pr as i8) == b3 {
            HandClass::ThirdPair
        } else {
            HandClass::WeakPair
        }
    } else {
        match overcards {
            2 => HandClass::AirTwoOver,
            1 => HandClass::AirOneOver,
            _ => HandClass::Air,
        }
    };

    // Draws on flop & turn
    let mut fd = false;
    let mut nut_fd = false;
    let mut bdfd = false;
    let mut straight_ranks = 0u8;

    if board.len() < 5 {
        for s in 0..4u8 {
            let hs = u8::from(s1 == s) + u8::from(s2 == s);
            let bs = b_suit_cnt[s as usize];
            if hs >= 1 && hs + bs == 4 {
                fd = true;
                let mut top = 12i8;
                while top >= 0 && (b_suit_mask[s as usize] & (1u16 << top)) != 0 {
                    top -= 1;
                }
                if (s1 == s && r1 as i8 == top) || (s2 == s && r2 as i8 == top) {
                    nut_fd = true;
                }
            }
            if board.len() == 3 && hs >= 1 && hs + bs == 3 {
                bdfd = true;
            }
        }
        if cat < 4 {
            let all_rank_mask = b_rank_mask | (1u16 << r1) | (1u16 << r2);
            for r in 0..13u8 {
                let bit = 1u16 << r;
                let player_hi = straight_high(all_rank_mask | bit);
                if player_hi < 0 {
                    continue;
                }
                if board.len() == 4 && straight_high(b_rank_mask | bit) >= player_hi {
                    continue; // board alone makes an equal or higher straight
                }
                straight_ranks += 1;
            }
        }
    }

    // Nut flush blocker: 3+ of a suit on board and hero holds highest missing rank of that suit
    let mut nut_blocker = false;
    for s in 0..4u8 {
        if b_suit_cnt[s as usize] >= 3 {
            let mut top = 12i8;
            while top >= 0 && (b_suit_mask[s as usize] & (1u16 << top)) != 0 {
                top -= 1;
            }
            if (s1 == s && r1 as i8 == top) || (s2 == s && r2 as i8 == top) {
                nut_blocker = true;
            }
        }
    }

    let oesd = straight_ranks >= 2;
    let gutshot = straight_ranks == 1;
    let packed = pack_hand_class(hand_class, fd, oesd, gutshot);
    let category = hand_class.to_category(fd || oesd || gutshot);

    Some(HandFeatures {
        hand_class,
        category,
        made_cat: cat,
        overcards,
        pocket,
        suited: s1 == s2,
        hole_hi: hi,
        hole_lo: lo,
        fd,
        nut_fd,
        bdfd,
        straight_ranks,
        nut_blocker,
        board_plays,
        packed,
    })
}

/// Core made-hand decomposition for an optimal 2-hole + 3-board Omaha 5-card hand.
#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub enum OmahaMade {
    Air,
    PocketPair(u8),
    BoardHitPair { pair_rank: u8, kicker: u8 },
    TwoPair,
    Trips,
    Set,
    Straight,
    Flush,
    FullHousePlus,
}

/// Decompose the winning Omaha `2 hole + 3 board` 5-card hand (`best_pair`, `best_board`, `cat`)
/// into its true Omaha made-hand category (strictly respecting that all 3 board cards & 2 hole cards play).
pub fn classify_omaha_made(best_pair: [Card; 2], best_board: [Card; 3], cat: u8) -> OmahaMade {
    let mut bh_cnt = [0u8; 13];
    for &c in &best_pair {
        bh_cnt[c.rank() as usize] += 1;
    }
    let mut bb_cnt = [0u8; 13];
    for &c in &best_board {
        bb_cnt[c.rank() as usize] += 1;
    }
    let r0 = best_pair[0].rank();
    let r1 = best_pair[1].rank();
    let pocket = r0 == r1;

    match cat {
        6..=8 => OmahaMade::FullHousePlus,
        5 => OmahaMade::Flush,
        4 => OmahaMade::Straight,
        3 => {
            let Some(tr) = (0..13u8).find(|&r| bh_cnt[r as usize] + bb_cnt[r as usize] == 3) else {
                return OmahaMade::Air;
            };
            match bh_cnt[tr as usize] {
                2 => OmahaMade::Set,
                1 => OmahaMade::Trips,
                _ => OmahaMade::Air,
            }
        }
        2 => {
            let bb_has_pair = bb_cnt.iter().any(|&c| c == 2);
            if !bb_has_pair {
                OmahaMade::TwoPair
            } else if pocket {
                OmahaMade::PocketPair(r0)
            } else if bb_cnt[r0 as usize] == 1 {
                OmahaMade::BoardHitPair {
                    pair_rank: r0,
                    kicker: r1,
                }
            } else if bb_cnt[r1 as usize] == 1 {
                OmahaMade::BoardHitPair {
                    pair_rank: r1,
                    kicker: r0,
                }
            } else {
                OmahaMade::Air
            }
        }
        1 => {
            let Some(pr) = (0..13u8).find(|&r| bh_cnt[r as usize] + bb_cnt[r as usize] == 2) else {
                return OmahaMade::Air;
            };
            match bh_cnt[pr as usize] {
                2 => OmahaMade::PocketPair(pr),
                1 => OmahaMade::BoardHitPair {
                    pair_rank: pr,
                    kicker: if r0 == pr { r1 } else { r0 },
                },
                _ => OmahaMade::Air,
            }
        }
        _ => OmahaMade::Air,
    }
}

/// Compute exact Omaha draws `(fd, nut_fd, bdfd, straight_ranks)` using strict 2-hole + 3-board rules.
pub fn omaha_draws(hole: &[Card], board: &[Card], made_cat: u8) -> (bool, bool, bool, u8) {
    if hole.len() < 4 || hole.len() > 6 || board.len() < 3 || board.len() >= 5 {
        return (false, false, false, 0);
    }

    let mut b_suit_cnt = [0u8; 4];
    let mut b_suit_mask = [0u16; 4];
    let mut total_rank_cnt = [0u8; 13];
    for &c in board {
        let r = c.rank() as usize;
        let s = c.suit() as usize;
        b_suit_cnt[s] += 1;
        b_suit_mask[s] |= 1u16 << r;
        total_rank_cnt[r] += 1;
    }
    for &c in hole {
        total_rank_cnt[c.rank() as usize] += 1;
    }

    let mut fd = false;
    let mut nut_fd = false;
    let mut bdfd = false;

    for s in 0..4u8 {
        let hs = hole.iter().filter(|c| c.suit() == s).count() as u8;
        let bs = b_suit_cnt[s as usize];
        if hs >= 2 && bs == 2 {
            fd = true;
            let mut top = 12i8;
            while top >= 0 && (b_suit_mask[s as usize] & (1u16 << top)) != 0 {
                top -= 1;
            }
            if hole.iter().any(|c| c.suit() == s && c.rank() as i8 == top) {
                nut_fd = true;
            }
        }
        if board.len() == 3 && hs >= 2 && bs == 1 {
            bdfd = true;
        }
    }

    let mut straight_ranks = 0u8;
    if made_cat < 4 {
        let mut h_pairs = [0u16; 15];
        let mut nh = 0usize;
        for i in 0..hole.len() {
            for j in (i + 1)..hole.len() {
                let r0 = hole[i].rank();
                let r1 = hole[j].rank();
                if r0 == r1 {
                    continue;
                }
                let hm = (1u16 << r0) | (1u16 << r1);
                if !h_pairs[..nh].contains(&hm) {
                    h_pairs[nh] = hm;
                    nh += 1;
                }
            }
        }
        let mut b_pairs = [0u16; 6];
        let mut nb = 0usize;
        for a in 0..board.len() {
            for b in (a + 1)..board.len() {
                let r0 = board[a].rank();
                let r1 = board[b].rank();
                if r0 == r1 {
                    continue;
                }
                let bm = (1u16 << r0) | (1u16 << r1);
                if !b_pairs[..nb].contains(&bm) {
                    b_pairs[nb] = bm;
                    nb += 1;
                }
            }
        }

        for add_r in 0..13u8 {
            if total_rank_cnt[add_r as usize] >= 4 {
                continue;
            }
            let add_bit = 1u16 << add_r;
            let mut hit = false;
            'outer: for &hm in &h_pairs[..nh] {
                for &bm in &b_pairs[..nb] {
                    let m = hm | bm | add_bit;
                    if m.count_ones() == 5 && straight_high(m) >= 0 {
                        hit = true;
                        break 'outer;
                    }
                }
            }
            if hit {
                straight_ranks += 1;
            }
        }
    }

    (fd, nut_fd, bdfd, straight_ranks)
}

/// Classify a PLO4/PLO5/PLO6 hand on a 3..=5 card board using exact "2 hole + 3 board" Omaha rules.
pub fn classify_omaha_hand(hole: &[Card], board: &[Card]) -> Option<HandFeatures> {
    if hole.len() < 4 || hole.len() > 6 || board.len() < 3 || board.len() > 5 {
        return None;
    }
    let (sc, best_pair, best_board) = eval_omaha_best_combo(hole, board).ok()?;
    let cat = score_category(sc);
    let made = classify_omaha_made(best_pair, best_board, cat);

    let mut b_cnt = [0u8; 13];
    let mut b_suit_cnt = [0u8; 4];
    let mut b_suit_mask = [0u16; 4];
    for &c in board {
        let r = c.rank() as usize;
        let s = c.suit() as usize;
        b_cnt[r] += 1;
        b_suit_cnt[s] += 1;
        b_suit_mask[s] |= 1u16 << r;
    }
    let mut b_ranks = [0u8; 5];
    let mut n_b_ranks = 0usize;
    for r in (0..13u8).rev() {
        if b_cnt[r as usize] > 0 {
            b_ranks[n_b_ranks] = r;
            n_b_ranks += 1;
        }
    }
    let b1 = b_ranks[0];
    let b2 = if n_b_ranks > 1 { b_ranks[1] as i8 } else { -1 };
    let b3 = if n_b_ranks > 2 { b_ranks[2] as i8 } else { -1 };
    let b_min = b_ranks[n_b_ranks - 1];

    let pocket = matches!(made, OmahaMade::PocketPair(_)) || best_pair[0].rank() == best_pair[1].rank();
    let hi = hole.iter().map(|c| c.rank()).max().unwrap_or(0);
    let lo = hole.iter().map(|c| c.rank()).min().unwrap_or(0);
    let overcards = hole.iter().filter(|c| c.rank() > b1).count().min(2) as u8;

    // In Omaha, the board can never play alone (must use 2 hole cards).
    let hand_class = match made {
        OmahaMade::FullHousePlus => HandClass::FullHousePlus,
        OmahaMade::Flush => HandClass::Flush,
        OmahaMade::Straight => HandClass::Straight,
        OmahaMade::Set => HandClass::Set,
        OmahaMade::Trips => HandClass::Trips,
        OmahaMade::TwoPair => HandClass::TwoPair,
        OmahaMade::PocketPair(pr) => {
            if pr > b1 {
                HandClass::Overpair
            } else if pr < b_min {
                HandClass::Underpair
            } else if (pr as i8) > b2 {
                HandClass::SecondPair
            } else if (pr as i8) > b3 {
                HandClass::ThirdPair
            } else {
                HandClass::WeakPair
            }
        }
        OmahaMade::BoardHitPair { pair_rank: pr, kicker } => {
            if pr == b1 {
                if kicker >= 9 {
                    HandClass::TopPairStrongKicker
                } else {
                    HandClass::TopPairWeakKicker
                }
            } else if (pr as i8) == b2 {
                HandClass::SecondPair
            } else if (pr as i8) == b3 {
                HandClass::ThirdPair
            } else {
                HandClass::WeakPair
            }
        }
        OmahaMade::Air => match overcards {
            2 => HandClass::AirTwoOver,
            1 => HandClass::AirOneOver,
            _ => HandClass::Air,
        },
    };

    let (fd, nut_fd, bdfd, straight_ranks) = omaha_draws(hole, board, cat);

    let mut nut_blocker = false;
    for s in 0..4u8 {
        if b_suit_cnt[s as usize] >= 3 {
            let mut top = 12i8;
            while top >= 0 && (b_suit_mask[s as usize] & (1u16 << top)) != 0 {
                top -= 1;
            }
            if hole.iter().any(|c| c.suit() == s && c.rank() as i8 == top) {
                nut_blocker = true;
            }
        }
    }

    let oesd = straight_ranks >= 2;
    let gutshot = straight_ranks == 1;
    let packed = pack_hand_class(hand_class, fd, oesd, gutshot);
    let category = hand_class.to_category(fd || oesd || gutshot);

    Some(HandFeatures {
        hand_class,
        category,
        made_cat: cat,
        overcards,
        pocket,
        suited: best_pair[0].suit() == best_pair[1].suit(),
        hole_hi: hi,
        hole_lo: lo,
        fd,
        nut_fd,
        bdfd,
        straight_ranks,
        nut_blocker,
        board_plays: false,
        packed,
    })
}

/// Classify a 2-card Short Deck (6+, ranks `6..=A`) hand on a 3..=5 card board.
/// Flush (`cat=6`) beats Full House (`cat=5`), Straight (`cat=4`) beats Trips (`cat=3`),
/// wheel straight is `A-6-7-8-9`, and draws are enumerated strictly over the 36-card deck (`6..=A`).
pub fn classify_short_deck_hand(hole: [Card; 2], board: &[Card]) -> Option<HandFeatures> {
    if board.len() < 3 || board.len() > 5 {
        return None;
    }
    if !hole[0].is_valid()
        || !hole[1].is_valid()
        || hole[0].rank() < 4
        || hole[1].rank() < 4
        || board.iter().any(|c| !c.is_valid() || c.rank() < 4)
    {
        return None;
    }

    let mut all = [0u8; 7];
    all[0] = hole[0].0;
    all[1] = hole[1].0;
    for (i, &c) in board.iter().enumerate() {
        all[2 + i] = c.0;
    }
    let sc = eval_short_deck_r4s(&all[..2 + board.len()]);
    if sc == 0 {
        return None;
    }
    let cat = ((sc >> 20) & 0x0F) as u8;

    let mut b_cnt = [0u8; 13];
    let mut b_suit_cnt = [0u8; 4];
    let mut b_suit_mask = [0u16; 4];
    let mut b_rank_mask = 0u16;
    for &c in board {
        let r = c.rank() as usize;
        let s = c.suit() as usize;
        b_cnt[r] += 1;
        b_suit_cnt[s] += 1;
        b_suit_mask[s] |= 1u16 << r;
        b_rank_mask |= 1u16 << r;
    }

    let mut b_ranks = [0u8; 5];
    let mut n_b_ranks = 0usize;
    for r in (4..13u8).rev() {
        if b_cnt[r as usize] > 0 {
            b_ranks[n_b_ranks] = r;
            n_b_ranks += 1;
        }
    }
    let b1 = b_ranks[0];
    let b2 = if n_b_ranks > 1 { b_ranks[1] as i8 } else { -1 };
    let b3 = if n_b_ranks > 2 { b_ranks[2] as i8 } else { -1 };
    let b_min = b_ranks[n_b_ranks - 1];

    let r1 = hole[0].rank();
    let r2 = hole[1].rank();
    let s1 = hole[0].suit();
    let s2 = hole[1].suit();
    let pocket = r1 == r2;
    let hi = r1.max(r2);
    let lo = r1.min(r2);
    let overcards = u8::from(r1 > b1) + u8::from(r2 > b1);
    let kicker_strong = |k: u8| k >= 9; // J..A

    let board_plays = if board.len() == 5 {
        let b5 = [board[0].0, board[1].0, board[2].0, board[3].0, board[4].0];
        eval_short_deck_r4s(&b5) == sc
    } else {
        false
    };

    let hand_class = if board_plays {
        match overcards {
            2 => HandClass::AirTwoOver,
            1 => HandClass::AirOneOver,
            _ => HandClass::Air,
        }
    } else if cat == 5 || cat >= 7 {
        HandClass::FullHousePlus
    } else if cat == 6 {
        HandClass::Flush
    } else if cat == 4 {
        HandClass::Straight
    } else if pocket && b_cnt[r1 as usize] >= 1 {
        HandClass::Set
    } else if !pocket && (b_cnt[r1 as usize] >= 2 || b_cnt[r2 as usize] >= 2) {
        HandClass::Trips
    } else if !pocket && b_cnt[r1 as usize] >= 1 && b_cnt[r2 as usize] >= 1 {
        HandClass::TwoPair
    } else if pocket {
        if r1 > b1 {
            HandClass::Overpair
        } else if r1 < b_min {
            HandClass::Underpair
        } else if (r1 as i8) > b2 {
            HandClass::SecondPair
        } else if (r1 as i8) > b3 {
            HandClass::ThirdPair
        } else {
            HandClass::WeakPair
        }
    } else if b_cnt[r1 as usize] >= 1 || b_cnt[r2 as usize] >= 1 {
        let (pr, kick) = if b_cnt[r1 as usize] >= 1 {
            (r1, r2)
        } else {
            (r2, r1)
        };
        if pr == b1 {
            if kicker_strong(kick) {
                HandClass::TopPairStrongKicker
            } else {
                HandClass::TopPairWeakKicker
            }
        } else if (pr as i8) == b2 {
            HandClass::SecondPair
        } else if (pr as i8) == b3 {
            HandClass::ThirdPair
        } else {
            HandClass::WeakPair
        }
    } else {
        match overcards {
            2 => HandClass::AirTwoOver,
            1 => HandClass::AirOneOver,
            _ => HandClass::Air,
        }
    };

    let mut fd = false;
    let mut nut_fd = false;
    let mut bdfd = false;
    let mut straight_ranks = 0u8;

    if board.len() < 5 {
        for s in 0..4u8 {
            let hs = u8::from(s1 == s) + u8::from(s2 == s);
            let bs = b_suit_cnt[s as usize];
            if hs >= 1 && hs + bs == 4 {
                fd = true;
                let mut top = 12i8;
                while top >= 4 && (b_suit_mask[s as usize] & (1u16 << top)) != 0 {
                    top -= 1;
                }
                if (s1 == s && r1 as i8 == top) || (s2 == s && r2 as i8 == top) {
                    nut_fd = true;
                }
            }
            if board.len() == 3 && hs >= 1 && hs + bs == 3 {
                bdfd = true;
            }
        }
        if cat < 4 {
            let all_rank_mask = b_rank_mask | (1u16 << r1) | (1u16 << r2);
            for r in 4..13u8 {
                let bit = 1u16 << r;
                let player_hi = straight_high_short_deck(all_rank_mask | bit);
                if player_hi < 0 {
                    continue;
                }
                if board.len() == 4 && straight_high_short_deck(b_rank_mask | bit) >= player_hi {
                    continue;
                }
                straight_ranks += 1;
            }
        }
    }

    let mut nut_blocker = false;
    for s in 0..4u8 {
        if b_suit_cnt[s as usize] >= 3 {
            let mut top = 12i8;
            while top >= 4 && (b_suit_mask[s as usize] & (1u16 << top)) != 0 {
                top -= 1;
            }
            if (s1 == s && r1 as i8 == top) || (s2 == s && r2 as i8 == top) {
                nut_blocker = true;
            }
        }
    }

    let oesd = straight_ranks >= 2;
    let gutshot = straight_ranks == 1;
    let packed = pack_hand_class(hand_class, fd, oesd, gutshot);
    let category = hand_class.to_category(fd || oesd || gutshot);

    Some(HandFeatures {
        hand_class,
        category,
        made_cat: cat,
        overcards,
        pocket,
        suited: s1 == s2,
        hole_hi: hi,
        hole_lo: lo,
        fd,
        nut_fd,
        bdfd,
        straight_ranks,
        nut_blocker,
        board_plays,
        packed,
    })
}

/// Dispatch hand classification for NLH (2 hole cards) or PLO4/5/6 (4..=6 hole cards).
pub fn classify_hand(hole: &[Card], board: &[Card]) -> Option<HandFeatures> {
    match hole.len() {
        2 => classify_nlh_hand([hole[0], hole[1]], board),
        4..=6 => classify_omaha_hand(hole, board),
        _ => None,
    }
}

// ============================================================================
// Board Texture Bitflags & School Flop Classification (`board-classes.mjs`)
// ============================================================================

/// 32-bit precomputed board texture bitflags stored in `HandRec::board_texture_bits`.
pub mod board_bits {
    // Flop texture (bits 0..15)
    pub const HAS_FLOP: u32 = 1 << 0;
    pub const FLOP_PAIRED: u32 = 1 << 1;
    pub const FLOP_TRIPS: u32 = 1 << 2;
    pub const FLOP_MONOTONE: u32 = 1 << 3;
    pub const FLOP_TWO_TONE: u32 = 1 << 4;
    pub const FLOP_RAINBOW: u32 = 1 << 5;
    pub const FLOP_ACE_HIGH: u32 = 1 << 6;
    pub const FLOP_KING_HIGH: u32 = 1 << 7;
    pub const FLOP_QUEEN_HIGH: u32 = 1 << 8;
    pub const FLOP_JACK_TEN_HIGH: u32 = 1 << 9;
    pub const FLOP_LOW: u32 = 1 << 10;
    pub const FLOP_BROADWAY_2PLUS: u32 = 1 << 11;
    pub const FLOP_STRAIGHT_DRAW: u32 = 1 << 12;
    pub const FLOP_CONNECTED: u32 = 1 << 13;
    pub const FLOP_SCATTERED: u32 = 1 << 14;
    pub const FLOP_PAIRED_HIGH: u32 = 1 << 15;

    // Turn runout (bits 16..23)
    pub const HAS_TURN: u32 = 1 << 16;
    pub const TURN_OVERCARD: u32 = 1 << 17;
    pub const TURN_PAIRS_BOARD: u32 = 1 << 18;
    pub const TURN_FLUSH_COMPLETE: u32 = 1 << 19;
    pub const TURN_FOUR_FLUSH: u32 = 1 << 20;
    pub const TURN_STRAIGHT_CHANGE: u32 = 1 << 21;
    pub const TURN_DOUBLE_PAIRED: u32 = 1 << 22;
    pub const TURN_BRINGS_FD: u32 = 1 << 23;

    // River runout (bits 24..31)
    pub const HAS_RIVER: u32 = 1 << 24;
    pub const RIVER_OVERCARD: u32 = 1 << 25;
    pub const RIVER_PAIRS_BOARD: u32 = 1 << 26;
    pub const RIVER_FLUSH_COMPLETE: u32 = 1 << 27;
    pub const RIVER_FOUR_FLUSH: u32 = 1 << 28;
    pub const RIVER_STRAIGHT_CHANGE: u32 = 1 << 29;
    pub const RIVER_FOUR_STRAIGHT: u32 = 1 << 30;
    pub const RIVER_DOUBLE_PAIRED_OR_TRIPS: u32 = 1 << 31;
}

/// 14 canonical flop texture classes.
#[repr(u8)]
#[derive(Copy, Clone, Eq, PartialEq, Hash, Debug, Serialize, Deserialize)]
pub enum FlopClass {
    Add = 0,
    ABd = 1,
    BBB = 2,
    BBd = 3,
    Kdd = 4,
    Qdd = 5,
    JTdd = 6,
    NineMinusDd = 7,
    Monotone = 8,
    Sd1Gap = 9,
    BbdPaired = 10,
    DdxPaired = 11,
    AJDro = 12,
    TMinusDro = 13,
}

impl FlopClass {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Add => "Add",
            Self::ABd => "ABd",
            Self::BBB => "BBB",
            Self::BBd => "BBd",
            Self::Kdd => "Kdd",
            Self::Qdd => "Qdd",
            Self::JTdd => "JTdd",
            Self::NineMinusDd => "9-dd",
            Self::Monotone => "sss",
            Self::Sd1Gap => "SD1Gap",
            Self::BbdPaired => "BBd P",
            Self::DdxPaired => "ddX P",
            Self::AJDro => "A-J dro",
            Self::TMinusDro => "T- dro",
        }
    }
}

/// 12 flop rank pattern classes.
#[repr(u8)]
#[derive(Copy, Clone, Eq, PartialEq, Hash, Debug, Serialize, Deserialize)]
pub enum RankPattern {
    Add = 0,
    ABd = 1,
    ABB = 2,
    BBB = 3,
    BBd = 4,
    Kdd = 5,
    Qdd = 6,
    JTdd = 7,
    Ddd = 8,
    PHigh = 9,
    PLow = 10,
    Trips = 11,
}

impl RankPattern {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Add => "Add",
            Self::ABd => "ABd",
            Self::ABB => "ABB",
            Self::BBB => "BBB",
            Self::BBd => "BBd",
            Self::Kdd => "Kdd",
            Self::Qdd => "Qdd",
            Self::JTdd => "JTdd",
            Self::Ddd => "ddd",
            Self::PHigh => "P high",
            Self::PLow => "P low",
            Self::Trips => "trips",
        }
    }
}

/// Full flop classification matching `board-classes.mjs` `flopClass()`.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct FlopClassification {
    pub flop_class: FlopClass,
    pub rank_pattern: RankPattern,
    pub paired: bool,
    pub trips: bool,
    pub mono: bool,
    pub fd: bool,
    pub sd: bool,
    pub straight_pairs: u8,
    pub scattered: bool,
    pub connectivity: u8,
    pub no_ace: bool,
    pub high: u8,
    pub mid: u8,
    pub low: u8,
}

/// Street-level board features matching `poker.mjs` `boardFeatures()`.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct BoardFeatures {
    pub b_paired: u8,
    pub b_trips: bool,
    pub b_suit_max: u8,
    pub b_straight_combos: u8,
    pub b_high: u8,
    pub b_broadway: u8,
    pub nc_over: bool,
    pub nc_pair: bool,
    pub nc_flush: bool,
    pub nc_straight: bool,
    pub nc_straight_up: bool,
}

/// Count unordered rank pairs `{a, b}` (`0 <= a < b < 13`) that form a straight with `rank_mask`.
#[inline]
pub fn straight_pairs_from_mask(rank_mask: u16) -> u8 {
    let mut n = 0u8;
    for a in 0..13u8 {
        let ma = rank_mask | (1u16 << a);
        for b in (a + 1)..13u8 {
            if straight_high(ma | (1u16 << b)) >= 0 {
                n += 1;
            }
        }
    }
    n
}

/// Count single ranks `r` (`0..13`) that complete a 1-card straight on the board (`4 to a straight`).
#[inline]
pub fn one_card_straights_from_mask(rank_mask: u16) -> u8 {
    let mut n = 0u8;
    for r in 0..13u8 {
        if straight_high(rank_mask | (1u16 << r)) >= 0 {
            n += 1;
        }
    }
    n
}

/// Exact port of `board-classes.mjs` `scattered(ranks)`.
/// Returns `true` when the top 2 distinct ranks do not fit in a 5-rank window (Ace counts high and low).
pub fn is_scattered(ranks: &[u8]) -> bool {
    let mut mask = 0u16;
    for &r in ranks {
        if r < 13 {
            mask |= 1u16 << r;
        }
    }
    let mut top2 = [0u8; 2];
    let mut k = 0usize;
    for r in (0..13u8).rev() {
        if (mask & (1u16 << r)) != 0 {
            top2[k] = r;
            k += 1;
            if k == 2 {
                break;
            }
        }
    }
    if k < 2 {
        return false;
    }
    let (a, b) = (top2[0], top2[1]);
    if a - b <= 4 {
        return false;
    }
    if a == 12 && b <= 3 {
        return false; // A + 2..5 wheel
    }
    true
}

/// Exact port of `board-v5.mjs` `connectivity(flop)`:
/// `3` = consecutive (span 2), `2` = one gap (span 3), `1` = two gaps (span 4), `0` = scattered/paired.
pub fn flop_connectivity(flop: &[Card; 3]) -> u8 {
    let mut r = [flop[0].rank(), flop[1].rank(), flop[2].rank()];
    r.sort_unstable();
    if r[0] == r[1] || r[1] == r[2] {
        return 0;
    }
    let span_hi = r[2] - r[0];
    let span = if r[2] == 12 {
        // Ace as -1 (below 2=0): span is r[1] - (-1) = r[1] + 1
        span_hi.min(r[1] + 1)
    } else {
        span_hi
    };
    match span {
        2 => 3,
        3 => 2,
        4 => 1,
        _ => 0,
    }
}

/// Classify a 3-card flop into its canonical texture class, rank pattern, and connectivity flags.
pub fn classify_flop(flop: &[Card; 3]) -> FlopClassification {
    let mut r = [flop[0].rank(), flop[1].rank(), flop[2].rank()];
    r.sort_unstable_by(|a, b| b.cmp(a)); // descending: r[0] >= r[1] >= r[2]

    let mut suit_mask = 0u8;
    for c in flop {
        suit_mask |= 1u8 << c.suit();
    }
    let suits = suit_mask.count_ones() as u8;
    let paired = r[0] == r[1] || r[1] == r[2];
    let trips = r[0] == r[2];
    let rmask = (1u16 << r[0]) | (1u16 << r[1]) | (1u16 << r[2]);
    let sp = straight_pairs_from_mask(rmask);
    let scattered = is_scattered(&r);
    let connectivity = flop_connectivity(flop);

    let sym = |x: u8| if x == 12 { b'A' } else if x >= 8 { b'B' } else { b'd' };
    let k = [sym(r[0]), sym(r[1]), sym(r[2])];
    let pr = if r[0] == r[1] { r[0] } else { r[1] };

    let rank_pattern = if trips {
        RankPattern::Trips
    } else if paired {
        if pr >= 8 {
            RankPattern::PHigh
        } else {
            RankPattern::PLow
        }
    } else {
        match &k {
            b"Add" => RankPattern::Add,
            b"ABd" => RankPattern::ABd,
            b"ABB" => RankPattern::ABB,
            b"BBB" => RankPattern::BBB,
            b"BBd" => RankPattern::BBd,
            b"Bdd" => match r[0] {
                11 => RankPattern::Kdd,
                10 => RankPattern::Qdd,
                _ => RankPattern::JTdd,
            },
            b"ddd" => RankPattern::Ddd,
            b"AAA" => RankPattern::Trips,
            _ => RankPattern::Ddd,
        }
    };

    let flop_class = if paired {
        if pr >= 8 {
            FlopClass::BbdPaired
        } else {
            FlopClass::DdxPaired
        }
    } else if suits == 1 {
        FlopClass::Monotone
    } else if &k == b"BBB" && suits == 3 {
        FlopClass::BBB
    } else if suits == 2 || sp >= 2 {
        if r[0] >= 9 {
            FlopClass::AJDro
        } else if suits == 3 && r[0] - r[2] >= 3 {
            FlopClass::Sd1Gap
        } else {
            FlopClass::TMinusDro
        }
    } else {
        match &k {
            b"AAA" | b"ABB" | b"ABd" => FlopClass::ABd,
            b"Add" => FlopClass::Add,
            b"BBd" => FlopClass::BBd,
            b"Bdd" => match r[0] {
                11 => FlopClass::Kdd,
                10 => FlopClass::Qdd,
                _ => FlopClass::JTdd,
            },
            _ => FlopClass::NineMinusDd,
        }
    };

    FlopClassification {
        flop_class,
        rank_pattern,
        paired,
        trips,
        mono: suits == 1,
        fd: suits == 2,
        sd: sp >= 2,
        straight_pairs: sp,
        scattered,
        connectivity,
        no_ace: r[0] != 12,
        high: r[0],
        mid: r[1],
        low: r[2],
    }
}

/// Extract deterministic board texture features for a 3..=5 card board.
pub fn board_features(board: &[Card]) -> Option<BoardFeatures> {
    if board.len() < 3 || board.len() > 5 || board.iter().any(|c| !c.is_valid()) {
        return None;
    }
    let mut cnt = [0u8; 13];
    let mut sc = [0u8; 4];
    let mut rmask = 0u16;
    let mut b_high = 0u8;
    let mut b_broadway = 0u8;
    for &c in board {
        let r = c.rank();
        let s = c.suit();
        cnt[r as usize] += 1;
        sc[s as usize] += 1;
        rmask |= 1u16 << r;
        if r > b_high {
            b_high = r;
        }
        if r >= 8 {
            b_broadway += 1;
        }
    }
    let b_suit_max = *sc.iter().max().unwrap_or(&0);
    let b_paired = cnt.iter().filter(|&&x| x >= 2).count() as u8;
    let b_trips = cnt.iter().any(|&x| x >= 3);
    let cur = if b_suit_max >= 5 {
        0
    } else {
        straight_pairs_from_mask(rmask)
    };

    let mut nc_over = false;
    let mut nc_pair = false;
    let mut nc_flush = false;
    let mut nc_straight = false;
    let mut nc_straight_up = false;

    if board.len() > 3 {
        let prev = &board[..board.len() - 1];
        let last = board[board.len() - 1];
        let mut prev_rmask = 0u16;
        let mut prev_high = 0u8;
        let mut prev_suit_cnt = 0u8;
        for &c in prev {
            prev_rmask |= 1u16 << c.rank();
            if c.rank() > prev_high {
                prev_high = c.rank();
            }
            if c.suit() == last.suit() {
                prev_suit_cnt += 1;
            }
            if c.rank() == last.rank() {
                nc_pair = true;
            }
        }
        let before = straight_pairs_from_mask(prev_rmask);
        nc_over = last.rank() > prev_high;
        nc_flush = prev_suit_cnt == 2;
        nc_straight = before == 0 && cur > 0;
        nc_straight_up = before > 0 && cur >= before.saturating_add(3);
    }

    Some(BoardFeatures {
        b_paired,
        b_trips,
        b_suit_max,
        b_straight_combos: cur,
        b_high,
        b_broadway,
        nc_over,
        nc_pair,
        nc_flush,
        nc_straight,
        nc_straight_up,
    })
}

/// Count single ranks `r` (`4..13`) that complete a 1-card Short Deck straight on the board.
#[inline]
pub fn one_card_straights_short_deck(rank_mask: u16) -> u8 {
    let mut n = 0u8;
    for r in 4..13u8 {
        if straight_high_short_deck(rank_mask | (1u16 << r)) >= 0 {
            n += 1;
        }
    }
    n
}

/// Count unordered Short Deck rank pairs `{a, b}` (`4 <= a < b < 13`) completing a straight with `rank_mask`.
#[inline]
pub fn straight_pairs_short_deck(rank_mask: u16) -> u8 {
    let mut n = 0u8;
    for a in 4..13u8 {
        let ma = rank_mask | (1u16 << a);
        for b in (a + 1)..13u8 {
            if straight_high_short_deck(ma | (1u16 << b)) >= 0 {
                n += 1;
            }
        }
    }
    n
}

/// Short Deck flop connectivity treating Ace (`12`) as both high (`12`) and low (`3`, below `6`=`4`).
#[inline]
fn sd_flop_connectivity(flop: &[Card; 3]) -> u8 {
    let span_to_conn = |r: [u8; 3]| -> u8 {
        let mut s = r;
        s.sort_unstable();
        if s[0] == s[1] || s[1] == s[2] {
            return 0;
        }
        match s[2] - s[0] {
            2 => 3,
            3 => 2,
            4 => 1,
            _ => 0,
        }
    };
    let r = [flop[0].rank(), flop[1].rank(), flop[2].rank()];
    let mut best = span_to_conn(r);
    if r.contains(&12) {
        let r_low = [
            if r[0] == 12 { 3 } else { r[0] },
            if r[1] == 12 { 3 } else { r[1] },
            if r[2] == 12 { 3 } else { r[2] },
        ];
        best = best.max(span_to_conn(r_low));
    }
    best
}

/// Short Deck scattered test: checks whether the top 2 distinct ranks fit in any 5-rank window
/// over `6..=A` or the wheel window `A-6-7-8-9` (Ace treated as both `12` and `3`).
#[inline]
fn sd_is_scattered(ranks: &[u8]) -> bool {
    let mut mask = 0u16;
    for &r in ranks {
        if (4..13).contains(&r) {
            mask |= 1u16 << r;
        }
    }
    let mut desc = [0u8; 5];
    let mut n = 0usize;
    for r in (4..13u8).rev() {
        if (mask & (1u16 << r)) != 0 && n < 5 {
            desc[n] = r;
            n += 1;
        }
    }
    if n < 2 {
        return false;
    }
    let (a, b) = (desc[0], desc[1]);
    if a - b <= 4 {
        return false;
    }
    // Wheel window: A (12) + 6..=9 (4..=7) -> Ace as 3 fits within 4 of 6..=9.
    if a == 12 && b <= 7 {
        return false;
    }
    true
}

/// Compute the 32-bit `HandRec::board_texture_bits` bitmask for the primary board (`0..=5` cards).
pub fn compute_board_texture_bits(board: &[Card]) -> u32 {
    compute_board_texture_bits_for_game(board, GameType::Nlh)
}

/// Compute the 32-bit `HandRec::board_texture_bits` bitmask aware of Short Deck (36-card) straight rules.
pub fn compute_board_texture_bits_for_game(board: &[Card], game_type: GameType) -> u32 {
    if board.len() < 3 || board[..3].iter().any(|c| !c.is_valid()) {
        return 0;
    }
    let is_sd = game_type == GameType::ShortDeck;
    let flop = [board[0], board[1], board[2]];
    let fc = classify_flop(&flop);

    let mut bits = board_bits::HAS_FLOP;
    if fc.paired {
        bits |= board_bits::FLOP_PAIRED;
        let pr = if fc.high == fc.mid { fc.high } else { fc.mid };
        if pr >= 8 {
            bits |= board_bits::FLOP_PAIRED_HIGH;
        }
    }
    if fc.trips {
        bits |= board_bits::FLOP_TRIPS;
    }
    if fc.mono {
        bits |= board_bits::FLOP_MONOTONE;
    } else if fc.fd {
        bits |= board_bits::FLOP_TWO_TONE;
    } else {
        bits |= board_bits::FLOP_RAINBOW;
    }
    match fc.high {
        12 => bits |= board_bits::FLOP_ACE_HIGH,
        11 => bits |= board_bits::FLOP_KING_HIGH,
        10 => bits |= board_bits::FLOP_QUEEN_HIGH,
        8 | 9 => bits |= board_bits::FLOP_JACK_TEN_HIGH,
        _ => bits |= board_bits::FLOP_LOW,
    }
    let flop_broadway = flop.iter().filter(|c| c.rank() >= 8).count();
    if flop_broadway >= 2 {
        bits |= board_bits::FLOP_BROADWAY_2PLUS;
    }
    let flop_rmask = flop.iter().fold(0u16, |m, c| m | (1u16 << c.rank()));
    let (flop_sd, flop_conn, flop_scattered) = if is_sd {
        let conn = sd_flop_connectivity(&flop);
        let scat = sd_is_scattered(&[flop[0].rank(), flop[1].rank(), flop[2].rank()]);
        (straight_pairs_short_deck(flop_rmask) > 0, conn, scat)
    } else {
        (fc.sd, fc.connectivity, fc.scattered)
    };
    if flop_sd {
        bits |= board_bits::FLOP_STRAIGHT_DRAW;
    }
    if flop_conn >= 2 {
        bits |= board_bits::FLOP_CONNECTED;
    }
    if flop_scattered {
        bits |= board_bits::FLOP_SCATTERED;
    }

    // Turn bits
    if board.len() >= 4 && board[3].is_valid() {
        if let Some(tf) = board_features(&board[..4]) {
            bits |= board_bits::HAS_TURN;
            if tf.nc_over {
                bits |= board_bits::TURN_OVERCARD;
            }
            if tf.nc_pair {
                bits |= board_bits::TURN_PAIRS_BOARD;
            }
            if tf.nc_flush {
                bits |= board_bits::TURN_FLUSH_COMPLETE;
            }
            if tf.b_suit_max >= 4 {
                bits |= board_bits::TURN_FOUR_FLUSH;
            }
            let turn_st_change = if is_sd {
                let prev_m = flop_rmask;
                let cur_m = prev_m | (1u16 << board[3].rank());
                let before = straight_pairs_short_deck(prev_m);
                let cur = if tf.b_suit_max >= 5 { 0 } else { straight_pairs_short_deck(cur_m) };
                (before == 0 && cur > 0) || (before > 0 && cur >= before.saturating_add(3))
            } else {
                tf.nc_straight || tf.nc_straight_up
            };
            if turn_st_change {
                bits |= board_bits::TURN_STRAIGHT_CHANGE;
            }
            if tf.b_paired >= 2 {
                bits |= board_bits::TURN_DOUBLE_PAIRED;
            }
            if !fc.mono && !fc.fd && flop.iter().any(|c| c.suit() == board[3].suit()) {
                bits |= board_bits::TURN_BRINGS_FD;
            }
        }
    }

    // River bits
    if board.len() == 5 && board[4].is_valid() {
        if let Some(rf) = board_features(board) {
            bits |= board_bits::HAS_RIVER;
            if rf.nc_over {
                bits |= board_bits::RIVER_OVERCARD;
            }
            if rf.nc_pair {
                bits |= board_bits::RIVER_PAIRS_BOARD;
            }
            if rf.nc_flush {
                bits |= board_bits::RIVER_FLUSH_COMPLETE;
            }
            if rf.b_suit_max >= 4 {
                bits |= board_bits::RIVER_FOUR_FLUSH;
            }
            let rmask = board.iter().fold(0u16, |m, c| m | (1u16 << c.rank()));
            let river_st_change = if is_sd {
                let prev_m = board[..4].iter().fold(0u16, |m, c| m | (1u16 << c.rank()));
                let before = straight_pairs_short_deck(prev_m);
                let cur = if rf.b_suit_max >= 5 { 0 } else { straight_pairs_short_deck(rmask) };
                (before == 0 && cur > 0) || (before > 0 && cur >= before.saturating_add(3))
            } else {
                rf.nc_straight || rf.nc_straight_up
            };
            if river_st_change {
                bits |= board_bits::RIVER_STRAIGHT_CHANGE;
            }
            let four_st = if is_sd {
                one_card_straights_short_deck(rmask) > 0
            } else {
                one_card_straights_from_mask(rmask) > 0
            };
            if four_st {
                bits |= board_bits::RIVER_FOUR_STRAIGHT;
            }
            if rf.b_paired >= 2 || rf.b_trips {
                bits |= board_bits::RIVER_DOUBLE_PAIRED_OR_TRIPS;
            }
        }
    }

    bits
}

/// Populate `hand.hand_rec.board_texture_bits` and every player's
/// `player.rec.{flop,turn,river}_hand_class` (packed 16-level `HandClass` + draw bits).
pub fn enrich_hand(hand: &mut CanonicalHand) {
    let b0_len = (hand.hand_rec.board_lens[0] as usize).min(5);
    let mut board_cards = [Card::NONE; 5];
    for i in 0..b0_len {
        board_cards[i] = Card(hand.hand_rec.boards[i]);
    }
    let board = &board_cards[..b0_len];

    let game_type = GameType::from_u8(hand.hand_rec.game_type);
    hand.hand_rec.board_texture_bits = compute_board_texture_bits_for_game(board, game_type);
    let expected_hole = game_type.hole_card_count() as usize;
    let classify_for = |h: &[Card], b: &[Card]| -> Option<HandFeatures> {
        if game_type == GameType::ShortDeck && h.len() == 2 {
            classify_short_deck_hand([h[0], h[1]], b)
        } else {
            classify_hand(h, b)
        }
    };

    for p in &mut hand.players {
        p.rec.flop_hand_class = hand_class_bits::NONE;
        p.rec.turn_hand_class = hand_class_bits::NONE;
        p.rec.river_hand_class = hand_class_bits::NONE;

        let hlen = (p.rec.hole_len as usize).min(6);
        if hlen < expected_hole {
            continue;
        }
        let mut hcards = [Card::NONE; 6];
        let mut all_valid = true;
        for i in 0..expected_hole {
            let c = Card(p.rec.hole_cards[i]);
            if !c.is_valid() {
                all_valid = false;
                break;
            }
            hcards[i] = c;
        }
        if !all_valid {
            continue;
        }
        let hole = &hcards[..expected_hole];

        let saw_flop = b0_len >= 3 && p.folded_street != Some(Street::Preflop);
        let saw_turn =
            b0_len >= 4 && !matches!(p.folded_street, Some(Street::Preflop | Street::Flop));
        let saw_river = b0_len == 5
            && !matches!(
                p.folded_street,
                Some(Street::Preflop | Street::Flop | Street::Turn)
            );

        if saw_flop {
            if let Some(f) = classify_for(hole, &board[..3]) {
                p.rec.flop_hand_class = f.packed;
            }
        }
        if saw_turn {
            if let Some(f) = classify_for(hole, &board[..4]) {
                p.rec.turn_hand_class = f.packed;
            }
        }
        if saw_river {
            if let Some(f) = classify_for(hole, &board[..5]) {
                p.rec.river_hand_class = f.packed;
            }
        }
    }
}

#[cfg(test)]
mod p1_09_tests {
    use super::*;
    use pd_model::Card;

    #[test]
    fn turn_gutshot_improving_board_straight_is_detected() {
        let board = [
            Card::parse("5c").unwrap(),
            Card::parse("6d").unwrap(),
            Card::parse("7h").unwrap(),
            Card::parse("8s").unwrap(),
        ];
        // As Td + 9 -> 6-7-8-9-T straight (beats board's 5-6-7-8-9)
        let f_at = classify_hand(
            &[Card::parse("As").unwrap(), Card::parse("Td").unwrap()],
            &board,
        )
        .unwrap();
        assert_ne!(
            f_at.packed & hand_class_bits::HAS_GUTSHOT,
            0,
            "As Td on 5c 6d 7h 8s must have gutshot"
        );
        assert_eq!(f_at.straight_ranks, 1);

        // As Kd + 9 -> 5-6-7-8-9 board straight only (no player improvement)
        let f_ak = classify_hand(
            &[Card::parse("As").unwrap(), Card::parse("Kd").unwrap()],
            &board,
        )
        .unwrap();
        assert_eq!(
            f_ak.packed & hand_class_bits::HAS_GUTSHOT,
            0,
            "As Kd on 5c 6d 7h 8s must NOT have gutshot"
        );
        assert_eq!(f_ak.straight_ranks, 0);

        // Control: As Td on 6c 7d 8h Ks
        let board2 = [
            Card::parse("6c").unwrap(),
            Card::parse("7d").unwrap(),
            Card::parse("8h").unwrap(),
            Card::parse("Ks").unwrap(),
        ];
        let f_ctrl = classify_hand(
            &[Card::parse("As").unwrap(), Card::parse("Td").unwrap()],
            &board2,
        )
        .unwrap();
        assert_ne!(f_ctrl.packed & hand_class_bits::HAS_GUTSHOT, 0);
    }

    #[test]
    fn short_deck_evaluator_parity_and_hand_classification() {
        use crate::allin_ev::{compute_allin_ev_with_config, eval_short_deck_7_r4s, AllinEvConfig, EvMethod};
        use pd_model::pot_layers::eval_short_deck_7;
        use pd_model::{ActionKind, Currency, GameFormat, RawEvent, RawParsedHand, RawSeat, Room};

        // 1) Explicit ranking checks: Flush > Full House, Straight > Trips, A-6-7-8-9 wheel
        let c = |s: &str| Card::parse(s).unwrap();
        let flush = eval_short_deck_7_r4s(&[c("6d").0, c("8d").0, c("Td").0, c("Kd").0, c("Qd").0, c("As").0, c("Ah").0]);
        let fh = eval_short_deck_7_r4s(&[c("As").0, c("Ah").0, c("Ad").0, c("Kc").0, c("Kh").0, c("6s").0, c("7d").0]);
        assert_eq!((flush >> 20) & 0x0F, 6);
        assert_eq!((fh >> 20) & 0x0F, 5);
        assert!(flush > fh, "Short Deck Flush must beat Full House");

        let wheel = eval_short_deck_7_r4s(&[c("As").0, c("6d").0, c("7h").0, c("8c").0, c("9s").0, c("Kd").0, c("Qd").0]);
        let trips = eval_short_deck_7_r4s(&[c("As").0, c("Ah").0, c("Ad").0, c("Kc").0, c("Qh").0, c("Js").0, c("9d").0]);
        assert_eq!((wheel >> 20) & 0x0F, 4);
        assert_eq!((trips >> 20) & 0x0F, 3);
        assert!(wheel > trips, "Short Deck wheel straight must beat Trips");
        let wheel_sf = eval_short_deck_7_r4s(&[c("Ad").0, c("6d").0, c("7d").0, c("8d").0, c("9d").0, c("Kc").0, c("Qh").0]);
        assert_eq!((wheel_sf >> 20) & 0x0F, 8);

        // 2) Bit-exact parity against pd_model::pot_layers::eval_short_deck_7 across 20,000 random 7-card hands
        let mut deck: Vec<u8> = (16..52u8).collect();
        let mut seed = 0x5D36_CAFE_1234_5678u64;
        for _ in 0..20_000 {
            for step in 0..7usize {
                seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
                let j = step + ((seed >> 33) as usize % (36 - step));
                deck.swap(step, j);
            }
            let h7 = [deck[0], deck[1], deck[2], deck[3], deck[4], deck[5], deck[6]];
            let fast = eval_short_deck_7_r4s(&h7);
            let ref_sc = eval_short_deck_7(
                [Card(h7[0]), Card(h7[1])],
                [Card(h7[2]), Card(h7[3]), Card(h7[4]), Card(h7[5]), Card(h7[6])],
            )
            .unwrap();
            assert_eq!(fast, ref_sc, "Mismatch on {:?}", h7);
        }

        // 3) Hand & draw classification on 36-card deck
        let f_wheel = classify_short_deck_hand(
            [c("As"), c("6d")],
            &[c("7h"), c("8c"), c("9s")],
        ).unwrap();
        assert_eq!(f_wheel.hand_class, HandClass::Straight);
        assert_eq!(f_wheel.category, PostflopCategory::Monster);

        let f_flush_paired = classify_short_deck_hand(
            [c("Ad"), c("Jd")],
            &[c("Kd"), c("Qd"), c("6d"), c("Ks"), c("Kh")],
        ).unwrap();
        assert_eq!(f_flush_paired.hand_class, HandClass::Flush);
        assert_eq!(f_flush_paired.made_cat, 6);

        let f_gut = classify_short_deck_hand(
            [c("As"), c("6d")],
            &[c("7h"), c("8c"), c("Ks")],
        ).unwrap();
        assert_eq!(f_gut.straight_ranks, 1, "A-6-7-8 needs only 9 in 36-card Short Deck");
        assert_ne!(f_gut.packed & hand_class_bits::HAS_GUTSHOT, 0);

        let f_oesd = classify_short_deck_hand(
            [c("6s"), c("7d")],
            &[c("8h"), c("9c"), c("Ks")],
        ).unwrap();
        assert_eq!(f_oesd.straight_ranks, 2, "6-7-8-9 needs T or A in 36-card Short Deck");
        assert_ne!(f_oesd.packed & hand_class_bits::HAS_OESD, 0);

        let f_no_five = classify_short_deck_hand(
            [c("6s"), c("7d")],
            &[c("8h"), c("Kc"), c("Qs")],
        ).unwrap();
        assert_eq!(f_no_five.straight_ranks, 0, "6-7 on 8-K-Q has zero straight outs without 5s");

        // 3b) P2 #5: board-plays straight with pocket pair must NOT be classified as Set (#3617660026)
        let f_bp = classify_short_deck_hand(
            [c("7s"), c("7c")],
            &[c("8d"), c("7h"), c("6s"), c("9c"), c("Ah")],
        ).unwrap();
        assert!(f_bp.board_plays);
        assert_eq!(f_bp.hand_class, HandClass::Air);

        // 3c) P2 #6: A-6-7 flop texture is CONNECTED, not SCATTERED (#2996860191)
        let tex_a67 = compute_board_texture_bits_for_game(
            &[c("7d"), c("As"), c("6s")],
            GameType::ShortDeck,
        );
        assert_ne!(tex_a67 & board_bits::FLOP_CONNECTED, 0);
        assert_eq!(tex_a67 & board_bits::FLOP_SCATTERED, 0);

        // 3d) P2 #9: duplicate card rejected by eval_short_deck_r4s / classify_short_deck_hand
        assert_eq!(
            eval_short_deck_7_r4s(&[c("Ad").0, c("Ad").0, c("Kd").0, c("Qd").0, c("Jd").0, c("Td").0, c("9d").0]),
            0
        );
        assert!(classify_short_deck_hand([c("Ad"), c("Ks")], &[c("Ad"), c("Qd"), c("Jd")]).is_none());

        // 4) Exact 28-card turn All-in EV (Flush vs Full House draw on 36-card deck)
        // Board turn: Kd Qd Td 6s (4 cards), Hero: Ad Jd (flush already made, KQJT6 vs pocket KK set)
        // Wait: Hero Ad Jd vs Villain Kh Kc on Kd Qd Td 6s:
        // Remaining 28 cards:
        //   - Td/6d -> Straight Flush or Flush beats everything; wait Kc is KQJT6 + pair.
        //   - Pair the board (Ks, 6h/6c, Qh/Qc/Qs, Th/Tc/Ts) -> Villain makes Quads (1) or FH (9),
        //     Hero ALREADY HAS FLUSH (and on 6d/Kd? no, board has Kd, Qd, Td, 6s -> Hero has Ad Jd = Royal SF on Qd? No, Q is on board!
        //     Wait, Ad Jd + Kd Qd Td = ROYAL FLUSH! Use 9d 8d vs Kh Kc on Kd Qd Td 6s instead:
        //     On 6h/6c/Qh/Qs/Qc/Th/Ts/Tc (8 cards) Villain makes FH -> still LOSES to Short Deck Flush!
        //     Only Ks (1 card) gives Villain Quads (beats Flush)!
        let raw = RawParsedHand {
            room: Room::PokerStars,
            room_hand_id: "sd_ev_1".into(),
            tournament_id: None,
            table_name: "SDTest".into(),
            game_type: GameType::ShortDeck,
            format: GameFormat::Cash,
            currency: Currency::Eur,
            table_max: 6,
            button_seat: 1,
            timestamp_utc: 1700000000,
            sb_units: 0,
            bb_units: 1000,
            ante_units: 0,
            straddle_units: 0,
            buyin_cents: 0,
            bounty_pool_cents: 0,
            buyin_currency: Currency::Chips,
            buyin_known: false,
            tournament_level: 0,
            rake_units: 0,
            splash_fee_units: 0,
            splash_dropped_units: 0,
            jackpot_units: 0,
            cashout_fee_units: 0,
            total_pot_reported: Some(20000),
            is_rit: false,
            is_two_boards: false,
            is_bomb_pot: false,
            fixed_short_bb: false,
            seats: vec![
                RawSeat {
                    seat_no: 1,
                    player_name: "Hero".into(),
                    starting_stack: 10000,
                    bounty: 0,
                    hole_cards: pd_model::HoleCards::parse_tokens("[9d 8d]"),
                    is_hero: true,
                    is_sitting_out: false,
                    showed_hand: true,
                    mucked_hand: false,
                },
                RawSeat {
                    seat_no: 2,
                    player_name: "Villain".into(),
                    starting_stack: 10000,
                    bounty: 0,
                    hole_cards: pd_model::HoleCards::parse_tokens("[Kh Kc]"),
                    is_hero: false,
                    is_sitting_out: false,
                    showed_hand: true,
                    mucked_hand: false,
                },
            ],
            events: vec![
                RawEvent::simple(1, pd_model::Street::Preflop, ActionKind::PostBb, 1000),
                RawEvent::simple(2, pd_model::Street::Preflop, ActionKind::Call, 1000),
                RawEvent::simple(1, pd_model::Street::Preflop, ActionKind::Check, 0),
                RawEvent::simple(2, pd_model::Street::Flop, ActionKind::Check, 0),
                RawEvent::simple(1, pd_model::Street::Flop, ActionKind::Check, 0),
                RawEvent::simple(2, pd_model::Street::Turn, ActionKind::AllIn, 9000),
                RawEvent::simple(1, pd_model::Street::Turn, ActionKind::Call, 9000),
                RawEvent::simple(1, pd_model::Street::Showdown, ActionKind::Collect, 20000),
            ],
            boards: {
                let mut b = pd_model::BoardSet::EMPTY;
                b.set_board(0, &[c("Kd"), c("Qd"), c("Td"), c("6s"), c("6h")]);
                b
            },
            raw_text: String::new(),
        };
        let mut ch = pd_model::canonicalize_and_verify(raw, 1, 1).expect("canonicalize SD turn all-in");
        let outcome = compute_allin_ev_with_config(&mut ch, &AllinEvConfig::default());
        assert!(outcome.applied);
        assert_eq!(outcome.method, EvMethod::Exact);
        // 28 remaining cards in 36-card deck: only Ks (1/28) makes quads to beat flush; 27/28 Hero wins
        // (even on 6h/6c/Qh/Qs/Qc/Th/Ts/Tc full house!)
        let expected_hero_col = (20000.0f64 * 27.0 / 28.0).round() as i64;
        assert_eq!(outcome.expected_collected[0], expected_hero_col);
        assert_eq!(outcome.expected_collected[1], 20000 - expected_hero_col);
    }
}
