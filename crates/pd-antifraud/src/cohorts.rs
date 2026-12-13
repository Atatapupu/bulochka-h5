//! Dynamic Cohort rule AST, expression parser (`hands >= 500 AND VPIP > 25 AND PFR <= 22`),
//! direct `.pddb` evaluator, and persistence into `meta.sqlite::cohorts`.

use crate::error::{AntiFraudError, Result};
use crate::layers::{antifraud_registry, LayerOp};
use pd_model::Room;
use pd_stats::{QueryFilter, StatEngine, StatRegistry, StatResult};
use pd_storage::{CohortRecord, Database};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};

/// Which metric of a stat a dynamic cohort predicate compares against.
#[derive(Copy, Clone, Debug, Default, Eq, PartialEq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CohortMetric {
    /// Primary stat value (`pct` for frequency stats, `value` for mean/count/expression stats).
    #[default]
    Value,
    Actions,
    Opps,
    NetBb,
    EvNetBb,
    EvFromNodeBb,
}

/// Declarative dynamic cohort rule AST.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum CohortRule {
    All {
        rules: Vec<CohortRule>,
    },
    Any {
        rules: Vec<CohortRule>,
    },
    Not {
        rule: Box<CohortRule>,
    },
    Hands {
        op: LayerOp,
        value: u64,
    },
    Stat {
        stat_id: String,
        #[serde(default)]
        metric: CohortMetric,
        op: LayerOp,
        value: f64,
        #[serde(default)]
        min_opps: u64,
    },
    RoomIn {
        rooms: Vec<Room>,
    },
    MarkIn {
        marks: Vec<String>,
    },
}

impl CohortRule {
    pub fn collect_stat_ids(&self, out: &mut Vec<String>, seen: &mut HashSet<String>) {
        match self {
            Self::All { rules } | Self::Any { rules } => {
                for r in rules {
                    r.collect_stat_ids(out, seen);
                }
            }
            Self::Not { rule } => rule.collect_stat_ids(out, seen),
            Self::Stat { stat_id, .. } => {
                if seen.insert(stat_id.clone()) {
                    out.push(stat_id.clone());
                }
            }
            Self::Hands { .. } | Self::RoomIn { .. } | Self::MarkIn { .. } => {}
        }
    }

    /// Extract a conservative minimum hand floor from top-level `All` / `Hands` nodes for O(1) pruning.
    pub fn min_hands_lower_bound(&self) -> u64 {
        match self {
            Self::Hands { op, value } => match op {
                LayerOp::Ge | LayerOp::Eq => *value,
                LayerOp::Gt => value.saturating_add(1),
                _ => 0,
            },
            Self::All { rules } => rules
                .iter()
                .map(Self::min_hands_lower_bound)
                .max()
                .unwrap_or(0),
            _ => 0,
        }
    }

    /// Returns `true` if any node in this rule tree references `MarkIn`.
    fn uses_marks(&self) -> bool {
        match self {
            Self::MarkIn { .. } => true,
            Self::All { rules } | Self::Any { rules } => rules.iter().any(Self::uses_marks),
            Self::Not { rule } => rule.uses_marks(),
            Self::Hands { .. } | Self::Stat { .. } | Self::RoomIn { .. } => false,
        }
    }

    /// Extract a conservative top-level allowed room set from `RoomIn` / `All` nodes for O(1) pruning.
    fn top_level_allowed_rooms(&self) -> Option<HashSet<Room>> {
        match self {
            Self::RoomIn { rooms } => Some(rooms.iter().copied().collect()),
            Self::All { rules } => {
                let mut acc: Option<HashSet<Room>> = None;
                for r in rules {
                    if let Some(sub) = r.top_level_allowed_rooms() {
                        acc = Some(match acc {
                            None => sub,
                            Some(cur) => cur.intersection(&sub).copied().collect(),
                        });
                    }
                }
                acc
            }
            _ => None,
        }
    }

