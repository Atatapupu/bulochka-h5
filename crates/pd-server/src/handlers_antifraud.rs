use crate::dto::{build_query_filter, parse_room, strip_windows_unc_prefix_str, FilterSpec};
use crate::error::{ApiError, ApiResult};
use crate::handlers_players::{aggregate_all_player_quick_stats_cancellable, PlayerQuickStats};
use crate::state::{AppState, CancelOnDrop};
use axum::extract::{Path as AxumPath, Query, State};
use axum::Json;
use pd_antifraud::{
    antifraud_registry, build_spin_blast_profile_cancellable, compare_players, compile_profile,
    detect_chipdump_softplay_cancellable, detect_coseat_cancellable,
    evaluate_player_portrait_with_pack_cancellable, extract_fingerprints_batch_cancellable,
    run_profile_cancellable, validate_profile_against_registry, AntiFraudProfile,
    ChipdumpSoftplayConfig, CompiledProfile, CoseatConfig, HonestSummary, LayerOp, LayerRule,
    RunProfileOptions, SimilarityConfig, SpinBlastConfig, SpinBlastProfileReport,
};
use pd_model::Room;
use pd_storage::{normalize_folder_path, PlayerSummaryQuery};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Instant;

/// User-scoped AntiFraud JSON profile directories checked during auto-discovery.
/// Clean OSS builds never hardcode personal machine paths.
pub const DEFAULT_ANTIFRAUD_PROFILE_DIRS: &[&str] = &[];

#[derive(Clone, Debug)]
pub struct DiscoveredAntiFraudProfile {
    pub profile: AntiFraudProfile,
    pub source_path: PathBuf,
}

/// Auto-discovers real user AntiFraud JSON profiles from configured/known profile directories.
/// Never invents synthetic `"pd-core-screen"` / `"Hand2Note 5 Core Screen"` profiles.
pub fn discover_real_antifraud_profiles(extra_dirs: &[PathBuf]) -> Vec<DiscoveredAntiFraudProfile> {
    let mut dirs: Vec<PathBuf> = Vec::new();
    for d in extra_dirs {
        if !d.as_os_str().is_empty() && !dirs.iter().any(|x| x == d) {
            dirs.push(d.clone());
        }
    }
    if let Ok(env_dir) = std::env::var("HAND2NOTE5_ANTIFRAUD_PROFILES_DIR") {
        let p = PathBuf::from(env_dir.trim());
        if !p.as_os_str().is_empty() && !dirs.iter().any(|x| x == &p) {
            dirs.push(p);
        }
    }
    if let Some(local) = std::env::var_os("LOCALAPPDATA") {
        let p = PathBuf::from(local).join("Hand2Note 5").join("antifraud-profiles");
        if !dirs.iter().any(|x| x == &p) {
            dirs.push(p);
        }
    }
    for raw in DEFAULT_ANTIFRAUD_PROFILE_DIRS {
        let p = PathBuf::from(raw);
        if !dirs.iter().any(|x| x == &p) {
            dirs.push(p);
        }
    }

    let mut seen_ids: HashSet<String> = HashSet::new();
    let mut out: Vec<DiscoveredAntiFraudProfile> = Vec::new();

    for dir in dirs {
        if !dir.is_dir() {
            continue;
        }
        let Ok(rd) = fs::read_dir(&dir) else {
            continue;
        };
        let mut files: Vec<PathBuf> = rd
            .filter_map(|e| e.ok().map(|x| x.path()))
            .filter(|p| {
                p.is_file()
                    && p.extension()
                        .and_then(|e| e.to_str())
                        .is_some_and(|ext| ext.eq_ignore_ascii_case("json"))
            })
            .collect();
        files.sort();

        for path in files {
            let Ok(profile) = AntiFraudProfile::load_file(&path) else {
                continue;
            };
            let id_key = profile.id.trim().to_ascii_lowercase();
            if id_key.is_empty() || id_key == "pd-core-screen" || seen_ids.contains(&id_key) {
                continue;
            }
            if compile_profile(&profile).is_err() {
                continue;
            }
            seen_ids.insert(id_key);
            out.push(DiscoveredAntiFraudProfile {
                profile,
                source_path: path,
            });
        }
    }

    out
}

// ============================================================================
// Human-Readable Russian AntiFraud Layer & Threshold Formatters
// ============================================================================

fn friendly_profile_name(_id: &str, raw_label: &str) -> String {
    raw_label.to_string()
}

fn friendly_profile_description(id: &str, raw_desc: Option<String>) -> String {
    match id.to_ascii_lowercase().as_str() {
        "wpn-mtt-v2" => {
            "Профиль WPN MTT V2 (дистанция до MTT-ядра, ривер IP−OOP, сайзинги): слои Отбор → Подтверждение → Вето."
                .to_string()
        }
        "wpn-mtt-v4" => {
            "Профиль WPN MTT V4 (расширенный с Delay, фолдом на 3-Bet с HJ и XXB): слои Отбор → Подтверждение → Вето."
                .to_string()
        }
        _ => raw_desc.unwrap_or_else(|| {
            "Декларативный JSON-профиль Отбор → Подтверждение → Вето (метрики и доказательные раздачи; вердикт ставит аналитик)."
                .to_string()
        }),
    }
}

fn axis_unit(key: &str) -> &'static str {
    match key {
        "dist" => "",
        _ => "%",
    }
}

fn friendly_axis_label(key: &str, fallback: &str) -> String {
    match key {
        "vpip" => "VPIP".to_string(),
        "pfr" => "PFR".to_string(),
        "gap" => "Разрыв VPIP − PFR".to_string(),
        "threebet" => "3-Bet".to_string(),
        "limp" => "Лимп".to_string(),
        "cbet" => "Контбет флопа".to_string(),
        "wtsd" => "WTSD".to_string(),
        "dist" => "Дистанция до MTT-ядра".to_string(),
        "rivgap" => "Разница бета ривера IP − OOP".to_string(),
        "ai" => "3-Bet олл-ин".to_string(),
        "r025" => "Доля ривера 0–25%".to_string(),
        "r5175" => "Доля ривера 51–75%".to_string(),
        "r101" => "Доля ривера 101–150%".to_string(),
        "rOver" => "Доля ривера 101%+".to_string(),
        "t025" => "Доля тёрна 0–25%".to_string(),
        "t101" => "Доля тёрна 101–150%".to_string(),
        "delay" => "Отложенный контбет".to_string(),
        "probe" => "Проб-бет тёрна".to_string(),
        "hj" => "RFI с HJ".to_string(),
        "xr" => "Чек-рейз флопа".to_string(),
        "delayRx" => "Чек ривера OOP после Delay".to_string(),
        "fv3hj" => "Фолд на 3-Bet с HJ".to_string(),
        "xxb" => "Бет ривера OOP после чек-чек".to_string(),
        _ => fallback.to_string(),
    }
}

fn fmt_threshold_num(v: f64, unit: &str) -> String {
    if (v - v.round()).abs() < 1e-6 {
        format!("{:.0}{unit}", v)
    } else {
        format!("{:.1}{unit}", v)
    }
}

fn fmt_op(op: LayerOp) -> &'static str {
    match op {
        LayerOp::Le => "≤",
        LayerOp::Lt => "<",
        LayerOp::Ge => "≥",
        LayerOp::Gt => ">",
        LayerOp::Eq => "=",
        LayerOp::Ne => "≠",
    }
}

fn eval_layer_rule(rule: &LayerRule, values: &BTreeMap<String, Option<f64>>) -> Option<bool> {
    if let Some(children) = &rule.all {
        let mut all_true = true;
        for c in children {
            match eval_layer_rule(c, values) {
                None => return None,
                Some(false) => all_true = false,
                Some(true) => {}
            }
        }
        return Some(all_true);
    }
    let vk = rule.value_key.as_ref()?;
    let op = rule.op?;
    let threshold = rule.value?;
    let actual = values.get(vk).copied().flatten()?;
    op.eval(actual, threshold)
}

