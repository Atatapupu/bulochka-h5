use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

// ============================================================================
// Authoritative H2N3 Lookup Dictionaries (from Hand2NoteCore.dll reflection)
// ============================================================================

/// All 93 `Hand2NoteCore.Model.ActionParameters` enum entries (IDs 0..=92).
pub const ACTION_PARAM_NAMES: [&str; 93] = [
    "IsFirstNonFoldActionOnStreet",           // 0
    "IsLastNonFoldActionOnStreet",            // 1
    "IsInPositionToEveryone",                 // 2
    "IsFirstPlayersActionOnStreet",           // 3
    "IsLastPlayersActionOnStreet",            // 4
    "AmountInBBLeft",                         // 5
    "AmountInBBRight",                        // 6
    "AmountToPotLeft",                        // 7
    "AmountToPotRight",                       // 8
    "AmountToInitialPotLeft",                 // 9
    "AmountToInitialPotRight",                // 10
    "AmountInMLeft",                          // 11
    "AmountInMRight",                         // 12
    "AmountToPrevActionLeft",                 // 13
    "AmountToPrevActionRight",                // 14
    "IsHeroByNickname",                       // 15
    "PotBeforeActionLeft",                    // 16
    "PotBeforeActionRight",                   // 17
    "StacksizeToInitPotLeft",                 // 18
    "StacksizeToInitPotRight",                // 19
    "StacksizeInBBLeft",                      // 20
    "StacksizeInBBRight",                     // 21
    "StacksizeInMLeft",                       // 22
    "StacksizeInMRight",                      // 23
    "EffStacksizeInBBLeft",                   // 24
    "EffStacksizeInBBRight",                  // 25
    "EffStacksizeInMLeft",                    // 26
    "EffStacksizeInMRight",                   // 27
    "EffStacksizeToInitPotLeft",              // 28
    "EffStacksizeToInitPotRight",             // 29
    "EffStacksizeToPrevActionLeft",           // 30
    "EffStacksizeToPrevActionRight",          // 31
    "EffStacksizeToPotLeft",                  // 32
    "EffStacksizeToPotRight",                 // 33
    "OnlyAllin",                              // 34
    "ExcludeAllin",                           // 35
    "IsReg",                                  // 36
    "IsFish",                                 // 37
    "IsFishOrAtLeast2RegsLeft",               // 38
    "EffStacksizeAmongVpipedInBBLeft",        // 39
    "EffStacksizeAmongVpipedInBBRight",       // 40
    "EffStacksizeAmongVpipedInMLeft",         // 41
    "EffStacksizeAmongVpipedInMRight",        // 42
    "ExcludeRegVsFish",                       // 43
    "IsRaisePossible",                        // 44
    "IsHeroLeftInHand",                       // 45
    "IsNotHeroByNickname",                    // 46
    "PossibleCallRangeInBBLeft",              // 47
    "PossibleCallRangeInBBRight",             // 48
    "PossibleRaiseRangeInBBLeft",             // 49
    "PossibleRaiseRangeInBBRight",            // 50
    "PossibleBetAmountInBBLeft",              // 51
    "PossibleCallRangeInMLeft",               // 52
    "PossibleCallRangeInMRight",              // 53
    "PossibleRaiseRangeInMLeft",              // 54
    "PossibleRaiseRangeInMRight",             // 55
    "PossibleBetAmountInMLeft",               // 56
    "PossibleCallRangeToPotLeft",             // 57
    "PossibleCallRangeToPotRight",            // 58
    "PossibleRaiseRangeToPotLeft",            // 59
    "PossibleRaiseRangeToPotRight",           // 60
    "PossibleBetAmountToPotLeft",             // 61
    "PossibleCallRangeToInitialPotLeft",      // 62
    "PossibleCallRangeToInitialPotRight",     // 63
    "PossibleRaiseRangeToInitialPotLeft",     // 64
    "PossibleRaiseRangeToInitialPotRight",    // 65
    "PossibleBetAmountToInitialPotLeft",      // 66
    "PossibleCallRangeToPrevActionLeft",      // 67
    "PossibleCallRangeToPrevActionRight",     // 68
    "PossibleRaiseRangeToPrevActionLeft",     // 69
    "PossibleRaiseRangeToPrevActionRight",    // 70
    "PossibleBetAmountToPrevActionLeft",      // 71
    "IsCallAllinPossible",                    // 72
    "IsCallNotAllinPossible",                 // 73
    "IsRaiseNotAllinPossible",                // 74
    "IsOutOfPositionToEveryone",              // 75
    "BetSizeToEffStackLeft",                  // 76
    "BetSizeToEffStackRight",                 // 77
    "IsFirstRaiseOnStreet",                   // 78
    "IsInPositionPostflopToAllVpiped",        // 79
    "IsOutOfPositionPostflopToAllVpiped",     // 80
    "IsFirstRaiseOnStreetPossible",           // 81
    "PossibleCallRangeToEffStacksizeLeft",    // 82
    "PossibleCallRangeToEffStacksizeRight",   // 83
    "PossibleRaiseRangeToEffStacksizeLeft",   // 84
    "PossibleRaiseRangeToEffStacksizeRight",  // 85
    "PlayersLeftInHandLeft",                  // 86
    "PlayersLeftInHandRight",                 // 87
    "PostedStraddle",                         // 88
    "NotPostedStraddle",                      // 89
    "IsLimp",                                 // 90
    "IsNotLimp",                              // 91
    "HadLimpOpp",                             // 92
];

