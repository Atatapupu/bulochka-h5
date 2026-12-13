//! Declarative `Reduce -> Prove -> Veto` AntiFraud profile engine.
//!
//! Fully compatible with PopupStudio JSON profiles (`wpn-mtt-v2.json`, `wpn-mtt-v4.json`,
//! and free-axis `values` + `layers` JSON files) plus built-in PokerDesk profiles and
//! 94-axis `portrait-cubes` evaluation.
//!
//! Ethical & honesty invariants:
//! - NEVER auto-labels any player as "bot". Outputs strictly layer pass/fail flags,
//!   exact `why` strings, unrounded axis values (`None` -> `"--"`), and evidence `hand_uids`.
//! - Human marks (`review` / `false` / `flagged`) come exclusively from `meta.sqlite::player_marks`.
//! - Strictly NO medians anywhere (only `HonestSummary`: n, sum, mean, min..max, std_dev).

use crate::behavioral::AntifraudSidecarView;
use crate::error::{AntiFraudError, Result};
use crate::stats_math::{antifraud_pool, HonestSummary};
use pd_model::{pf_flags, ActionKind, EventV2Rec, PlayerHandRec, Room, Street};
use pd_stats::decisions_sidecar::SEAT_FLAG_NEEDS_FULL_REPLAY;
use pd_stats::{
    default_registry, is_identity_value_expr, portrait_cubes_pack, ActionMask, CmpOp,
    DrilldownFilter, ExpressionStatDef, HandSet, NumericField, PlainStatDef, PortraitCubesPack,
    PortraitGroup, Pred, QueryFilter, StatDef, StatEngine, StatRegistry, StatResult, StatScope,
    StatValueMode, Subject,
};
use pd_storage::{Database, SegmentReader};
use rayon::prelude::*;
use serde::{Deserialize, Serialize};
use std::cmp::Reverse;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};

const MTT_RIVSZ: [&str; 7] = [
    "BF_MTT_RIVSZ_0_25",
    "BF_MTT_RIVSZ_26_33",
    "BF_MTT_RIVSZ_34_50",
    "BF_MTT_RIVSZ_51_75",
    "BF_MTT_RIVSZ_76_100",
    "BF_MTT_RIVSZ_101_150",
    "BF_MTT_RIVSZ_151p",
];

const MTT_TURNSZ: [&str; 7] = [
    "BF_MTT_TURNSZ_0_25",
    "BF_MTT_TURNSZ_26_33",
    "BF_MTT_TURNSZ_34_50",
    "BF_MTT_TURNSZ_51_75",
    "BF_MTT_TURNSZ_76_100",
    "BF_MTT_TURNSZ_101_150",
    "BF_MTT_TURNSZ_151p",
];

/// Comparison operator supported in declarative AntiFraud layer JSON rules.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash, Serialize, Deserialize)]
pub enum LayerOp {
    #[serde(rename = "<=")]
    Le,
    #[serde(rename = "<")]
    Lt,
    #[serde(rename = ">=")]
    Ge,
    #[serde(rename = ">")]
    Gt,
    #[serde(rename = "==")]
    Eq,
    #[serde(rename = "!=")]
    Ne,
}

impl LayerOp {
    #[inline]
    pub fn eval(self, left: f64, right: f64) -> Option<bool> {
        if !left.is_finite() || !right.is_finite() {
            return None;
        }
        Some(match self {
            Self::Le => left <= right,
            Self::Lt => left < right,
            Self::Ge => left >= right,
            Self::Gt => left > right,
            Self::Eq => (left - right).abs() <= 1e-12,
            Self::Ne => (left - right).abs() > 1e-12,
        })
    }
}

/// Bin-share specification (`100 * sum(bins[i]) / sum(bins)`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ShareSpec {
    pub bins: Vec<String>,
    #[serde(default)]
    pub index: Option<usize>,
    #[serde(default)]
    pub indices: Option<Vec<usize>>,
}

/// How an axis value is extracted from computed stats (PopupStudio `antifraud-layers.mjs` compatible).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum ValueSpec {
    StatKeyShorthand(String),
    Detailed(ValueSpecObj),
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ValueSpecObj {
    #[serde(default)]
    pub stat_key: Option<String>,
    #[serde(default)]
    pub sub: Option<Vec<String>>,
    #[serde(default)]
    pub share: Option<ShareSpec>,
    #[serde(default)]
    pub label: Option<String>,
}

impl ValueSpec {
    pub fn stat_key(key: impl Into<String>, label: impl Into<String>) -> Self {
        Self::Detailed(ValueSpecObj {
            stat_key: Some(key.into()),
            label: Some(label.into()),
            ..Default::default()
        })
    }

    pub fn sub(left: impl Into<String>, right: impl Into<String>, label: impl Into<String>) -> Self {
        Self::Detailed(ValueSpecObj {
            sub: Some(vec![left.into(), right.into()]),
            label: Some(label.into()),
            ..Default::default()
        })
    }

    pub fn share(bins: Vec<String>, indices: Vec<usize>, label: impl Into<String>) -> Self {
        Self::Detailed(ValueSpecObj {
            share: Some(ShareSpec {
                bins,
                index: None,
                indices: Some(indices),
            }),
            label: Some(label.into()),
            ..Default::default()
        })
    }

    pub fn label_or<'a>(&'a self, fallback: &'a str) -> &'a str {
        match self {
            Self::StatKeyShorthand(_) => fallback,
            Self::Detailed(o) => o.label.as_deref().unwrap_or(fallback),
        }
    }

    pub fn referenced_stat_keys(&self) -> Vec<String> {
        match self {
            Self::StatKeyShorthand(k) => vec![k.clone()],
            Self::Detailed(o) => {
                let mut out = Vec::new();
                if let Some(k) = &o.stat_key {
                    out.push(k.clone());
                }
                if let Some(sub) = &o.sub {
                    out.extend(sub.iter().cloned());
                }
                if let Some(sh) = &o.share {
                    out.extend(sh.bins.iter().cloned());
                }
                out
            }
        }
    }
}

/// Declarative rule node: either an atomic threshold comparison or a nested `all: [...]` conjunction.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LayerRule {
    #[serde(default)]
    pub id: Option<String>,
    #[serde(default)]
    pub value_key: Option<String>,
    #[serde(default)]
    pub op: Option<LayerOp>,
    #[serde(default)]
    pub value: Option<f64>,
    #[serde(default)]
    pub required: Option<bool>,
    #[serde(default)]
    pub all: Option<Vec<LayerRule>>,
}

impl LayerRule {
    pub fn atom(id: Option<&str>, value_key: &str, op: LayerOp, value: f64) -> Self {
        Self {
            id: id.map(str::to_string),
            value_key: Some(value_key.to_string()),
            op: Some(op),
            value: Some(value),
            required: None,
            all: None,
        }
    }

    pub fn all_of(id: Option<&str>, children: Vec<LayerRule>) -> Self {
        Self {
            id: id.map(str::to_string),
            value_key: None,
            op: None,
            value: None,
            required: None,
            all: Some(children),
        }
    }

    fn walk_atoms<F: FnMut(&LayerRule)>(&self, f: &mut F) {
        if let Some(children) = &self.all {
            for c in children {
                c.walk_atoms(f);
            }
        } else {
            f(self);
        }
    }

    fn value_keys(&self) -> Vec<String> {
        let mut out = Vec::new();
        self.walk_atoms(&mut |a| {
            if let Some(k) = &a.value_key {
                out.push(k.clone());
            }
        });
        out
    }

    fn required_missing(&self, values: &BTreeMap<String, Option<f64>>, is_veto: bool) -> Vec<String> {
        let mut missing = Vec::new();
        self.walk_atoms(&mut |a| {
            let required = a.required == Some(true) || (a.required != Some(false) && !is_veto);
            if required {
                if let Some(vk) = &a.value_key {
                    if values.get(vk).copied().flatten().is_none() {
                        missing.push(vk.clone());
                    }
                }
            }
        });
        missing
    }

    fn eval(&self, values: &BTreeMap<String, Option<f64>>) -> Option<bool> {
        if let Some(children) = &self.all {
            let mut all_true = true;
            for c in children {
                match c.eval(values) {
                    None => return None,
                    Some(false) => all_true = false,
                    Some(true) => {}
                }
            }
            return Some(all_true);
        }
        let vk = self.value_key.as_ref()?;
        let op = self.op?;
        let threshold = self.value?;
        let actual = values.get(vk).copied().flatten()?;
        op.eval(actual, threshold)
    }

    /// Like `eval`, but an atom with `required: false` and no value is skipped (counts as passed).
    fn eval_skip_optional(&self, values: &BTreeMap<String, Option<f64>>) -> Option<bool> {
        if let Some(children) = &self.all {
            let mut all_true = true;
            for c in children {
                match c.eval_skip_optional(values) {
                    None => return None,
                    Some(false) => all_true = false,
                    Some(true) => {}
                }
            }
            return Some(all_true);
        }
        let missing = self
            .value_key
            .as_ref()
            .is_some_and(|vk| values.get(vk).copied().flatten().is_none());
        if self.required == Some(false) && missing {
            return Some(true);
        }
        self.eval(values)
    }
}

/// Three-layer declarative structure: `reduce` (AND all), `prove` (OR of groups), `veto` (ANY excludes).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProfileLayers {
    #[serde(default)]
    pub reduce: Vec<LayerRule>,
    #[serde(default)]
    pub prove: Vec<LayerRule>,
    #[serde(default)]
    pub veto: Vec<LayerRule>,
}

/// Legacy `proveB` family branch inside PopupStudio `wpn-mtt-v4.json`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LegacyProveB {
    pub rivgap_min: f64,
    pub r025_max: f64,
    pub hj_min: f64,
}

/// Legacy PopupStudio `wpn-mtt-v2.json` / `wpn-mtt-v4.json` threshold block.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LegacyMttThresholds {
    pub reduce_max: f64,
    pub rivgap_min: f64,
    pub ai_max: f64,
    pub r025_max: f64,
    pub delay: f64,
    pub probe: f64,
    pub rivgap_flip: f64,
    pub ai_veto: f64,
    pub mini_riv: f64,
    pub mini_turn: f64,
    pub turn_over: f64,
    pub limp: f64,
    pub r101_veto: f64,
    pub r_over_veto: f64,
    #[serde(default)]
    pub delay_rx_min: Option<f64>,
    #[serde(default)]
    pub delay_rx_hj_max: Option<f64>,
    #[serde(default)]
    pub fv3_hj_min: Option<f64>,
    #[serde(default)]
    pub xxb_max: Option<f64>,
    #[serde(default)]
    pub xxb_hj_max: Option<f64>,
    #[serde(default)]
    pub prove_b: Option<LegacyProveB>,
}

/// Declarative AntiFraud search profile (parses both PopupStudio legacy & free-axis JSON directly).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AntiFraudProfile {
    pub id: String,
    pub label: String,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub database_tag: Option<String>,
    #[serde(default)]
    pub room: Option<String>,
    #[serde(default)]
    pub min_hands: u64,
    #[serde(default)]
    pub stat_keys: Vec<String>,
    #[serde(default)]
    pub card_only: Vec<String>,
    #[serde(default)]
    pub values: BTreeMap<String, ValueSpec>,
    #[serde(default)]
    pub layers: Option<ProfileLayers>,
    #[serde(default)]
    pub thresholds: Option<LegacyMttThresholds>,
}

impl AntiFraudProfile {
    pub fn from_json_str(json: &str) -> Result<Self> {
        let p: Self = serde_json::from_str(json)?;
        Ok(p)
    }