fn collect_rule_atoms<'a>(
    rule: &'a LayerRule,
    group_prefix: Option<&str>,
    out: &mut Vec<(String, &'a str, LayerOp, f64)>,
) {
    if let Some(children) = &rule.all {
        let next_prefix = rule.id.as_deref().or(group_prefix);
        for c in children {
            collect_rule_atoms(c, next_prefix, out);
        }
        return;
    }
    if let (Some(vk), Some(op), Some(val)) = (rule.value_key.as_deref(), rule.op, rule.value) {
        let rid = match (group_prefix, rule.id.as_deref()) {
            (Some(p), Some(id)) => format!("{p}:{id}"),
            (Some(p), None) => format!("{p}:{vk}"),
            (None, Some(id)) => id.to_string(),
            (None, None) => vk.to_string(),
        };
        out.push((rid, vk, op, val));
    }
}

fn build_structured_reasons_and_why(
    compiled: &CompiledProfile,
    values: &BTreeMap<String, Option<f64>>,
    hands: u64,
    verdict: &str,
) -> (Vec<ReasonItemDto>, String, usize) {
    let axis_labels: HashMap<&str, &str> = compiled
        .axes
        .iter()
        .map(|a| (a.key.as_str(), a.label.as_str()))
        .collect();
    let label_for = |vk: &str| -> String {
        let fb = axis_labels.get(vk).copied().unwrap_or(vk);
        friendly_axis_label(vk, fb)
    };

    // 1. Reduce layer (combine lower+upper atomic bounds on the same key into a clean range, e.g. 15–40%)
    let mut reduce_matched = Vec::new();
    let mut reduce_failed = Vec::new();
    let mut reduce_atoms = Vec::new();
    for rule in &compiled.layers.reduce {
        collect_rule_atoms(rule, None, &mut reduce_atoms);
    }

    let mut consumed = vec![false; reduce_atoms.len()];
    for i in 0..reduce_atoms.len() {
        if consumed[i] {
            continue;
        }
        let (ref rid, vk, op, val) = reduce_atoms[i];
        let unit = axis_unit(vk);
        let actual = values.get(vk).copied().flatten();

        // Look for a paired upper/lower bound on the exact same value_key
        let pair_idx = ((i + 1)..reduce_atoms.len()).find(|&j| {
            !consumed[j]
                && reduce_atoms[j].1 == vk
                && matches!(
                    (op, reduce_atoms[j].2),
                    (LayerOp::Ge | LayerOp::Gt, LayerOp::Le | LayerOp::Lt)
                        | (LayerOp::Le | LayerOp::Lt, LayerOp::Ge | LayerOp::Gt)
                )
        });

        if let Some(j) = pair_idx {
            consumed[i] = true;
            consumed[j] = true;
            let (lo, lo_op, hi, hi_op) = if matches!(op, LayerOp::Ge | LayerOp::Gt) {
                (val, op, reduce_atoms[j].3, reduce_atoms[j].2)
            } else {
                (reduce_atoms[j].3, reduce_atoms[j].2, val, op)
            };
            let range_txt = format!(
                "{}–{}",
                fmt_threshold_num(lo, ""),
                fmt_threshold_num(hi, unit)
            );
            let eval_res = actual.and_then(|a| {
                Some(lo_op.eval(a, lo)? && hi_op.eval(a, hi)?)
            });
            let (passed, status, status_ru) = match eval_res {
                Some(true) => (true, "matched", "пройден"),
                Some(false) => (false, "failed", "вне диапазона"),
                None => (false, "no_data", "нет данных"),
            };
            let item = ReasonItemDto {
                layer: "reduce",
                rule_id: format!("{vk}_range"),
                label: label_for(vk),
                observed: actual,
                threshold: format!("{range_txt} ({status_ru})"),
                sample: hands,
                passed,
                status,
            };
            if passed {
                reduce_matched.push(item);
            } else {
                reduce_failed.push(item);
            }
        } else {
            consumed[i] = true;
            let cond_txt = format!("{} {}", fmt_op(op), fmt_threshold_num(val, unit));
            let eval_res = actual.and_then(|a| op.eval(a, val));
            let (passed, status, status_ru) = match eval_res {
                Some(true) => (true, "matched", "пройден"),
                Some(false) => (false, "failed", "не пройден"),
                None => (false, "no_data", "нет данных"),
            };
            let item = ReasonItemDto {
                layer: "reduce",
                rule_id: rid.clone(),
                label: label_for(vk),
                observed: actual,
                threshold: format!("{cond_txt} ({status_ru})"),
                sample: hands,
                passed,
                status,
            };
            if passed {
                reduce_matched.push(item);
            } else {
                reduce_failed.push(item);
            }
        }
    }

    // 2. Prove layer (OR across groups; AND inside each group)
    let mut prove_hits = 0usize;
    let mut matched_group_idxs = Vec::new();
    for (idx, grp) in compiled.layers.prove.iter().enumerate() {
        if eval_layer_rule(grp, values) == Some(true) {
            prove_hits += 1;
            matched_group_idxs.push(idx);
        }
    }

    let prove_groups_to_show: Vec<usize> = if !matched_group_idxs.is_empty() {
        matched_group_idxs.into_iter().take(2).collect()
    } else if !compiled.layers.prove.is_empty() {
        vec![0]
    } else {
        vec![]
    };

    let mut prove_matched = Vec::new();
    let mut prove_failed = Vec::new();
    for gidx in prove_groups_to_show {
        let mut atoms = Vec::new();
        collect_rule_atoms(&compiled.layers.prove[gidx], None, &mut atoms);
        let mut p_consumed = vec![false; atoms.len()];
        for i in 0..atoms.len() {
            if p_consumed[i] {
                continue;
            }
            let (ref rid, vk, op, val) = atoms[i];
            let unit = axis_unit(vk);
            let actual = values.get(vk).copied().flatten();
            let pair_idx = ((i + 1)..atoms.len()).find(|&j| {
                !p_consumed[j]
                    && atoms[j].1 == vk
                    && matches!(
                        (op, atoms[j].2),
                        (LayerOp::Ge | LayerOp::Gt, LayerOp::Le | LayerOp::Lt)
                            | (LayerOp::Le | LayerOp::Lt, LayerOp::Ge | LayerOp::Gt)
                    )
            });

            if let Some(j) = pair_idx {
                p_consumed[i] = true;
                p_consumed[j] = true;
                let (lo, lo_op, hi, hi_op) = if matches!(op, LayerOp::Ge | LayerOp::Gt) {
                    (val, op, atoms[j].3, atoms[j].2)
                } else {
                    (atoms[j].3, atoms[j].2, val, op)
                };
                let range_txt = format!(
                    "{}–{}",
                    fmt_threshold_num(lo, ""),
                    fmt_threshold_num(hi, unit)
                );
                let eval_res = actual.and_then(|a| {
                    Some(lo_op.eval(a, lo)? && hi_op.eval(a, hi)?)
                });
                let (passed, status, status_ru) = match eval_res {
                    Some(true) => (true, "matched", "совпадение"),
                    Some(false) => (false, "failed", "не совпало"),
                    None => (false, "no_data", "нет данных"),
                };
                let item = ReasonItemDto {
                    layer: "prove",
                    rule_id: format!("{rid}_range"),
                    label: label_for(vk),
                    observed: actual,
                    threshold: format!("{range_txt} ({status_ru})"),
                    sample: hands,
                    passed,
                    status,
                };
                if passed {
                    prove_matched.push(item);
                } else {
                    prove_failed.push(item);
                }
            } else {
                p_consumed[i] = true;
                let cond_txt = format!("{} {}", fmt_op(op), fmt_threshold_num(val, unit));
                let eval_res = actual.and_then(|a| op.eval(a, val));
                let (passed, status, status_ru) = match eval_res {
                    Some(true) => (true, "matched", "совпадение"),
                    Some(false) => (false, "failed", "не совпало"),
                    None => (false, "no_data", "нет данных"),
                };
                let item = ReasonItemDto {
                    layer: "prove",
                    rule_id: rid.clone(),
                    label: label_for(vk),
                    observed: actual,
                    threshold: format!("{cond_txt} ({status_ru})"),
                    sample: hands,
                    passed,
                    status,
                };
                if passed {
                    prove_matched.push(item);
                } else {
                    prove_failed.push(item);
                }
            }
        }
    }

    // 3. Veto layer (ANY triggered rule vetoes the player)
    let mut veto_triggered_items = Vec::new();
    let mut veto_ok_items = Vec::new();
    for rule in &compiled.layers.veto {
        let rule_hit = eval_layer_rule(rule, values) == Some(true);
        let mut atoms = Vec::new();
        collect_rule_atoms(rule, None, &mut atoms);
        for (rid, vk, op, val) in atoms {
            let unit = axis_unit(vk);
            let actual = values.get(vk).copied().flatten();
            let cond_txt = format!("{} {}", fmt_op(op), fmt_threshold_num(val, unit));
            if rule_hit {
                veto_triggered_items.push(ReasonItemDto {
                    layer: "veto",
                    rule_id: rid,
                    label: label_for(vk),
                    observed: actual,
                    threshold: format!("{cond_txt} (вето сработало)"),
                    sample: hands,
                    passed: false,
                    status: "vetoed",
                });
            } else if actual.is_some() {
                veto_ok_items.push(ReasonItemDto {
                    layer: "veto",
                    rule_id: rid,
                    label: label_for(vk),
                    observed: actual,
                    threshold: format!("{cond_txt} (в норме)"),
                    sample: hands,
                    passed: true,
                    status: "ok",
                });
            }
        }
    }

    let brief_item = |it: &ReasonItemDto| -> String {
        let vk_guess = it.rule_id.rsplit(':').next().unwrap_or(&it.rule_id);
        let unit = if vk_guess == "dist" { "" } else { "%" };
        match it.observed {
            Some(v) => format!("{} {:.1}{unit}", it.label, v),
            None => format!("{}: нет данных", it.label),
        }
    };

    // Build concise human-readable Russian summary (`why`)
    let why = match verdict {
        "vetoed" => {
            let parts: Vec<String> = veto_triggered_items.iter().take(3).map(brief_item).collect();
            if parts.is_empty() {
                "Снято правилом вето".to_string()
            } else {
                format!("Снято вето: {}", parts.join(", "))
            }
        }
        "review" => {
            let parts: Vec<String> = prove_matched
                .iter()
                .chain(reduce_matched.iter())
                .take(3)
                .map(brief_item)
                .collect();
            if parts.is_empty() {
                "Отбор и подтверждение пройдены, вето нет".to_string()
            } else {
                format!("Отбор и подтверждение пройдены: {}", parts.join(", "))
            }
        }
        "watch" => {
            let parts: Vec<String> = prove_failed.iter().take(2).map(brief_item).collect();
            if parts.is_empty() {
                "Отбор пройден, подтверждение не сработало".to_string()
            } else {
                format!("Отбор пройден, без подтверждения: {}", parts.join(", "))
            }
        }
        _ => {
            let parts: Vec<String> = reduce_failed.iter().take(2).map(brief_item).collect();
            if parts.is_empty() {
                "Не прошёл слой отбора".to_string()
            } else {
                format!("Не прошёл отбор: {}", parts.join(", "))
            }
        }
    };

    // Order reasons so `reasons[0]` is always the primary actionable signal for this row
    let mut reasons = Vec::new();
    match verdict {
        "vetoed" => {
            reasons.extend(veto_triggered_items);
            reasons.extend(prove_matched);
            reasons.extend(prove_failed);
            reasons.extend(reduce_matched);
            reasons.extend(reduce_failed);
            reasons.extend(veto_ok_items);
        }
        "review" => {
            reasons.extend(prove_matched);
            reasons.extend(reduce_matched);
            reasons.extend(veto_ok_items);
        }
        "watch" => {
            reasons.extend(prove_failed);
            reasons.extend(prove_matched);
            reasons.extend(reduce_matched);
            reasons.extend(veto_ok_items);
        }
        _ => {
            reasons.extend(reduce_failed);
            reasons.extend(reduce_matched);
            reasons.extend(prove_failed);
            reasons.extend(prove_matched);
            reasons.extend(veto_triggered_items);
            reasons.extend(veto_ok_items);
        }
    }

    (reasons, why, prove_hits)
}

