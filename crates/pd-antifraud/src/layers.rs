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

use crate::error::{AntiFraudError, Result};
use crate::stats_math::HonestSummary;
use pd_model::{Room, Street};
use pd_stats::{
    default_registry, portrait_cubes_pack, ActionMask, CmpOp, DrilldownFilter, ExpressionStatDef,
    HandSet, NumericField, PlainStatDef, PortraitCubesPack, PortraitGroup, Pred, QueryFilter,
    StatEngine, StatRegistry, StatResult, StatScope, Subject,
};
use pd_storage::Database;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::Path;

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
    /// Filtered hands matching the active run `query` (or total DB hands when unfiltered).
    pub hands: u64,
    /// Total hands for this player in the full DB (always kept distinct from `hands`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total_db_hands: Option<u64>,
    /// Unrounded axis values (`None` -> `"--"` / `NO_DATA`, never `0`).
    pub values: BTreeMap<String, Option<f64>>,
    pub reduce: bool,
    pub prove: bool,
    pub veto: Vec<String>,
    pub passed_all_layers: bool,
    pub why: String,
    /// Sample hand UIDs backing the player's evaluated profile axes for human audit.
    pub evidence_hand_uids: Vec<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub evidence_stat: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub evidence_hand_set: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub evidence_note: Option<String>,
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