/// All 29 `Hand2NoteCore.Model.HandOptionParameters` enum entries (IDs 0..=28).
pub const HAND_OPTION_NAMES: [&str; 29] = [
    "BBLeft",                         // 0
    "BBRight",                        // 1
    "HeroOnBb",                       // 2
    "HeroOnSB",                       // 3
    "HeroOnSBOrBB",                   // 4
    "ChipsumLeft",                    // 5
    "ChipsumRight",                   // 6
    "PlayersInHandLeft",              // 7
    "PlayersInHandRight",             // 8
    "IsZoom",                         // 9
    "AnteLeft",                       // 10
    "AnteRight",                      // 11
    "FishOnBB",                       // 12
    "FishOnSB",                       // 13
    "FishOnSBorBB",                   // 14
    "RegsOnBlinds",                   // 15
    "SomebodyPostedBlindsOutOfQueue", // 16
    "PlayersPosition",                // 17
    "BBHiddenRight",                  // 18
    "BuyInHiddenRight",               // 19
    "HasStraddle",                    // 20
    "HasNoStraddle",                  // 21
    "HeroOnStraddle",                 // 22
    "IsFishOnStraddle",               // 23
    "IsRegOnStraddle",                // 24
    "IsOmaha",                        // 25
    "IsTexasHoldem",                  // 26
    "IsShortDeck",                    // 27
    "IsOmahaFive",                    // 28
];

/// Position flags in `Hand2NoteCore.Poker.Positions` (earliest position = highest bit).
pub const POSITION_BITS: [(u32, &str); 11] = [
    (1024, "Straddle"),
    (512, "UTG"),
    (256, "UTG1"),
    (128, "UTG2"),
    (64, "MP"),
    (32, "MP1"),
    (16, "MP2"),
    (8, "CO"),
    (4, "BTN"),
    (2, "SB"),
    (1, "BB"),
];

pub fn action_param_name(id: i32) -> Option<&'static str> {
    usize::try_from(id)
        .ok()
        .and_then(|i| ACTION_PARAM_NAMES.get(i).copied())
}

pub fn hand_option_name(id: i32) -> Option<&'static str> {
    usize::try_from(id)
        .ok()
        .and_then(|i| HAND_OPTION_NAMES.get(i).copied())
}

pub fn decode_position_mask(mask: u32) -> Vec<String> {
    let mut out = Vec::new();
    for (bit, name) in POSITION_BITS {
        if (mask & bit) != 0 {
            out.push(name.to_string());
        }
    }
    let extra = mask & !0x7FF;
    if extra != 0 {
        out.push(format!("+0x{:x}", extra));
    }
    out
}

pub fn h2n_room_name(room_id: i32) -> &'static str {
    match room_id {
        0 => "Unrecognized",
        1 => "Baazi",
        3 => "BetSense",
        4 => "MonkeyBet",
        7 => "Microgaming",
        9 => "Winamax",
        10 => "PokerStars",
        11 => "PartyPoker",
        12 => "Dollaro",
        13 => "IPoker",
        14 => "Pacific",
        15 => "WinningPokerNetwork",
        16 => "GGNet",
        21 => "BetOnline",
        33 => "PokerDom",
        34 => "Pokermatch",
        39 => "SportsBetting",
        40 => "TigerGaming",
        46 => "Vbet",
        49 => "PokerMaster",
        60 => "PPPoker",
        62 => "PokerKing",
        67 => "KKPoker",
        69 => "RedDragon",
        70 => "WePoker",
        73 => "UPoker",
        79 => "PokerBROS",
        80 => "ChicoNetwork",
        86 => "Ignition",
        89 => "SupremaPoker",
        90 => "Xpoker",
        91 => "Clubgg",
        94 => "Pokerrr2",
        96 => "CoinPoker",
        101 => "WPTGlobal",
        102 => "JackPoker",
        104 => "PokerNow",
        109 => "AAPoker",
        _ => "Other",
    }
}