// ============================================================================
// GET /api/antifraud/profiles
// ============================================================================

#[derive(Serialize)]
pub struct AntiFraudProfileSummaryDto {
    pub id: String,
    pub name: String,
    pub description: String,
    pub min_hands_default: u64,
    pub room: Option<String>,
    pub source_path: String,
    pub layers: Vec<&'static str>,
}

#[derive(Serialize)]
pub struct ListProfilesResponse {
    pub profiles: Vec<AntiFraudProfileSummaryDto>,
}

pub async fn list_antifraud_profiles(
    State(state): State<Arc<AppState>>,
) -> ApiResult<Json<ListProfilesResponse>> {
    let extra_dirs = state.antifraud_profile_dirs();
    let profiles = tokio::task::spawn_blocking(move || {
        discover_real_antifraud_profiles(&extra_dirs)
            .into_iter()
            .map(|d| {
                let p = d.profile;
                let name = friendly_profile_name(&p.id, &p.label);
                let description = friendly_profile_description(&p.id, p.description);
                AntiFraudProfileSummaryDto {
                    id: p.id,
                    name,
                    description,
                    min_hands_default: p.min_hands,
                    room: p.room,
                    source_path: strip_windows_unc_prefix_str(&d.source_path.display().to_string()),
                    layers: vec!["reduce", "prove", "veto"],
                }
            })
            .collect::<Vec<_>>()
    })
    .await
    .map_err(|e| ApiError::internal(format!("join error: {e}")))?;

    Ok(Json(ListProfilesResponse { profiles }))
}

// ============================================================================
// POST /api/antifraud/run (`Reduce -> Prove -> Veto`)
// ============================================================================

#[derive(Deserialize, Default)]
pub struct RunAntiFraudRequest {
    #[serde(default)]
    pub profile_id: Option<String>,
    #[serde(default)]
    pub profile_path: Option<String>,
    #[serde(default)]
    pub min_hands: Option<u64>,
    #[serde(default)]
    pub filter: Option<FilterSpec>,
    #[serde(default)]
    pub custom_profile_json: Option<serde_json::Value>,
    #[serde(default)]
    pub save: bool,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub folder: Option<String>,
}

fn is_zero_usize(v: &usize) -> bool {
    *v == 0
}

#[derive(Clone, Serialize)]
pub struct PoolSummaryDto {
    pub n_players: u64,
    pub mean_hands: Option<f64>,
    pub min_hands: Option<u64>,
    pub max_hands: Option<u64>,
    pub sigma_hands: Option<f64>,
}

#[derive(Clone, Serialize)]
pub struct ReasonItemDto {
    pub layer: &'static str,
    pub rule_id: String,
    pub label: String,
    pub observed: Option<f64>,
    pub threshold: String,
    pub sample: u64,
    pub passed: bool,
    pub status: &'static str,
}

#[derive(Clone, Serialize)]
pub struct AntiFraudRosterRowDto {
    pub player_id: u64,
    pub room: String,
    pub player_name: String,
    pub hands: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total_db_hands: Option<u64>,
    pub vpip_pct: Option<f64>,
    pub pfr_pct: Option<f64>,
    pub bb_per_100: Option<f64>,
    pub ev_bb_per_100: Option<f64>,
    /// Honest review status: `"review" | "watch" | "vetoed" | "clear"` (NEVER `"bot"`!).
    pub verdict: &'static str,
    /// True iff `verdict == "review"` (all screening layers passed without veto).
    pub needs_review: bool,
    pub reduce_passed: bool,
    pub prove_hits: usize,
    pub veto_triggered: bool,
    pub score: f64,
    pub why: String,
    pub values: BTreeMap<String, Option<f64>>,
    pub reasons: Vec<ReasonItemDto>,
    pub evidence_hand_uids: Vec<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub evidence_stat: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub evidence_hand_set: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub evidence_note: Option<String>,
    pub mark: Option<String>,
    pub note: String,
}

#[derive(Clone, Serialize)]
pub struct RunAntiFraudResponse {
    pub profile_id: String,
    pub profile_name: String,
    pub effective_rooms: Vec<String>,
    pub profile_room_tag: Option<String>,
    pub profile_sha256: String,
    pub profile_json: serde_json::Value,
    pub run_ms: f64,
    pub evaluated_players: usize,
    pub flagged_for_review: usize,
    pub needs_review: usize,
    pub pool_summary: PoolSummaryDto,
    pub roster: Vec<AntiFraudRosterRowDto>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub saved_run_id: Option<i64>,
    #[serde(default)]
    pub db_uuid: String,
    pub db_snapshot_sig: String,
    #[serde(default, skip_serializing_if = "is_zero_usize")]
    pub roster_truncated_clear: usize,
}

pub const MAX_SAVED_ANTIFRAUD_CLEAR_ROWS: usize = 2_000;