    pub fn load_file(path: impl AsRef<Path>) -> Result<Self> {
        let text = std::fs::read_to_string(path)?;
        Self::from_json_str(&text)
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ProfileAxisMeta {
    pub key: String,
    pub label: String,
    pub role: String,
    pub veto_id: Option<String>,
    pub stat_keys: Vec<String>,
}

#[derive(Clone, Debug)]
pub struct CompiledProfile {
    pub id: String,
    pub label: String,
    pub min_hands: u64,
    pub source_kind: String,
    pub values: BTreeMap<String, ValueSpec>,
    pub layers: ProfileLayers,
    pub axes: Vec<ProfileAxisMeta>,
    pub required_stat_keys: Vec<String>,
}

/// Result of evaluating a single player's axis values through `Reduce -> Prove -> Veto`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct LayerVerdict {
    pub reduce: bool,
    pub prove: bool,
    pub veto: Vec<String>,
    /// True iff `reduce && prove && veto.is_empty()`. Never implies an automated "bot" label.
    #[serde(alias = "hit")]
    pub passed_all_layers: bool,
    pub why: String,
}

/// Per-player AntiFraud evaluation row (with exact evidence hand UIDs and optional human mark).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PlayerLayerVerdict {
    pub player_id: u64,
    pub player_name: String,
    pub room: String,
    pub hands: u64,
    /// Unrounded axis values (`None` -> `"--"` / `NO_DATA`, never `0`).
    pub values: BTreeMap<String, Option<f64>>,
    pub reduce: bool,
    pub prove: bool,
    pub veto: Vec<String>,
    pub passed_all_layers: bool,
    pub why: String,
    /// Sample hand UIDs backing the player's evaluated profile axes for human audit.
    pub evidence_hand_uids: Vec<u64>,
    /// Optional human-assigned mark from `meta.sqlite::player_marks` (`review` / `false` / `flagged`).
    pub human_mark: Option<String>,
    pub human_note: Option<String>,
}

/// Options controlling a full `.pddb` AntiFraud profile run.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RunProfileOptions {
    #[serde(default)]
    pub min_hands: Option<u64>,
    #[serde(default)]
    pub room_filter: Option<Room>,
    #[serde(default)]
    pub player_ids: Option<Vec<u64>>,
    #[serde(default)]
    pub query: QueryFilter,
    /// Maximum evidence hand UIDs attached per player passing Reduce or all layers (default 15).
    #[serde(default = "default_max_evidence")]
    pub max_evidence_hands: usize,
    /// When true, persists the run into `meta.sqlite::research_runs` with `kind = "antifraud_run"`.
    #[serde(default)]
    pub save_to_db: bool,
}

fn default_max_evidence() -> usize {
    15
}

impl Default for RunProfileOptions {
    fn default() -> Self {
        Self {
            min_hands: None,
            room_filter: None,
            player_ids: None,
            query: QueryFilter::new(),
            max_evidence_hands: default_max_evidence(),
            save_to_db: false,
        }
    }
}

/// Full report returned by [`run_profile`]. Strictly NO medians (only `HonestSummary`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AntiFraudRunReport {
    pub profile_id: String,
    pub profile_label: String,
    pub db_snapshot_sig: String,
    pub min_hands: u64,
    pub players_scanned: u64,
    pub players_meeting_min_hands: u64,
    pub passed_reduce_count: u64,
    pub passed_all_layers_count: u64,
    pub vetoed_count: u64,
    pub axes: Vec<ProfileAxisMeta>,
    /// Honest Mean / Sum / n / Min..Max / sigma per axis across evaluated players (NO medians).
    pub axis_summaries: BTreeMap<String, HonestSummary>,
    /// Honest summaries restricted to players who passed all layers (NO medians).
    pub passed_axis_summaries: BTreeMap<String, HonestSummary>,
    pub rows: Vec<PlayerLayerVerdict>,
}

fn legacy_mtt_values() -> BTreeMap<String, ValueSpec> {
    let riv_bins: Vec<String> = MTT_RIVSZ.iter().map(|s| (*s).to_string()).collect();
    let turn_bins: Vec<String> = MTT_TURNSZ.iter().map(|s| (*s).to_string()).collect();
    let mut m = BTreeMap::new();
    m.insert("dist".into(), ValueSpec::stat_key("BF_MTT_DIST_CORE", "DIST"));
    m.insert("hj".into(), ValueSpec::stat_key("RFI HJ", "RFI HJ"));
    m.insert("xr".into(), ValueSpec::stat_key("Check-Raise Flop", "Check-Raise Flop"));
    m.insert("ai".into(), ValueSpec::stat_key("3Bet Allin", "3Bet Allin"));
    m.insert(
        "rivgap".into(),
        ValueSpec::sub("BF_MTT_RIVBET_IP", "BF_MTT_RIVBET_OOP", "River IP-OOP Gap"),
    );
    m.insert("r025".into(), ValueSpec::share(riv_bins.clone(), vec![0], "River 0-25%"));
    m.insert("r5175".into(), ValueSpec::share(riv_bins.clone(), vec![3], "River 51-75%"));
    m.insert("r101".into(), ValueSpec::share(riv_bins.clone(), vec![5], "River 101-150%"));
    m.insert("rOver".into(), ValueSpec::share(riv_bins, vec![5, 6], "River 101%+"));
    m.insert("t025".into(), ValueSpec::share(turn_bins.clone(), vec![0], "Turn 0-25%"));
    m.insert("t101".into(), ValueSpec::share(turn_bins, vec![5], "Turn 101-150%"));
    m.insert("delay".into(), ValueSpec::stat_key("Delay CBet", "Delay CBet"));
    m.insert("probe".into(), ValueSpec::stat_key("Probe Turn", "Probe Turn"));
    m.insert("limp".into(), ValueSpec::stat_key("Limp", "Limp"));
    m.insert(
        "delayRx".into(),
        ValueSpec::stat_key("PU_GP_DELAY_TB_RX_OOP_R2", "River Check After Delay"),
    );
    m.insert(
        "fv3hj".into(),
        ValueSpec::stat_key("PU_FV3BET_NAI_HJ_R1_Total", "Fold vs 3Bet HJ"),
    );
    m.insert(
        "xxb".into(),
        ValueSpec::stat_key("PU_Pc_Mw_Fx_Tx_Rb_OOP_R2", "XXB OOP"),
    );
    m
}

fn compile_legacy_layers(t: &LegacyMttThresholds) -> ProfileLayers {
    let reduce = vec![LayerRule::atom(Some("dist"), "dist", LayerOp::Le, t.reduce_max)];

    let mut prove = vec![LayerRule::all_of(
        Some("proveA"),
        vec![
            LayerRule::atom(None, "rivgap", LayerOp::Ge, t.rivgap_min),
            LayerRule::atom(None, "ai", LayerOp::Le, t.ai_max),
            LayerRule::atom(None, "r025", LayerOp::Le, t.r025_max),
        ],
    )];
    if let Some(pb) = &t.prove_b {
        prove.push(LayerRule::all_of(
            Some("proveB"),
            vec![
                LayerRule::atom(None, "rivgap", LayerOp::Ge, pb.rivgap_min),
                LayerRule::atom(None, "ai", LayerOp::Le, t.ai_max),
                LayerRule::atom(None, "r025", LayerOp::Le, pb.r025_max),
                LayerRule::atom(None, "hj", LayerOp::Ge, pb.hj_min),
            ],
        ));
    }

    let mut veto = vec![
        LayerRule::atom(Some("delay"), "delay", LayerOp::Ge, t.delay),
        LayerRule::atom(Some("probe"), "probe", LayerOp::Ge, t.probe),
        LayerRule::atom(Some("rivgapFlip"), "rivgap", LayerOp::Le, t.rivgap_flip),
        LayerRule::atom(Some("ai"), "ai", LayerOp::Ge, t.ai_veto),
        LayerRule::atom(Some("miniRiv"), "r025", LayerOp::Ge, t.mini_riv),
        LayerRule::atom(Some("miniTurn"), "t025", LayerOp::Ge, t.mini_turn),
        LayerRule::atom(Some("turnOver"), "t101", LayerOp::Ge, t.turn_over),
        LayerRule::atom(Some("limp"), "limp", LayerOp::Ge, t.limp),
        LayerRule::all_of(
            Some("rivOver"),
            vec![
                LayerRule::atom(None, "r101", LayerOp::Gt, t.r101_veto),
                LayerRule::atom(None, "rOver", LayerOp::Gt, t.r_over_veto),
            ],
        ),
    ];
    if let Some(delay_rx_min) = t.delay_rx_min {
        veto.push(LayerRule::all_of(
            Some("delayRxHj"),
            vec![
                LayerRule::atom(None, "delayRx", LayerOp::Lt, delay_rx_min),
                LayerRule::atom(None, "hj", LayerOp::Lt, t.delay_rx_hj_max.unwrap_or(33.0)),
            ],
        ));
    }
    if let Some(fv3_min) = t.fv3_hj_min {
        veto.push(LayerRule::atom(Some("fv3hj"), "fv3hj", LayerOp::Lt, fv3_min));
    }
    if let Some(xxb_max) = t.xxb_max {
        veto.push(LayerRule::all_of(
            Some("xxbHj"),
            vec![
                LayerRule::atom(None, "xxb", LayerOp::Lt, xxb_max),
                LayerRule::atom(None, "hj", LayerOp::Lt, t.xxb_hj_max.unwrap_or(30.0)),
            ],
        ));
    }

    ProfileLayers {
        reduce,
        prove,
        veto,
    }
}

/// Validate a declarative AntiFraud profile (returns `Ok(())` or a clear list of issues).
pub fn validate_profile(profile: &AntiFraudProfile) -> Result<()> {
    let mut errs = Vec::new();
    if profile.id.trim().is_empty() {
        errs.push("profile id is empty".to_string());
    }
    if profile.label.trim().is_empty() {
        errs.push("profile label is empty".to_string());
    }
    if profile.layers.is_none() && profile.thresholds.is_none() {
        errs.push("profile requires either `layers` + `values` or legacy `thresholds`".to_string());
    }
    if let Some(layers) = &profile.layers {
        if profile.values.is_empty() {
            errs.push("`layers` profile requires non-empty `values` map".to_string());
        }
        if layers.reduce.is_empty() && layers.prove.is_empty() && layers.veto.is_empty() {
            errs.push("`layers` must specify at least one of reduce, prove, or veto".to_string());
        }
        let known: HashSet<&str> = profile.values.keys().map(String::as_str).collect();
        for (lname, rules) in [
            ("reduce", &layers.reduce),
            ("prove", &layers.prove),
            ("veto", &layers.veto),
        ] {
            for r in rules {
                r.walk_atoms(&mut |a| {
                    if let Some(vk) = &a.value_key {
                        if !known.contains(vk.as_str()) {
                            errs.push(format!("{lname}: unknown valueKey '{vk}'"));
                        }
                    } else {
                        errs.push(format!("{lname}: atomic rule missing valueKey"));
                    }
                    if a.op.is_none() {
                        errs.push(format!("{lname}: atomic rule missing op"));
                    }
                    match a.value {
                        Some(v) if v.is_finite() => {}
                        _ => errs.push(format!("{lname}: atomic rule missing finite threshold value")),
                    }
                });
            }
        }
    }
    if errs.is_empty() {
        Ok(())
    } else {
        Err(AntiFraudError::InvalidProfile(errs.join("; ")))
    }
}