// ============================================================================
// Common H2N3 Primitives & Visual Schema
// ============================================================================

/// Represents `Hand2NoteCore.Common.Range { f1: Left, f2: Right }`.
/// Non-finite IEEE-754 values (`±Infinity`, `NaN`) normalize to `None` so JSON stays valid.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct RangeF64 {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub left: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub right: Option<f64>,
}

impl RangeF64 {
    pub fn from_raw(left: Option<f64>, right: Option<f64>) -> Self {
        Self {
            left: left.filter(|v| v.is_finite()),
            right: right.filter(|v| v.is_finite()),
        }
    }

    pub fn contains(&self, value: f64) -> bool {
        if let Some(lo) = self.left {
            if value < lo {
                return false;
            }
        }
        if let Some(hi) = self.right {
            if value > hi {
                return false;
            }
        }
        true
    }

    pub fn is_unbounded(&self) -> bool {
        self.left.is_none() && self.right.is_none()
    }
}

/// Common base fields on `Hand2NoteCore.Common.MultiEntity` (`f107`).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct MultiEntityHeader {
    pub id: i32,
    pub name: String,
    #[serde(default, skip_serializing_if = "is_false")]
    pub is_base: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pack_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pack_name: Option<String>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub is_hidden_in_editor: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub should_be_removed_if_not_purchased: bool,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BorderType {
    #[default]
    Outer,
    LeftOnly,
    TopOnly,
    RightOnly,
    BottomOnly,
    All,
    Inner,
    NoBorder,
}

impl BorderType {
    pub fn from_i32(v: i32) -> Self {
        match v {
            0 => Self::Outer,
            1 => Self::LeftOnly,
            2 => Self::TopOnly,
            3 => Self::RightOnly,
            4 => Self::BottomOnly,
            5 => Self::All,
            6 => Self::Inner,
            7 => Self::NoBorder,
            _ => Self::Outer,
        }
    }

