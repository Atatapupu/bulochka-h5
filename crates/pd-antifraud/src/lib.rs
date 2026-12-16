//! PokerDesk AntiFraud, Dynamic Cohorts, and Research Run engine.
//!
//! Includes:
//! - Declarative `Reduce -> Prove -> Veto` profile engine (PopupStudio JSON + free-axis rules),
//! - 6-component pairwise player similarity + Pearson Chi-squared mixed-cell test + `thinning_null`,
//! - Behavioral detectors (`coseat`, `account_change`, `chipdump` / `softplay`),
//! - Dynamic Cohort rule evaluator + `meta.sqlite::cohorts` persistence,
//! - Research Run builders (`spot_map`, `subjects_compare`) + `meta.sqlite::research_runs` persistence.
//!
//! Strictly NO medians anywhere (only Mean / Sum / n / Min..Max / sigma) and NO auto-labeling "bot".

pub mod behavioral;
pub mod cohorts;
pub mod error;
pub mod layers;
pub mod research;
pub mod similarity;
pub mod spin_blast;
pub mod stats_math;

pub use behavioral::{
    detect_account_changes, detect_chipdump_softplay, detect_chipdump_softplay_cancellable,
    detect_coseat, detect_coseat_cancellable, AccountChangeCandidate, AccountChangeConfig,
    AccountChangeReport, ChipdumpCandidate, ChipdumpSoftplayConfig, ChipdumpSoftplayReport,
    CoseatComponent, CoseatConfig, CoseatEdge, CoseatReport, SoftplayCandidate,
};
pub use cohorts::{
    evaluate_and_save_dynamic_cohort, evaluate_and_save_dynamic_cohort_cancellable,
    evaluate_dynamic_cohort, evaluate_dynamic_cohort_cancellable, parse_cohort_rule_expr,
    CohortEvalReport, CohortMemberSummary, CohortMetric, CohortRule,
};
pub use error::{AntiFraudError, Result};
pub use layers::{
    antifraud_registry, builtin_profiles, compile_profile, evaluate_layers,
    evaluate_player_portrait, evaluate_player_portrait_cancellable,
    evaluate_player_portrait_with_pack_cancellable, extract_profile_values, extract_value,
    load_or_builtin_profile, run_profile, run_profile_cancellable, validate_profile,
    validate_profile_against_registry, AntiFraudProfile, AntiFraudRunReport, CompiledProfile,
    LayerOp, LayerRule, LayerVerdict, LegacyMttThresholds, LegacyProveB, PlayerLayerVerdict,
    PlayerPortrait, PortraitAxisValue, ProfileAxisMeta, ProfileLayers, RunProfileOptions, ShareSpec,
    ValueSpec, ValueSpecObj,
};
pub use research::{
    build_spot_map, build_subjects_compare, build_subjects_compare_cancellable, save_research_run,
    CompareStatRowSpec, CompareSubjectSpec, ResearchCell, SpotMapAxisItem, SpotMapBinding,
    SpotMapPayload, SpotMapSpec, SubjectsComparePayload, SubjectsCompareRow, SubjectsCompareSpec,
};
pub use similarity::{
    chi2_mixed_cells, compare_players, compare_players_in_db, extract_fingerprints_batch,
    extract_fingerprints_batch_cancellable, extract_player_fingerprint,
    extract_player_fingerprint_cancellable, thin_cells_to_match, thinning_null_test,
    ComponentSimilarity, MixedCellTestResult, PairwiseSimilarityReport, PlayerFingerprint,
    SimilarityConfig, ThinningConfig, ThinningModule, ThinningNullReport, POST_STAT_KEYS,
    PRE_STAT_KEYS,
};
pub use spin_blast::{
    build_spin_analytics_report_cancellable, build_spin_blast_profile,
    build_spin_blast_profile_cancellable, matrix_169_label, SpinAnalyticsReport,
    SpinBlastComboEntropy, SpinBlastConfig, SpinBlastGameChain, SpinBlastProfileReport,
    SpinBlastSpotBucket, SpinBuyinRow, SpinFinancialSummary, SpinGameRow, SpinMultiplierRow,
    SpinPhaseSplit, SpinStackBracketRow,
};
pub use stats_math::{
    chi2_sf, ln_gamma, normal_p_two_sided, round_opt, sample_hypergeometric,
    sample_multivariate_hypergeometric, HonestSummary, SplitMix64,
};

/// Paginate `Database::list_players` in bounded batches so pools with >1M players never truncate.
pub(crate) fn list_all_players_paginated(
    db: &pd_storage::Database,
    room_filter: Option<pd_model::Room>,
) -> std::result::Result<Vec<pd_storage::PlayerInfo>, pd_storage::StorageError> {
    const PAGE: usize = 100_000;
    let mut out = Vec::new();
    let mut offset = 0usize;
    loop {
        let batch = db.list_players(room_filter, None, PAGE, offset)?;
        let got = batch.len();
        out.extend(batch);
        if got < PAGE {
            break;
        }
        offset = offset.saturating_add(got);
    }
    Ok(out)
}

/// Exact-first, unambiguous-case-insensitive lookup for human player marks within each room.
pub(crate) struct PlayerMarkLookup {
    exact: std::collections::HashMap<u8, std::collections::HashMap<String, (String, String)>>,
    ci: std::collections::HashMap<
        u8,
        std::collections::HashMap<String, Option<(String, String, String)>>,
    >,
    player_ci_counts: std::collections::HashMap<u8, std::collections::HashMap<String, usize>>,
}

impl PlayerMarkLookup {
    /// Build from `list_player_marks` (ordered `updated_at DESC`) plus room candidate players.
    pub fn from_records_with_players(
        records: Vec<pd_storage::PlayerMarkRecord>,
        players: &[pd_storage::PlayerInfo],
    ) -> Self {
        use std::collections::{hash_map::Entry, HashMap};

        let mut player_ci_counts: HashMap<u8, HashMap<String, usize>> = HashMap::new();
        for p in players {
            if !p.name.is_ascii() {
                continue;
            }
            *player_ci_counts
                .entry(p.room_id)
                .or_default()
                .entry(p.name.to_ascii_lowercase())
                .or_insert(0) += 1;
        }

        let mut exact: HashMap<u8, HashMap<String, (String, String)>> = HashMap::new();
        let mut ci: HashMap<u8, HashMap<String, Option<(String, String, String)>>> =
            HashMap::new();

        for m in records {
            // Keep first-seen record per exact name (`list_player_marks` sorts `updated_at DESC`).
            exact
                .entry(m.room_id)
                .or_default()
                .entry(m.player_name.clone())
                .or_insert_with(|| (m.mark.clone(), m.note.clone()));

            if m.player_name.is_ascii() {
                let lower = m.player_name.to_ascii_lowercase();
                let ci_room = ci.entry(m.room_id).or_default();
                match ci_room.entry(lower) {
                    Entry::Vacant(e) => {
                        e.insert(Some((m.player_name, m.mark, m.note)));
                    }
                    Entry::Occupied(mut e) => {
                        if let Some((ref existing_name, _, _)) = *e.get() {
                            if existing_name != &m.player_name {
                                *e.get_mut() = None;
                            }
                        }
                    }
                }
            }
        }

        Self {
            exact,
            ci,
            player_ci_counts,
        }
    }