/// Compile a declarative `AntiFraudProfile` into executable layers, axis metadata, and stat dependencies.
pub fn compile_profile(profile: &AntiFraudProfile) -> Result<CompiledProfile> {
    validate_profile(profile)?;

    let (source_kind, values, layers, axis_order) = if let Some(layers) = &profile.layers {
        let vals = profile.values.clone();
        let order: Vec<String> = vals.keys().cloned().collect();
        ("layers".to_string(), vals, layers.clone(), order)
    } else if let Some(t) = &profile.thresholds {
        let mut vals = legacy_mtt_values();
        for (k, v) in &profile.values {
            vals.insert(k.clone(), v.clone());
        }
        let layers = compile_legacy_layers(t);
        let is_v4 = t.delay_rx_min.is_some() || profile.id == "wpn-mtt-v4";
        let mut order: Vec<String> = [
            "dist", "rivgap", "ai", "r025", "r101", "rOver", "delay", "probe", "limp", "t025",
            "t101", "hj", "xr",
        ]
        .into_iter()
        .map(str::to_string)
        .collect();
        if is_v4 {
            order.extend(["delayRx", "fv3hj", "xxb"].into_iter().map(str::to_string));
        }
        ("legacy".to_string(), vals, layers, order)
    } else {
        return Err(AntiFraudError::InvalidProfile(
            "profile has neither layers nor thresholds".into(),
        ));
    };

    let mut roles: HashMap<String, String> = HashMap::new();
    let mut veto_ids: HashMap<String, String> = HashMap::new();
    for r in &layers.reduce {
        for k in r.value_keys() {
            roles.entry(k).or_insert_with(|| "reduce".into());
        }
    }
    for r in &layers.prove {
        for k in r.value_keys() {
            roles.entry(k).or_insert_with(|| "prove".into());
        }
    }
    for r in &layers.veto {
        let id = r
            .id
            .clone()
            .or_else(|| r.value_key.clone())
            .unwrap_or_else(|| "veto".into());
        for k in r.value_keys() {
            roles.entry(k.clone()).or_insert_with(|| "veto".into());
            veto_ids.entry(k).or_insert_with(|| id.clone());
        }
    }

    let mut axes = Vec::with_capacity(axis_order.len());
    let mut req_seen = HashSet::new();
    let mut required_stat_keys = Vec::new();
    for key in axis_order {
        if let Some(spec) = values.get(&key) {
            let stat_keys = spec.referenced_stat_keys();
            for sk in &stat_keys {
                if req_seen.insert(sk.clone()) {
                    required_stat_keys.push(sk.clone());
                }
            }
            axes.push(ProfileAxisMeta {
                label: spec.label_or(&key).to_string(),
                role: roles.get(&key).cloned().unwrap_or_else(|| "info".into()),
                veto_id: veto_ids.get(&key).cloned(),
                key,
                stat_keys,
            });
        }
    }
    for sk in &profile.stat_keys {
        if req_seen.insert(sk.clone()) {
            required_stat_keys.push(sk.clone());
        }
    }

    Ok(CompiledProfile {
        id: profile.id.clone(),
        label: profile.label.clone(),
        min_hands: profile.min_hands,
        source_kind,
        values,
        layers,
        axes,
        required_stat_keys,
    })
}

/// Extract numeric value for one `ValueSpec` from a computed stat map (exact `None` on `NO_DATA`).
pub fn extract_value(spec: &ValueSpec, stats: &HashMap<String, StatResult>) -> Option<f64> {
    let lookup_val = |key: &str| -> Option<f64> {
        let r = stats.get(key)?;
        r.pct.or(r.value).filter(|v| v.is_finite())
    };
    let lookup_count = |key: &str| -> u64 { stats.get(key).map(|r| r.actions).unwrap_or(0) };

    match spec {
        ValueSpec::StatKeyShorthand(k) => lookup_val(k),
        ValueSpec::Detailed(o) => {
            if let Some(k) = &o.stat_key {
                return lookup_val(k);
            }
            if let Some(sub) = &o.sub {
                if sub.len() >= 2 {
                    let l = lookup_val(&sub[0])?;
                    let r = lookup_val(&sub[1])?;
                    return Some(l - r);
                }
            }
            if let Some(sh) = &o.share {
                let counts: Vec<u64> = sh.bins.iter().map(|b| lookup_count(b)).collect();
                let total: u64 = counts.iter().sum();
                if total == 0 {
                    return None;
                }
                let idxs: Vec<usize> = if let Some(list) = &sh.indices {
                    list.clone()
                } else if let Some(i) = sh.index {
                    vec![i]
                } else {
                    Vec::new()
                };
                let num: u64 = idxs
                    .into_iter()
                    .filter_map(|i| counts.get(i).copied())
                    .sum();
                return Some(100.0 * (num as f64) / (total as f64));
            }
            None
        }
    }
}

/// Extract all compiled axis values from a computed stat map.
pub fn extract_profile_values(
    compiled: &CompiledProfile,
    stats: &HashMap<String, StatResult>,
) -> BTreeMap<String, Option<f64>> {
    compiled
        .values
        .iter()
        .map(|(k, spec)| (k.clone(), extract_value(spec, stats)))
        .collect()
}

/// Evaluate `Reduce -> Prove -> Veto` on extracted axis values (exact parity with `antifraud-layers.mjs`).
pub fn evaluate_layers(
    values: &BTreeMap<String, Option<f64>>,
    layers: &ProfileLayers,
) -> LayerVerdict {
    let reduce_missing: Vec<String> = layers
        .reduce
        .iter()
        .flat_map(|r| r.required_missing(values, false))
        .collect();
    let reduce = if layers.reduce.is_empty() {
        true
    } else {
        reduce_missing.is_empty()
            && layers
                .reduce
                .iter()
                .all(|r| r.eval_skip_optional(values) == Some(true))
    };

    let mut prove = true;
    let mut prove_missing = false;
    if !layers.prove.is_empty() {
        let mut any_pass = false;
        let mut all_missing = true;
        for group in &layers.prove {
            let missing = group.required_missing(values, false);
            if missing.is_empty() {
                all_missing = false;
                if group.eval(values) == Some(true) {
                    any_pass = true;
                }
            }
        }
        prove_missing = all_missing;
        prove = any_pass;
    }

    let mut veto = Vec::new();
    for rule in &layers.veto {
        if rule.eval(values) == Some(true) {
            let id = rule
                .id
                .clone()
                .or_else(|| rule.value_key.clone())
                .unwrap_or_else(|| "veto".into());
            veto.push(id);
        }
    }

    let reduce_why = if layers.reduce.is_empty() {
        "pass-reduce"
    } else if !reduce_missing.is_empty() {
        if reduce_missing.iter().any(|k| k == "dist") {
            "no-dist"
        } else {
            "no-reduce"
        }
    } else if reduce {
        "pass-reduce"
    } else {
        "fail-reduce"
    };

    let prove_why = if layers.prove.is_empty() {
        "pass-prove"
    } else if prove_missing {
        "no-prove"
    } else if prove {
        "pass-prove"
    } else {
        "fail-prove"
    };

    let veto_why = if veto.is_empty() {
        "pass-veto".to_string()
    } else {
        format!("fail-veto:{}", veto.join(","))
    };

    let why = format!("{reduce_why}|{prove_why}|{veto_why}");
    let passed_all_layers = reduce && prove && veto.is_empty();
    LayerVerdict {
        reduce,
        prove,
        veto,
        passed_all_layers,
        why,
    }
}

/// Build an AntiFraud-ready `StatRegistry` combining `default_registry()` (canonical + 94 portrait cubes)
/// with native PokerDesk definitions for PopupStudio MTT river/turn sizing bins & IP/OOP river bets
/// so `wpn-mtt-v2.json` and `wpn-mtt-v4.json` run seamlessly out-of-the-box on any `.pddb`.
pub fn antifraud_registry() -> StatRegistry {
    let mut reg = default_registry();

    let first_to_bet = Pred::and(vec![
        Pred::cmp_field(NumericField::NBets, CmpOp::Eq, 0.0),
        Pred::cmp_field(NumericField::ToCallBb, CmpOp::Eq, 0.0),
        Pred::cmp_field(NumericField::NShortAllins, CmpOp::Eq, 0.0),
        Pred::cmp_field(NumericField::ActionNumOnStreet, CmpOp::Eq, 0.0),
    ]);
    let act_bet = Pred::ActionIs(ActionMask::BET);
    let act_check = Pred::ActionIs(ActionMask::CHECK);
    let act_fold = Pred::ActionIs(ActionMask::FOLD);

    reg.register_plain(
        PlainStatDef::freq(
            "BF_MTT_RIVBET_IP",
            StatScope::River,
            Pred::and(vec![first_to_bet.clone(), Pred::IsIpAll]),
            act_bet.clone(),
            "River bet frequency when IP to all active opponents",
        )
        .with_group("AntiFraud"),
    );
    reg.register_plain(
        PlainStatDef::freq(
            "BF_MTT_RIVBET_OOP",
            StatScope::River,
            Pred::and(vec![first_to_bet.clone(), Pred::IsOopAll]),
            act_bet.clone(),
            "River bet frequency when OOP to all active opponents",
        )
        .with_group("AntiFraud"),
    );

    let size_edges: [(&str, f64, Option<f64>); 7] = [
        ("0_25", 0.0, Some(2550.0)),
        ("26_33", 2550.0, Some(3350.0)),
        ("34_50", 3350.0, Some(5050.0)),
        ("51_75", 5050.0, Some(7550.0)),
        ("76_100", 7550.0, Some(10050.0)),
        ("101_150", 10050.0, Some(15050.0)),
        ("151p", 15050.0, None),
    ];

    for (prefix, scope) in [
        ("BF_MTT_RIVSZ", StatScope::River),
        ("BF_MTT_TURNSZ", StatScope::Turn),
    ] {
        for (suffix, lo_bp, hi_bp) in size_edges {
            let mut preds = vec![
                act_bet.clone(),
                Pred::not(Pred::IsModeAllIn),
                Pred::cmp_field(NumericField::SizeToPotBp, CmpOp::Ge, lo_bp),
            ];
            if let Some(hi) = hi_bp {
                preds.push(Pred::cmp_field(NumericField::SizeToPotBp, CmpOp::Lt, hi));
            }
            reg.register_plain(
                PlainStatDef::count(
                    format!("{prefix}_{suffix}"),
                    scope,
                    Pred::and(preds),
                    format!("Sizing bin {prefix}_{suffix} (exact bp)"),
                )
                .with_group("AntiFraud"),
            );
        }
    }

    // Native equivalents for V4 extra axes
    reg.register_plain(
        PlainStatDef::freq(
            "PU_GP_DELAY_TB_RX_OOP_R2",
            StatScope::River,
            Pred::and(vec![
                Pred::IsPfa,
                Pred::IsOopAll,
                Pred::FirstBettorRole {
                    street: Street::Flop,
                    role: pd_stats::StreetRole::None,
                },
                Pred::HeroStreetLine {
                    street: Street::Turn,
                    line: pd_stats::StreetLineMatch::SingleBet,
                },
                first_to_bet.clone(),
            ]),
            act_check,
            "River check OOP after delayed c-bet on turn",
        )
        .with_group("AntiFraud"),
    );
    reg.register_plain(
        PlainStatDef::freq(
            "PU_FV3BET_NAI_HJ_R1_Total",
            StatScope::Preflop,
            Pred::and(vec![
                Pred::HeroPosIn(pd_stats::pos_bit(pd_model::Position::Hj)),
                Pred::cmp_field(NumericField::NBets, CmpOp::Eq, 2.0),
                Pred::cmp_field(NumericField::HeroPreflopRaiseLevel, CmpOp::Eq, 1.0),
                Pred::not(Pred::FacingAllIn),
            ]),
            act_fold,
            "Fold to non-allin 3-bet from HJ",
        )
        .with_group("AntiFraud"),
    );
    reg.register_plain(
        PlainStatDef::freq(
            "PU_Pc_Mw_Fx_Tx_Rb_OOP_R2",
            StatScope::River,
            Pred::and(vec![
                Pred::not(Pred::IsPfa),
                Pred::PfaIn,
                Pred::cmp_field(NumericField::NFlop, CmpOp::Ge, 3.0),
                Pred::IsOopAll,
                Pred::FirstBettorRole {
                    street: Street::Flop,
                    role: pd_stats::StreetRole::None,
                },
                Pred::FirstBettorRole {
                    street: Street::Turn,
                    role: pd_stats::StreetRole::None,
                },
                first_to_bet,
            ]),
            act_bet,
            "Multiway river bet OOP after check-check flop and turn (PFA still in hand)",
        )
        .with_group("AntiFraud"),
    );

    // Default Euclidean distance squared to a typical tight-aggressive MTT core (can be overridden in custom registries)
    if let Ok(expr) = ExpressionStatDef::parse(
        "BF_MTT_DIST_CORE",
        "pow(Value(VPIP) - 24.0, 2) + pow(Value(PFR) - 18.0, 2) + pow(Value(3Bet) - 8.0, 2) + pow(Value(CBet Flop) - 55.0, 2) + pow(Value(WTSD) - 28.0, 2)",
    ) {
        reg.register_expression(
            expr.with_group("AntiFraud")
                .with_description("Squared distance to MTT baseline core across 5 primary frequencies"),
        );
    }

    reg
}