    fn eval(
        &self,
        hands: u64,
        room: Room,
        mark: Option<&str>,
        stats: &HashMap<String, StatResult>,
    ) -> bool {
        match self {
            Self::All { rules } => rules.iter().all(|r| r.eval(hands, room, mark, stats)),
            Self::Any { rules } => rules.iter().any(|r| r.eval(hands, room, mark, stats)),
            Self::Not { rule } => !rule.eval(hands, room, mark, stats),
            Self::Hands { op, value } => op.eval(hands as f64, *value as f64) == Some(true),
            Self::RoomIn { rooms } => rooms.contains(&room),
            Self::MarkIn { marks } => mark.is_some_and(|m| {
                marks.iter().any(|allowed| allowed.eq_ignore_ascii_case(m))
            }),
            Self::Stat {
                stat_id,
                metric,
                op,
                value,
                min_opps,
            } => {
                let Some(res) = stats.get(stat_id) else {
                    return false;
                };
                if res.opps < *min_opps {
                    return false;
                }
                let actual = match metric {
                    CohortMetric::Value => res.pct.or(res.value),
                    CohortMetric::Actions => Some(res.actions as f64),
                    CohortMetric::Opps => Some(res.opps as f64),
                    CohortMetric::NetBb => Some(res.net_bb_total),
                    CohortMetric::EvNetBb => Some(res.ev_net_bb_total),
                    CohortMetric::EvFromNodeBb => Some(res.ev_from_node_bb_total),
                };
                actual.and_then(|v| op.eval(v, *value)) == Some(true)
            }
        }
    }
}

/// Parse a readable boolean rule expression into `CohortRule`, e.g.:
/// `"hands >= 500 AND VPIP > 25 AND (PFR >= 18 OR 3Bet >= 8) AND NOT Limp > 10"`.
pub fn parse_cohort_rule_expr(input: &str) -> Result<CohortRule> {
    let tokens = tokenize_rule(input)?;
    if tokens.is_empty() {
        return Err(AntiFraudError::InvalidCohortRule("empty rule expression".into()));
    }
    let mut parser = RuleParser { tokens: &tokens, pos: 0 };
    let rule = parser.parse_or()?;
    if parser.pos < parser.tokens.len() {
        return Err(AntiFraudError::InvalidCohortRule(format!(
            "unexpected trailing token {:?}",
            parser.tokens[parser.pos]
        )));
    }
    Ok(rule)
}

#[derive(Clone, Debug, PartialEq)]
enum Tok {
    LParen,
    RParen,
    And,
    Or,
    Not,
    Op(LayerOp),
    Ident(String),
    Number(f64),
}

fn tokenize_rule(s: &str) -> Result<Vec<Tok>> {
    let bytes = s.as_bytes();
    let mut i = 0usize;
    let mut out = Vec::new();
    while i < bytes.len() {
        let b = bytes[i];
        if b.is_ascii_whitespace() {
            i += 1;
            continue;
        }
        if b == b'(' {
            out.push(Tok::LParen);
            i += 1;
            continue;
        }
        if b == b')' {
            out.push(Tok::RParen);
            i += 1;
            continue;
        }
        if i + 1 < bytes.len() {
            // Compare bytes: slicing `s` here would panic inside a multibyte char.
            let two = &bytes[i..i + 2];
            match two {
                b"<=" => {
                    out.push(Tok::Op(LayerOp::Le));
                    i += 2;
                    continue;
                }
                b">=" => {
                    out.push(Tok::Op(LayerOp::Ge));
                    i += 2;
                    continue;
                }
                b"==" => {
                    out.push(Tok::Op(LayerOp::Eq));
                    i += 2;
                    continue;
                }
                b"!=" => {
                    out.push(Tok::Op(LayerOp::Ne));
                    i += 2;
                    continue;
                }
                b"&&" => {
                    out.push(Tok::And);
                    i += 2;
                    continue;
                }
                b"||" => {
                    out.push(Tok::Or);
                    i += 2;
                    continue;
                }
                _ => {}
            }
        }
        match b {
            b'<' => {
                out.push(Tok::Op(LayerOp::Lt));
                i += 1;
                continue;
            }
            b'>' => {
                out.push(Tok::Op(LayerOp::Gt));
                i += 1;
                continue;
            }
            b'=' => {
                out.push(Tok::Op(LayerOp::Eq));
                i += 1;
                continue;
            }
            b'"' | b'\'' => {
                let quote = b;
                i += 1;
                let start = i;
                while i < bytes.len() && bytes[i] != quote {
                    i += 1;
                }
                if i >= bytes.len() {
                    return Err(AntiFraudError::InvalidCohortRule("unclosed quoted stat name".into()));
                }
                out.push(Tok::Ident(s[start..i].to_string()));
                i += 1;
                continue;
            }
            _ => {}
        }

        // Number (optional leading '-' followed by digit)
        if b.is_ascii_digit()
            || (b == b'-' && i + 1 < bytes.len() && bytes[i + 1].is_ascii_digit())
        {
            let start = i;
            if b == b'-' {
                i += 1;
            }
            while i < bytes.len() && (bytes[i].is_ascii_digit() || bytes[i] == b'.') {
                i += 1;
            }
            // If immediately followed by letters (like `3Bet` or `4Bet`), treat as identifier!
            if i < bytes.len() && (bytes[i].is_ascii_alphabetic() || bytes[i] == b'_') {
                while i < bytes.len()
                    && (bytes[i].is_ascii_alphanumeric()
                        || matches!(bytes[i], b'_' | b'-' | b'.' | b'$' | b'+'))
                {
                    i += 1;
                }
                out.push(Tok::Ident(s[start..i].to_string()));
            } else {
                let n: f64 = s[start..i].parse().map_err(|_| {
                    AntiFraudError::InvalidCohortRule(format!("invalid number '{}'", &s[start..i]))
                })?;
                out.push(Tok::Number(n));
            }
            continue;
        }

        // Identifier
        if b.is_ascii_alphabetic() || b == b'_' {
            let start = i;
            while i < bytes.len()
                && (bytes[i].is_ascii_alphanumeric()
                    || matches!(bytes[i], b'_' | b'-' | b'.' | b'$' | b'+'))
            {
                i += 1;
            }
            let word = &s[start..i];
            match word.to_ascii_uppercase().as_str() {
                "AND" => out.push(Tok::And),
                "OR" => out.push(Tok::Or),
                "NOT" => out.push(Tok::Not),
                _ => out.push(Tok::Ident(word.to_string())),
            }
            continue;
        }

        return Err(AntiFraudError::InvalidCohortRule(format!(
            "unexpected character '{}' in cohort rule",
            s[i..].chars().next().unwrap_or('?')
        )));
    }
    Ok(out)
}