/// Keep 100% of `review`/`watch`/`vetoed` and analyst-marked rows while capping large `clear`
/// tails so persisted SQLite reports remain fast and compact without losing summary totals.
pub(crate) fn cap_antifraud_roster_for_storage(
    mut resp: RunAntiFraudResponse,
    max_clear_rows: usize,
) -> RunAntiFraudResponse {
    let mut kept = Vec::with_capacity(resp.roster.len().min(max_clear_rows.saturating_add(256)));
    let mut clear_kept = 0usize;
    let mut clear_omitted = 0usize;
    for row in resp.roster.drain(..) {
        let priority = row.verdict != "clear" || row.mark.as_deref().is_some_and(|m| !m.is_empty());
        if priority || clear_kept < max_clear_rows {
            if !priority {
                clear_kept += 1;
            }
            kept.push(row);
        } else {
            clear_omitted += 1;
        }
    }
    resp.roster = kept;
    resp.roster_truncated_clear = resp.roster_truncated_clear.saturating_add(clear_omitted);
    resp
}

pub(crate) fn trim_antifraud_payload_value_for_storage(
    mut val: serde_json::Value,
    max_clear_rows: usize,
) -> serde_json::Value {
    let Some(obj) = val.as_object_mut() else {
        return val;
    };
    let Some(arr) = obj.get_mut("roster").and_then(|v| v.as_array_mut()) else {
        return val;
    };
    let mut kept = Vec::with_capacity(arr.len().min(max_clear_rows.saturating_add(256)));
    let mut clear_kept = 0usize;
    let mut clear_omitted = 0usize;
    for row in arr.drain(..) {
        let verdict = row.get("verdict").and_then(|v| v.as_str()).unwrap_or("clear");
        let has_mark = row
            .get("mark")
            .and_then(|v| v.as_str())
            .is_some_and(|m| !m.is_empty());
        let priority = verdict != "clear" || has_mark;
        if priority || clear_kept < max_clear_rows {
            if !priority {
                clear_kept += 1;
            }
            kept.push(row);
        } else {
            clear_omitted += 1;
        }
    }
    *arr = kept;
    let prev_omitted = obj
        .get("roster_truncated_clear")
        .and_then(|v| v.as_u64())
        .unwrap_or(0) as usize;
    let total_omitted = prev_omitted.saturating_add(clear_omitted);
    if total_omitted > 0 {
        obj.insert(
            "roster_truncated_clear".to_string(),
            serde_json::json!(total_omitted),
        );
    }
    val
}

fn resolve_requested_profile(
    req: &RunAntiFraudRequest,
    extra_dirs: &[PathBuf],
) -> ApiResult<AntiFraudProfile> {
    if let Some(ref custom_val) = req.custom_profile_json {
        match custom_val {
            serde_json::Value::Null => {}
            serde_json::Value::String(s) if !s.trim().is_empty() => {
                return Ok(AntiFraudProfile::from_json_str(s)?);
            }
            serde_json::Value::String(_) => {}
            other => {
                let s = serde_json::to_string(other)?;
                return Ok(AntiFraudProfile::from_json_str(&s)?);
            }
        }
    }

    if let Some(ref path_str) = req.profile_path {
        let trimmed = path_str.trim();
        if !trimmed.is_empty() {
            let p = Path::new(trimmed);
            if !p.is_file() {
                return Err(ApiError::not_found(format!(
                    "AntiFraud profile JSON file not found: {trimmed}"
                )));
            }
            return Ok(AntiFraudProfile::load_file(p)?);
        }
    }

    if let Some(ref pid_raw) = req.profile_id {
        let pid = pid_raw.trim();
        if !pid.is_empty() {
            for disc in discover_real_antifraud_profiles(extra_dirs) {
                if disc.profile.id.eq_ignore_ascii_case(pid) {
                    return Ok(disc.profile);
                }
            }
            let as_path = Path::new(pid);
            if as_path.is_file() {
                return Ok(AntiFraudProfile::load_file(as_path)?);
            }
            return Err(ApiError::not_found(format!(
                "AntiFraud profile '{pid}' not found in real JSON profile folders. Provide a valid profile_id, profile_path, or custom_profile_json."
            )));
        }
    }

    Err(ApiError::bad_request(
        "Specify a real AntiFraud profile_id, profile_path, or custom_profile_json",
    ))
}