    /// Maps H2N3 border type to PopupStudio/CSS `borderSides` string (`trbl`).
    pub fn to_sides_str(self) -> &'static str {
        match self {
            Self::Outer | Self::All | Self::Inner => "trbl",
            Self::LeftOnly => "l",
            Self::TopOnly => "t",
            Self::RightOnly => "r",
            Self::BottomOnly => "b",
            Self::NoBorder => "",
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct BorderOptions {
    #[serde(deserialize_with = "de_f64_or_zero")]
    pub edge_value: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub brush: Option<String>,
    pub border_type: BorderType,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct FontOptions {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub font_size: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub foreground: Option<String>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub is_bold: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub is_underlined: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub underline_offset: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub underline_opacity: Option<f64>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Thickness {
    #[serde(deserialize_with = "de_f64_or_zero")]
    pub left: f64,
    #[serde(deserialize_with = "de_f64_or_zero")]
    pub top: f64,
    #[serde(deserialize_with = "de_f64_or_zero")]
    pub right: f64,
    #[serde(deserialize_with = "de_f64_or_zero")]
    pub bottom: f64,
}

impl Thickness {
    pub fn is_zero(&self) -> bool {
        self.left == 0.0 && self.top == 0.0 && self.right == 0.0 && self.bottom == 0.0
    }
}

/// `Hand2NoteCore.Model.Templatable<T>`: holds either an inline `custom_value` (f1) or `template_id` (f2).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Templatable<T> {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub custom_value: Option<T>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub template_id: Option<i32>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum HAlign {
    #[default]
    Left,
    Center,
    Right,
    Stretch,
}

impl HAlign {
    pub fn from_i32(v: i32) -> Self {
        match v {
            0 => Self::Left,
            1 => Self::Center,
            2 => Self::Right,
            3 => Self::Stretch,
            _ => Self::Left,
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum VAlign {
    #[default]
    Top,
    Center,
    Bottom,
    Stretch,
}

impl VAlign {
    pub fn from_i32(v: i32) -> Self {
        match v {
            0 => Self::Top,
            1 => Self::Center,
            2 => Self::Bottom,
            3 => Self::Stretch,
            _ => Self::Top,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ColorRange {
    pub range: RangeF64,
    pub color: String,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PopupTabsPlacement {
    #[default]
    TopLeft,
    LeftTop,
    BottomLeft,
}

impl PopupTabsPlacement {
    pub fn from_i32(v: i32) -> Self {
        match v {
            0 => Self::TopLeft,
            1 => Self::LeftTop,
            2 => Self::BottomLeft,
            _ => Self::TopLeft,
        }
    }
}

// ============================================================================
// Popup / HUD Profile & Cell Schema
// ============================================================================

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PopupProfile {
    pub header: MultiEntityHeader,
    pub popup: Popup,
    #[serde(default, skip_serializing_if = "is_false")]
    pub was_encrypted: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HudProfile {
    pub header: MultiEntityHeader,
    pub popup: Popup,
    #[serde(default, skip_serializing_if = "is_false")]
    pub was_encrypted: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Popup {
    pub id: i32,
    #[serde(default, skip_serializing_if = "is_false")]
    pub is_vertical: bool,
    pub tabs_placement: PopupTabsPlacement,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub background: Option<String>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub is_smaller_tabs_size: bool,
    pub stat_pages: Vec<StatPage>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct StatPage {
    pub header: MultiEntityHeader,
    /// Real tab title from `StatPage.f1` (`MultiEntity.f2` is typically garbage `"New tab"`).
    pub title: String,
    pub items: Vec<StatPageItem>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct RectF64 {
    #[serde(deserialize_with = "de_f64_or_zero")]
    pub x: f64,
    #[serde(deserialize_with = "de_f64_or_zero")]
    pub y: f64,
    #[serde(deserialize_with = "de_f64_or_zero")]
    pub width: f64,
    #[serde(deserialize_with = "de_f64_or_zero")]
    pub height: f64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct StatPageItem {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id_in_page: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bounds: Option<RectF64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub display_options: Option<DisplayOptions>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub border: Option<BorderOptions>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub is_display_options_hidden: bool,
    pub content: StatPageItemContent,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum StatPageItemContent {
    #[default]
    Empty,
    StatsTable(StatsTable),
    NestedPopup(Popup),
    PreflopDiagram(PreflopDiagramOptions),
    HandsContainer { filter_id: i32 },
    NotesContainer { title: Option<String>, id: Option<String> },
    Unknown { tag: u32 },
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct StatsTable {
    pub row_count: i32,
    pub column_count: i32,
    pub cells: Vec<StatsTableCell>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub display_as_table_in_hud: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub show_on_hero: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct StatsTableCell {
    /// 0-based row (protobuf-net default 0).
    pub row: i32,
    /// 0-based col (protobuf-net default 0).
    pub col: i32,
    /// Row span (minimum 1).
    pub row_span: i32,
    /// Column span (minimum 1).
    pub col_span: i32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub background: Option<Templatable<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub border_thickness: Option<Thickness>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub border: Option<Templatable<BorderOptions>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub display_options: Option<DisplayOptions>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub padding: Option<Thickness>,
    pub h_align: HAlign,
    pub v_align: VAlign,
    #[serde(default, skip_serializing_if = "is_false")]
    pub is_display_options_hidden: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub show_only_on_hero: bool,
    pub content: CellContent,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StatEntityKind {
    Filter,
    Expression,
    Unknown,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TextCellKind {
    #[default]
    Plain,
    Nickname,
    CashWinRate,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SystemStatKind {
    Generic,
    Stacksize,
    EffStacksize,
    EffStacksizeVsHero,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum CellContent {
    #[default]
    Empty,
    /// `f101`: `TextCellContent` (+ `NicknameCellContent` f100, `CashWinRateCellContent` f101).
    Text {
        text: String,
        text_kind: TextCellKind,
        #[serde(skip_serializing_if = "Option::is_none")]
        max_length: Option<i32>,
        #[serde(skip_serializing_if = "Option::is_none")]
        font: Option<Templatable<FontOptions>>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        color_ranges: Vec<ColorRange>,
        #[serde(skip_serializing_if = "Option::is_none")]
        color_ranges_dependency_id: Option<i32>,
        h_align: HAlign,
        v_align: VAlign,
        #[serde(skip_serializing_if = "Option::is_none")]
        assigned_popup_id: Option<i32>,
        #[serde(default, skip_serializing_if = "is_false")]
        is_popup_assigned: bool,
    },
    /// `f105`: `StatCellContent` distinguishing `[ProtoInclude(100)] Filter` vs `[ProtoInclude(101)] ExpressionStat`.
    Stat {
        entity_kind: StatEntityKind,
        entity_id: i32,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        color_ranges: Vec<ColorRange>,
        #[serde(skip_serializing_if = "Option::is_none")]
        color_ranges_dependency_id: Option<i32>,
        #[serde(default, skip_serializing_if = "is_false")]
        do_not_show_vs_hero_in_scopes: bool,
        #[serde(default, skip_serializing_if = "is_false")]
        do_not_substitute_by_vs_hero: bool,
        #[serde(skip_serializing_if = "Option::is_none")]
        font: Option<Templatable<FontOptions>>,
        h_align: HAlign,
        v_align: VAlign,
        #[serde(skip_serializing_if = "Option::is_none")]
        assigned_popup_id: Option<i32>,
        #[serde(default, skip_serializing_if = "is_false")]
        is_popup_assigned: bool,
    },
    /// `f111`: `PostflopDiagramCellContent`.
    PostflopDiagram {
        filter_id: i32,
        is_vertical: bool,
        show_percents: bool,
        show_hands_count: bool,
        show_weak_hands_percent: bool,
        indicators_equal_sizes: bool,
        divide_values_by_wtsd: bool,
    },
    /// `f109`: `PreflopDiagramOptions`.
    PreflopDiagram(PreflopDiagramOptions),
    /// `f115`: `NotesIconCellContent`.
    NotesIcon,
    /// `f116`: `BadgeCellContent`.
    Badge {
        #[serde(skip_serializing_if = "Option::is_none")]
        badge: Option<BadgeEntity>,
        h_align: HAlign,
        v_align: VAlign,
        #[serde(skip_serializing_if = "Option::is_none")]
        assigned_popup_id: Option<i32>,
        #[serde(default, skip_serializing_if = "is_false")]
        is_popup_assigned: bool,
    },
    /// `f117`: `HandsCounterCellContent`.
    HandsCounter {
        filter_id: i32,
        #[serde(skip_serializing_if = "Option::is_none")]
        font: Option<Templatable<FontOptions>>,
        h_align: HAlign,
        v_align: VAlign,
    },
    /// `f118`: `SystemStatCellContent` (+ Stacksize f200 / EffStacksize f300 / EffStacksizeVsHero f301).
    SystemStat {
        system_kind: SystemStatKind,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        color_ranges: Vec<ColorRange>,
        #[serde(skip_serializing_if = "Option::is_none")]
        color_ranges_dependency_id: Option<i32>,
        #[serde(skip_serializing_if = "Option::is_none")]
        font: Option<Templatable<FontOptions>>,
        h_align: HAlign,
        v_align: VAlign,
        #[serde(skip_serializing_if = "Option::is_none")]
        assigned_popup_id: Option<i32>,
        #[serde(default, skip_serializing_if = "is_false")]
        is_popup_assigned: bool,
    },
    Unknown {
        tag: u32,
    },
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PreflopDiagramOptions {
    pub size_id: i32,
    pub filter_id: i32,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct BadgeEntity {
    pub header: MultiEntityHeader,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expression: Option<StatisticalExpression>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub image_file_name: Option<String>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub is_text: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub border: Option<BorderOptions>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub background: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub font: Option<FontOptions>,
}

/// `Hand2NoteCore.Model.DisplayOptions` (conditional visibility rules on HUD/Popup panels & cells).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct DisplayOptions {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub initial_players_range: Option<RangeF64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bb_range: Option<RangeF64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub initial_stack_m_range: Option<RangeF64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub eff_initial_stack_m_range: Option<RangeF64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub initial_stack_bb_range: Option<RangeF64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub eff_initial_stack_bb_range: Option<RangeF64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hands_range: Option<RangeF64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub position_mask: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hero_position_mask: Option<u32>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub is_ip_to_hero: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub is_oop_to_hero: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub is_reg: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub is_fish: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub filters_to_hit: Vec<i32>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub excluding_filters: Vec<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub show_on_preflop: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub show_on_flop: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub show_on_turn: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub show_on_river: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub players_left_range: Option<RangeF64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub opportunities_range: Option<RangeF64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub opportunities_filter_id: Option<i32>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub is_ignored: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub is_including_filters_or: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub is_excluding_filters_or: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub including_rooms: Vec<i32>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub excluding_rooms: Vec<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub poker_game: Option<i32>,
    /// Extra boolean flags (`IsZoom`, `HideWhenPlayerFolded`, `IsHuOnFlop`, straddle flags, etc.).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub flags: BTreeMap<String, bool>,
}

// ============================================================================
// Filter (.filter2 / .filter2l) & ExpressionStat (.exst / .exstl) Schema
// ============================================================================

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "UPPERCASE")]
pub enum H2nStreet {
    Pre,
    Flop,
    Turn,
    River,
    Unknown(u32),
}

impl H2nStreet {
    pub fn from_proto(v: Option<u32>) -> Self {
        match v {
            None | Some(0) | Some(1) | Some(2) => Self::Pre,
            Some(3) => Self::Flop,
            Some(4) => Self::Turn,
            Some(5) => Self::River,
            Some(other) => Self::Unknown(other),
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub enum H2nActionType {
    /// Protobuf-net default `0` (when `f1` is absent).
    #[default]
    Fold,
    Call,
    Raise,
    Check,
    Bet,
    Unknown(i32),
}

impl H2nActionType {
    pub fn from_i32(v: i32) -> Self {
        match v {
            0 => Self::Fold,
            1 => Self::Call,
            2 => Self::Raise,
            3 => Self::Check,
            4 => Self::Bet,
            other => Self::Unknown(other),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ActionParam {
    pub id: i32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, deserialize_with = "de_f64_or_nan")]
    pub value: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FilterStatRange {
    pub filter_id: i32,
    pub range: RangeF64,
    pub min_opportunities: i32,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ActionInFilter {
    pub action_type: H2nActionType,
    pub is_players_action: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub player_id: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub positions_mask: Option<u32>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub positions: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub params: Vec<ActionParam>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub stat_ranges: Vec<FilterStatRange>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub is_stat_ranges_applied_to_left_villains: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ActionRow {
    pub actions: Vec<ActionInFilter>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct StreetDetails {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub initial_players_count: Option<RangeF64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub initial_pot: Option<RangeF64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StreetFilter {
    pub street: H2nStreet,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub details: Option<StreetDetails>,
    /// ALL OR-branches (`f3*`) for this street. Never truncated to first branch!
    pub branches: Vec<ActionRow>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HandOptionParam {
    pub id: i32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, deserialize_with = "de_f64_or_nan")]
    pub value: f64,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub decoded_positions: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum HandStrengthOperator {
    Or,
    And,
    Not,
    AndNot,
    OrNot,
    Unknown(i32),
}

impl HandStrengthOperator {
    pub fn from_i32(v: i32) -> Self {
        match v {
            0 => Self::Or,
            1 => Self::And,
            2 => Self::Not,
            3 => Self::AndNot,
            4 => Self::OrNot,
            other => Self::Unknown(other),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum BoardTreeNode {
    Group {
        items: Vec<BoardTreeNode>,
    },
    Predicate {
        #[serde(skip_serializing_if = "Option::is_none")]
        hand_flop: Option<u64>,
        #[serde(skip_serializing_if = "Option::is_none")]
        hand_turn: Option<u64>,
        #[serde(skip_serializing_if = "Option::is_none")]
        hand_river: Option<u64>,
        #[serde(skip_serializing_if = "Option::is_none")]
        board_flop: Option<u64>,
        #[serde(skip_serializing_if = "Option::is_none")]
        board_turn: Option<u64>,
        #[serde(skip_serializing_if = "Option::is_none")]
        board_river: Option<u64>,
    },
    Operator {
        op: HandStrengthOperator,
    },
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct HandStrengthFilter {
    /// 169-element preflop range matrix (`AA..22`, suited upper, offsuit lower).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub preflop_range: Vec<bool>,
    pub is_full_preflop_range: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub board_tree: Option<BoardTreeNode>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct FilterEntity {
    pub header: MultiEntityHeader,
    pub streets: Vec<StreetFilter>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub is_streets_or: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub groups_ids: Vec<i32>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub board_groups_ids: Vec<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hand_strength: Option<HandStrengthFilter>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub hand_options: Vec<HandOptionParam>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bet_sizing: Option<BetSizingConfig>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub build_second_diagram: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub is_auto_description_hidden: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub was_encrypted: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub decode_warnings: Vec<String>,
}

impl FilterEntity {
    pub fn has_alternatives(&self) -> bool {
        self.streets.iter().any(|s| s.branches.len() > 1)
    }

    pub fn total_action_count(&self) -> usize {
        self.streets
            .iter()
            .flat_map(|s| s.branches.iter())
            .map(|r| r.actions.len())
            .sum()
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct StatisticalExpression {
    pub formula: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub filter_ids: Vec<i32>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ExpressionStatEntity {
    pub header: MultiEntityHeader,
    pub expression: StatisticalExpression,
    #[serde(default, skip_serializing_if = "is_false")]
    pub was_encrypted: bool,
}

// ============================================================================
// Templates, FilterGroup, PlayerAlias, BetSizing.cg2, GameTypes.cg2
// ============================================================================

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct FontTemplate {
    pub header: MultiEntityHeader,
    pub font: FontOptions,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct BackgroundTemplate {
    pub header: MultiEntityHeader,
    pub background: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct BorderTemplate {
    pub header: MultiEntityHeader,
    pub border: BorderOptions,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct FilterGroupEntity {
    pub header: MultiEntityHeader,
    pub filter_id: i32,
    pub abbreviation: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub color: Option<String>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub is_weak: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct NicknameRoom {
    pub nickname: String,
    pub room_id: i32,
    pub room_name: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PlayerAliasEntity {
    pub header: MultiEntityHeader,
    pub players: Vec<NicknameRoom>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub integrate_into_hud: bool,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HandStage {
    #[default]
    Preflop,
    Postflop,
}

impl HandStage {
    pub fn from_i32(v: i32) -> Self {
        if v == 0 {
            Self::Preflop
        } else {
            Self::Postflop
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct BetSizingOption {
    pub id_short: i32,
    pub description: String,
    pub action_type: H2nActionType,
    pub hand_stage: HandStage,
    pub amount_range: RangeF64,
    #[serde(default, skip_serializing_if = "is_false")]
    pub to_pot: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub in_bb: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub to_prev_action: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stacksize_to_x_range: Option<RangeF64>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub is_allin: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub not_allin: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub in_m: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct BetSizingConfig {
    pub options: Vec<BetSizingOption>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub do_not_calculate_bet_sizing_stats: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct FishRegOption {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub vpip_range: Option<RangeF64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pfr_range: Option<RangeF64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub vpip_pfr_diff_range: Option<RangeF64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub limp_range: Option<RangeF64>,
    pub min_hands_count: i32,
    pub min_hands_count_to_be_reg: i32,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct GameTypesRange {
    pub is_texas_holdem: bool,
    pub is_omaha: bool,
    pub is_no_limit: bool,
    pub is_pot_limit: bool,
    pub is_limit: bool,
    pub is_cash: bool,
    pub is_tourney: bool,
    pub is_zoom: bool,
    pub is_cap: bool,
    pub is_short_deck_family: bool,
    pub is_omaha_five: bool,
    pub has_straddle_poster: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub players_in_hand_range: Option<RangeF64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bb_amount_range: Option<RangeF64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub table_size_range: Option<RangeF64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ante_range: Option<RangeF64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub room_id: Option<i32>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct GameTypeProfile {
    pub id: i32,
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub game_types_range: Option<GameTypesRange>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fish_reg_option: Option<FishRegOption>,
    pub popup_profile_id: i32,
    pub default_hud_profile_id: i32,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct GameTypesConfig {
    pub profiles: Vec<GameTypeProfile>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub requires_profiles_dialog: bool,
}

// ============================================================================
// Resolved PokerDesk Popup JSON Model (ready for `pd-storage`, UI, & XLSX)
// ============================================================================

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct NormalizedColor {
    pub raw: String,
    /// Standard `#rrggbb` lowercase hex string (compatible with CSS & `rust_xlsxwriter`).
    pub hex: String,
    /// Alpha 0..=255 (255 = fully opaque).
    pub alpha: u8,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ResolvedColorBand {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub from: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub to: Option<f64>,
    pub fg: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct ResolvedCellStyle {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bg: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fg: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub font_family: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub font_size: Option<f64>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub bold: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub underline: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub align: Option<HAlign>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub valign: Option<VAlign>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub border_color: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub border_sides: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub border_width: Option<f64>,
    /// Cell padding `[top, right, bottom, left]` in px from H2N3 WPF `StatsTableCell.padding`.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "de_opt_padding"
    )]
    pub padding: Option<[f64; 4]>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub color_ranges: Vec<ResolvedColorBand>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub decimals: Option<u8>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub min_sample: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ImportedCellKind {
    Empty,
    Text {
        text: String,
        #[serde(default)]
        text_kind: TextCellKind,
    },
    FilterStat {
        filter_id: i32,
        #[serde(skip_serializing_if = "Option::is_none")]
        filter_name: Option<String>,
        resolved: bool,
    },
    ExpressionStat {
        expression_id: i32,
        #[serde(skip_serializing_if = "Option::is_none")]
        expression_name: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        formula: Option<String>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        dependency_filter_ids: Vec<i32>,
        resolved: bool,
    },
    /// Native / PopupStudio stat binding by stable name.
    BoundStat {
        stat_key: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        display: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        display_metric: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        ev_street: Option<String>,
        #[serde(default, skip_serializing_if = "is_false")]
        omit_unit: bool,
    },
    /// PopupStudio local derived cell (`argmin` / `sum` / `score`).
    Derived {
        spec: crate::popupstudio::DerivedCellSpec,
    },
    PostflopDiagram {
        filter_id: i32,
        is_vertical: bool,
        show_percents: bool,
        show_hands_count: bool,
    },
    PreflopDiagram {
        filter_id: i32,
        size_id: i32,
    },
    Badge {
        name: String,
        text: Option<String>,
        image_file_name: Option<String>,
        formula: Option<String>,
    },
    HandsCounter {
        filter_id: i32,
    },
    SystemStat {
        system_kind: SystemStatKind,
    },
    NotesIcon,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct ImportedPanelMeta {
    pub panel_idx: u16,
    #[serde(deserialize_with = "de_f64_or_zero")]
    pub x: f64,
    #[serde(deserialize_with = "de_f64_or_zero")]
    pub y: f64,
    pub rows: u32,
    pub cols: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ImportedCell {
    #[serde(default, skip_serializing_if = "is_zero_u16")]
    pub panel_idx: u16,
    #[serde(default)]
    pub row: u32,
    #[serde(default)]
    pub col: u32,
    #[serde(default = "default_one_u32")]
    pub row_span: u32,
    #[serde(default = "default_one_u32")]
    pub col_span: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    pub content: ImportedCellKind,
    #[serde(default)]
    pub style: ResolvedCellStyle,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub color_ranges_dependency_id: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub assigned_popup_id: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_options: Option<DisplayOptions>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct ImportedPageLayout {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub col_width: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub row_height: Option<u32>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub col_widths: Vec<u32>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub row_heights: Vec<u32>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct ImportedPage {
    pub id: String,
    pub title: String,
    /// Full slash-delimited hierarchy path (e.g. `"Single Raise Pot / RvBB"`).
    pub path: String,
    pub tab_id: i32,
    pub rows: u32,
    pub cols: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub background: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub theme: Option<crate::popupstudio::VisualTheme>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub layout: Option<ImportedPageLayout>,
    /// Present when an H2N3 `StatPage` canvas holds 2+ `StatsTable` panels side-by-side / stacked.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub panels: Vec<ImportedPanelMeta>,
    pub cells: Vec<ImportedCell>,
}

/// Current layout decoding version for `ImportedPopup`.
/// v2: exact per-side `StatsTableCell.border_thickness` (WPF `f6`), 0.5px widths, nested bg inheritance.
/// v3: preserves native H2N3 `tabs_placement`, nested `group_tabs_placement`, and `tab_dividers_before`.
/// v4: merges multi-table H2N3 `StatPage` canvases (`panels` + `cell.panel_idx`) onto one unified page.
pub const CURRENT_POPUP_LAYOUT_VERSION: u32 = 4;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct ImportedPopup {
    pub source_format: String,
    pub id: String,
    pub source_id: Option<i32>,
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    pub is_hud: bool,
    pub was_encrypted: bool,
    #[serde(default)]
    pub layout_version: u32,
    #[serde(default)]
    pub tabs_placement: PopupTabsPlacement,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub group_tabs_placement: BTreeMap<String, PopupTabsPlacement>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tab_dividers_before: Vec<String>,
    pub pages: Vec<ImportedPage>,
    /// All resolved H2N3 Filter definitions referenced directly or via expressions in this popup.
    pub filters: BTreeMap<i32, FilterEntity>,
    /// All resolved H2N3 ExpressionStat definitions referenced in this popup.
    pub expressions: BTreeMap<i32, ExpressionStatEntity>,
    /// Assigned sub-popups referenced by cells (`assigned_popup_id`), resolved recursively.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub sub_popups: BTreeMap<i32, ImportedSubPopupRef>,
    /// IDs of filters referenced by the popup/expressions that were missing from the Config catalog.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub missing_filter_ids: Vec<i32>,
    /// IDs of expressions referenced by the popup that were missing from the Config catalog.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub missing_expression_ids: Vec<i32>,
    /// IDs of templates referenced by cells that were missing from the Config catalog.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub missing_template_ids: Vec<i32>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ImportedSubPopupRef {
    pub popup_id: i32,
    pub name: String,
    pub page_count: usize,
}

#[inline]
fn is_false(v: &bool) -> bool {
    !*v
}

#[inline]
fn is_zero_u16(v: &u16) -> bool {
    *v == 0
}

#[inline]
fn default_one_u32() -> u32 {
    1
}

fn de_f64_or_zero<'de, D>(deserializer: D) -> Result<f64, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let v: Option<f64> = Option::deserialize(deserializer)?;
    Ok(match v {
        Some(x) if x.is_finite() => x,
        _ => 0.0,
    })
}

fn de_f64_or_nan<'de, D>(deserializer: D) -> Result<f64, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let v: Option<f64> = Option::deserialize(deserializer)?;
    Ok(match v {
        Some(x) if x.is_finite() => x,
        _ => f64::NAN,
    })
}

fn de_opt_padding<'de, D>(deserializer: D) -> Result<Option<[f64; 4]>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let v: Option<[Option<f64>; 4]> = Option::deserialize(deserializer)?;
    Ok(v.map(|arr| {
        arr.map(|item| match item {
            Some(x) if x.is_finite() => x,
            _ => 0.0,
        })
    }))
}