/// Built-in profiles available immediately in PokerDesk UI, CLI, and Python SDK.
pub fn builtin_profiles() -> Vec<AntiFraudProfile> {
    let wpn_v2: AntiFraudProfile = serde_json::from_str(include_str_wpn_v2())
        .expect("builtin wpn-mtt-v2 profile must parse");
    let wpn_v4: AntiFraudProfile = serde_json::from_str(include_str_wpn_v4())
        .expect("builtin wpn-mtt-v4 profile must parse");
    let pd_core = AntiFraudProfile {
        id: "pd-core-screen".into(),
        label: "PokerDesk Core Screen (Free-Axis)".into(),
        description: Some(
            "Declarative Reduce/Prove/Veto screen over canonical VPIP/PFR/3Bet/CBet/Limp axes (evidence only, never auto-labels)."
                .into(),
        ),
        database_tag: None,
        room: None,
        min_hands: 100,
        stat_keys: vec![
            "VPIP".into(),
            "PFR".into(),
            "3Bet".into(),
            "Limp".into(),
            "CBet Flop".into(),
            "WTSD".into(),
        ],
        card_only: vec![],
        values: {
            let mut v = BTreeMap::new();
            v.insert("vpip".into(), ValueSpec::stat_key("VPIP", "VPIP"));
            v.insert("pfr".into(), ValueSpec::stat_key("PFR", "PFR"));
            v.insert("gap".into(), ValueSpec::sub("VPIP", "PFR", "VPIP - PFR"));
            v.insert("threebet".into(), ValueSpec::stat_key("3Bet", "3-Bet"));
            v.insert("limp".into(), ValueSpec::stat_key("Limp", "Limp"));
            v.insert("cbet".into(), ValueSpec::stat_key("CBet Flop", "CBet Flop"));
            v.insert("wtsd".into(), ValueSpec::stat_key("WTSD", "WTSD"));
            v
        },
        layers: Some(ProfileLayers {
            reduce: vec![
                LayerRule::atom(Some("vpip_lo"), "vpip", LayerOp::Ge, 15.0),
                LayerRule::atom(Some("vpip_hi"), "vpip", LayerOp::Le, 40.0),
            ],
            prove: vec![LayerRule::all_of(
                Some("tight_gap"),
                vec![
                    LayerRule::atom(None, "gap", LayerOp::Le, 10.0),
                    LayerRule::atom(None, "pfr", LayerOp::Ge, 12.0),
                ],
            )],
            veto: vec![
                LayerRule::atom(Some("high_limp"), "limp", LayerOp::Ge, 15.0),
                LayerRule::atom(Some("extreme_wtsd"), "wtsd", LayerOp::Ge, 45.0),
            ],
        }),
        thresholds: None,
    };
    vec![pd_core, wpn_v2, wpn_v4]
}

fn include_str_wpn_v2() -> &'static str {
    r#"{
      "id": "wpn-mtt-v2",
      "label": "WPN MTT V2",
      "databaseTag": "BOTFINDER_EventV1_20260905",
      "room": "wpn",
      "minHands": 3000,
      "statKeys": [
        "BF_MTT_DIST_CORE", "BF_MTT_RIVBET_IP", "BF_MTT_RIVBET_OOP",
        "3Bet Allin", "Limp", "Delay CBet", "Probe Turn", "RFI HJ", "Check-Raise Flop",
        "BF_MTT_RIVSZ_0_25", "BF_MTT_RIVSZ_26_33", "BF_MTT_RIVSZ_34_50",
        "BF_MTT_RIVSZ_51_75", "BF_MTT_RIVSZ_76_100", "BF_MTT_RIVSZ_101_150", "BF_MTT_RIVSZ_151p",
        "BF_MTT_TURNSZ_0_25", "BF_MTT_TURNSZ_26_33", "BF_MTT_TURNSZ_34_50",
        "BF_MTT_TURNSZ_51_75", "BF_MTT_TURNSZ_76_100", "BF_MTT_TURNSZ_101_150", "BF_MTT_TURNSZ_151p"
      ],
      "cardOnly": ["RFI HJ", "Check-Raise Flop"],
      "thresholds": {
        "reduceMax": 540, "rivgapMin": 5.5, "aiMax": 2.9, "r025Max": 2.2,
        "delay": 45, "probe": 55, "rivgapFlip": 0, "aiVeto": 3.5,
        "miniRiv": 5, "miniTurn": 7, "turnOver": 4, "limp": 4,
        "r101Veto": 8, "rOverVeto": 20
      }
    }"#
}

fn include_str_wpn_v4() -> &'static str {
    r#"{
      "id": "wpn-mtt-v4",
      "label": "WPN MTT V4",
      "databaseTag": "BOTFINDER_EventV1_20260905",
      "room": "wpn",
      "minHands": 3000,
      "statKeys": [
        "BF_MTT_DIST_CORE", "BF_MTT_RIVBET_IP", "BF_MTT_RIVBET_OOP",
        "3Bet Allin", "Limp", "Delay CBet", "Probe Turn", "RFI HJ", "Check-Raise Flop",
        "BF_MTT_RIVSZ_0_25", "BF_MTT_RIVSZ_26_33", "BF_MTT_RIVSZ_34_50",
        "BF_MTT_RIVSZ_51_75", "BF_MTT_RIVSZ_76_100", "BF_MTT_RIVSZ_101_150", "BF_MTT_RIVSZ_151p",
        "BF_MTT_TURNSZ_0_25", "BF_MTT_TURNSZ_26_33", "BF_MTT_TURNSZ_34_50",
        "BF_MTT_TURNSZ_51_75", "BF_MTT_TURNSZ_76_100", "BF_MTT_TURNSZ_101_150", "BF_MTT_TURNSZ_151p",
        "PU_GP_DELAY_TB_RX_OOP_R2", "PU_FV3BET_NAI_HJ_R1_Total", "PU_Pc_Mw_Fx_Tx_Rb_OOP_R2"
      ],
      "cardOnly": ["RFI HJ", "Check-Raise Flop"],
      "thresholds": {
        "reduceMax": 540, "rivgapMin": 5.5, "aiMax": 2.9, "r025Max": 2.2,
        "delay": 45, "probe": 55, "rivgapFlip": 0, "aiVeto": 3.5,
        "miniRiv": 5, "miniTurn": 7, "turnOver": 4, "limp": 4,
        "r101Veto": 8, "rOverVeto": 20,
        "delayRxMin": 45, "delayRxHjMax": 33, "fv3HjMin": 27, "xxbMax": 30, "xxbHjMax": 30,
        "proveB": { "rivgapMin": 15, "r025Max": 3.6, "hjMin": 30 }
      }
    }"#
}

/// Resolve a profile by built-in ID or filesystem JSON path.
pub fn load_or_builtin_profile(id_or_path: &str) -> Result<AntiFraudProfile> {
    let trimmed = id_or_path.trim();
    for p in builtin_profiles() {
        if p.id.eq_ignore_ascii_case(trimmed) {
            return Ok(p);
        }
    }
    let path = Path::new(trimmed);
    if path.is_file() {
        return AntiFraudProfile::load_file(path);
    }
    Err(AntiFraudError::InvalidProfile(format!(
        "unknown profile ID or missing JSON file: '{trimmed}'"
    )))
}

/// Execute a declarative AntiFraud profile over `.pddb` (parallelized on 4-thread pool).
pub fn run_profile(
    db: &Database,
    profile: &AntiFraudProfile,
    registry_override: Option<&StatRegistry>,
    opts: &RunProfileOptions,
) -> Result<AntiFraudRunReport> {
    run_profile_cancellable(db, profile, registry_override, opts, &|| false)
}