struct RuleParser<'a> {
    tokens: &'a [Tok],
    pos: usize,
}

impl<'a> RuleParser<'a> {
    fn peek(&self) -> Option<&Tok> {
        self.tokens.get(self.pos)
    }

    fn parse_or(&mut self) -> Result<CohortRule> {
        let mut items = vec![self.parse_and()?];
        while self.peek() == Some(&Tok::Or) {
            self.pos += 1;
            items.push(self.parse_and()?);
        }
        if items.len() == 1 {
            Ok(items.pop().unwrap())
        } else {
            Ok(CohortRule::Any { rules: items })
        }
    }

    fn parse_and(&mut self) -> Result<CohortRule> {
        let mut items = vec![self.parse_unary()?];
        while self.peek() == Some(&Tok::And) {
            self.pos += 1;
            items.push(self.parse_unary()?);
        }
        if items.len() == 1 {
            Ok(items.pop().unwrap())
        } else {
            Ok(CohortRule::All { rules: items })
        }
    }

    fn parse_unary(&mut self) -> Result<CohortRule> {
        if self.peek() == Some(&Tok::Not) {
            self.pos += 1;
            let inner = self.parse_unary()?;
            return Ok(CohortRule::Not {
                rule: Box::new(inner),
            });
        }
        if self.peek() == Some(&Tok::LParen) {
            self.pos += 1;
            let inner = self.parse_or()?;
            if self.peek() != Some(&Tok::RParen) {
                return Err(AntiFraudError::InvalidCohortRule("missing closing ')'".into()));
            }
            self.pos += 1;
            return Ok(inner);
        }
        self.parse_atom()
    }