fn validate_value_spec(key: &str, spec: &ValueSpec, errs: &mut Vec<String>) {
    match spec {
        ValueSpec::StatKeyShorthand(k) => {
            if k.trim().is_empty() {
                errs.push(format!("values['{key}']: empty statKey"));
            }
        }
        ValueSpec::Detailed(o) => {
            let modes = u8::from(o.stat_key.is_some())
                + u8::from(o.sub.is_some())
                + u8::from(o.share.is_some());
            if modes != 1 {
                errs.push(format!(
                    "values['{key}']: must specify exactly one of statKey, sub, or share"
                ));
            }
            if let Some(k) = &o.stat_key {
                if k.trim().is_empty() {
                    errs.push(format!("values['{key}']: empty statKey"));
                }
            }
            if let Some(sub) = &o.sub {
                if sub.len() != 2 || sub.iter().any(|s| s.trim().is_empty()) {
                    errs.push(format!(
                        "values['{key}'].sub: must contain exactly 2 non-empty stat keys"
                    ));
                }
            }
            if let Some(sh) = &o.share {
                if sh.bins.is_empty() {
                    errs.push(format!("values['{key}'].share.bins: must not be empty"));
                }
                let mut seen_bins = HashSet::with_capacity(sh.bins.len());
                for b in &sh.bins {
                    let norm = b.trim().to_ascii_lowercase();
                    if norm.is_empty() {
                        errs.push(format!(
                            "values['{key}'].share.bins: bin stat key must not be empty"
                        ));
                    } else if !seen_bins.insert(norm) {
                        errs.push(format!(
                            "values['{key}'].share.bins: duplicate bin stat key '{b}'"
                        ));
                    }
                }
                match (&sh.index, &sh.indices) {
                    (Some(_), Some(_)) => {
                        errs.push(format!(
                            "values['{key}'].share: specify either `index` or `indices`, not both"
                        ));
                    }
                    (None, None) => {
                        errs.push(format!(
                            "values['{key}'].share: must specify `index` or non-empty `indices`"
                        ));
                    }
                    (Some(i), None) => {
                        if *i >= sh.bins.len() {
                            errs.push(format!(
                                "values['{key}'].share.index: {i} out of bounds for {} bins",
                                sh.bins.len()
                            ));
                        }
                    }
                    (None, Some(list)) => {
                        if list.is_empty() {
                            errs.push(format!(
                                "values['{key}'].share.indices: must not be empty"
                            ));
                        }
                        let mut seen_idxs = HashSet::with_capacity(list.len());
                        for &i in list {
                            if i >= sh.bins.len() {
                                errs.push(format!(
                                    "values['{key}'].share.indices: {i} out of bounds for {} bins",
                                    sh.bins.len()
                                ));
                            } else if !seen_idxs.insert(i) {
                                errs.push(format!(
                                    "values['{key}'].share.indices: duplicate index {i}"
                                ));
                            }
                        }
                    }
                }
            }
        }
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
    for (vk, spec) in &profile.values {
        validate_value_spec(vk, spec, &mut errs);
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

/// Compile and verify that every stat referenced by `profile` exists in `reg`.
pub fn validate_profile_against_registry(
    profile: &AntiFraudProfile,
    reg: &StatRegistry,
) -> Result<CompiledProfile> {
    let compiled = compile_profile(profile)?;
    let missing: Vec<&str> = compiled
        .required_stat_keys
        .iter()
        .filter(|sk| reg.get(sk).is_none())
        .map(String::as_str)
        .collect();
    if !missing.is_empty() {
        return Err(AntiFraudError::InvalidProfile(format!(
            "unknown or unregistered stat key(s): {}",
            missing.join(", ")
        )));
    }
    Ok(compiled)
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
        if r.missing_dep {
            return None;
        }
        r.pct.or(r.value).filter(|v| v.is_finite())
    };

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
                let mut counts = Vec::with_capacity(sh.bins.len());
                for b in &sh.bins {
                    let r = stats.get(b)?;
                    if r.missing_dep {
                        return None;
                    }
                    counts.push(r.actions);
                }
                let total: u64 = counts.iter().sum();
                if total == 0 {
                    return None;
                }
                let idxs: Vec<usize> = match (&sh.index, &sh.indices) {
                    (Some(_), Some(_)) => return None,
                    (Some(i), None) => vec![*i],
                    (None, Some(list)) if !list.is_empty() => list.clone(),
                    _ => return None,
                };
                let mut seen_idxs = HashSet::with_capacity(idxs.len());
                let mut num: u64 = 0;
                for i in idxs {
                    if !seen_idxs.insert(i) {
                        return None;
                    }
                    num = num.saturating_add(*counts.get(i)?);
                }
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
    let default_reg = antifraud_registry();
    let reg = registry_override.unwrap_or(&default_reg);
    let compiled = validate_profile_against_registry(profile, reg)?;

    let min_hands = opts.min_hands.unwrap_or(compiled.min_hands);
    let mut stat_ids: Vec<&str> = compiled
        .required_stat_keys
        .iter()
        .map(String::as_str)
        .collect();
    if reg.get("HANDS").is_some() && !stat_ids.iter().any(|s| s.eq_ignore_ascii_case("HANDS")) {
        stat_ids.push("HANDS");
    }

    // Validate SQLite player/room table before enumerating candidates.
    db.warm_player_rooms_lookup()?;

    // Load all human marks once
    let marks_list = db.list_player_marks(opts.room_filter)?;
    let mut marks_map: HashMap<(u8, String), (String, String)> =
        HashMap::with_capacity(marks_list.len());
    for m in marks_list {
        marks_map.insert((m.room_id, m.player_name.to_lowercase()), (m.mark, m.note));
    }

    // Gather candidate players (total DB hands acts strictly as an upper bound pre-filter for `min_hands`)
    let all_players = crate::list_all_players_paginated(db, opts.room_filter)?;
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
        let db_hands = db.player_hand_count(p.player_id);
        if db_hands >= min_hands {
            candidates.push((p, db_hands));
        }
    }

    // Pick a representative evidence stat (first prove/reduce plain stat, else first required stat)
    let evidence_stat_id: Option<&str> = compiled
        .axes
        .iter()
        .filter(|a| a.role == "prove" || a.role == "reduce")
        .flat_map(|a| a.stat_keys.iter())
        .find(|sk| reg.get(sk).is_some())
        .map(String::as_str)
        .or_else(|| compiled.required_stat_keys.first().map(String::as_str));

    let query = &opts.query;
    let is_unfiltered = query.is_unfiltered_for_summary();
    let max_ev = opts.max_evidence_hands;
    let cand_id_set: HashSet<u64> = candidates.iter().map(|(p, _)| p.player_id).collect();
    let batch_stats = if stat_ids.is_empty() || candidates.is_empty() {
        let tombstoned = db.tombstoned_uploads();
        let has_tombstones = !tombstoned.is_empty();
        for seg in db.segments() {
            if is_cancelled() {
                return Err(AntiFraudError::Stats(pd_stats::StatsError::Cancelled));
            }
            let hdr = seg.header();
            if has_tombstones && hdr.upload_id != 0 && tombstoned.contains(&hdr.upload_id) {
                continue;
            }
            if query.segment_may_match(hdr, &Subject::AllPlayers) {
                db.validate_segment_csr_rooms(seg)?;
            }
        }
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

    let mut rows: Vec<PlayerLayerVerdict> = Vec::with_capacity(candidates.len());
    for (p, db_hands) in candidates {
        if is_cancelled() {
            return Err(AntiFraudError::Stats(pd_stats::StatsError::Cancelled));
        }
        let stats = batch_stats.get(&p.player_id).unwrap_or(&empty_stats);
        let filtered_hands = if is_unfiltered {
            db_hands
        } else {
            stats.get("HANDS").map(|r| r.actions).unwrap_or(0)
        };
        if filtered_hands < min_hands
            || (!is_unfiltered && filtered_hands == 0 && opts.player_ids.is_none())
        {
            continue;
        }
        let values = extract_profile_values(&compiled, stats);
        let verdict = evaluate_layers(&values, &compiled.layers);

        // Collect strictly query-matched Action evidence hands (never leak unfiltered DB hands!)
        let mut evidence_hand_uids = Vec::new();
        let mut evidence_stat_used = None;
        let mut evidence_hand_set = None;
        let mut evidence_note = None;
        if max_ev > 0 && (verdict.passed_all_layers || verdict.reduce) {
            if let Some(ev_stat) = evidence_stat_id {
                evidence_stat_used = Some(ev_stat.to_string());
                evidence_hand_set = Some("action".to_string());
                match pd_stats::query_stat_hands_cancellable(
                    db,
                    reg,
                    &Subject::player(p.player_id),
                    query,
                    ev_stat,
                    HandSet::Action,
                    None,
                    &DrilldownFilter::none(),
                    max_ev,
                    0,
                    is_cancelled,
                ) {
                    Ok(dd) => {
                        evidence_hand_uids = dd.hands.into_iter().map(|e| e.hand_uid).collect();
                        if evidence_hand_uids.is_empty() {
                            evidence_note = Some(format!(
                                "No matching Action hands for '{ev_stat}' in active filter (sample={filtered_hands})"
                            ));
                        }
                    }
                    Err(pd_stats::StatsError::Cancelled) => {
                        return Err(AntiFraudError::Stats(pd_stats::StatsError::Cancelled));
                    }
                    Err(e @ pd_stats::StatsError::Storage(_)) => {
                        return Err(AntiFraudError::Stats(e));
                    }
                    Err(_) => {
                        evidence_note = Some(format!(
                            "No matching Action hands for '{ev_stat}' in active filter"
                        ));
                    }
                }
            }
            if is_cancelled() {
                return Err(AntiFraudError::Stats(pd_stats::StatsError::Cancelled));
            }
        }

        let mark_entry = marks_map.get(&(p.room_id, p.name.to_lowercase()));
        rows.push(PlayerLayerVerdict {
            player_id: p.player_id,
            player_name: p.name,
            room: Room::from_u8(p.room_id).as_str().to_string(),
            hands: filtered_hands,
            total_db_hands: Some(db_hands),
            values,
            reduce: verdict.reduce,
            prove: verdict.prove,
            veto: verdict.veto,
            passed_all_layers: verdict.passed_all_layers,
            why: verdict.why,
            evidence_hand_uids,
            evidence_stat: evidence_stat_used,
            evidence_hand_set,
            evidence_note,
            human_mark: mark_entry.map(|(m, _)| m.clone()),
            human_note: mark_entry
                .map(|(_, n)| n.clone())
                .filter(|n| !n.is_empty()),
        });
    }
    let players_meeting_min_hands = rows.len() as u64;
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
    db.warm_player_rooms_lookup()?;
    let info = match db.get_player(player_id)? {
        Some(p) => p,
        None => {
            let tombstoned = db.tombstoned_uploads();
            let has_tombstones = !tombstoned.is_empty();
            for seg in db.segments() {
                let hdr = seg.header();
                if has_tombstones && hdr.upload_id != 0 && tombstoned.contains(&hdr.upload_id) {
                    continue;
                }
                if seg.player_csr_entry(player_id).is_some() {
                    return Err(AntiFraudError::Storage(
                        pd_storage::StorageError::Corrupt {
                            path: db.path().to_path_buf(),
                            detail: format!(
                                "player_id {player_id} referenced in segment {} CSR is missing from meta.sqlite::players",
                                hdr.segment_id
                            ),
                        },
                    ));
                }
            }
            return Err(AntiFraudError::PlayerNotFound(format!(
                "player_id={player_id}"
            )));
        }
    };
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