pub async fn run_antifraud(
    State(state): State<Arc<AppState>>,
    body: Option<Json<RunAntiFraudRequest>>,
) -> ApiResult<Json<RunAntiFraudResponse>> {
    let req = body.map(|Json(r)| r).unwrap_or_default();
    let (_p, db_arc) = state.active_db()?;
    let extra_dirs = state.antifraud_profile_dirs();
    let client_cancelled = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let _drop_guard = CancelOnDrop(client_cancelled.clone());
    let permit = state
        .heavy_query_sem
        .clone()
        .acquire_owned()
        .await
        .map_err(|_| ApiError::internal("query semaphore closed"))?;
    if client_cancelled.load(Ordering::Relaxed) {
        return Err(ApiError::cancelled("antifraud scan cancelled by client"));
    }

    let resp = tokio::task::spawn_blocking(move || -> ApiResult<RunAntiFraudResponse> {
        let _permit = permit;
        if client_cancelled.load(Ordering::Relaxed) {
            return Err(ApiError::cancelled("antifraud scan cancelled by client"));
        }
        let t0 = Instant::now();
        let profile = resolve_requested_profile(&req, &extra_dirs)?;
        let reg = antifraud_registry();
        let compiled = validate_profile_against_registry(&profile, &reg)?;
        let qf = build_query_filter(req.filter.as_ref())?;
        let effective_rooms: Vec<String> = qf.rooms.iter().map(|r| r.as_str().to_string()).collect();
        let is_unfiltered = qf.is_unfiltered_for_summary();
        let opts = RunProfileOptions {
            min_hands: req.min_hands,
            query: qf,
            ..Default::default()
        };

        let db = db_arc
            .read()
            .map_err(|_| ApiError::internal("db lock poisoned"))?;
        if client_cancelled.load(Ordering::Relaxed) {
            return Err(ApiError::cancelled("antifraud scan cancelled by client"));
        }
        let is_cancelled = || client_cancelled.load(Ordering::Relaxed);
        let report = run_profile_cancellable(&db, &profile, Some(&reg), &opts, &is_cancelled)?;
        let effective_min_hands = report.min_hands;

        let hand_counts_f: Vec<f64> = report.rows.iter().map(|r| r.hands as f64).collect();
        let hand_sum = HonestSummary::from_slice(&hand_counts_f);

        let filtered_qs_map = if !is_unfiltered && !report.rows.is_empty() {
            let row_ids: HashSet<u64> = report.rows.iter().map(|r| r.player_id).collect();
            Some(pd_stats::StatEngine::compute_per_player_cancellable(
                &db,
                &reg,
                &opts.query,
                &["VPIP", "PFR", "BB_PER_100", "EV_BB_PER_100"],
                0,
                Some(&row_ids),
                &is_cancelled,
            )?)
        } else {
            None
        };

        let ev_backfill_pending = db.has_ev_overlay_backfill_pending();
        let use_point_lookup = filtered_qs_map.is_none()
            && !db.is_summary_dirty()
            && report.rows.len() <= 2_000
            && db.count_player_summaries()? > 0;
        let quick_map = if filtered_qs_map.is_some() || use_point_lookup {
            None
        } else {
            Some(aggregate_all_player_quick_stats_cancellable(
                &db,
                &client_cancelled,
            )?)
        };

        let mut roster = Vec::with_capacity(report.rows.len());

        for row in report.rows {
            let (vpip_pct, pfr_pct, bb_per_100, ev_bb_per_100) =
                if let Some(ref fqs) = filtered_qs_map {
                    let s = fqs.get(&row.player_id);
                    (
                        s.and_then(|m| m.get("VPIP")).and_then(|r| r.pct),
                        s.and_then(|m| m.get("PFR")).and_then(|r| r.pct),
                        s.and_then(|m| m.get("BB_PER_100")).and_then(|r| r.value),
                        (!ev_backfill_pending)
                            .then(|| s.and_then(|m| m.get("EV_BB_PER_100")).and_then(|r| r.value))
                            .flatten(),
                    )
                } else {
                    let qs = if let Some(ref quick) = quick_map {
                        quick.get(&row.player_id).copied().unwrap_or_default()
                    } else {
                        db.get_player_summary(row.player_id)?
                            .map(PlayerQuickStats::from)
                            .unwrap_or_default()
                    };
                    (
                        qs.vpip_pct(),
                        qs.pfr_pct(),
                        qs.bb_per_100(),
                        (!ev_backfill_pending)
                            .then(|| qs.ev_bb_per_100())
                            .flatten(),
                    )
                };
            let veto_triggered = !row.veto.is_empty();
            let needs_review = row.passed_all_layers;
            let verdict = if needs_review {
                "review"
            } else if row.reduce && veto_triggered {
                "vetoed"
            } else if row.reduce {
                "watch"
            } else {
                "clear"
            };
            let (reasons, why, prove_hits) =
                build_structured_reasons_and_why(&compiled, &row.values, row.hands, verdict);
            let score = if needs_review {
                1.0
            } else if row.reduce && row.prove && veto_triggered {
                0.5
            } else if row.reduce {
                0.4
            } else if row.prove {
                0.25
            } else {
                0.0
            };

            roster.push(AntiFraudRosterRowDto {
                player_id: row.player_id,
                room: row.room,
                player_name: row.player_name,
                hands: row.hands,
                total_db_hands: row.total_db_hands,
                vpip_pct,
                pfr_pct,
                bb_per_100,
                ev_bb_per_100,
                verdict,
                needs_review,
                reduce_passed: row.reduce,
                prove_hits,
                veto_triggered,
                score,
                why,
                values: row.values,
                reasons,
                evidence_hand_uids: row.evidence_hand_uids,
                evidence_stat: row.evidence_stat,
                evidence_hand_set: row.evidence_hand_set,
                evidence_note: row.evidence_note,
                mark: row.human_mark,
                note: row.human_note.unwrap_or_default(),
            });
        }

        let db_uuid = db.db_uuid().to_string();
        let db_sig = db.db_snapshot_sig();
        let evaluated_players = roster.len();
        let flagged_for_review = roster.iter().filter(|r| r.needs_review).count();
        let profile_name = friendly_profile_name(&report.profile_id, &report.profile_label);
        let profile_canonical_json = serde_json::to_string(&profile).unwrap_or_default();
        let profile_sha256 = format!("{:x}", Sha256::digest(profile_canonical_json.as_bytes()));
        let profile_json = serde_json::to_value(&profile).unwrap_or(serde_json::Value::Null);
        let run_ms = t0.elapsed().as_secs_f64() * 1000.0;

        let mut resp = RunAntiFraudResponse {
            profile_id: report.profile_id,
            profile_name,
            effective_rooms: effective_rooms.clone(),
            profile_room_tag: profile.room.clone(),
            profile_sha256: profile_sha256.clone(),
            profile_json: profile_json.clone(),
            run_ms,
            evaluated_players,
            flagged_for_review,
            needs_review: flagged_for_review,
            pool_summary: PoolSummaryDto {
                n_players: hand_sum.n,
                mean_hands: hand_sum.mean,
                min_hands: hand_sum.min.map(|v| v.round() as u64),
                max_hands: hand_sum.max.map(|v| v.round() as u64),
                sigma_hands: hand_sum.std_dev,
            },
            roster,
            saved_run_id: None,
            db_uuid: db_uuid.clone(),
            db_snapshot_sig: db_sig.clone(),
            roster_truncated_clear: 0,
        };

        if req.save {
            let run_title = req
                .title
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .unwrap_or_else(|| {
                    format!(
                        "Скрининг · {} (≥{} рук)",
                        resp.profile_name, effective_min_hands
                    )
                });
            let target_folder = normalize_folder_path(req.folder.as_deref().unwrap_or(""));
            let params_val = serde_json::json!({
                "profile_id": resp.profile_id,
                "profile_name": resp.profile_name,
                "profile_path": req.profile_path,
                "min_hands": effective_min_hands,
                "requested_min_hands": req.min_hands,
                "effective_rooms": effective_rooms,
                "profile_room_tag": profile.room,
                "profile_sha256": profile_sha256,
                "profile_json": profile_json,
                "filter": req.filter,
                "evaluated_players": resp.evaluated_players,
                "flagged_for_review": resp.flagged_for_review,
                "run_ms": resp.run_ms,
                "db_uuid": db_uuid,
                "db_snapshot_sig": db_sig,
            });
            let params_json = serde_json::to_string(&params_val)?;
            let storage_resp = cap_antifraud_roster_for_storage(
                resp.clone(),
                MAX_SAVED_ANTIFRAUD_CLEAR_ROWS,
            );
            let payload_json = serde_json::to_string(&storage_resp)?;
            let rec = db.create_research_run_in_folder(
                &run_title,
                "antifraud_run",
                "",
                "native_rust",
                &params_json,
                &payload_json,
                &target_folder,
            )?;
            resp.saved_run_id = Some(rec.run_id);
        }

        Ok(resp)
    })
    .await
    .map_err(|e| ApiError::internal(format!("join error: {e}")))??;

    Ok(Json(resp))
}

// ============================================================================
// GET / POST /api/antifraud/portrait/{player_id} (Clean 94 Portrait Cubes)
// ============================================================================

#[derive(Deserialize, Default)]
pub struct PortraitRequest {
    #[serde(default)]
    pub filter: FilterSpec,
}

#[derive(Serialize)]
pub struct PortraitCubeDto {
    pub stat_id: String,
    pub label: String,
    pub actions: u64,
    pub opps: u64,
    pub value: Option<f64>,
    pub display: String,
    pub no_data: bool,
    pub pool_mean: Option<f64>,
    pub z_score: Option<f64>,
}

#[derive(Serialize)]
pub struct PortraitGroupDto {
    pub group_id: String,
    pub group: String,
    pub cubes: Vec<PortraitCubeDto>,
}

#[derive(Serialize)]
pub struct PortraitResponse {
    pub player_id: u64,
    pub room: String,
    pub player_name: String,
    pub hands: u64,
    pub groups: Vec<PortraitGroupDto>,
}

pub async fn get_player_portrait(
    State(state): State<Arc<AppState>>,
    AxumPath(player_id): AxumPath<u64>,
) -> ApiResult<Json<PortraitResponse>> {
    eval_player_portrait_impl(state, player_id, FilterSpec::default()).await
}

pub async fn post_player_portrait(
    State(state): State<Arc<AppState>>,
    AxumPath(player_id): AxumPath<u64>,
    body: Option<Json<PortraitRequest>>,
) -> ApiResult<Json<PortraitResponse>> {
    let filter_spec = body.map(|Json(r)| r.filter).unwrap_or_default();
    eval_player_portrait_impl(state, player_id, filter_spec).await
}

async fn eval_player_portrait_impl(
    state: Arc<AppState>,
    player_id: u64,
    filter_spec: FilterSpec,
) -> ApiResult<Json<PortraitResponse>> {
    let (_p, db_arc) = state.active_db()?;
    let query = build_query_filter(Some(&filter_spec))?;
    let pack = state.portrait_pack.clone();
    let client_cancelled = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let _drop_guard = CancelOnDrop(client_cancelled.clone());
    let permit = state
        .heavy_query_sem
        .clone()
        .acquire_owned()
        .await
        .map_err(|_| ApiError::internal("query semaphore closed"))?;
    if client_cancelled.load(Ordering::Relaxed) {
        return Err(ApiError::cancelled("portrait scan cancelled by client"));
    }

    let resp = tokio::task::spawn_blocking(move || -> ApiResult<PortraitResponse> {
        let _permit = permit;
        if client_cancelled.load(Ordering::Relaxed) {
            return Err(ApiError::cancelled("portrait scan cancelled by client"));
        }
        let db = db_arc
            .read()
            .map_err(|_| ApiError::internal("db lock poisoned"))?;
        let is_cancelled = || client_cancelled.load(Ordering::Relaxed);
        let portrait = evaluate_player_portrait_with_pack_cancellable(
            &db,
            player_id,
            &query,
            &pack,
            &is_cancelled,
        )?;

        let by_key: HashMap<&str, &pd_antifraud::PortraitAxisValue> = portrait
            .axes
            .iter()
            .map(|a| (a.stat_key.as_str(), a))
            .collect();

        let mut groups = Vec::with_capacity(portrait.groups.len());
        for g in &portrait.groups {
            let mut cubes = Vec::with_capacity(g.stat_keys.len());
            for key in &g.stat_keys {
                let ax = by_key.get(key.as_str()).copied();
                let (actions, opps, value) = match ax {
                    Some(a) => (a.actions, a.opps, a.pct),
                    None => (0, 0, None),
                };
                let no_data = opps == 0 || value.is_none();
                let display = match value {
                    Some(v) if !no_data => format!("{v:.1}%"),
                    _ => "--".to_string(),
                };
                cubes.push(PortraitCubeDto {
                    stat_id: key.clone(),
                    label: key.clone(),
                    actions,
                    opps,
                    value: if no_data { None } else { value },
                    display,
                    no_data,
                    pool_mean: None,
                    z_score: None,
                });
            }
            groups.push(PortraitGroupDto {
                group_id: g.id.clone(),
                group: g.label.clone(),
                cubes,
            });
        }

        Ok(PortraitResponse {
            player_id: portrait.player_id,
            room: portrait.room,
            player_name: portrait.player_name,
            hands: portrait.hands,
            groups,
        })
    })
    .await
    .map_err(|e| ApiError::internal(format!("join error: {e}")))??;

    Ok(Json(resp))
}