    fn parse_atom(&mut self) -> Result<CohortRule> {
        let ident = match self.peek().cloned() {
            Some(Tok::Ident(s)) => {
                self.pos += 1;
                s
            }
            other => {
                return Err(AntiFraudError::InvalidCohortRule(format!(
                    "expected stat or field identifier, got {other:?}"
                )));
            }
        };
        let op = match self.peek().cloned() {
            Some(Tok::Op(o)) => {
                self.pos += 1;
                o
            }
            other => {
                return Err(AntiFraudError::InvalidCohortRule(format!(
                    "expected comparison operator after '{ident}', got {other:?}"
                )));
            }
        };
        let val = match self.peek().cloned() {
            Some(Tok::Number(n)) => {
                self.pos += 1;
                n
            }
            other => {
                return Err(AntiFraudError::InvalidCohortRule(format!(
                    "expected numeric threshold after '{ident}', got {other:?}"
                )));
            }
        };

        if ident.eq_ignore_ascii_case("hands") {
            return Ok(CohortRule::Hands {
                op,
                value: val.max(0.0).round() as u64,
            });
        }

        // Optional suffix syntax: `VPIP.opps >= 50` or `CBET_FLOP.ev_node > 0`
        let (stat_id, metric) = if let Some((base, suffix)) = ident.rsplit_once('.') {
            match suffix.to_ascii_lowercase().as_str() {
                "actions" | "cases" => (base.to_string(), CohortMetric::Actions),
                "opps" => (base.to_string(), CohortMetric::Opps),
                "net_bb" => (base.to_string(), CohortMetric::NetBb),
                "ev_bb" | "ev_net_bb" => (base.to_string(), CohortMetric::EvNetBb),
                "ev_node" | "ev_from_node_bb" => (base.to_string(), CohortMetric::EvFromNodeBb),
                _ => (ident, CohortMetric::Value),
            }
        } else {
            (ident, CohortMetric::Value)
        };

        Ok(CohortRule::Stat {
            stat_id,
            metric,
            op,
            value: val,
            min_opps: 0,
        })
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CohortMemberSummary {
    pub player_id: u64,
    pub player_name: String,
    pub room: String,
    pub hands: u64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CohortEvalReport {
    pub name: String,
    pub rule: CohortRule,
    pub players_scanned: u64,
    pub players_matched: usize,
    pub membership_hash: String,
    pub member_ids: Vec<u64>,
    pub members: Vec<CohortMemberSummary>,
    pub saved_record: Option<CohortRecord>,
}

/// Evaluate a dynamic `CohortRule` directly against `.pddb` (without mutating `db`).
pub fn evaluate_dynamic_cohort(
    db: &Database,
    name: impl Into<String>,
    rule: &CohortRule,
    query: &QueryFilter,
    registry_override: Option<&StatRegistry>,
) -> Result<CohortEvalReport> {
    evaluate_dynamic_cohort_cancellable(db, name, rule, query, registry_override, &|| false)
}

/// Cancellable variant of [`evaluate_dynamic_cohort`].
pub fn evaluate_dynamic_cohort_cancellable<F>(
    db: &Database,
    name: impl Into<String>,
    rule: &CohortRule,
    query: &QueryFilter,
    registry_override: Option<&StatRegistry>,
    is_cancelled: &F,
) -> Result<CohortEvalReport>
where
    F: Fn() -> bool + Sync,
{
    if is_cancelled() {
        return Err(AntiFraudError::Stats(pd_stats::StatsError::Cancelled));
    }
    let name = name.into();
    let default_reg = antifraud_registry();
    let reg = registry_override.unwrap_or(&default_reg);

    let mut stat_ids_owned = Vec::new();
    let mut seen = HashSet::new();
    rule.collect_stat_ids(&mut stat_ids_owned, &mut seen);
    for sid in &stat_ids_owned {
        if reg.get(sid).is_none() {
            return Err(AntiFraudError::InvalidCohortRule(format!(
                "unknown stat '{sid}' referenced in cohort rule"
            )));
        }
    }
    let stat_ids: Vec<&str> = stat_ids_owned.iter().map(String::as_str).collect();

    let min_hands_floor = rule.min_hands_lower_bound();
    let allowed_rooms = rule.top_level_allowed_rooms();
    let all_players = db.list_players(None, None, 1_000_000, 0)?;
    let players_scanned = all_players.len() as u64;

    let marks_map: HashMap<(u8, String), String> = if rule.uses_marks() {
        db.list_player_marks(None)?
            .into_iter()
            .map(|m| ((m.room_id, m.player_name.to_lowercase()), m.mark))
            .collect()
    } else {
        HashMap::new()
    };

    // Pre-filter on O(1) hand count floor and top-level room constraints before entering StatVM
    let pre_candidates: Vec<_> = all_players
        .into_iter()
        .filter_map(|p| {
            if let Some(ref rooms) = allowed_rooms {
                if !rooms.contains(&Room::from_u8(p.room_id)) {
                    return None;
                }
            }
            let hc = db.player_hand_count(p.player_id);
            if hc >= min_hands_floor {
                Some((p, hc))
            } else {
                None
            }
        })
        .collect();

    let candidate_ids: HashSet<u64> = pre_candidates.iter().map(|(p, _)| p.player_id).collect();
    let filtered_query = !query.is_unfiltered_for_summary();
    let mut eval_ids: Vec<&str> = stat_ids.clone();
    let use_filtered_hands = filtered_query && reg.get("HANDS").is_some();
    if use_filtered_hands && !eval_ids.iter().any(|&s| s.eq_ignore_ascii_case("HANDS")) {
        eval_ids.push("HANDS");
    }

    let mut stats_by_player: HashMap<u64, HashMap<String, StatResult>> =
        if eval_ids.is_empty() || candidate_ids.is_empty() {
            HashMap::new()
        } else {
            StatEngine::compute_per_player_cancellable(
                db,
                reg,
                query,
                &eval_ids,
                0,
                Some(&candidate_ids),
                is_cancelled,
            )?
        };

    let mut matched: Vec<CohortMemberSummary> = Vec::new();
    for (p, hc) in pre_candidates {
        if is_cancelled() {
            return Err(AntiFraudError::Stats(pd_stats::StatsError::Cancelled));
        }
        let stats = stats_by_player.remove(&p.player_id).unwrap_or_default();
        let eff_hc = if use_filtered_hands {
            stats
                .iter()
                .find(|(k, _)| k.eq_ignore_ascii_case("HANDS"))
                .map_or(0, |(_, r)| r.opps)
        } else {
            hc
        };
        if filtered_query && eff_hc == 0 {
            continue;
        }
        let room = Room::from_u8(p.room_id);
        let mark = marks_map
            .get(&(p.room_id, p.name.to_lowercase()))
            .map(String::as_str);
        if rule.eval(eff_hc, room, mark, &stats) {
            matched.push(CohortMemberSummary {
                player_id: p.player_id,
                player_name: p.name,
                room: room.as_str().to_string(),
                hands: eff_hc,
            });
        }
    }

    matched.sort_by(|a, b| b.hands.cmp(&a.hands).then_with(|| a.player_id.cmp(&b.player_id)));
    let member_ids: Vec<u64> = matched.iter().map(|m| m.player_id).collect();
    let membership_hash = Database::compute_membership_hash(&member_ids);

    Ok(CohortEvalReport {
        name,
        rule: rule.clone(),
        players_scanned,
        players_matched: member_ids.len(),
        membership_hash,
        member_ids,
        members: matched,
        saved_record: None,
    })
}

/// Evaluate a dynamic `CohortRule` against `.pddb` AND persist/upsert its membership into `meta.sqlite::cohorts`.
pub fn evaluate_and_save_dynamic_cohort(
    db: &mut Database,
    name: impl Into<String>,
    rule: &CohortRule,
    query: &QueryFilter,
    registry_override: Option<&StatRegistry>,
) -> Result<CohortEvalReport> {
    evaluate_and_save_dynamic_cohort_cancellable(
        db,
        name,
        rule,
        query,
        registry_override,
        &|| false,
    )
}

/// Cancellable variant of [`evaluate_and_save_dynamic_cohort`].
pub fn evaluate_and_save_dynamic_cohort_cancellable<F>(
    db: &mut Database,
    name: impl Into<String>,
    rule: &CohortRule,
    query: &QueryFilter,
    registry_override: Option<&StatRegistry>,
    is_cancelled: &F,
) -> Result<CohortEvalReport>
where
    F: Fn() -> bool + Sync,
{
    let name = name.into();
    let mut report = evaluate_dynamic_cohort_cancellable(
        db,
        &name,
        rule,
        query,
        registry_override,
        is_cancelled,
    )?;
    if is_cancelled() {
        return Err(AntiFraudError::Stats(pd_stats::StatsError::Cancelled));
    }
    let rule_json = serde_json::to_string(rule)?;
    let members_json = serde_json::to_string(&report.member_ids)?;

    let saved = if let Some(existing) = db.get_cohort_by_name(&name)? {
        db.update_cohort(
            existing.cohort_id,
            &name,
            "dynamic",
            &rule_json,
            &report.membership_hash,
            &members_json,
        )?;
        db.get_cohort(existing.cohort_id)?
    } else {
        Some(db.create_cohort(
            &name,
            "dynamic",
            &rule_json,
            &report.membership_hash,
            &members_json,
        )?)
    };
    report.saved_record = saved;
    Ok(report)
}