    pub fn get(&self, room_id: u8, player_name: &str) -> Option<(&str, &str)> {
        if let Some((mark, note)) = self
            .exact
            .get(&room_id)
            .and_then(|room_map| room_map.get(player_name))
        {
            return Some((mark.as_str(), note.as_str()));
        }
        if !player_name.is_ascii() {
            return None;
        }
        let lower = player_name.to_ascii_lowercase();
        if self
            .player_ci_counts
            .get(&room_id)
            .and_then(|counts| counts.get(&lower))
            .copied()
            .unwrap_or(0)
            > 1
        {
            return None;
        }
        self.ci
            .get(&room_id)
            .and_then(|room_map| room_map.get(&lower))
            .and_then(|v| v.as_ref())
            .map(|(_, mark, note)| (mark.as_str(), note.as_str()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use pd_model::{
        canonicalize_and_verify, ActionKind, BoardSet, CanonicalHand, Card, Currency, GameFormat,
        GameType, HoleCards, RawEvent, RawParsedHand, RawSeat, Room, Street,
    };
    use pd_stats::{default_registry, QueryFilter, Subject};
    use pd_storage::Database;
    use std::collections::BTreeMap;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    static TEST_SEQ: AtomicU64 = AtomicU64::new(1);

    struct TempDb(PathBuf);
    impl TempDb {
        fn new(tag: &str) -> Self {
            let n = TEST_SEQ.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!(
                "pd_af_test_{tag}_{}_{n}.pddb",
                std::process::id()
            ));
            let _ = std::fs::remove_dir_all(&dir);
            Self(dir)
        }
    }
    impl Drop for TempDb {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn raise_ev(seat: u8, street: Street, to_amount: i64) -> RawEvent {
        RawEvent {
            actor_seat: seat,
            street,
            action: ActionKind::Raise,
            amount: to_amount,
            is_raise_to: true,
            is_allin_marked: false,
            board_idx: 0,
            time_ms: 0,
            synthesized: false,
        }
    }

    fn mk_hu_hand(
        id: &str,
        ts: i64,
        p1: &str,
        p1_cards: &str,
        p2: &str,
        p2_cards: &str,
        p1_raises: bool,
        p1_wins: bool,
        p1_open_to: i64,
        flop_bet: Option<i64>,
    ) -> CanonicalHand {
        let bb = 10_000i64;
        let sb = 5_000i64;
        let mut events = vec![
            RawEvent::simple(1, Street::Preflop, ActionKind::PostSb, sb),
            RawEvent::simple(2, Street::Preflop, ActionKind::PostBb, bb),
        ];
        if p1_raises {
            events.push(raise_ev(1, Street::Preflop, p1_open_to));
            events.push(RawEvent::simple(2, Street::Preflop, ActionKind::Call, p1_open_to - bb));
            let pot_flop = p1_open_to * 2;
            if let Some(bet) = flop_bet {
                events.push(RawEvent::simple(2, Street::Flop, ActionKind::Check, 0));
                events.push(RawEvent::simple(1, Street::Flop, ActionKind::Bet, bet));
                if p1_wins {
                    events.push(RawEvent::simple(2, Street::Flop, ActionKind::Fold, 0));
                    events.push(RawEvent::simple(1, Street::Flop, ActionKind::UncalledReturn, bet));
                    events.push(RawEvent::simple(1, Street::Flop, ActionKind::Collect, pot_flop));
                } else {
                    events.push(RawEvent::simple(2, Street::Flop, ActionKind::Call, bet));
                    events.push(RawEvent::simple(2, Street::Turn, ActionKind::Check, 0));
                    events.push(RawEvent::simple(1, Street::Turn, ActionKind::Check, 0));
                    events.push(RawEvent::simple(2, Street::River, ActionKind::Check, 0));
                    events.push(RawEvent::simple(1, Street::River, ActionKind::Check, 0));
                    events.push(RawEvent::simple(
                        2,
                        Street::Showdown,
                        ActionKind::Collect,
                        pot_flop + bet * 2,
                    ));
                }
            } else {
                // Checked down to showdown
                events.push(RawEvent::simple(2, Street::Flop, ActionKind::Check, 0));
                events.push(RawEvent::simple(1, Street::Flop, ActionKind::Check, 0));
                events.push(RawEvent::simple(2, Street::Turn, ActionKind::Check, 0));
                events.push(RawEvent::simple(1, Street::Turn, ActionKind::Check, 0));
                events.push(RawEvent::simple(2, Street::River, ActionKind::Check, 0));
                events.push(RawEvent::simple(1, Street::River, ActionKind::Check, 0));
                let winner = if p1_wins { 1 } else { 2 };
                events.push(RawEvent::simple(
                    winner,
                    Street::Showdown,
                    ActionKind::Collect,
                    pot_flop,
                ));
            }
        } else {
            events.push(RawEvent::simple(1, Street::Preflop, ActionKind::Fold, 0));
            events.push(RawEvent::simple(2, Street::Preflop, ActionKind::UncalledReturn, sb));
            events.push(RawEvent::simple(2, Street::Preflop, ActionKind::Collect, sb * 2));
        }

        let mut bs = BoardSet::EMPTY;
        if p1_raises {
            let cards: Vec<Card> = ["Jd", "8d", "4c", "9s", "3h"]
                .iter()
                .map(|c| Card::parse(c).unwrap())
                .collect();
            bs.set_board(0, &cards);
        }

        let raw = RawParsedHand {
            room: Room::Poker888,
            room_hand_id: id.into(),
            tournament_id: None,
            table_name: "T1".into(),
            game_type: GameType::Nlh,
            format: GameFormat::Cash,
            currency: Currency::Usd,
            table_max: 2,
            button_seat: 1,
            timestamp_utc: ts,
            sb_units: sb,
            bb_units: bb,
            ante_units: 0,
            straddle_units: 0,
            buyin_cents: 0,
            bounty_pool_cents: 0,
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
            buyin_currency: pd_model::Currency::Chips,
            buyin_known: false,
            fixed_short_bb: false,
            seats: vec![
                RawSeat {
                    seat_no: 1,
                    player_name: p1.into(),
                    starting_stack: 100 * bb,
                    bounty: 0,
                    hole_cards: HoleCards::parse_tokens(p1_cards),
                    is_hero: true,
                    is_sitting_out: false,
                    showed_hand: p1_raises,
                    mucked_hand: false,
                },
                RawSeat {
                    seat_no: 2,
                    player_name: p2.into(),
                    starting_stack: 100 * bb,
                    bounty: 0,
                    hole_cards: HoleCards::parse_tokens(p2_cards),
                    is_hero: false,
                    is_sitting_out: false,
                    showed_hand: p1_raises,
                    mucked_hand: false,
                },
            ],
            events,
            boards: bs,
            raw_text: format!("Hand #{id}"),
        };
        canonicalize_and_verify(raw, 0, 0).expect("hand verifies")
    }

    #[test]
    fn reduce_prove_veto_legacy_wpn_v2_v4_and_custom_json() {
        let profiles = builtin_profiles();
        assert!(profiles.len() >= 3);
        let v4 = load_or_builtin_profile("wpn-mtt-v4").unwrap();
        let compiled = compile_profile(&v4).unwrap();

        // Case 1: Passes Reduce + ProveA + 0 Veto
        let mut vals = BTreeMap::new();
        vals.insert("dist".into(), Some(310.0));
        vals.insert("rivgap".into(), Some(9.2));
        vals.insert("ai".into(), Some(1.8));
        vals.insert("r025".into(), Some(1.5));
        vals.insert("hj".into(), Some(31.0));
        vals.insert("delay".into(), Some(30.0));
        vals.insert("probe".into(), Some(32.0));
        vals.insert("limp".into(), Some(1.0));
        let verdict = evaluate_layers(&vals, &compiled.layers);
        assert!(verdict.reduce);
        assert!(verdict.prove);
        assert!(verdict.veto.is_empty());
        assert!(verdict.passed_all_layers);
        assert_eq!(verdict.why, "pass-reduce|pass-prove|pass-veto");

        // Case 2: Vetoed by rivOver (r101 > 8 AND rOver > 20)
        vals.insert("r101".into(), Some(11.0));
        vals.insert("rOver".into(), Some(24.0));
        let v2 = evaluate_layers(&vals, &compiled.layers);
        assert!(!v2.passed_all_layers);
        assert_eq!(v2.veto, vec!["rivOver".to_string()]);
        assert_eq!(v2.why, "pass-reduce|pass-prove|fail-veto:rivOver");

        // Case 3: Missing `dist` -> honest `no-dist`, NEVER passes reduce as 0!
        vals.insert("dist".into(), None);
        let v3 = evaluate_layers(&vals, &compiled.layers);
        assert!(!v3.reduce);
        assert!(v3.why.starts_with("no-dist|"));

        // Case 4: Load real JSON profile if provided via PD_TEST_ANTIFRAUD_PROFILE
        if let Ok(env_p) = std::env::var("PD_TEST_ANTIFRAUD_PROFILE") {
            let real_v2 = std::path::Path::new(&env_p);
            if real_v2.is_file() {
                let loaded = AntiFraudProfile::load_file(real_v2).unwrap();
                assert_eq!(loaded.id, "wpn-mtt-v2");
                let c = compile_profile(&loaded).unwrap();
                assert!(!c.axes.is_empty());
            }
        }
    }

    #[test]
    fn similarity_chi2_mixed_cells_and_thinning_null() {
        let mut a = PlayerFingerprint {
            player_id: 1,
            player_name: "CloneA".into(),
            room: "888poker".into(),
            hands: 1000,
            ..Default::default()
        };
        let mut b = PlayerFingerprint {
            player_id: 2,
            player_name: "CloneB".into(),
            room: "888poker".into(),
            hands: 1000,
            ..Default::default()
        };
        let mut reg = PlayerFingerprint {
            player_id: 3,
            player_name: "HumanReg".into(),
            room: "888poker".into(),
            hands: 4000,
            ..Default::default()
        };

        // 10 shared mixed cells: CloneA & CloneB follow identical 40/20/40 mix; HumanReg plays 75/15/10
        for i in 0..10 {
            let k = format!("RFI:9:{i}");
            a.pre_ranges.insert(k.clone(), vec![20, 10, 20]);
            b.pre_ranges.insert(k.clone(), vec![19, 11, 20]);
            reg.pre_ranges.insert(k, vec![150, 30, 20]);
        }
        a.open_sizes.insert("POS_BTN".into(), vec![0, 5, 45, 50, 0, 0, 0, 0]);
        b.open_sizes.insert("POS_BTN".into(), vec![0, 6, 44, 50, 0, 0, 0, 0]);
        reg.open_sizes.insert("POS_BTN".into(), vec![0, 80, 10, 10, 0, 0, 0, 0]);

        let cfg = SimilarityConfig::default();
        let rep_ab = compare_players(&a, &b, &cfg);
        let rep_ar = compare_players(&a, &reg, &cfg);
        assert!(
            rep_ab.composite_similarity.unwrap() > 0.90,
            "clones must have high similarity: {:?}",
            rep_ab.composite_similarity
        );
        assert!(
            rep_ab.composite_similarity.unwrap() > rep_ar.composite_similarity.unwrap(),
            "clones must be far closer than human reg"
        );

        let pre_ab = rep_ab
            .components
            .iter()
            .find(|c| c.component == "pre_ranges")
            .unwrap();
        assert_eq!(pre_ab.compatible, Some(true));
        let pre_ar = rep_ar
            .components
            .iter()
            .find(|c| c.component == "pre_ranges")
            .unwrap();
        assert_eq!(pre_ar.compatible, Some(false));

        // Thinning null: HumanReg thinned down to CloneA's exact sample sizes should NOT match CloneB
        let thin_cfg = ThinningConfig {
            min_df: 10,
            ..Default::default()
        };
        let tn = thinning_null_test(&a, &[&b], &[&reg], ThinningModule::PreRanges, &thin_cfg);
        assert_eq!(tn.observed_links, 1);
        assert_eq!(tn.controls_ge_observed, 0);
        assert_eq!(tn.controls_tested, 1);
    }

    #[test]
    fn behavioral_coseat_account_change_chipdump_cohorts_and_research_runs() {
        let tmp = TempDb::new("behavioral");
        let mut db = Database::open_or_create(&tmp.0).unwrap();

        let mut hands = Vec::new();
        // 1) OldAcc plays 30 hands at t=1_700_000_000..+3000 with consistent 2.5bb opens & 50% flop cbet
        for i in 0..30 {
            hands.push(mk_hu_hand(
                &format!("old_{i}"),
                1_700_000_000 + i * 100,
                "OldAcc",
                "Ah Kh",
                "PoolA",
                "Qs Js",
                i % 5 != 0,
                i % 2 == 0,
                25_000,
                Some(25_000),
            ));
        }
        // 2) NewAcc plays 30 hands starting 10 days later with IDENTICAL strategy (account change!)
        for i in 0..30 {
            hands.push(mk_hu_hand(
                &format!("new_{i}"),
                1_700_900_000 + i * 100,
                "NewAcc",
                "Ah Kh",
                "PoolB",
                "Qs Js",
                i % 5 != 0,
                i % 2 == 0,
                25_000,
                Some(25_000),
            ));
        }
        // 3) Donor dumps 20 consecutive H2H pots to Receiver (checked/folded flop every time -> extreme Z!)
        for i in 0..20 {
            hands.push(mk_hu_hand(
                &format!("dump_{i}"),
                1_700_500_000 + i * 60,
                "Donor",
                "7c 2d",
                "Receiver",
                "As Ac",
                true,
                false,
                60_000,
                Some(40_000),
            ));
        }

        db.ingest_hands("behav", hands, vec![]).unwrap();

        // Co-seat detection
        let cs = detect_coseat(
            &db,
            &CoseatConfig {
                min_shared_hands: 15,
                min_ratio: 1.0,
                ..Default::default()
            },
        )
        .unwrap();
        assert!(!cs.edges.is_empty());
        assert!(cs
            .edges
            .iter()
            .any(|e| (e.player_a_name == "Donor" && e.player_b_name == "Receiver")
                || (e.player_b_name == "Donor" && e.player_a_name == "Receiver")));

        // Account-change detection (OldAcc -> NewAcc)
        let ac = detect_account_changes(
            &db,
            &AccountChangeConfig {
                min_hands: 25,
                min_similarity: 0.70,
                min_available_components: 1,
                similarity: SimilarityConfig {
                    min_stat_opps: 5,
                    min_cell_n: 3,
                    min_df: 1,
                    ..Default::default()
                },
                ..Default::default()
            },
        )
        .unwrap();
        assert!(
            ac.candidates
                .iter()
                .any(|c| c.old_player_name == "OldAcc" && c.new_player_name == "NewAcc"),
            "expected OldAcc -> NewAcc candidate, got: {:?}",
            ac.candidates
        );

        // Chipdump detection (Donor -> Receiver) — full DB scan AND focused mode exact parity!
        let donor_id = db.resolve_player_id(Room::Poker888, "Donor").unwrap().unwrap();
        let recv_id = db.resolve_player_id(Room::Poker888, "Receiver").unwrap().unwrap();

        let cs_focus = detect_coseat(
            &db,
            &CoseatConfig {
                min_shared_hands: 15,
                min_ratio: 1.0,
                focus_player_ids: Some(vec![donor_id, recv_id]),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(cs_focus.edges.len(), 1);
        let full_dr = cs
            .edges
            .iter()
            .find(|e| {
                (e.player_a_id == donor_id && e.player_b_id == recv_id)
                    || (e.player_b_id == donor_id && e.player_a_id == recv_id)
            })
            .unwrap();
        assert_eq!(cs_focus.edges[0].shared_hands, full_dr.shared_hands);
        assert!(
            (cs_focus.edges[0].expected_hands - full_dr.expected_hands).abs() < 1e-9,
            "focus coseat expected_hands must match full scan exactly"
        );

        let cd = detect_chipdump_softplay(
            &db,
            &ChipdumpSoftplayConfig {
                min_shared_hands: 10,
                min_h2h_pots: 10,
                min_chipdump_z: 2.0,
                ..Default::default()
            },
        )
        .unwrap();
        let cd_focus = detect_chipdump_softplay(
            &db,
            &ChipdumpSoftplayConfig {
                min_shared_hands: 10,
                min_h2h_pots: 10,
                min_chipdump_z: 2.0,
                focus_player_ids: Some(vec![donor_id, recv_id]),
                ..Default::default()
            },
        )
        .unwrap();
        assert!(
            cd.chipdump_candidates
                .iter()
                .any(|c| c.donor_player_name == "Donor" && c.receiver_player_name == "Receiver"),
            "expected Donor -> Receiver chipdump, got: {:?}",
            cd.chipdump_candidates
        );
        assert_eq!(cd_focus.chipdump_candidates.len(), 1);
        let full_cd_dr = cd
            .chipdump_candidates
            .iter()
            .find(|c| c.donor_player_id == donor_id && c.receiver_player_id == recv_id)
            .unwrap();
        assert_eq!(cd_focus.chipdump_candidates[0].h2h_pots, full_cd_dr.h2h_pots);
        assert!(
            (cd_focus.chipdump_candidates[0].net_transfer_bb - full_cd_dr.net_transfer_bb).abs()
                < 1e-9,
            "focus chipdump net_transfer_bb must match full scan exactly"
        );

        // Dynamic Cohort rule parser + evaluator + SQLite persistence
        let rule = parse_cohort_rule_expr("hands >= 25 AND VPIP >= 70").unwrap();
        let coh = evaluate_and_save_dynamic_cohort(&mut db, "active_loose", &rule, &QueryFilter::new(), None)
            .unwrap();
        assert!(coh.players_matched >= 2);
        assert!(coh.saved_record.is_some());
        assert_eq!(db.list_cohorts().unwrap().len(), 1);

        // Spot map & Subjects compare research runs saved into meta.sqlite::research_runs
        let reg = default_registry();
        let old_id = db.resolve_player_id(Room::Poker888, "OldAcc").unwrap().unwrap();
        let new_id = db.resolve_player_id(Room::Poker888, "NewAcc").unwrap().unwrap();

        let sm = build_spot_map(
            &db,
            &reg,
            &SpotMapSpec {
                title: "HU Spot Map".into(),
                subject: Subject::player(old_id),
                subject_label: "OldAcc".into(),
                base_filter: QueryFilter::new(),
                rows: vec![SpotMapAxisItem {
                    id: "all".into(),
                    label: "All".into(),
                    filter: None,
                }],
                cols: vec![
                    SpotMapAxisItem { id: "vpip".into(), label: "VPIP".into(), filter: None },
                    SpotMapAxisItem { id: "fivebet".into(), label: "5Bet".into(), filter: None },
                ],
                bindings: vec![
                    SpotMapBinding {
                        row_id: "all".into(),
                        col_id: "vpip".into(),
                        stat_id: "VPIP".into(),
                        filter_override: None,
                        min_sample: Some(10),
                        decimals: 1,
                    },
                    SpotMapBinding {
                        row_id: "all".into(),
                        col_id: "fivebet".into(),
                        stat_id: "FIVEBET".into(),
                        filter_override: None,
                        min_sample: Some(10),
                        decimals: 1,
                    },
                ],
                max_sample_hands: 5,
            },
        )
        .unwrap();
        assert_eq!(sm.cells["all::fivebet"].display, "--", "0 opps must render as --, never 0");
        assert!(sm.cells["all::vpip"].value.is_some());

        let sc = build_subjects_compare(
            &db,
            &reg,
            &SubjectsCompareSpec {
                title: "OldAcc vs NewAcc".into(),
                base_filter: QueryFilter::new(),
                subjects: vec![
                    CompareSubjectSpec {
                        id: "old".into(),
                        label: "OldAcc".into(),
                        subject: Subject::player(old_id),
                        filter_override: None,
                    },
                    CompareSubjectSpec {
                        id: "new".into(),
                        label: "NewAcc".into(),
                        subject: Subject::player(new_id),
                        filter_override: None,
                    },
                ],
                stats: vec![CompareStatRowSpec {
                    stat_id: "VPIP".into(),
                    label: "VPIP".into(),
                    min_sample: Some(10),
                    decimals: 1,
                }],
                reference_subject_id: Some("old".into()),
                max_sample_hands: 5,
            },
        )
        .unwrap();
        assert_eq!(sc.rows.len(), 1);
        assert_eq!(sc.rows[0].deltas_vs_reference["new"], Some(0.0));

        let rec = save_research_run(
            &mut db,
            "HU Spot Map",
            "spot_map",
            "inline",
            "abc123",
            &serde_json::json!({"tag": "unit"}),
            &sm,
        )
        .unwrap();
        assert!(rec.run_id > 0);
        assert_eq!(db.list_research_runs(Some("spot_map"), 10, 0).unwrap().len(), 1);

        // Portrait cubes 94 clean axes test
        let portrait = evaluate_player_portrait(&db, old_id, &QueryFilter::new()).unwrap();
        assert_eq!(portrait.axes.len(), 94);
        assert_eq!(portrait.groups.len(), 6);

        // Full profile run test (pd-core-screen)
        let prof = load_or_builtin_profile("pd-core-screen").unwrap();
        let af_rep = run_profile(
            &db,
            &prof,
            None,
            &RunProfileOptions {
                min_hands: Some(20),
                ..Default::default()
            },
        )
        .unwrap();
        assert!(af_rep.players_meeting_min_hands >= 4);

        // Regression checks for cooperative cancellation across all AntiFraud entrypoints.
        use std::sync::atomic::{AtomicUsize, Ordering};
        assert!(matches!(
            evaluate_player_portrait_cancellable(&db, old_id, &QueryFilter::new(), &|| true),
            Err(AntiFraudError::Stats(pd_stats::StatsError::Cancelled))
        ));
        assert!(matches!(
            extract_player_fingerprint_cancellable(&db, old_id, &QueryFilter::new(), &|| true),
            Err(AntiFraudError::Stats(pd_stats::StatsError::Cancelled))
        ));
        let fp_calls = AtomicUsize::new(0);
        let fp_batch_res = extract_fingerprints_batch_cancellable(
            &db,
            &[old_id, new_id, donor_id],
            &QueryFilter::new(),
            &|| fp_calls.fetch_add(1, Ordering::Relaxed) >= 2,
        );
        assert!(matches!(
            fp_batch_res,
            Err(AntiFraudError::Stats(pd_stats::StatsError::Cancelled))
        ));

        for focus in [Some(vec![donor_id, recv_id]), None] {
            let cs_calls = AtomicUsize::new(0);
            let cs_res = detect_coseat_cancellable(
                &db,
                &CoseatConfig {
                    min_shared_hands: 1,
                    min_ratio: 0.0,
                    focus_player_ids: focus.clone(),
                    ..Default::default()
                },
                &|| cs_calls.fetch_add(1, Ordering::Relaxed) >= 1,
            );
            assert!(
                matches!(cs_res, Err(AntiFraudError::Stats(pd_stats::StatsError::Cancelled))),
                "expected detect_coseat_cancellable cancel for focus={focus:?}"
            );

            let cd_calls = AtomicUsize::new(0);
            let cd_res = detect_chipdump_softplay_cancellable(
                &db,
                &ChipdumpSoftplayConfig {
                    min_shared_hands: 1,
                    min_h2h_pots: 1,
                    min_chipdump_z: 0.0,
                    focus_player_ids: focus.clone(),
                    ..Default::default()
                },
                &|| cd_calls.fetch_add(1, Ordering::Relaxed) >= 1,
            );
            assert!(
                matches!(cd_res, Err(AntiFraudError::Stats(pd_stats::StatsError::Cancelled))),
                "expected detect_chipdump_softplay_cancellable cancel for focus={focus:?}"
            );
        }

        // 1-vs-DB (`target_player_id`) exact parity with full-DB coseat & chipdump/softplay.
        let full_coseat = detect_coseat(
            &db,
            &CoseatConfig {
                min_shared_hands: 1,
                min_ratio: 0.0,
                ..Default::default()
            },
        )
        .unwrap();
        let target_coseat = detect_coseat(
            &db,
            &CoseatConfig {
                min_shared_hands: 1,
                min_ratio: 0.0,
                target_player_id: Some(donor_id),
                ..Default::default()
            },
        )
        .unwrap();
        let full_donor_edges: Vec<_> = full_coseat
            .edges
            .iter()
            .filter(|e| e.player_a_id == donor_id || e.player_b_id == donor_id)
            .collect();
        assert_eq!(target_coseat.edges.len(), full_donor_edges.len());
        assert!(target_coseat
            .edges
            .iter()
            .any(|e| e.player_a_id == recv_id || e.player_b_id == recv_id));
        for (a, b) in target_coseat.edges.iter().zip(full_donor_edges.iter()) {
            assert_eq!(a.shared_hands, b.shared_hands);
            assert!((a.expected_hands - b.expected_hands).abs() < 1e-9);
        }

        let full_cd = detect_chipdump_softplay(
            &db,
            &ChipdumpSoftplayConfig {
                min_shared_hands: 1,
                min_h2h_pots: 1,
                min_chipdump_z: 0.0,
                ..Default::default()
            },
        )
        .unwrap();
        let target_cd = detect_chipdump_softplay(
            &db,
            &ChipdumpSoftplayConfig {
                min_shared_hands: 1,
                min_h2h_pots: 1,
                min_chipdump_z: 0.0,
                target_player_id: Some(donor_id),
                ..Default::default()
            },
        )
        .unwrap();
        assert!(!target_cd.chipdump_candidates.is_empty());
        assert_eq!(
            target_cd.chipdump_candidates.len(),
            full_cd
                .chipdump_candidates
                .iter()
                .filter(|c| c.donor_player_id == donor_id || c.receiver_player_id == donor_id)
                .count()
        );
    }

    #[test]
    fn v5106_coseat_bitset_pass1_and_pass2_match_full_and_cancel() {
        let dir = TempDb::new("v5106_coseat_bitset");
        let mut db = Database::open_or_create(&dir.0).unwrap();

        let base_ts = 1_736_000_000i64;
        let mut recs = Vec::new();
        // 21 distinct opponents (plus TargetZero = 22 players >= 16 triggers bitset serial path in Pass 1 & Pass 2).
        for opp in 1..=21u32 {
            for k in 0..2i64 {
                recs.push(mk_hu_hand(
                    &format!("cs_{opp}_{k}"),
                    base_ts + ((opp as i64 * 10 + k) * 60),
                    "TargetZero",
                    "Ah Kh",
                    &format!("Opp_{opp:02}"),
                    "Qs Js",
                    true,
                    false,
                    25_000,
                    Some(25_000),
                ));
            }
        }
        db.ingest_hands("coseat_bitset.txt", recs, vec![]).unwrap();

        let target_pid = db
            .resolve_players_by_exact_name("TargetZero")
            .unwrap()
            .into_iter()
            .next()
            .unwrap()
            .0;
        let all_pids = db.list_all_player_ids().unwrap();
        assert_eq!(all_pids.len(), 22);

        let full = detect_coseat(
            &db,
            &CoseatConfig {
                min_shared_hands: 1,
                min_ratio: 0.0,
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(full.edges.len(), 21);
        let mut full_edges = full.edges.clone();
        full_edges.sort_by_key(|e| (e.player_a_id, e.player_b_id));

        // Pass 1 bitset (>= 16 present focus players)
        let focus_all = detect_coseat(
            &db,
            &CoseatConfig {
                min_shared_hands: 1,
                min_ratio: 0.0,
                focus_player_ids: Some(all_pids),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(focus_all.edges.len(), full_edges.len());
        let mut focus_edges = focus_all.edges.clone();
        focus_edges.sort_by_key(|e| (e.player_a_id, e.player_b_id));
        for (a, b) in focus_edges.iter().zip(full_edges.iter()) {
            assert_eq!((a.player_a_id, a.player_b_id), (b.player_a_id, b.player_b_id));
            assert_eq!(a.shared_hands, b.shared_hands);
            assert_eq!(a.hands_a, b.hands_a);
            assert_eq!(a.hands_b, b.hands_b);
            assert!((a.expected_hands - b.expected_hands).abs() < 1e-11);
        }

        // Pass 2 bitset (>= 16 qualifying opps for target_player_id)
        let target_res = detect_coseat(
            &db,
            &CoseatConfig {
                min_shared_hands: 1,
                min_ratio: 0.0,
                target_player_id: Some(target_pid),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(target_res.edges.len(), 21);
        let mut target_edges = target_res.edges.clone();
        target_edges.sort_by_key(|e| (e.player_a_id, e.player_b_id));
        for (a, b) in target_edges.iter().zip(full_edges.iter()) {
            assert_eq!((a.player_a_id, a.player_b_id), (b.player_a_id, b.player_b_id));
            assert_eq!(a.shared_hands, b.shared_hands);
            assert_eq!(a.hands_a, b.hands_a);
            assert_eq!(a.hands_b, b.hands_b);
            assert!((a.expected_hands - b.expected_hands).abs() < 1e-11);
        }

        // Pre-cancelled hook must abort cleanly with Cancelled
        let cancelled_err = detect_coseat_cancellable(
            &db,
            &CoseatConfig {
                min_shared_hands: 1,
                min_ratio: 0.0,
                target_player_id: Some(target_pid),
                ..Default::default()
            },
            &|| true,
        )
        .unwrap_err();
        assert!(matches!(
            cancelled_err,
            crate::AntiFraudError::Stats(pd_stats::StatsError::Cancelled)
        ));
    }

    #[test]
    fn spin_blast_profile_entropy_cev_and_preset_compare() {
        let dir = TempDb::new("spin_blast");
        let mut db = Database::open_or_create(&dir.0).unwrap();

        let mk_spin_hu = |id: &str,
                          tid: Option<&str>,
                          ts: i64,
                          p1: &str,
                          s1: i64,
                          p2: &str,
                          s2: i64,
                          cards1: &str,
                          act: u8|
         -> CanonicalHand {
            // act: 0 = Fold, 1 = Limp/Call + checkdown win p1, 2 = MinRaise 2bb win p1, 3 = Jam all-in fold
            let bb = 200_000i64; // 20 chips (UNIT_SCALE=10_000)
            let sb = 100_000i64; // 10 chips
            let mut events = vec![
                RawEvent::simple(1, Street::Preflop, ActionKind::PostSb, sb),
                RawEvent::simple(2, Street::Preflop, ActionKind::PostBb, bb),
            ];
            let mut boards = BoardSet::EMPTY;
            let show = act == 1;
            match act {
                0 => {
                    events.push(RawEvent::simple(1, Street::Preflop, ActionKind::Fold, 0));
                    events.push(RawEvent::simple(2, Street::Preflop, ActionKind::UncalledReturn, sb));
                    events.push(RawEvent::simple(2, Street::Preflop, ActionKind::Collect, sb * 2));
                }
                1 => {
                    events.push(RawEvent::simple(1, Street::Preflop, ActionKind::Call, bb - sb));
                    events.push(RawEvent::simple(2, Street::Preflop, ActionKind::Check, 0));
                    for st in [Street::Flop, Street::Turn, Street::River] {
                        events.push(RawEvent::simple(2, st, ActionKind::Check, 0));
                        events.push(RawEvent::simple(1, st, ActionKind::Check, 0));
                    }
                    events.push(RawEvent::simple(1, Street::Showdown, ActionKind::Collect, bb * 2));
                    let c: Vec<Card> = ["Jd", "8d", "4c", "9s", "3h"]
                        .iter()
                        .map(|x| Card::parse(x).unwrap())
                        .collect();
                    boards.set_board(0, &c);
                }
                2 => {
                    events.push(raise_ev(1, Street::Preflop, 2 * bb));
                    events.push(RawEvent::simple(2, Street::Preflop, ActionKind::Fold, 0));
                    events.push(RawEvent::simple(1, Street::Preflop, ActionKind::UncalledReturn, bb));
                    events.push(RawEvent::simple(1, Street::Preflop, ActionKind::Collect, bb * 2));
                }
                _ => {
                    events.push(RawEvent {
                        actor_seat: 1,
                        street: Street::Preflop,
                        action: ActionKind::AllIn,
                        amount: s1 - sb,
                        is_raise_to: false,
                        is_allin_marked: true,
                        board_idx: 0,
                        time_ms: 0,
                        synthesized: false,
                    });
                    events.push(RawEvent::simple(2, Street::Preflop, ActionKind::Fold, 0));
                    events.push(RawEvent::simple(
                        1,
                        Street::Preflop,
                        ActionKind::UncalledReturn,
                        s1 - bb,
                    ));
                    events.push(RawEvent::simple(1, Street::Preflop, ActionKind::Collect, bb * 2));
                }
            }
            let raw = RawParsedHand {
                room: Room::Poker888,
                room_hand_id: id.into(),
                tournament_id: tid.map(str::to_string),
                table_name: "BLAST".into(),
                game_type: GameType::Nlh,
                format: GameFormat::BlastSpin,
                currency: Currency::Chips,
                table_max: 2,
                button_seat: 1,
                timestamp_utc: ts,
                sb_units: sb,
                bb_units: bb,
                ante_units: 0,
                straddle_units: 0,
                buyin_cents: 500,
                bounty_pool_cents: 0,
                tournament_level: 1,
                rake_units: 0,
                splash_fee_units: 0,
                splash_dropped_units: 0,
                jackpot_units: 0,
                cashout_fee_units: 0,
                total_pot_reported: None,
                is_rit: false,
                is_two_boards: false,
                is_bomb_pot: false,
                buyin_currency: pd_model::Currency::Chips,
            buyin_known: false,
            fixed_short_bb: false,
                seats: vec![
                    RawSeat {
                        seat_no: 1,
                        player_name: p1.into(),
                        starting_stack: s1,
                        bounty: 0,
                        hole_cards: HoleCards::parse_tokens(cards1),
                        is_hero: true,
                        is_sitting_out: false,
                        showed_hand: show,
                        mucked_hand: false,
                    },
                    RawSeat {
                        seat_no: 2,
                        player_name: p2.into(),
                        starting_stack: s2,
                        bounty: 0,
                        hole_cards: HoleCards::parse_tokens("6s 5s"),
                        is_hero: false,
                        is_sitting_out: false,
                        showed_hand: show,
                        mucked_hand: false,
                    },
                ],
                events,
                boards,
                raw_text: format!("Hand #{id}"),
            };
            canonicalize_and_verify(raw, 0, 0).expect("spin hand verifies")
        };

        let mut hands = Vec::new();
        let base_ts = 1_750_000_000i64;
        for &(pname, hid_base) in &[("SpinHero", 800_000u64), ("SpinClone", 900_000u64)] {
            for g in 0..2i64 {
                let mut s1 = 2_000_000i64;
                let s2 = 2_000_000i64;
                for h_in_g in 0..4i64 {
                    let act = (h_in_g % 4) as u8;
                    let ch = mk_spin_hu(
                        &format!("{}", hid_base + (g as u64) * 10 + (h_in_g as u64)),
                        Some("123456789"),
                        base_ts + g * 2000 + h_in_g * 20,
                        pname,
                        s1,
                        "SpinOpp",
                        s2,
                        "Ah Kh",
                        act,
                    );
                    let net1 = ch.players[0].rec.net_units;
                    s1 += net1;
                    hands.push(ch);
                }
            }
            for act in 0..4u8 {
                let g = 10 + act as i64;
                let hid = hid_base + 500 + act as u64;
                hands.push(mk_spin_hu(
                    &format!("{hid}"),
                    Some("123456789"),
                    base_ts + g * 2000,
                    pname,
                    2_000_000,
                    "SpinOpp",
                    2_000_000,
                    "Ah Kh",
                    act,
                ));
            }
        }

        let mut s_fb = 2_000_000i64;
        for i in 0..3 {
            let ch = mk_spin_hu(
                &format!("manual_{i}"),
                None,
                base_ts + 50_000 + i * 20,
                "SpinNoId",
                s_fb,
                "SpinOpp",
                2_000_000,
                "As Ad",
                2,
            );
            s_fb += ch.players[0].rec.net_units;
            hands.push(ch);
        }

        db.ingest_hands_with_options(
            "spin_test",
            hands,
            vec![],
            pd_storage::IngestOptions {
                store_raw_text: false,
                ..Default::default()
            },
        )
        .unwrap();

        let hero_id = db.resolve_player_id(Room::Poker888, "SpinHero").unwrap().unwrap();
        let clone_id = db.resolve_player_id(Room::Poker888, "SpinClone").unwrap().unwrap();
        let noid_id = db.resolve_player_id(Room::Poker888, "SpinNoId").unwrap().unwrap();

        let rep_hero = build_spin_blast_profile(
            &db,
            hero_id,
            &SpinBlastConfig {
                min_cell_n: 4,
                only_blast_spin_format: true,
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(rep_hero.total_hands, 12);
        assert_eq!(rep_hero.games_reconstructed, 6);
        assert_eq!(rep_hero.reconstruction_method, "room_hand_id");
        assert!(rep_hero.cev_per_game.is_some());
        assert!(rep_hero.net_chips_per_game.mean.is_some());
        assert!(rep_hero.action_cells.contains_key("hu_SB::10bb"));
        assert!(
            rep_hero
                .combo_entropies
                .iter()
                .any(|c| c.combo_label == "AKs" && c.eff_stack_bb == 10 && c.shannon_entropy_bits > 1.5),
            "expected mixed AKs at 10bb entropy > 1.5 bits, got: {:?}",
            rep_hero.combo_entropies
        );

        let rep_noid =
            build_spin_blast_profile(&db, noid_id, &SpinBlastConfig::default()).unwrap();
        assert_eq!(rep_noid.games_reconstructed, 1);
        assert_eq!(rep_noid.reconstruction_method, "stack_graph");
        assert!((rep_noid.cev_per_game.unwrap() - 60.0).abs() < 1e-6);

        let sim = compare_players_in_db(
            &db,
            hero_id,
            clone_id,
            &QueryFilter::new(),
            &SimilarityConfig {
                min_cell_n: 2,
                min_df: 1,
                min_stat_opps: 2,
                preset: Some("spin_blast".into()),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(sim.preset.as_deref(), Some("spin_blast"));
        assert!(sim.spin_blast_a.is_some());
        assert!(sim.spin_blast_b.is_some());
        let comp_sb = sim
            .components
            .iter()
            .find(|c| c.component == "spin_blast_1bb")
            .expect("spin_blast_1bb component missing");
        assert_eq!(comp_sb.similarity, Some(1.0));
    }

    #[test]
    fn v5064_similarity_canon_portrait_filter_and_lookup_count_fixes() {
        let tmp = TempDb::new("v5064_sim_portrait");
        let mut db = Database::open_or_create(&tmp.0).unwrap();
        let bb = 10_000i64;

        // 1) 2-max HU hand -> pre_ranges uses "HU" (never "SB"/"BTN") & open_sizes has POS_HU and zero "ALL"
        let h_hu = mk_hu_hand(
            "af_hu_1",
            1_747_000_001,
            "SimHero",
            "Ah Kh",
            "SimVill",
            "Qh Qd",
            true,
            true,
            25_000,
            Some(20_000),
        );

        // 2) Cold-caller facing open raise + 3-bet (NOT Hero opening!) -> MUST NOT enter V3B!
        //    Seat 1 (BTN=SimHero) cold-calls Co's open, SB 3-bets, BTN folds.
        let mut h_cc_vs_3bet_raw = RawParsedHand {
            room: Room::Poker888,
            room_hand_id: "af_cc_v3b".into(),
            tournament_id: None,
            table_name: "6Max".into(),
            game_type: pd_model::GameType::Nlh,
            format: pd_model::GameFormat::Cash,
            currency: pd_model::Currency::Usd,
            table_max: 6,
            button_seat: 1,
            timestamp_utc: 1_747_000_100,
            sb_units: 5_000,
            bb_units: bb,
            ante_units: 0,
            straddle_units: 0,
            buyin_cents: 0,
            bounty_pool_cents: 0,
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
            buyin_currency: pd_model::Currency::Chips,
            buyin_known: false,
            fixed_short_bb: false,
            seats: vec![
                pd_model::RawSeat {
                    seat_no: 1,
                    player_name: "SimHero".into(),
                    starting_stack: 1_000_000,
                    bounty: 0,
                    hole_cards: HoleCards::parse_tokens("Js Ts"),
                    is_hero: true,
                    is_sitting_out: false,
                    showed_hand: false,
                    mucked_hand: false,
                },
                pd_model::RawSeat {
                    seat_no: 2,
                    player_name: "Sb3b".into(),
                    starting_stack: 1_000_000,
                    bounty: 0,
                    hole_cards: HoleCards::EMPTY,
                    is_hero: false,
                    is_sitting_out: false,
                    showed_hand: false,
                    mucked_hand: false,
                },
                pd_model::RawSeat {
                    seat_no: 3,
                    player_name: "BbF".into(),
                    starting_stack: 1_000_000,
                    bounty: 0,
                    hole_cards: HoleCards::EMPTY,
                    is_hero: false,
                    is_sitting_out: false,
                    showed_hand: false,
                    mucked_hand: false,
                },
                pd_model::RawSeat {
                    seat_no: 4,
                    player_name: "LjF".into(),
                    starting_stack: 1_000_000,
                    bounty: 0,
                    hole_cards: HoleCards::EMPTY,
                    is_hero: false,
                    is_sitting_out: false,
                    showed_hand: false,
                    mucked_hand: false,
                },
                pd_model::RawSeat {
                    seat_no: 5,
                    player_name: "HjF".into(),
                    starting_stack: 1_000_000,
                    bounty: 0,
                    hole_cards: HoleCards::EMPTY,
                    is_hero: false,
                    is_sitting_out: false,
                    showed_hand: false,
                    mucked_hand: false,
                },
                pd_model::RawSeat {
                    seat_no: 6,
                    player_name: "CoOpen".into(),
                    starting_stack: 1_000_000,
                    bounty: 0,
                    hole_cards: HoleCards::EMPTY,
                    is_hero: false,
                    is_sitting_out: false,
                    showed_hand: false,
                    mucked_hand: false,
                },
            ],
            events: vec![
                RawEvent::simple(2, Street::Preflop, ActionKind::PostSb, 5_000),
                RawEvent::simple(3, Street::Preflop, ActionKind::PostBb, 10_000),
                RawEvent::simple(4, Street::Preflop, ActionKind::Fold, 0),
                RawEvent::simple(5, Street::Preflop, ActionKind::Fold, 0),
                raise_ev(6, Street::Preflop, 25_000),
                RawEvent::simple(1, Street::Preflop, ActionKind::Call, 25_000),
                raise_ev(2, Street::Preflop, 110_000),
                RawEvent::simple(3, Street::Preflop, ActionKind::Fold, 0),
                RawEvent::simple(6, Street::Preflop, ActionKind::Fold, 0),
                RawEvent::simple(1, Street::Preflop, ActionKind::Fold, 0),
                RawEvent::simple(2, Street::Preflop, ActionKind::UncalledReturn, 85_000),
                RawEvent::simple(2, Street::Preflop, ActionKind::Collect, 85_000),
            ],
            boards: BoardSet::EMPTY,
            raw_text: "cc_v3b".into(),
        };
        h_cc_vs_3bet_raw.bb_units = bb;
        let h_cc_vs_3bet = canonicalize_and_verify(h_cc_vs_3bet_raw, 0, 0).unwrap();

        db.ingest_hands("v5064_af", vec![h_hu, h_cc_vs_3bet], vec![]).unwrap();
        let hero_id = db.resolve_player_id(Room::Poker888, "SimHero").unwrap().unwrap();

        let fp = extract_player_fingerprint_cancellable(&db, hero_id, &QueryFilter::new(), &|| false).unwrap();
        assert!(!fp.open_sizes.contains_key("ALL"), "open_sizes must not double-count into ALL");
        assert!(fp.open_sizes.contains_key("POS_HU"), "2-max open must key under POS_HU");
        assert!(
            fp.pre_ranges.keys().any(|k| k.starts_with("RFI:HU:")),
            "2-max open must key under RFI:HU:*"
        );
        assert!(
            !fp.pre_ranges.keys().any(|k| k.starts_with("V3B:")),
            "cold-caller facing squeeze must NOT enter V3B (keys={:?})",
            fp.pre_ranges.keys().collect::<Vec<_>>()
        );

        // Filtered portrait hands count must match QueryFilter (ts >= 1_747_000_050 excludes h_hu -> 1 hand, not 2!)
        let pack = pd_stats::portrait_cubes_pack();
        let filtered_q = QueryFilter {
            min_timestamp_utc: Some(1_747_000_050),
            ..Default::default()
        };
        let p_filtered = evaluate_player_portrait_with_pack_cancellable(
            &db,
            hero_id,
            &filtered_q,
            &pack,
            &|| false,
        )
        .unwrap();
        assert_eq!(p_filtered.hands, 1, "portrait hands must reflect QueryFilter, not unfiltered db.player_hand_count");
        assert_eq!(p_filtered.axes.len(), 94);
        assert_eq!(p_filtered.groups.len(), 6);

        // lookup_count must return 0 when actions==0 even if opps>0 (`ShareSpec` over empty bins returns None, not 0/N!)
        let mut fake_stats = std::collections::HashMap::new();
        fake_stats.insert(
            "ZERO_ACT_NONZERO_OPP".to_string(),
            pd_stats::StatResult {
                id: "ZERO_ACT_NONZERO_OPP".to_string(),
                actions: 0,
                opps: 10,
                pct: Some(0.0),
                value: Some(0.0),
                ev_net_bb_total: 0.0,
                ev_from_node_bb_total: 0.0,
                ev_from_street_bb_total: [0.0; 4],
                ev_from_street_computed_mask: 0x0F,
                net_bb_total: 0.0,
                net_from_node_bb_total: 0.0,
                net_currency_total: 0.0,
                ev_currency_total: 0.0,
                won_any_pot_cases: 0,
                went_to_sd_cases: 0,
                won_at_sd_cases: 0,
                lost_at_sd_cases: 0,
                missing_dep: false,
                ev_pending: false,
            },
        );
        let share_spec = crate::layers::ValueSpec::Detailed(crate::layers::ValueSpecObj {
            share: Some(crate::layers::ShareSpec {
                bins: vec!["ZERO_ACT_NONZERO_OPP".to_string()],
                index: Some(0),
                indices: None,
            }),
            ..Default::default()
        });
        assert_eq!(
            extract_value(&share_spec, &fake_stats),
            None,
            "zero-action bins must NOT fall back to opps in lookup_count"
        );
    }

    #[test]
    fn v5066_spin_analytics_report_cev_roi_ps_vs_gg_and_pool_mode() {
        let dir = TempDb::new("pd_af_v5066_spin_report");
        let mut db = Database::open_or_create(&dir.0).unwrap();
        let unit = pd_model::UNIT_SCALE;
        let bb = 20 * unit;

        // Tournament 1 (GG): 3-max hand + HU hand -> 1st place ($50 buy-in, $500 10x prize pool, Hero wins $400)
        // Tournament 2 (GG): 3-max hand -> 3rd place unpaid ($50 buy-in, $100 2x prize pool, Hero wins $0)
        // Tournament 3 (PS): 3-max hand -> PS winner-only summary (no hero_place -> excluded from ITM/ROI!)
        let mk_spin = |hid: &str, tid: &str, room: Room, ts: i64, seats: Vec<RawSeat>, events: Vec<RawEvent>, buyin_c: i32, cur: Currency| -> CanonicalHand {
            let raw = RawParsedHand {
                room,
                room_hand_id: hid.into(),
                tournament_id: Some(tid.into()),
                table_name: "Spin".into(),
                game_type: GameType::Nlh,
                format: GameFormat::BlastSpin,
                currency: Currency::Chips,
                table_max: 3,
                button_seat: 1,
                timestamp_utc: ts,
                sb_units: bb / 2,
                bb_units: bb,
                ante_units: 0,
                straddle_units: 0,
                buyin_cents: buyin_c,
                bounty_pool_cents: 0,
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
                buyin_currency: cur,
                buyin_known: buyin_c > 0,
                fixed_short_bb: false,
                seats,
                events,
                boards: BoardSet::EMPTY,
                raw_text: hid.into(),
            };
            canonicalize_and_verify(raw, 0, 0).unwrap()
        };

        let seat_p = |s: u8, name: &str, stack_chips: i64, hero: bool, cards: &str| RawSeat {
            seat_no: s,
            player_name: name.into(),
            starting_stack: stack_chips * unit,
            bounty: 0,
            hole_cards: if cards.is_empty() {
                HoleCards::EMPTY
            } else {
                HoleCards::parse_tokens(cards)
            },
            is_hero: hero,
            is_sitting_out: false,
            showed_hand: false,
            mucked_hand: false,
        };

        let h_gg1_3m = mk_spin(
            "SG1001",
            "GG100",
            Room::GGPoker,
            1_750_000_001,
            vec![
                seat_p(1, "HeroSpin", 500, true, "As Kh"),
                seat_p(2, "VillA", 500, false, ""),
                seat_p(3, "VillB", 500, false, ""),
            ],
            vec![
                RawEvent::simple(2, Street::Preflop, ActionKind::PostSb, bb / 2),
                RawEvent::simple(3, Street::Preflop, ActionKind::PostBb, bb),
                raise_ev(1, Street::Preflop, bb * 2),
                RawEvent::simple(2, Street::Preflop, ActionKind::Fold, 0),
                RawEvent::simple(3, Street::Preflop, ActionKind::Fold, 0),
                RawEvent::simple(1, Street::Preflop, ActionKind::UncalledReturn, bb),
                RawEvent::simple(1, Street::Preflop, ActionKind::Collect, (bb * 5) / 2),
            ],
            5000,
            Currency::Usd,
        );
        let h_gg1_hu = mk_spin(
            "SG1002",
            "GG100",
            Room::GGPoker,
            1_750_000_020,
            vec![
                seat_p(1, "HeroSpin", 515, true, "Ac Ad"),
                seat_p(2, "VillA", 495, false, ""),
            ],
            vec![
                RawEvent::simple(1, Street::Preflop, ActionKind::PostSb, bb / 2),
                RawEvent::simple(2, Street::Preflop, ActionKind::PostBb, bb),
                RawEvent {
                    is_allin_marked: true,
                    ..RawEvent::simple(1, Street::Preflop, ActionKind::Raise, 505 * unit)
                },
                RawEvent::simple(2, Street::Preflop, ActionKind::Fold, 0),
                RawEvent::simple(1, Street::Preflop, ActionKind::UncalledReturn, 495 * unit),
                RawEvent::simple(1, Street::Preflop, ActionKind::Collect, 40 * unit),
            ],
            5000,
            Currency::Usd,
        );
        let h_gg2_3m = mk_spin(
            "SG2001",
            "GG200",
            Room::GGPoker,
            1_750_000_100,
            vec![
                seat_p(1, "HeroSpin", 500, true, "7c 2d"),
                seat_p(2, "VillA", 500, false, ""),
                seat_p(3, "VillB", 500, false, ""),
            ],
            vec![
                RawEvent::simple(2, Street::Preflop, ActionKind::PostSb, bb / 2),
                RawEvent::simple(3, Street::Preflop, ActionKind::PostBb, bb),
                RawEvent::simple(1, Street::Preflop, ActionKind::Fold, 0),
                RawEvent::simple(2, Street::Preflop, ActionKind::Fold, 0),
                RawEvent::simple(3, Street::Preflop, ActionKind::Collect, bb + bb / 2),
            ],
            5000,
            Currency::Usd,
        );
        let h_ps3 = mk_spin(
            "259990001",
            "PS300",
            Room::PokerStars,
            1_750_000_200,
            vec![
                seat_p(1, "HeroSpin", 500, true, "Kd Qs"),
                seat_p(2, "VillC", 500, false, ""),
                seat_p(3, "VillD", 500, false, ""),
            ],
            vec![
                RawEvent::simple(2, Street::Preflop, ActionKind::PostSb, bb / 2),
                RawEvent::simple(3, Street::Preflop, ActionKind::PostBb, bb),
                RawEvent::simple(1, Street::Preflop, ActionKind::Call, bb),
                RawEvent::simple(2, Street::Preflop, ActionKind::Fold, 0),
                raise_ev(3, Street::Preflop, bb * 3),
                RawEvent::simple(1, Street::Preflop, ActionKind::Fold, 0),
                RawEvent::simple(3, Street::Preflop, ActionKind::UncalledReturn, bb * 2),
                RawEvent::simple(3, Street::Preflop, ActionKind::Collect, (bb * 5) / 2),
            ],
            100,
            Currency::Usd,
        );

        db.ingest_hands("v5066_spin_rep", vec![h_gg1_3m, h_gg1_hu, h_gg2_3m, h_ps3], vec![])
            .unwrap();

        let th1 = pd_model::compute_tournament_hash(Room::GGPoker, "GG100");
        let th2 = pd_model::compute_tournament_hash(Room::GGPoker, "GG200");
        let th3 = pd_model::compute_tournament_hash(Room::PokerStars, "PS300");
        db.upsert_tournament_summaries(&[
            pd_storage::TournamentSummaryRecord {
                room_id: Room::GGPoker as u8,
                tournament_hash: th1,
                tournament_id: "GG100".into(),
                title: "Spin&Gold $50".into(),
                format_code: Some(GameFormat::BlastSpin as u8),
                buyin_cents: Some(5000),
                rake_cents: None,
                buyin_currency: Currency::Usd as u8,
                players_count: Some(3),
                total_prize_pool_cents: Some(50000),
                multiplier_x100: Some(1000),
                hero_name: "HeroSpin".into(),
                hero_place: Some(1),
                hero_prize_cents: Some(40000),
                started_at_ts: Some(1_750_000_001),
                updated_at: 0,
            },
            pd_storage::TournamentSummaryRecord {
                room_id: Room::GGPoker as u8,
                tournament_hash: th2,
                tournament_id: "GG200".into(),
                title: "Spin&Gold $50".into(),
                format_code: Some(GameFormat::BlastSpin as u8),
                buyin_cents: Some(5000),
                rake_cents: None,
                buyin_currency: Currency::Usd as u8,
                players_count: Some(3),
                total_prize_pool_cents: Some(10000),
                multiplier_x100: Some(200),
                hero_name: "HeroSpin".into(),
                hero_place: Some(3),
                // `parse_gg_tournament_summary` emits `Some(0)` for untruncated unpaid 3rd place;
                // `None` means unknown/truncated payout and stays out of ROI denominator per S05.
                hero_prize_cents: Some(0),
                started_at_ts: Some(1_750_000_100),
                updated_at: 0,
            },
            pd_storage::TournamentSummaryRecord {
                room_id: Room::PokerStars as u8,
                tournament_hash: th3,
                tournament_id: "PS300".into(),
                title: "PS".into(),
                format_code: Some(GameFormat::BlastSpin as u8),
                buyin_cents: Some(100),
                rake_cents: None,
                buyin_currency: Currency::Usd as u8,
                players_count: Some(3),
                total_prize_pool_cents: Some(200),
                multiplier_x100: Some(200),
                hero_name: "HeroSpin".into(),
                // PS winner-only summary lacks hero_place when losing -> must NOT skew ROI
                hero_place: None,
                hero_prize_cents: Some(200),
                started_at_ts: Some(1_750_000_200),
                updated_at: 0,
            },
        ])
        .unwrap();

        let hero_id = db.resolve_player_id(Room::GGPoker, "HeroSpin").unwrap().unwrap();
        let vill_id = db.resolve_player_id(Room::GGPoker, "VillA").unwrap().unwrap();
        let rep = build_spin_analytics_report_cancellable(
            &db,
            &Subject::Alias {
                name: "HeroAlias".into(),
                members: vec![
                    pd_stats::AliasMember::unbounded(hero_id),
                    pd_stats::AliasMember::unbounded(
                        db.resolve_player_id(Room::PokerStars, "HeroSpin").unwrap().unwrap(),
                    ),
                ],
            },
            "HeroAlias".into(),
            &QueryFilter::new(),
            100,
            &|| false,
        )
        .unwrap();

        assert!(!rep.is_pool_mode);
        assert_eq!(rep.tournaments_count, 3);
        assert_eq!(rep.total_hands, 4);
        assert_eq!(rep.three_way.hands, 3);
        assert_eq!(rep.hu.hands, 1);
        // Net chips: GG1 (+30 + 20 = +50), GG2 (0), PS3 (-20) => total +30 chips across 3 games = +10 cEV/game
        assert!((rep.total_net_chips - 30.0).abs() < 1e-6);
        assert!((rep.cev_per_game.unwrap() - 10.0).abs() < 1e-6);
        // GG1 (+$400 on $50) + GG2 ($0 on $50) => total_buyin=$100, total_won=$400, net=+$300, ROI=300%, ITM=50%, Win=50%
        assert_eq!(rep.financial.summaries_matched, 3);
        assert_eq!(rep.financial.full_results_matched, 2);
        assert_eq!(rep.financial.itm_count, 1);
        assert_eq!(rep.financial.win_count, 1);
        assert!((rep.financial.roi_pct.unwrap() - 300.0).abs() < 1e-6);
        assert!((rep.financial.itm_pct.unwrap() - 50.0).abs() < 1e-6);

        // Opponent VillA MUST NOT inherit Hero's GG finish/ROI even if summary matches!
        let vill_rep = build_spin_analytics_report_cancellable(
            &db,
            &Subject::player(vill_id),
            "VillA".into(),
            &QueryFilter::new(),
            100,
            &|| false,
        )
        .unwrap();
        assert_eq!(vill_rep.financial.full_results_matched, 0);
        assert_eq!(vill_rep.financial.roi_pct, None);

        // Pool mode must expose tournaments/brackets cleanly without bogus cEV/game
        let pool_rep = build_spin_analytics_report_cancellable(
            &db,
            &Subject::AllPlayers,
            "All Players".into(),
            &QueryFilter::new(),
            100,
            &|| false,
        )
        .unwrap();
        assert!(pool_rep.is_pool_mode);
        assert_eq!(pool_rep.tournaments_count, 3);
        assert_eq!(pool_rep.cev_per_game, None);
        assert!(!pool_rep.stack_brackets.is_empty());

        // SPN-104: 4-max spin hands populate `four_way` without polluting `three_way`
        assert_eq!(rep.four_way.hands, 0);
        assert_eq!(pool_rep.four_way.hands, 0);
        let h_gg_4max = mk_spin(
            "SG4001",
            "GG400",
            Room::GGPoker,
            1_750_000_300,
            vec![
                seat_p(1, "VillBtn", 500, false, ""),
                seat_p(2, "VillSb", 500, false, ""),
                seat_p(3, "VillBb", 500, false, ""),
                seat_p(4, "HeroSpin", 500, true, "As Ks"),
            ],
            vec![
                RawEvent::simple(2, Street::Preflop, ActionKind::PostSb, bb / 2),
                RawEvent::simple(3, Street::Preflop, ActionKind::PostBb, bb),
                raise_ev(4, Street::Preflop, bb * 2),
                RawEvent::simple(1, Street::Preflop, ActionKind::Fold, 0),
                RawEvent::simple(2, Street::Preflop, ActionKind::Fold, 0),
                RawEvent::simple(3, Street::Preflop, ActionKind::Fold, 0),
                RawEvent::simple(4, Street::Preflop, ActionKind::UncalledReturn, bb),
                RawEvent::simple(4, Street::Preflop, ActionKind::Collect, (bb * 5) / 2),
            ],
            5000,
            Currency::Usd,
        );
        db.ingest_hands("spin_4max_test", vec![h_gg_4max], Vec::new()).unwrap();
        let rep4 = build_spin_analytics_report_cancellable(
            &db,
            &Subject::player(hero_id),
            "HeroSpin".into(),
            &QueryFilter::new(),
            100,
            &|| false,
        )
        .unwrap();
        assert_eq!(rep4.four_way.hands, 1);
        assert_eq!(rep4.three_way.hands, 2);
        assert_eq!(rep4.hu.hands, 1);
        assert!(
            rep4.stack_brackets.iter().any(|r| r.table_state == "4max" && r.position == "CO" && r.opps == 1),
            "expected 4max CO bracket row, got: {:?}",
            rep4.stack_brackets
        );

        let mut cohort_pids = vec![hero_id];
        cohort_pids.extend(8_800_001u64..=8_800_070u64);
        let rep_large_cohort = build_spin_analytics_report_cancellable(
            &db,
            &Subject::Cohort {
                name: Some("Spin71".into()),
                player_ids: cohort_pids,
            },
            "Spin71".into(),
            &QueryFilter::new(),
            100,
            &|| false,
        )
        .unwrap();
        assert!(
            rep_large_cohort.is_pool_mode,
            "Spin cohort > 64 members must switch to bounded pool_mode"
        );
        assert_eq!(
            rep_large_cohort.total_hands,
            rep4.total_hands,
            "large spin cohort pool_mode must filter strictly to cohort members ({} vs {})",
            rep_large_cohort.total_hands,
            rep4.total_hands
        );
        assert_ne!(vill_rep.total_hands, 0);
    }
}