// ============================================================================
// POST /api/antifraud/similarity (6-Component Similarity + Behavioral Detectors)
// ============================================================================

#[derive(Deserialize, Default)]
pub struct SimilarityRequest {
    #[serde(default)]
    pub player_ids: Vec<u64>,
    #[serde(default)]
    pub min_hands: Option<u64>,
    #[serde(default)]
    pub top_pairs: Option<usize>,
    #[serde(default = "default_true")]
    pub include_detectors: bool,
    #[serde(default)]
    pub filter: Option<FilterSpec>,
    #[serde(default)]
    pub save: bool,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub folder: Option<String>,
    #[serde(default)]
    pub scan_limit: Option<usize>,
    #[serde(default)]
    pub focus_player_id: Option<u64>,
}

fn default_true() -> bool {
    true
}

#[derive(Clone, Serialize)]
pub struct SimilarityComponentsDto {
    pub pre_stats: Option<f64>,
    pub pre_ranges: Option<f64>,
    pub open_sizes: Option<f64>,
    pub post_stats: Option<f64>,
    pub post_sizes: Option<f64>,
    pub post_by_hand: Option<f64>,
}

#[derive(Clone, Serialize)]
pub struct SimilarityPairDto {
    pub player_a_id: u64,
    pub player_a_name: String,
    pub player_b_id: u64,
    pub player_b_name: String,
    pub overall_similarity: Option<f64>,
    pub components: SimilarityComponentsDto,
    pub chi2_stat: Option<f64>,
    pub chi2_p_value: Option<f64>,
    pub thinning_null_z: Option<f64>,
    pub shared_tables: Option<u64>,
    pub temporal_overlap_pct: Option<f64>,
    pub h2h_hands: Option<u64>,
    pub h2h_net_a_to_b_bb: Option<f64>,
    pub h2h_transfer_std_dev_bb: Option<f64>,
    pub h2h_z_score: Option<f64>,
    pub h2h_p_value: Option<f64>,
    pub h2h_constant_transfer: bool,
    pub flags: Vec<String>,
}

struct H2hPairStats {
    hands: u64,
    net_k0_to_k1_bb: f64,
    std_dev_bb: Option<f64>,
    z_score: Option<f64>,
    p_value: Option<f64>,
    chipdump_flag: bool,
    constant_transfer: bool,
}

#[derive(Clone, Serialize)]
pub struct SimilarityResponse {
    pub run_ms: f64,
    pub players_compared: usize,
    pub pairs: Vec<SimilarityPairDto>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub saved_run_id: Option<i64>,
    #[serde(default)]
    pub db_uuid: String,
    pub db_snapshot_sig: String,
}

fn compute_temporal_overlap_pct(
    a_first: Option<i64>,
    a_last: Option<i64>,
    b_first: Option<i64>,
    b_last: Option<i64>,
) -> Option<f64> {
    let (af, al, bf, bl) = (a_first?, a_last?, b_first?, b_last?);
    let span_a = (al - af).max(0) as f64;
    let span_b = (bl - bf).max(0) as f64;
    let min_span = span_a.min(span_b);
    let ov = (al.min(bl) - af.max(bf)).max(0) as f64;
    if min_span <= 0.0 {
        return Some(if af == bf { 100.0 } else { 0.0 });
    }
    Some((ov / min_span * 100.0).clamp(0.0, 100.0))
}

fn ordered_pair(a: u64, b: u64) -> (u64, u64) {
    if a < b { (a, b) } else { (b, a) }
}