/// Cancellable variant of [`run_profile`] checking `is_cancelled()` across stats, candidates, and evidence fetch.
pub fn run_profile_cancellable<F>(
    db: &Database,
    profile: &AntiFraudProfile,
    registry_override: Option<&StatRegistry>,
    opts: &RunProfileOptions,
    is_cancelled: &F,
) -> Result<AntiFraudRunReport>
where
    F: Fn() -> bool + Sync,
{
    if is_cancelled() {
        return Err(AntiFraudError::Stats(pd_stats::StatsError::Cancelled));
    }
    let compiled = compile_profile(profile)?;
    let default_reg = antifraud_registry();
    let reg = registry_override.unwrap_or(&default_reg);

    let min_hands = opts.min_hands.unwrap_or(compiled.min_hands);
    let stat_ids: Vec<&str> = compiled
        .required_stat_keys
        .iter()
        .filter(|id| reg.get(id).is_some())
        .map(String::as_str)
        .collect();

    // Load all human marks once
    let marks_list = db.list_player_marks(opts.room_filter)?;
    let mut marks_map: HashMap<(u8, String), (String, String)> =
        HashMap::with_capacity(marks_list.len());
    for m in marks_list {
        marks_map.insert((m.room_id, m.player_name.to_lowercase()), (m.mark, m.note));
    }

    // Gather candidate players
    let all_players = db.list_players(opts.room_filter, None, 1_000_000, 0)?;
    let filter_set: Option<HashSet<u64>> = opts
        .player_ids
        .as_ref()
        .map(|ids| ids.iter().copied().collect());

    let mut candidates = Vec::new();
    let mut players_scanned = 0u64;
    for p in all_players {
        if is_cancelled() {
            return Err(AntiFraudError::Stats(pd_stats::StatsError::Cancelled));
        }
        if let Some(set) = &filter_set {
            if !set.contains(&p.player_id) {
                continue;
            }
        }
        players_scanned += 1;
        let hc = db.player_hand_count(p.player_id);
        if hc >= min_hands {
            candidates.push((p, hc));
        }
    }
    let players_meeting_min_hands = candidates.len() as u64;

    // Pick a representative evidence stat (first prove/reduce plain stat, else HANDS)
    let evidence_stat_id: Option<&str> = compiled
        .axes
        .iter()
        .filter(|a| a.role == "prove" || a.role == "reduce")
        .flat_map(|a| a.stat_keys.iter())
        .find(|sk| reg.get(sk).is_some())
        .map(String::as_str)
        .or_else(|| stat_ids.first().copied());

    let query = &opts.query;
    let max_ev = opts.max_evidence_hands;
    let cand_id_set: HashSet<u64> = candidates.iter().map(|(p, _)| p.player_id).collect();
    let batch_stats = if stat_ids.is_empty() || candidates.is_empty() {
        HashMap::new()
    } else {
        StatEngine::compute_per_player_cancellable(
            db,
            reg,
            query,
            &stat_ids,
            min_hands,
            Some(&cand_id_set),
            is_cancelled,
        )?
    };
    let empty_stats: HashMap<String, StatResult> = HashMap::new();

    // Phase 1: Evaluate Reduce -> Prove -> Veto for all candidates in memory (sub-ms).
    let mut evaluated = Vec::with_capacity(candidates.len());
    let mut need_ev_pids: Vec<u64> = Vec::new();
    for (p, hc) in candidates {
        if is_cancelled() {
            return Err(AntiFraudError::Stats(pd_stats::StatsError::Cancelled));
        }
        let stats = batch_stats.get(&p.player_id).unwrap_or(&empty_stats);
        let values = extract_profile_values(&compiled, stats);
        let verdict = evaluate_layers(&values, &compiled.layers);
        if max_ev > 0 && (verdict.passed_all_layers || verdict.reduce) {
            need_ev_pids.push(p.player_id);
        }
        evaluated.push((p, hc, values, verdict));
    }

    // Phase 2: Collect bounded evidence hands for ALL passed players in ONE parallel batched pass!
    let mut evidence_by_player = collect_profile_evidence_batch(
        db,
        reg,
        query,
        evidence_stat_id,
        &need_ev_pids,
        max_ev,
        is_cancelled,
    )?;

    let mut rows: Vec<PlayerLayerVerdict> = Vec::with_capacity(evaluated.len());
    for (p, hc, values, verdict) in evaluated {
        let evidence_hand_uids = evidence_by_player.remove(&p.player_id).unwrap_or_default();
        let mark_entry = marks_map.get(&(p.room_id, p.name.to_lowercase()));
        rows.push(PlayerLayerVerdict {
            player_id: p.player_id,
            player_name: p.name,
            room: Room::from_u8(p.room_id).as_str().to_string(),
            hands: hc,
            values,
            reduce: verdict.reduce,
            prove: verdict.prove,
            veto: verdict.veto,
            passed_all_layers: verdict.passed_all_layers,
            why: verdict.why,
            evidence_hand_uids,
            human_mark: mark_entry.map(|(m, _)| m.clone()),
            human_note: mark_entry
                .map(|(_, n)| n.clone())
                .filter(|n| !n.is_empty()),
        });
    }
    rows.sort_by(|a, b| {
        b.passed_all_layers
            .cmp(&a.passed_all_layers)
            .then_with(|| b.reduce.cmp(&a.reduce))
            .then_with(|| b.hands.cmp(&a.hands))
            .then_with(|| a.player_name.cmp(&b.player_name))
    });

    let passed_reduce_count = rows.iter().filter(|r| r.reduce).count() as u64;
    let passed_all_layers_count = rows.iter().filter(|r| r.passed_all_layers).count() as u64;
    let vetoed_count = rows
        .iter()
        .filter(|r| r.reduce && !r.veto.is_empty())
        .count() as u64;

    // Honest Mean / Sum / n / Min..Max / sigma summaries per axis (ZERO medians!)
    let mut axis_summaries = BTreeMap::new();
    let mut passed_axis_summaries = BTreeMap::new();
    for axis in &compiled.axes {
        let all_vals: Vec<f64> = rows
            .iter()
            .filter_map(|r| r.values.get(&axis.key).copied().flatten())
            .collect();
        axis_summaries.insert(axis.key.clone(), HonestSummary::from_slice(&all_vals));

        let pass_vals: Vec<f64> = rows
            .iter()
            .filter(|r| r.passed_all_layers)
            .filter_map(|r| r.values.get(&axis.key).copied().flatten())
            .collect();
        passed_axis_summaries.insert(axis.key.clone(), HonestSummary::from_slice(&pass_vals));
    }

    Ok(AntiFraudRunReport {
        profile_id: compiled.id,
        profile_label: compiled.label,
        db_snapshot_sig: db.db_snapshot_sig(),
        min_hands,
        players_scanned,
        players_meeting_min_hands,
        passed_reduce_count,
        passed_all_layers_count,
        vetoed_count,
        axes: compiled.axes,
        axis_summaries,
        passed_axis_summaries,
        rows,
    })
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
enum FastEvidenceKind {
    AllHands,
    Vpip,
}

impl FastEvidenceKind {
    #[inline]
    fn req_pf_flags(self) -> u64 {
        match self {
            Self::AllHands => 0,
            Self::Vpip => pf_flags::VPIP,
        }
    }

    #[inline]
    fn matches_rec(self, hand: &pd_model::HandRec, rec: &PlayerHandRec) -> bool {
        match self {
            Self::AllHands => true,
            Self::Vpip => {
                rec.seat_idx < 16
                    && hand.event_count > 0
                    && (rec.preflop_flags & pf_flags::VPIP) != 0
            }
        }
    }
}

/// Exact VM replay check for `Pred::ActedPre && Pred::Vpip` on `seat_idx` (`vm.rs:7505-7607`):
/// `SingleSeatSink` sets `acted_pre = true` and `vpip = true` on preflop `Call | Bet | Raise`
/// before any hero fold; stops immediately if hero folds preflop or street leaves preflop.
#[inline]
fn verify_preflop_vpip_events(events: &[EventV2Rec], seat_idx: u8) -> bool {
    if seat_idx >= 16 {
        return false;
    }
    for ev in events {
        if Street::from_u8(ev.street) != Street::Preflop {
            continue;
        }
        if ev.actor_seat != seat_idx {
            continue;
        }
        match ActionKind::from_u8(ev.action) {
            ActionKind::Call | ActionKind::Bet | ActionKind::Raise => return true,
            ActionKind::Fold => return false,
            _ => {}
        }
    }
    false
}

/// Detect whether `ev_stat` for `HandSet::Action` is provably 100% sound for the batched
/// newest-first wave evidence scan:
/// - Requires `query.stack_filters.is_empty()` so `bb_units == 0` `StartingOwnStack` semantics
///   always match `drilldown.rs`.
/// - `AllHands` (`True && True`): 100% exact without event reads.
/// - `Vpip` (`ActedPre && Vpip`): `pf_flags::VPIP` is a proven superset of VM `scratch.vpip`
///   (every canonical preflop Call/Bet/Raise sets `pf_flags::VPIP` unconditionally), and top-K
///   candidates are verified against `EventSuperchunkCursor` so legacy/corrupt hands without
///   preflop events never produce false positives.
/// - `Pfr` is intentionally routed through exact VM drilldown because non-raising preflop
///   `ActionKind::Raise` leaves `pf_flags::PFR` unset while VM sets `scratch.pfr = true`.
fn detect_fast_evidence_kind(
    reg: &StatRegistry,
    query: &QueryFilter,
    ev_stat: &str,
) -> Option<FastEvidenceKind> {
    if !query.stack_filters.is_empty() {
        return None;
    }
    let deps = reg.resolve_plain_dependencies(ev_stat).ok()?;
    if deps.len() != 1 {
        return None;
    }
    if matches!(reg.get(ev_stat), Some(StatDef::Expression(_)))
        && !is_identity_value_expr(ev_stat, reg)
    {
        return None;
    }
    let def = reg.get_plain(&deps[0])?;
    if def.scope != StatScope::Hand || def.filter.is_some() {
        return None;
    }
    match (&def.value_mode, &def.opp, &def.act) {
        (StatValueMode::Count | StatValueMode::Frequency, Pred::True, Pred::True) => {
            Some(FastEvidenceKind::AllHands)
        }
        (StatValueMode::Frequency, Pred::ActedPre, Pred::Vpip) => Some(FastEvidenceKind::Vpip),
        _ => None,
    }
}

#[inline]
fn prune_top_k_evidence(v: &mut Vec<(i64, u64, u8)>, max_ev: usize) {
    if v.len() > 1 {
        v.sort_unstable_by_key(|&(ts, uid, seat)| (Reverse(ts), Reverse(uid), seat));
        v.dedup_by_key(|&mut (_, uid, seat)| (uid, seat));
    }
    if v.len() > max_ev {
        v.truncate(max_ev);
    }
}

/// Confirm up to `max_ev` newest `Vpip` candidates per player in `seg` via sequential
/// `EventSuperchunkCursor` verification (handles legacy/corrupt hands with stale `pf_flags::VPIP`).
fn confirm_vpip_candidates_in_seg(
    seg: &SegmentReader,
    mut raw_by_player: HashMap<u64, Vec<(i64, u64, u32, u8)>>,
    max_ev: usize,
    is_cancelled: &(dyn Fn() -> bool + Sync),
) -> Result<HashMap<u64, Vec<(i64, u64, u8)>>> {
    let mut confirmed: HashMap<u64, Vec<(i64, u64, u8)>> =
        HashMap::with_capacity(raw_by_player.len());
    if raw_by_player.is_empty() {
        return Ok(confirmed);
    }
    // Sort and dedup each player's candidates newest-first; track cursor index per player.
    let mut cursors: Vec<(u64, usize, Vec<(i64, u64, u32, u8)>)> =
        Vec::with_capacity(raw_by_player.len());
    for (pid, mut cands) in raw_by_player.drain() {
        if cands.len() > 1 {
            cands.sort_unstable_by_key(|&(ts, uid, _, seat)| (Reverse(ts), Reverse(uid), seat));
            cands.dedup_by_key(|&mut (_, uid, _, seat)| (uid, seat));
        }
        cursors.push((pid, 0usize, cands));
    }

    let hands = seg.hands();
    let sidecar = AntifraudSidecarView::open(seg, false, false);
    let mut ev_cursor = crate::behavioral::EventSuperchunkCursor::new(seg);
    let mut batch: Vec<(u32, usize, i64, u64, u8)> = Vec::new();

    // Normally 1 round verifies all top-`max_ev` hits via zero-Zstd `decisions_hot.bin` (or
    // ascending `EventSuperchunkCursor` fallback); only loops if a corrupt/legacy hand fails
    // event verification and needs a backfill candidate.
    loop {
        batch.clear();
        for (c_idx, (pid, pos, cands)) in cursors.iter_mut().enumerate() {
            let have = confirmed.get(pid).map_or(0, Vec::len);
            let need = max_ev.saturating_sub(have);
            if need == 0 || *pos >= cands.len() {
                continue;
            }
            let end = (*pos + need).min(cands.len());
            for &(ts, uid, h_idx, seat) in &cands[*pos..end] {
                if let Some(ref sc) = sidecar {
                    if let Some(s_pos) = sc.find_seat(h_idx as usize, seat) {
                        let s_rec = sc.seats_hot()[s_pos];
                        if (s_rec.sidecar_flags & SEAT_FLAG_NEEDS_FULL_REPLAY) == 0 {
                            let d_start = s_rec.dec_start as usize;
                            let d_end = d_start.saturating_add(s_rec.dec_count as usize);
                            let decs = sc.decs_hot();
                            if d_end <= decs.len() {
                                let mut is_vpip = false;
                                for dec in &decs[d_start..d_end] {
                                    if dec.street_u8() != 0 {
                                        break;
                                    }
                                    match dec.action() {
                                        ActionKind::Call | ActionKind::Bet | ActionKind::Raise => {
                                            is_vpip = true;
                                            break;
                                        }
                                        ActionKind::Fold => break,
                                        _ => {}
                                    }
                                }
                                if is_vpip {
                                    confirmed.entry(*pid).or_default().push((ts, uid, seat));
                                }
                                continue;
                            }
                        }
                    }
                }
                batch.push((h_idx, c_idx, ts, uid, seat));
            }
            *pos = end;
        }
        if batch.is_empty() {
            let any_unfinished = cursors.iter().any(|(pid, pos, cands)| {
                let have = confirmed.get(pid).map_or(0, Vec::len);
                have < max_ev && *pos < cands.len()
            });
            if !any_unfinished {
                break;
            }
            continue;
        }
        batch.sort_unstable_by_key(|x| (x.0, x.4));
        let last_b_idx = batch
            .last()
            .map(|x| seg.event_block_for_hand_idx(x.0))
            .unwrap_or(0);
        let total = batch.len();
        for (i, &(h_idx, c_idx, ts, uid, seat)) in batch.iter().enumerate() {
            if (i & 0xFF) == 0 && is_cancelled() {
                return Err(AntiFraudError::Stats(pd_stats::StatsError::Cancelled));
            }
            let Some(hand) = hands.get(h_idx as usize) else {
                continue;
            };
            let remaining_after = total.saturating_sub(i + 1);
            let ev_slice =
                ev_cursor.read_for_hand(hand, h_idx, remaining_after, last_b_idx, is_cancelled)?;
            if verify_preflop_vpip_events(ev_slice, seat) {
                let pid = cursors[c_idx].0;
                confirmed.entry(pid).or_default().push((ts, uid, seat));
            }
        }
    }

    for v in confirmed.values_mut() {
        prune_top_k_evidence(v, max_ev);
    }
    Ok(confirmed)
}

/// Collect bounded evidence hand UIDs for ALL passed players simultaneously with 100% exact parity
/// with serial `query_stat_hands_cancellable(..., HandSet::Action, None, &DrilldownFilter::none(), max_ev, 0)`
/// + `collect_player_sample_uids_ephemeral` fallback.
fn collect_profile_evidence_batch<F: Fn() -> bool + Sync>(
    db: &Database,
    reg: &StatRegistry,
    query: &QueryFilter,
    evidence_stat_id: Option<&str>,
    need_ev_pids: &[u64],
    max_ev: usize,
    is_cancelled: &F,
) -> Result<HashMap<u64, Vec<u64>>> {
    if max_ev == 0 || need_ev_pids.is_empty() {
        return Ok(HashMap::new());
    }
    if is_cancelled() {
        return Err(AntiFraudError::Stats(pd_stats::StatsError::Cancelled));
    }

    let Some(ev_stat) = evidence_stat_id else {
        return crate::behavioral::collect_player_sample_uids_batch_ephemeral(
            db,
            need_ev_pids,
            max_ev,
            is_cancelled,
        );
    };

    // Non-identity / multi-dependency expressions always return empty from `query_stat_hands`.
    let is_empty_expr = match reg.resolve_plain_dependencies(ev_stat) {
        Ok(deps) => {
            matches!(reg.get(ev_stat), Some(StatDef::Expression(_)))
                && (deps.len() > 1 || !is_identity_value_expr(ev_stat, reg))
        }
        Err(_) => true,
    };
    if is_empty_expr {
        return crate::behavioral::collect_player_sample_uids_batch_ephemeral(
            db,
            need_ev_pids,
            max_ev,
            is_cancelled,
        );
    }

    let mut out: HashMap<u64, Vec<u64>> = HashMap::with_capacity(need_ev_pids.len());

    if let Some(fast_kind) = detect_fast_evidence_kind(reg, query, ev_stat) {
        // Single-pass newest-first wave parallel scan (zero-Zstd `decisions_hot.bin` mmap when
        // available; seamless `player_hands.zst` + `EventSuperchunkCursor` fallback otherwise!).
        let compiled = query.compile(&Subject::AllPlayers);
        let overlays = db.card_overlay_view();
        let has_overlays = db.has_overlays();
        let has_tombstones = db.has_tombstoned_uploads();
        let sidecar_query_ok = !(has_overlays && compiled.only_with_hole_cards);
        let req_pf = fast_kind.req_pf_flags();

        let mut seg_refs: Vec<&SegmentReader> = db
            .segments()
            .iter()
            .filter(|seg| {
                let hdr = seg.header();
                if has_tombstones && hdr.upload_id != 0 && db.is_upload_tombstoned(hdr.upload_id) {
                    return false;
                }
                compiled.segment_may_match(hdr)
            })
            .collect();
        // Match `drilldown.rs` exact newest-first ordering so top-K cutoffs are provably exact.
        seg_refs.sort_unstable_by_key(|s| {
            let h = s.header();
            (Reverse(h.max_timestamp_utc), Reverse(h.segment_id))
        });

        // `remaining`: player_id -> optional minimum timestamp cutoff (exact kth timestamp so far).
        let mut remaining: HashMap<u64, Option<i64>> = need_ev_pids
            .iter()
            .map(|&pid| (pid, None))
            .collect();
        let mut top_by_player: HashMap<u64, Vec<(i64, u64, u8)>> =
            HashMap::with_capacity(need_ev_pids.len());

        const WAVE_SEGS: usize = 12;
        let mut wave_start = 0usize;
        while wave_start < seg_refs.len() && !remaining.is_empty() {
            if is_cancelled() {
                return Err(AntiFraudError::Stats(pd_stats::StatsError::Cancelled));
            }
            let wave_end = (wave_start + WAVE_SEGS).min(seg_refs.len());
            let wave = &seg_refs[wave_start..wave_end];

            let small_members: Option<Vec<(u64, Option<i64>, Option<i64>)>> =
                if remaining.len() <= 32 {
                    let mut v: Vec<(u64, Option<i64>, Option<i64>)> =
                        remaining.keys().map(|&pid| (pid, None, None)).collect();
                    v.sort_unstable_by_key(|x| x.0);
                    Some(v)
                } else {
                    None
                };

            let wave_parts: Vec<HashMap<u64, Vec<(i64, u64, u8)>>> = antifraud_pool().install(|| {
                wave.par_iter()
                    .map(|seg| -> Result<HashMap<u64, Vec<(i64, u64, u8)>>> {
                        if is_cancelled() {
                            return Err(AntiFraudError::Stats(pd_stats::StatsError::Cancelled));
                        }
                        let mut local_all: HashMap<u64, Vec<(i64, u64, u8)>> = HashMap::new();
                        let mut local_vpip: HashMap<u64, Vec<(i64, u64, u32, u8)>> = HashMap::new();
                        let hands = seg.hands();
                        if hands.is_empty() {
                            return Ok(local_all);
                        }

                        // Zero-Zstd `decisions_hot.bin` fast-path (skips both `player_hands.zst` and `events.zst`!).
                        if sidecar_query_ok && small_members.is_none() {
                            if let Some(sc) = AntifraudSidecarView::open(seg, false, false)
                                .filter(|sc| !has_tombstones || !sc.has_mixed_uploads())
                            {
                                let seats = sc.seats_hot();
                                let fins = sc.seats_fin();
                                let decs = sc.decs_hot();
                                for (s_idx, seat) in seats.iter().enumerate() {
                                    if (s_idx & 4095) == 0 && is_cancelled() {
                                        return Err(AntiFraudError::Stats(
                                            pd_stats::StatsError::Cancelled,
                                        ));
                                    }
                                    if (seat.preflop_flags & req_pf) != req_pf {
                                        continue;
                                    }
                                    let Some(&cutoff_opt) = remaining.get(&seat.player_id) else {
                                        continue;
                                    };
                                    let Some(hand) = hands.get(seat.hand_local_idx as usize) else {
                                        continue;
                                    };
                                    if has_tombstones && db.is_upload_tombstoned(hand.upload_id) {
                                        continue;
                                    }
                                    if let Some(c_ts) = cutoff_opt {
                                        if hand.timestamp_utc < c_ts {
                                            continue;
                                        }
                                    }
                                    let rec =
                                        AntifraudSidecarView::make_player_rec(seat, &fins[s_idx], hand);
                                    if !fast_kind.matches_rec(hand, &rec)
                                        || !compiled.matches_hand(hand, &rec)
                                    {
                                        continue;
                                    }
                                    match fast_kind {
                                        FastEvidenceKind::AllHands => {
                                            let v = local_all.entry(seat.player_id).or_default();
                                            v.push((
                                                hand.timestamp_utc,
                                                hand.hand_uid,
                                                seat.seat_idx,
                                            ));
                                            if v.len() >= max_ev.saturating_mul(4).max(32) {
                                                prune_top_k_evidence(v, max_ev);
                                            }
                                        }
                                        FastEvidenceKind::Vpip => {
                                            if (seat.sidecar_flags & SEAT_FLAG_NEEDS_FULL_REPLAY)
                                                == 0
                                            {
                                                let d_start = seat.dec_start as usize;
                                                let d_end =
                                                    d_start.saturating_add(seat.dec_count as usize);
                                                if d_end <= decs.len() {
                                                    let mut is_vpip = false;
                                                    for dec in &decs[d_start..d_end] {
                                                        if dec.street_u8() != 0 {
                                                            break;
                                                        }
                                                        match dec.action() {
                                                            ActionKind::Call
                                                            | ActionKind::Bet
                                                            | ActionKind::Raise => {
                                                                is_vpip = true;
                                                                break;
                                                            }
                                                            ActionKind::Fold => break,
                                                            _ => {}
                                                        }
                                                    }
                                                    if is_vpip {
                                                        let v = local_all
                                                            .entry(seat.player_id)
                                                            .or_default();
                                                        v.push((
                                                            hand.timestamp_utc,
                                                            hand.hand_uid,
                                                            seat.seat_idx,
                                                        ));
                                                        if v.len()
                                                            >= max_ev.saturating_mul(4).max(32)
                                                        {
                                                            prune_top_k_evidence(v, max_ev);
                                                        }
                                                    }
                                                } else {
                                                    local_vpip
                                                        .entry(seat.player_id)
                                                        .or_default()
                                                        .push((
                                                            hand.timestamp_utc,
                                                            hand.hand_uid,
                                                            seat.hand_local_idx,
                                                            seat.seat_idx,
                                                        ));
                                                }
                                            } else {
                                                local_vpip
                                                    .entry(seat.player_id)
                                                    .or_default()
                                                    .push((
                                                        hand.timestamp_utc,
                                                        hand.hand_uid,
                                                        seat.hand_local_idx,
                                                        seat.seat_idx,
                                                    ));
                                            }
                                        }
                                    }
                                }
                                if !local_vpip.is_empty() {
                                    let fb = confirm_vpip_candidates_in_seg(
                                        seg,
                                        local_vpip,
                                        max_ev,
                                        is_cancelled,
                                    )?;
                                    for (pid, mut entries) in fb {
                                        local_all.entry(pid).or_default().append(&mut entries);
                                    }
                                }
                                for v in local_all.values_mut() {
                                    prune_top_k_evidence(v, max_ev);
                                }
                                return Ok(local_all);
                            }
                        }

                        let cancel_flag = AtomicBool::new(false);
                        let mut push_match = |mut rec: PlayerHandRec| {
                            let Some(&cutoff_opt) = remaining.get(&rec.player_id) else {
                                return;
                            };
                            if has_tombstones && db.is_upload_tombstoned(rec.upload_id) {
                                return;
                            }
                            let Some(hand) = hands.get(rec.hand_local_idx as usize) else {
                                return;
                            };
                            if has_tombstones && db.is_upload_tombstoned(hand.upload_id) {
                                return;
                            }
                            if let Some(c_ts) = cutoff_opt {
                                if hand.timestamp_utc < c_ts {
                                    return;
                                }
                            }
                            if !fast_kind.matches_rec(hand, &rec) {
                                return;
                            }
                            if has_overlays {
                                overlays.apply(&mut rec);
                            }
                            if !compiled.matches_hand(hand, &rec) {
                                return;
                            }
                            match fast_kind {
                                FastEvidenceKind::AllHands => {
                                    let v = local_all.entry(rec.player_id).or_default();
                                    v.push((hand.timestamp_utc, hand.hand_uid, rec.seat_idx));
                                    if v.len() >= max_ev.saturating_mul(4).max(32) {
                                        prune_top_k_evidence(v, max_ev);
                                    }
                                }
                                FastEvidenceKind::Vpip => {
                                    local_vpip.entry(rec.player_id).or_default().push((
                                        hand.timestamp_utc,
                                        hand.hand_uid,
                                        rec.hand_local_idx,
                                        rec.seat_idx,
                                    ));
                                }
                            }
                        };

                        if let Some(ref members) = small_members {
                            let recs = crate::behavioral::read_multi_player_hands_polled(
                                seg,
                                members,
                                req_pf,
                                is_cancelled,
                                |rec, _, _| {
                                    if has_tombstones && db.is_upload_tombstoned(rec.upload_id) {
                                        return false;
                                    }
                                    let Some(hand) = hands.get(rec.hand_local_idx as usize) else {
                                        return false;
                                    };
                                    !(has_tombstones && db.is_upload_tombstoned(hand.upload_id))
                                        && fast_kind.matches_rec(hand, rec)
                                },
                            )?;
                            for rec in recs {
                                push_match(rec);
                            }
                        } else {
                            let mut cancelled = false;
                            let mut ph_blk_buf: Vec<PlayerHandRec> = Vec::new();
                            let mut ph_comp_buf: Vec<u8> = Vec::new();
                            let bulk_res = seg.for_each_player_block_bulk_cancellable(
                                Some(&cancel_flag),
                                &mut ph_blk_buf,
                                &mut ph_comp_buf,
                                |blk| {
                                    if cancelled {
                                        return;
                                    }
                                    if is_cancelled() {
                                        cancel_flag.store(true, Ordering::Relaxed);
                                        cancelled = true;
                                        return;
                                    }
                                    for rec in blk {
                                        if (rec.preflop_flags & req_pf) != req_pf {
                                            continue;
                                        }
                                        if !remaining.contains_key(&rec.player_id) {
                                            continue;
                                        }
                                        push_match(*rec);
                                    }
                                },
                            );
                            if cancelled
                                || matches!(bulk_res, Err(pd_storage::StorageError::Cancelled))
                            {
                                return Err(AntiFraudError::Stats(
                                    pd_stats::StatsError::Cancelled,
                                ));
                            }
                            bulk_res?;
                        }

                        match fast_kind {
                            FastEvidenceKind::AllHands => {
                                for v in local_all.values_mut() {
                                    prune_top_k_evidence(v, max_ev);
                                }
                                Ok(local_all)
                            }
                            FastEvidenceKind::Vpip => {
                                confirm_vpip_candidates_in_seg(seg, local_vpip, max_ev, is_cancelled)
                            }
                        }
                    })
                    .collect::<Result<Vec<_>>>()
            })?;

            for part in wave_parts {
                for (pid, mut entries) in part {
                    let dst = top_by_player.entry(pid).or_default();
                    dst.append(&mut entries);
                }
            }

            let next_wave_max_ts = seg_refs
                .get(wave_end)
                .map(|s| s.header().max_timestamp_utc);

            // Consolidate top-K per touched player and drop players provably finished before next wave.
            let mut finished_pids: Vec<u64> = Vec::new();
            for (&pid, cutoff_slot) in remaining.iter_mut() {
                if let Some(dst) = top_by_player.get_mut(&pid) {
                    prune_top_k_evidence(dst, max_ev);
                    if dst.len() >= max_ev {
                        let kth_ts = dst[max_ev - 1].0;
                        *cutoff_slot = Some(cutoff_slot.map_or(kth_ts, |cur| cur.max(kth_ts)));
                        if let Some(next_ts) = next_wave_max_ts {
                            if kth_ts > next_ts {
                                finished_pids.push(pid);
                            }
                        }
                    }
                }
            }
            for pid in finished_pids {
                remaining.remove(&pid);
            }

            wave_start = wave_end;
        }

        for (pid, mut entries) in top_by_player {
            prune_top_k_evidence(&mut entries, max_ev);
            if !entries.is_empty() {
                out.insert(pid, entries.into_iter().map(|(_, uid, _)| uid).collect());
            }
        }
    } else {
        // General plain stat: parallelize across passed players on `antifraud_pool()`.
        let per_player: Vec<(u64, Vec<u64>)> = antifraud_pool().install(|| {
            need_ev_pids
                .par_iter()
                .map(|&pid| -> Result<(u64, Vec<u64>)> {
                    if is_cancelled() {
                        return Err(AntiFraudError::Stats(pd_stats::StatsError::Cancelled));
                    }
                    match pd_stats::query_stat_hands_cancellable(
                        db,
                        reg,
                        &Subject::player(pid),
                        query,
                        ev_stat,
                        HandSet::Action,
                        None,
                        &DrilldownFilter::none(),
                        max_ev,
                        0,
                        is_cancelled,
                    ) {
                        Ok(dd) => Ok((pid, dd.hands.into_iter().map(|e| e.hand_uid).collect())),
                        Err(pd_stats::StatsError::Cancelled) => {
                            Err(AntiFraudError::Stats(pd_stats::StatsError::Cancelled))
                        }
                        Err(_) => Ok((pid, Vec::new())),
                    }
                })
                .collect::<Result<Vec<_>>>()
        })?;
        for (pid, uids) in per_player {
            if !uids.is_empty() {
                out.insert(pid, uids);
            }
        }
    }

    // Batched fallback for any passed players whose evidence stat returned 0 hands.
    let missing_pids: Vec<u64> = need_ev_pids
        .iter()
        .copied()
        .filter(|pid| out.get(pid).is_none_or(Vec::is_empty))
        .collect();
    if !missing_pids.is_empty() {
        let fallback = crate::behavioral::collect_player_sample_uids_batch_ephemeral(
            db,
            &missing_pids,
            max_ev,
            is_cancelled,
        )?;
        for (pid, uids) in fallback {
            if !uids.is_empty() {
                out.insert(pid, uids);
            }
        }
    }

    Ok(out)
}

/// Evaluate all 94 `portrait-cubes` HUD axes for a single player (honest raw `actions/opps/pct`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PlayerPortrait {
    pub player_id: u64,
    pub player_name: String,
    pub room: String,
    pub hands: u64,
    pub groups: Vec<PortraitGroup>,
    pub axes: Vec<PortraitAxisValue>,
    pub human_mark: Option<String>,
    pub human_note: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PortraitAxisValue {
    pub stat_key: String,
    pub actions: u64,
    pub opps: u64,
    /// `None` when `opps == 0` -> UI displays `"--"`.
    pub pct: Option<f64>,
    pub ev_from_node_bb: Option<f64>,
}

pub fn evaluate_player_portrait(
    db: &Database,
    player_id: u64,
    query: &QueryFilter,
) -> Result<PlayerPortrait> {
    evaluate_player_portrait_cancellable(db, player_id, query, &|| false)
}

pub fn evaluate_player_portrait_cancellable<F: Fn() -> bool + Sync>(
    db: &Database,
    player_id: u64,
    query: &QueryFilter,
    is_cancelled: &F,
) -> Result<PlayerPortrait> {
    let pack = portrait_cubes_pack();
    evaluate_player_portrait_with_pack_cancellable(db, player_id, query, &pack, is_cancelled)
}

pub fn evaluate_player_portrait_with_pack_cancellable<F: Fn() -> bool + Sync>(
    db: &Database,
    player_id: u64,
    query: &QueryFilter,
    pack: &PortraitCubesPack,
    is_cancelled: &F,
) -> Result<PlayerPortrait> {
    if is_cancelled() {
        return Err(AntiFraudError::Stats(pd_stats::StatsError::Cancelled));
    }
    let info = db
        .get_player(player_id)?
        .ok_or_else(|| AntiFraudError::PlayerNotFound(format!("player_id={player_id}")))?;
    let mut key_refs: Vec<&str> = Vec::with_capacity(pack.stat_keys.len() + 1);
    key_refs.push("HANDS");
    key_refs.extend(pack.stat_keys.iter().map(String::as_str));
    let results = StatEngine::compute_cancellable(
        db,
        &pack.registry,
        &Subject::player(player_id),
        query,
        &key_refs,
        is_cancelled,
    )?;
    let hands = results.get("HANDS").map(|r| r.actions).unwrap_or(0);
    let room = Room::from_u8(info.room_id);
    let mark = db.get_player_mark(room, &info.name)?;

    let axes = pack
        .stat_keys
        .iter()
        .map(|k| match results.get(k) {
            Some(r) => PortraitAxisValue {
                stat_key: k.clone(),
                actions: r.actions,
                opps: r.opps,
                pct: r.pct,
                ev_from_node_bb: if r.actions > 0 {
                    Some(r.ev_from_node_bb_total / (r.actions as f64))
                } else {
                    None
                },
            },
            None => PortraitAxisValue {
                stat_key: k.clone(),
                actions: 0,
                opps: 0,
                pct: None,
                ev_from_node_bb: None,
            },
        })
        .collect();

    Ok(PlayerPortrait {
        player_id,
        player_name: info.name,
        room: room.as_str().to_string(),
        hands,
        groups: pack.groups.clone(),
        axes,
        human_mark: mark.as_ref().map(|m| m.mark.clone()),
        human_note: mark.map(|m| m.note).filter(|n| !n.is_empty()),
    })
}

#[cfg(test)]
mod ws4_parity_tests {
    use super::*;
    use pd_model::{
        canonicalize_and_verify, ActionKind, BoardSet, Currency, GameFormat, GameType, HoleCards,
        RawEvent, RawParsedHand, RawSeat, UNIT_SCALE,
    };

    fn mk_hand(hid: &str, ts: i64, p1: &str, p2: &str, p1_raise: bool) -> pd_model::CanonicalHand {
        let bb = 100 * UNIT_SCALE;
        let seats = vec![
            RawSeat {
                seat_no: 1,
                player_name: p1.to_string(),
                starting_stack: 100 * bb,
                bounty: 0,
                is_hero: true,
                is_sitting_out: false,
                hole_cards: HoleCards::parse_tokens("As Ks"),
                showed_hand: false,
                mucked_hand: false,
            },
            RawSeat {
                seat_no: 2,
                player_name: p2.to_string(),
                starting_stack: 100 * bb,
                bounty: 0,
                is_hero: false,
                is_sitting_out: false,
                hole_cards: HoleCards::EMPTY,
                showed_hand: false,
                mucked_hand: false,
            },
        ];
        let mut events = vec![
            RawEvent::simple(1, Street::Preflop, ActionKind::PostSb, bb / 2),
            RawEvent::simple(2, Street::Preflop, ActionKind::PostBb, bb),
        ];
        if p1_raise {
            events.push(RawEvent {
                actor_seat: 1,
                street: Street::Preflop,
                action: ActionKind::Raise,
                amount: 3 * bb,
                is_raise_to: true,
                is_allin_marked: false,
                board_idx: 0,
                time_ms: 0,
                synthesized: false,
            });
            events.push(RawEvent::simple(2, Street::Preflop, ActionKind::Fold, 0));
            events.push(RawEvent::simple(1, Street::Preflop, ActionKind::UncalledReturn, 2 * bb));
            events.push(RawEvent::simple(1, Street::Showdown, ActionKind::Collect, 2 * bb));
        } else {
            events.push(RawEvent::simple(1, Street::Preflop, ActionKind::Fold, 0));
            events.push(RawEvent::simple(2, Street::Preflop, ActionKind::UncalledReturn, bb / 2));
            events.push(RawEvent::simple(2, Street::Showdown, ActionKind::Collect, bb));
        }
        let raw = RawParsedHand {
            room: Room::PokerStars,
            room_hand_id: hid.to_string(),
            tournament_id: None,
            table_name: "L1".to_string(),
            game_type: GameType::Nlh,
            format: GameFormat::Cash,
            currency: Currency::Usd,
            table_max: 2,
            button_seat: 1,
            timestamp_utc: ts,
            sb_units: bb / 2,
            bb_units: bb,
            ante_units: 0,
            straddle_units: 0,
            buyin_cents: 0,
            bounty_pool_cents: 0,
            buyin_currency: Currency::Usd,
            buyin_known: false,
            tournament_level: 0,
            rake_units: 0,
            splash_fee_units: 0,
            splash_dropped_units: 0,
            jackpot_units: 0,
            cashout_fee_units: 0,
            total_pot_reported: None,
            is_rit: false,
            is_two_boards: false,
            is_bomb_pot: false,
            fixed_short_bb: false,
            seats,
            events,
            boards: BoardSet::EMPTY,
            raw_text: format!("Hand #{hid}"),
        };
        canonicalize_and_verify(raw, 1, 1).unwrap()
    }

    #[test]
    fn ws4_run_profile_batched_evidence_matches_serial_drilldown_exact() {
        let dir = std::env::temp_dir().join(format!(
            "pd_af_ws4_layers_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let mut db = Database::open_or_create(&dir).unwrap();

        // Ingest 3 segments with overlapping & tied timestamps across 4 players
        for seg_idx in 0..3i64 {
            let mut batch = Vec::new();
            for i in 0..12i64 {
                let p1 = if i % 2 == 0 { "Alice" } else { "Bob" };
                let p2 = if i % 3 == 0 { "Carol" } else { "Dave" };
                // Intentionally introduce timestamp ties & slight segment overlap
                let ts = 1_750_000_000 + seg_idx * 500 + (i / 2) * 100;
                batch.push(mk_hand(
                    &format!("l_{seg_idx}_{i}"),
                    ts,
                    p1,
                    p2,
                    i % 3 != 0,
                ));
            }
            db.ingest_hands(&format!("s{seg_idx}.txt"), batch, vec![]).unwrap();
        }

        let reg = antifraud_registry();
        let prof = builtin_profiles().into_iter().next().unwrap(); // pd-core-screen (ev_stat = "VPIP")
        let opts = RunProfileOptions {
            min_hands: Some(1),
            max_evidence_hands: 5,
            ..Default::default()
        };
        let rep = run_profile(&db, &prof, Some(&reg), &opts).unwrap();
        assert!(!rep.rows.is_empty());

        for row in &rep.rows {
            if !(row.passed_all_layers || row.reduce) {
                assert!(row.evidence_hand_uids.is_empty());
                continue;
            }
            let mut expected: Vec<u64> = pd_stats::query_stat_hands(
                &db,
                &reg,
                &Subject::player(row.player_id),
                &opts.query,
                "VPIP",
                HandSet::Action,
                None,
                &DrilldownFilter::none(),
                opts.max_evidence_hands,
                0,
            )
            .map(|dd| dd.hands.into_iter().map(|e| e.hand_uid).collect())
            .unwrap_or_default();
            if expected.is_empty() {
                expected = crate::behavioral::collect_player_sample_uids_ephemeral(
                    &db,
                    row.player_id,
                    opts.max_evidence_hands,
                );
            }
            assert_eq!(
                row.evidence_hand_uids, expected,
                "evidence mismatch for player {}",
                row.player_name
            );
        }

        // Also verify PFR fast-path directly against serial query_stat_hands
        let all_pids: Vec<u64> = rep.rows.iter().map(|r| r.player_id).collect();
        let pfr_batch = collect_profile_evidence_batch(
            &db,
            &reg,
            &opts.query,
            Some("PFR"),
            &all_pids,
            5,
            &|| false,
        )
        .unwrap();
        for &pid in &all_pids {
            let mut exp: Vec<u64> = pd_stats::query_stat_hands(
                &db,
                &reg,
                &Subject::player(pid),
                &opts.query,
                "PFR",
                HandSet::Action,
                None,
                &DrilldownFilter::none(),
                5,
                0,
            )
            .map(|dd| dd.hands.into_iter().map(|e| e.hand_uid).collect())
            .unwrap_or_default();
            if exp.is_empty() {
                exp = crate::behavioral::collect_player_sample_uids_ephemeral(&db, pid, 5);
            }
            assert_eq!(pfr_batch.get(&pid).cloned().unwrap_or_default(), exp);
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn ws4_bughunt_pfr_non_raising_raise_and_stack_filter_parity() {
        let dir = std::env::temp_dir().join(format!(
            "pd_af_ws4_layers_bh_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let mut db = Database::open_or_create(&dir).unwrap();

        let bb = 100 * UNIT_SCALE;
        // Construct a hand with a non-raising preflop `ActionKind::Raise` (short-stack raise <= current_bet)
        // where `canonicalize_and_verify` leaves `pf_flags::PFR` unset while VM sets `scratch.pfr = true`.
        let seats = vec![
            RawSeat {
                seat_no: 1,
                player_name: "ShortRaiser".to_string(),
                starting_stack: 2 * bb,
                bounty: 0,
                is_hero: true,
                is_sitting_out: false,
                hole_cards: HoleCards::parse_tokens("As Ks"),
                showed_hand: false,
                mucked_hand: false,
            },
            RawSeat {
                seat_no: 2,
                player_name: "BigOpener".to_string(),
                starting_stack: 100 * bb,
                bounty: 0,
                is_hero: false,
                is_sitting_out: false,
                hole_cards: HoleCards::EMPTY,
                showed_hand: false,
                mucked_hand: false,
            },
            RawSeat {
                seat_no: 3,
                player_name: "Third".to_string(),
                starting_stack: 100 * bb,
                bounty: 0,
                is_hero: false,
                is_sitting_out: false,
                hole_cards: HoleCards::EMPTY,
                showed_hand: false,
                mucked_hand: false,
            },
        ];
        let events = vec![
            RawEvent::simple(2, Street::Preflop, ActionKind::PostSb, bb / 2),
            RawEvent::simple(3, Street::Preflop, ActionKind::PostBb, bb),
            RawEvent {
                actor_seat: 1,
                street: Street::Preflop,
                action: ActionKind::Raise,
                amount: 2 * bb,
                is_raise_to: true,
                is_allin_marked: false,
                board_idx: 0,
                time_ms: 0,
                synthesized: false,
            },
            RawEvent {
                actor_seat: 2,
                street: Street::Preflop,
                action: ActionKind::Raise,
                amount: 5 * bb,
                is_raise_to: true,
                is_allin_marked: false,
                board_idx: 0,
                time_ms: 0,
                synthesized: false,
            },
            // Seat 3 emits ActionKind::Raise with amount <= current_bet (non-raising Raise: pf_flags::PFR unset!)
            RawEvent {
                actor_seat: 3,
                street: Street::Preflop,
                action: ActionKind::Raise,
                amount: 3 * bb,
                is_raise_to: true,
                is_allin_marked: false,
                board_idx: 0,
                time_ms: 0,
                synthesized: false,
            },
            RawEvent::simple(2, Street::Showdown, ActionKind::Collect, 10 * bb),
        ];
        let raw = RawParsedHand {
            room: Room::PokerStars,
            room_hand_id: "nr_raise_1".to_string(),
            tournament_id: None,
            table_name: "NR1".to_string(),
            game_type: GameType::Nlh,
            format: GameFormat::Cash,
            currency: Currency::Usd,
            table_max: 6,
            button_seat: 1,
            timestamp_utc: 1_750_000_500,
            sb_units: bb / 2,
            bb_units: bb,
            ante_units: 0,
            straddle_units: 0,
            buyin_cents: 0,
            bounty_pool_cents: 0,
            buyin_currency: Currency::Usd,
            buyin_known: false,
            tournament_level: 0,
            rake_units: 0,
            splash_fee_units: 0,
            splash_dropped_units: 0,
            jackpot_units: 0,
            cashout_fee_units: 0,
            total_pot_reported: None,
            is_rit: false,
            is_two_boards: false,
            is_bomb_pot: false,
            fixed_short_bb: false,
            seats,
            events,
            boards: BoardSet::EMPTY,
            raw_text: "Hand #nr_raise_1".to_string(),
        };
        let hand = canonicalize_and_verify(raw, 1, 1).unwrap();
        db.ingest_hands("nr.txt", vec![hand], vec![]).unwrap();

        let reg = antifraud_registry();
        let pid3 = db.resolve_player_id(Room::PokerStars, "Third").unwrap().unwrap();
        let pid1 = db
            .resolve_player_id(Room::PokerStars, "ShortRaiser")
            .unwrap()
            .unwrap();
        let pids = [pid1, pid3];

        // 1. PFR must route through exact VM and match query_stat_hands on non-raising preflop Raise.
        let q_empty = QueryFilter::new();
        assert!(detect_fast_evidence_kind(&reg, &q_empty, "PFR").is_none());
        let pfr_got = collect_profile_evidence_batch(
            &db,
            &reg,
            &q_empty,
            Some("PFR"),
            &pids,
            5,
            &|| false,
        )
        .unwrap();
        for &pid in &pids {
            let exp: Vec<u64> = pd_stats::query_stat_hands(
                &db,
                &reg,
                &Subject::player(pid),
                &q_empty,
                "PFR",
                HandSet::Action,
                None,
                &DrilldownFilter::none(),
                5,
                0,
            )
            .unwrap()
            .hands
            .into_iter()
            .map(|e| e.hand_uid)
            .collect();
            assert_eq!(pfr_got.get(&pid).cloned().unwrap_or_default(), exp);
        }

        // 2. VPIP must also match query_stat_hands with 0 diff (and verify_preflop_vpip_events works).
        let vpip_got = collect_profile_evidence_batch(
            &db,
            &reg,
            &q_empty,
            Some("VPIP"),
            &pids,
            5,
            &|| false,
        )
        .unwrap();
        for &pid in &pids {
            let exp: Vec<u64> = pd_stats::query_stat_hands(
                &db,
                &reg,
                &Subject::player(pid),
                &q_empty,
                "VPIP",
                HandSet::Action,
                None,
                &DrilldownFilter::none(),
                5,
                0,
            )
            .unwrap()
            .hands
            .into_iter()
            .map(|e| e.hand_uid)
            .collect();
            assert_eq!(vpip_got.get(&pid).cloned().unwrap_or_default(), exp);
        }

        // 3. Verify zero-Zstd `decisions_hot.bin` evidence path matches Cold 100% bit-for-bit
        //    (both `small_members` <= 32 and bulk > 32 passed-player paths!).
        let vpip_cold_all = collect_profile_evidence_batch(
            &db,
            &reg,
            &q_empty,
            Some("VPIP"),
            &pids,
            5,
            &|| false,
        )
        .unwrap();
        let hands_cold_all = collect_profile_evidence_batch(
            &db,
            &reg,
            &q_empty,
            Some("HANDS"),
            &pids,
            5,
            &|| false,
        )
        .unwrap();
        pd_stats::ensure_decisions_sidecars(&db).unwrap();
        let vpip_hot_all = collect_profile_evidence_batch(
            &db,
            &reg,
            &q_empty,
            Some("VPIP"),
            &pids,
            5,
            &|| false,
        )
        .unwrap();
        let hands_hot_all = collect_profile_evidence_batch(
            &db,
            &reg,
            &q_empty,
            Some("HANDS"),
            &pids,
            5,
            &|| false,
        )
        .unwrap();
        assert_eq!(vpip_hot_all, vpip_cold_all);
        assert_eq!(hands_hot_all, hands_cold_all);
        // Also exercise the bulk `small_members.is_none()` (`> 32` passed players) zero-Zstd path!
        let mut bulk_pids: Vec<u64> = pids.to_vec();
        bulk_pids.extend(990_000u64..990_040u64);
        let vpip_hot_bulk = collect_profile_evidence_batch(
            &db,
            &reg,
            &q_empty,
            Some("VPIP"),
            &bulk_pids,
            5,
            &|| false,
        )
        .unwrap();
        let hands_hot_bulk = collect_profile_evidence_batch(
            &db,
            &reg,
            &q_empty,
            Some("HANDS"),
            &bulk_pids,
            5,
            &|| false,
        )
        .unwrap();
        assert_eq!(vpip_hot_bulk, vpip_cold_all);
        assert_eq!(hands_hot_bulk, hands_cold_all);

        // 4. Any stack_filter (even StartingOwnStack) must disable zero-event fast-path so bb_units==0 semantics stay 100% exact.
        let mut q_stack = QueryFilter::new();
        q_stack.stack_filters.push(pd_stats::StackFilter {
            basis: pd_stats::StackBasis::StartingOwnStack,
            min_bb: Some(10.0),
            max_bb: Some(200.0),
            max_exclusive: false,
        });
        assert!(detect_fast_evidence_kind(&reg, &q_stack, "VPIP").is_none());
        assert!(detect_fast_evidence_kind(&reg, &q_stack, "HANDS").is_none());

        let _ = std::fs::remove_dir_all(&dir);
    }
}