pub async fn compute_similarity(
    State(state): State<Arc<AppState>>,
    body: Option<Json<SimilarityRequest>>,
) -> ApiResult<Json<SimilarityResponse>> {
    let req = body.map(|Json(r)| r).unwrap_or_default();
    let (_p, db_arc) = state.active_db()?;
    let client_cancelled = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let _drop_guard = CancelOnDrop(client_cancelled.clone());
    let permit = state
        .heavy_query_sem
        .clone()
        .acquire_owned()
        .await
        .map_err(|_| ApiError::internal("query semaphore closed"))?;
    if client_cancelled.load(Ordering::Relaxed) {
        return Err(ApiError::cancelled("similarity scan cancelled by client"));
    }

    let resp = tokio::task::spawn_blocking(move || -> ApiResult<SimilarityResponse> {
        let _permit = permit;
        if client_cancelled.load(Ordering::Relaxed) {
            return Err(ApiError::cancelled("similarity scan cancelled by client"));
        }
        let t0 = Instant::now();
        let qf = build_query_filter(req.filter.as_ref())?;
        let min_hands = req.min_hands.unwrap_or(50);
        let top_pairs = req.top_pairs.unwrap_or(30).clamp(1, 500);

        let db = db_arc
            .read()
            .map_err(|_| ApiError::internal("db lock poisoned"))?;

        let focus_id = req.focus_player_id.filter(|&id| id > 0);
        // Choose target players: explicit player_ids or top 40 active players via O(1) indexed `player_summary` query
        let target_ids: Vec<u64> = if !req.player_ids.is_empty() {
            let mut ids = req.player_ids;
            if let Some(fid) = focus_id {
                ids.push(fid);
            }
            ids.sort_unstable();
            ids.dedup();
            ids
        } else {
            let mut indexed_ids: Vec<u64> =
                if !db.is_summary_dirty() && db.count_player_summaries()? > 0 {
                    db.query_player_summaries(&PlayerSummaryQuery {
                        room_id: None,
                        name_contains: None,
                        min_hands: Some(min_hands),
                        sort_by: "hands",
                        limit: 40,
                        offset: 0,
                    })?
                    .rows
                    .into_iter()
                    .map(|r| r.player_id)
                    .collect()
                } else {
                    if db.is_summary_dirty()
                        && db.fast_live_hand_count() > 1_000_000
                        && !db.has_active_uploads()
                        && !db.has_pending_finishes()
                    {
                        return Err(ApiError::conflict(
                            "Player summaries are incomplete. Refresh counters in Databases before scanning.",
                        ));
                    }
                    let quick = aggregate_all_player_quick_stats_cancellable(&db, &client_cancelled)?;
                    let mut eligible: Vec<(u64, u64)> = quick
                        .into_iter()
                        .filter(|(_, st)| st.hands >= min_hands)
                        .map(|(pid, st)| (pid, st.hands))
                        .collect();
                    eligible.sort_by(|a, b| b.1.cmp(&a.1));
                    eligible.into_iter().take(40).map(|(pid, _)| pid).collect()
                };
            if let Some(fid) = focus_id {
                indexed_ids.push(fid);
                indexed_ids.sort_unstable();
                indexed_ids.dedup();
            }
            indexed_ids
        };

        let is_cancelled = || client_cancelled.load(Ordering::Relaxed);
        let mut fps = extract_fingerprints_batch_cancellable(&db, &target_ids, &qf, &is_cancelled)?;
        if min_hands > 0 {
            fps.retain(|fp| fp.hands >= min_hands);
        }
        let evaluated_player_ids: Vec<u64> = fps.iter().map(|fp| fp.player_id).collect();
        let players_compared = fps.len();
        let focus_present = focus_id.filter(|fid| evaluated_player_ids.contains(fid));

        // Optional behavioral detectors for shared tables + H2H transfer enrichment
        // Strictly focused on surviving `evaluated_player_ids` (0 OnceLock RAM retention, O(focus hands) speed!).
        let mut coseat_map: HashMap<(u64, u64), (u64, Option<f64>)> = HashMap::new();
        let mut h2h_map: HashMap<(u64, u64), H2hPairStats> = HashMap::new();
        let detectors_ran = req.include_detectors
            && players_compared >= 2
            && (focus_id.is_none() || focus_present.is_some());
        if detectors_ran {
            match detect_coseat_cancellable(
                &db,
                &CoseatConfig {
                    min_shared_hands: 1,
                    min_ratio: 0.0,
                    focus_player_ids: Some(evaluated_player_ids.clone()),
                    target_player_id: focus_present,
                    query: qf.clone(),
                    ..Default::default()
                },
                &is_cancelled,
            ) {
                Ok(cs) => {
                    for edge in cs.edges {
                        coseat_map.insert(
                            ordered_pair(edge.player_a_id, edge.player_b_id),
                            (edge.shared_hands, edge.ratio_o_over_e),
                        );
                    }
                }
                Err(
                    pd_antifraud::AntiFraudError::Stats(pd_stats::StatsError::Cancelled)
                    | pd_antifraud::AntiFraudError::Storage(pd_storage::StorageError::Cancelled),
                ) => {
                    return Err(ApiError::cancelled("similarity scan cancelled by client"));
                }
                Err(e) => {
                    return Err(ApiError::internal(format!(
                        "coseat detector failed: {e}"
                    )));
                }
            }
            match detect_chipdump_softplay_cancellable(
                &db,
                &ChipdumpSoftplayConfig {
                    min_shared_hands: 1,
                    min_h2h_pots: 1,
                    min_chipdump_z: 0.0,
                    focus_player_ids: Some(evaluated_player_ids.clone()),
                    target_player_id: focus_present,
                    query: qf.clone(),
                    include_all_h2h_pairs: true,
                    ..Default::default()
                },
                &is_cancelled,
            ) {
                Ok(cd) => {
                    for cand in cd.chipdump_candidates {
                        let key = ordered_pair(cand.donor_player_id, cand.receiver_player_id);
                        // Positive `net_k0_to_k1_bb` means `key.0` donated to `key.1` (`donor -> receiver`).
                        let signed = if cand.donor_player_id == key.0 {
                            cand.net_transfer_bb
                        } else {
                            -cand.net_transfer_bb
                        };
                        let flagged =
                            cand.z_score.is_some_and(|z| z.abs() >= 2.5) || cand.constant_transfer;
                        h2h_map.insert(
                            key,
                            H2hPairStats {
                                hands: cand.h2h_pots,
                                net_k0_to_k1_bb: signed,
                                std_dev_bb: cand.transfer_std_dev_bb,
                                z_score: cand.z_score,
                                p_value: cand.p_value_two_sided,
                                chipdump_flag: flagged,
                                constant_transfer: cand.constant_transfer,
                            },
                        );
                    }
                }
                Err(
                    pd_antifraud::AntiFraudError::Stats(pd_stats::StatsError::Cancelled)
                    | pd_antifraud::AntiFraudError::Storage(pd_storage::StorageError::Cancelled),
                ) => {
                    return Err(ApiError::cancelled("similarity scan cancelled by client"));
                }
                Err(e) => {
                    return Err(ApiError::internal(format!(
                        "chipdump detector failed: {e}"
                    )));
                }
            }
        }

        let sim_cfg = SimilarityConfig {
            min_stat_opps: 5,
            min_cell_n: 3,
            min_df: 2,
            ..Default::default()
        };

        let mut pairs: Vec<SimilarityPairDto> = Vec::new();
        for i in 0..fps.len() {
            for j in (i + 1)..fps.len() {
                let a = &fps[i];
                let b = &fps[j];
                if let Some(fid) = focus_id {
                    if a.player_id != fid && b.player_id != fid {
                        continue;
                    }
                }
                let rep = compare_players(a, b, &sim_cfg);

                let comp_val = |name: &str| -> Option<f64> {
                    rep.components
                        .iter()
                        .find(|c| c.component == name)
                        .and_then(|c| c.similarity)
                };

                let mut chi2_sum = 0.0f64;
                let mut chi2_any = false;
                let mut min_p: Option<f64> = None;
                for c in &rep.components {
                    if let Some(x2) = c.chi2 {
                        chi2_sum += x2;
                        chi2_any = true;
                    }
                    if let Some(p) = c.p_value {
                        min_p = Some(min_p.map_or(p, |cur| cur.min(p)));
                    }
                }

                let key = ordered_pair(a.player_id, b.player_id);
                let (
                    shared_tables,
                    coseat_ratio,
                    h2h_hands,
                    h2h_net_a_to_b_bb,
                    h2h_transfer_std_dev_bb,
                    h2h_z_score,
                    h2h_p_value,
                    chipdump_flag,
                    constant_transfer_flag,
                ) = if req.include_detectors {
                    let (st_cnt, ratio) = coseat_map.get(&key).copied().unwrap_or((0, None));
                    if let Some(h2h) = h2h_map.get(&key) {
                        let net_a_to_b = if a.player_id == key.0 {
                            h2h.net_k0_to_k1_bb
                        } else {
                            -h2h.net_k0_to_k1_bb
                        };
                        (
                            Some(st_cnt),
                            ratio,
                            Some(h2h.hands),
                            Some(net_a_to_b),
                            h2h.std_dev_bb,
                            h2h.z_score,
                            h2h.p_value,
                            h2h.chipdump_flag,
                            h2h.constant_transfer,
                        )
                    } else {
                        (Some(st_cnt), ratio, Some(0), None, None, None, None, false, false)
                    }
                } else {
                    (None, None, None, None, None, None, None, false, false)
                };
                let overlap = compute_temporal_overlap_pct(
                    a.first_timestamp_utc,
                    a.last_timestamp_utc,
                    b.first_timestamp_utc,
                    b.last_timestamp_utc,
                );

                let mut flags = Vec::new();
                if rep.composite_similarity.is_some_and(|s| s >= 0.85) {
                    flags.push("high_similarity".to_string());
                }
                if coseat_ratio.is_some_and(|r| r >= 2.0) && shared_tables.unwrap_or(0) >= 15 {
                    flags.push("elevated_coseat".to_string());
                }
                if overlap.is_some_and(|o| o <= 5.0)
                    && rep.composite_similarity.is_some_and(|s| s >= 0.80)
                {
                    flags.push("account_change_candidate".to_string());
                }
                if chipdump_flag {
                    flags.push("h2h_transfer_anomaly".to_string());
                }
                if constant_transfer_flag {
                    flags.push("h2h_constant_transfer".to_string());
                }

                pairs.push(SimilarityPairDto {
                    player_a_id: a.player_id,
                    player_a_name: a.player_name.clone(),
                    player_b_id: b.player_id,
                    player_b_name: b.player_name.clone(),
                    overall_similarity: rep.composite_similarity,
                    components: SimilarityComponentsDto {
                        pre_stats: comp_val("pre_stats"),
                        pre_ranges: comp_val("pre_ranges"),
                        open_sizes: comp_val("open_sizes"),
                        post_stats: comp_val("post_stats"),
                        post_sizes: comp_val("post_sizes"),
                        post_by_hand: comp_val("post_by_hand"),
                    },
                    chi2_stat: if chi2_any { Some(chi2_sum) } else { None },
                    chi2_p_value: min_p,
                    thinning_null_z: None,
                    shared_tables,
                    temporal_overlap_pct: overlap,
                    h2h_hands,
                    h2h_net_a_to_b_bb,
                    h2h_transfer_std_dev_bb,
                    h2h_z_score,
                    h2h_p_value,
                    h2h_constant_transfer: constant_transfer_flag,
                    flags,
                });
            }
        }

        pairs.sort_by(|a, b| {
            let sa = a.overall_similarity.unwrap_or(-1.0);
            let sb = b.overall_similarity.unwrap_or(-1.0);
            sb.total_cmp(&sa)
                .then_with(|| b.shared_tables.unwrap_or(0).cmp(&a.shared_tables.unwrap_or(0)))
        });
        pairs.truncate(top_pairs);

        let db_uuid = db.db_uuid().to_string();
        let db_sig = db.db_snapshot_sig();
        let mut resp = SimilarityResponse {
            run_ms: t0.elapsed().as_secs_f64() * 1000.0,
            players_compared,
            pairs,
            saved_run_id: None,
            db_uuid: db_uuid.clone(),
            db_snapshot_sig: db_sig.clone(),
        };

        if req.save {
            let run_title = req
                .title
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .unwrap_or_else(|| {
                    format!(
                        "Клоны и связи · {} игроков ({} пар)",
                        resp.players_compared,
                        resp.pairs.len()
                    )
                });
            let target_folder = normalize_folder_path(req.folder.as_deref().unwrap_or(""));
            let params_val = serde_json::json!({
                "min_hands": min_hands,
                "top_pairs": top_pairs,
                "scan_limit": req.scan_limit,
                "focus_player_id": req.focus_player_id,
                "player_ids": evaluated_player_ids,
                "players_compared": resp.players_compared,
                "include_detectors": req.include_detectors,
                "filter": req.filter,
                "run_ms": resp.run_ms,
                "db_uuid": db_uuid,
                "db_snapshot_sig": db_sig,
            });
            let params_json = serde_json::to_string(&params_val)?;
            let payload_json = serde_json::to_string(&resp)?;
            let rec = db.create_research_run_in_folder(
                &run_title,
                "antifraud_similarity",
                "",
                "native_rust",
                &params_json,
                &payload_json,
                &target_folder,
            )?;
            resp.saved_run_id = Some(rec.run_id);
        }

        Ok(resp)
    })
    .await
    .map_err(|e| ApiError::internal(format!("join error: {e}")))??;

    Ok(Json(resp))
}

#[derive(Deserialize)]
pub struct SpinBlastReportRequest {
    pub player_id: u64,
    #[serde(default)]
    pub filter: Option<FilterSpec>,
    #[serde(default)]
    pub config: Option<SpinBlastConfig>,
}

pub async fn get_spin_blast_report(
    State(state): State<Arc<AppState>>,
    Json(req): Json<SpinBlastReportRequest>,
) -> ApiResult<Json<SpinBlastProfileReport>> {
    let (_p, db_arc) = state.active_db()?;
    let client_cancelled = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let _drop_guard = CancelOnDrop(client_cancelled.clone());
    let permit = state
        .heavy_query_sem
        .clone()
        .acquire_owned()
        .await
        .map_err(|_| ApiError::internal("query semaphore closed"))?;
    if client_cancelled.load(Ordering::Relaxed) {
        return Err(ApiError::cancelled("spin/blast scan cancelled by client"));
    }

    let report = tokio::task::spawn_blocking(move || -> ApiResult<SpinBlastProfileReport> {
        let _permit = permit;
        if client_cancelled.load(Ordering::Relaxed) {
            return Err(ApiError::cancelled("spin/blast scan cancelled by client"));
        }
        let mut cfg = req.config.unwrap_or_default();
        if req.filter.is_some() {
            cfg.query = build_query_filter(req.filter.as_ref())?;
        }
        let db = db_arc
            .read()
            .map_err(|_| ApiError::internal("db lock poisoned"))?;
        let is_cancelled = || client_cancelled.load(Ordering::Relaxed);
        let rep = build_spin_blast_profile_cancellable(&db, req.player_id, &cfg, &is_cancelled)?;
        Ok(rep)
    })
    .await
    .map_err(|e| ApiError::internal(format!("join error: {e}")))??;

    Ok(Json(report))
}

// ============================================================================
// Player Marks (`GET/POST /api/marks`)
// ============================================================================

#[derive(Deserialize)]
pub struct ListMarksQuery {
    pub room: Option<String>,
}

#[derive(Serialize)]
pub struct PlayerMarkDto {
    pub room: String,
    pub room_id: u8,
    pub player_name: String,
    pub mark: String,
    pub note: String,
    pub updated_at: i64,
    pub allow_ci_fallback: bool,
}

#[derive(Serialize)]
pub struct ListMarksResponse {
    pub marks: Vec<PlayerMarkDto>,
}

pub async fn list_marks(
    State(state): State<Arc<AppState>>,
    Query(q): Query<ListMarksQuery>,
) -> ApiResult<Json<ListMarksResponse>> {
    let (_p, db_arc) = state.active_db()?;
    let room_opt = match q.room.as_deref().filter(|s| !s.trim().is_empty()) {
        Some(r) => Some(parse_room(r)?),
        None => None,
    };

    let marks = tokio::task::spawn_blocking(move || -> ApiResult<Vec<PlayerMarkDto>> {
        let db = db_arc
            .read()
            .map_err(|_| ApiError::internal("db lock poisoned"))?;
        let raw_marks = db.list_player_marks(room_opt)?;
        let mut mark_ci_counts: HashMap<(u8, String), usize> = HashMap::with_capacity(raw_marks.len());
        for m in &raw_marks {
            if m.player_name.is_ascii() {
                let k = (m.room_id, m.player_name.to_ascii_lowercase());
                *mark_ci_counts.entry(k).or_insert(0) += 1;
            }
        }
        let mut out = Vec::with_capacity(raw_marks.len());
        for m in raw_marks {
            let allow_ci_fallback = if m.player_name.is_ascii() {
                let mark_cnt = mark_ci_counts
                    .get(&(m.room_id, m.player_name.to_ascii_lowercase()))
                    .copied()
                    .unwrap_or(0);
                mark_cnt <= 1 && db.player_mark_ci_fallback_allowed(m.room_id, &m.player_name)?
            } else {
                false
            };
            out.push(PlayerMarkDto {
                room: Room::from_u8(m.room_id).as_str().to_string(),
                room_id: m.room_id,
                player_name: m.player_name,
                mark: m.mark,
                note: m.note,
                updated_at: m.updated_at,
                allow_ci_fallback,
            });
        }
        Ok(out)
    })
    .await
    .map_err(|e| ApiError::internal(format!("join error: {e}")))??;

    Ok(Json(ListMarksResponse { marks }))
}

#[derive(Deserialize)]
pub struct UpsertMarkRequest {
    pub room: String,
    pub player_name: String,
    pub mark: String,
    #[serde(default)]
    pub note: String,
}

pub async fn upsert_mark(
    State(state): State<Arc<AppState>>,
    Json(req): Json<UpsertMarkRequest>,
) -> ApiResult<Json<serde_json::Value>> {
    let room = parse_room(&req.room)?;
    let player_name = req.player_name.trim().to_string();
    if player_name.is_empty() {
        return Err(ApiError::bad_request("player_name cannot be empty"));
    }
    let mark = req.mark.trim().to_ascii_lowercase();
    if !matches!(mark.as_str(), "review" | "false" | "flagged" | "clear") {
        return Err(ApiError::bad_request(
            "mark must be one of: 'review', 'false', 'flagged', 'clear'",
        ));
    }
    let note = req.note;
    let (_p, db_arc) = state.active_db()?;

    let val = tokio::task::spawn_blocking(move || -> ApiResult<serde_json::Value> {
        let mut db = db_arc
            .write()
            .map_err(|_| ApiError::internal("db lock poisoned"))?;
        if mark == "clear" {
            let deleted = db.delete_player_mark(room, &player_name)?;
            Ok(serde_json::json!({
                "deleted": deleted,
                "room": room.as_str(),
                "player_name": player_name
            }))
        } else {
            let rec = db.upsert_player_mark(room, &player_name, &mark, &note)?;
            let allow_ci_fallback = if rec.player_name.is_ascii() {
                let target_lower = rec.player_name.to_ascii_lowercase();
                let mark_cnt = db
                    .list_player_marks(Some(room))?
                    .into_iter()
                    .filter(|m| m.player_name.is_ascii() && m.player_name.to_ascii_lowercase() == target_lower)
                    .count();
                mark_cnt <= 1 && db.player_mark_ci_fallback_allowed(rec.room_id, &rec.player_name)?
            } else {
                false
            };
            Ok(serde_json::to_value(PlayerMarkDto {
                room: Room::from_u8(rec.room_id).as_str().to_string(),
                room_id: rec.room_id,
                player_name: rec.player_name,
                mark: rec.mark,
                note: rec.note,
                updated_at: rec.updated_at,
                allow_ci_fallback,
            })?)
        }
    })
    .await
    .map_err(|e| ApiError::internal(format!("join error: {e}")))??;

    Ok(Json(val))
}
