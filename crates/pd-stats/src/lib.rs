pub mod builtin_pack;
pub mod custom_spec;
pub mod distributions;
pub mod drilldown;
pub mod error;
pub mod pot_report;
pub mod query;
pub(crate) mod stage_filter;
pub mod vm;

pub use builtin_pack::{
    canonical_pack, core_builtin_pack, default_registry, is_core_builtin_stat_id,
    portrait_cubes_pack, PortraitCubesPack, PortraitGroup, CORE_BUILTIN_STAT_IDS,
};
pub use custom_spec::{
    build_plain_stat_from_spec, compile_custom_stat_spec_into_registry,
    compile_custom_stat_spec_into_registry_with_group, compile_custom_stats_two_pass,
    compile_custom_stats_two_pass_with_groups, parse_combo_169_ranges, CustomStatStoredSpec,
    ExpressionBuilderSpec, PlainBuilderSpec, SizeRangeSpec,
};
pub use distributions::{
    buckets_from_bb_edges, buckets_from_multiple_edges, buckets_from_pct_edges,
    cell_distribution_to_api_json, combo_169_label, compute_cell_distribution,
    compute_cell_distribution_cancellable, compute_cell_distribution_with_hands,
    compute_cell_distribution_with_hands_and_cache,
    compute_cell_distribution_with_hands_cancellable, compute_plain_cell_distribution,
    compute_plain_cell_distribution_with_hands,
    compute_plain_cell_distribution_with_hands_cancellable, compute_stats_and_distribution,
    compute_stats_and_distribution_cancellable, default_buckets_for_basis,
    default_postflop_pot_buckets, default_preflop_bb_buckets, default_raise_multiple_buckets,
    find_bucket_index, h2n_postflop_pot_buckets, is_identity_value_expr, is_weak_strength_slot,
    parse_combo_169_label, resolve_postflop_strength_slot, BxCounts, CategoryBucket, Cell169,
    CellDistribution, CellDistributionRequest, ExtendedStatSummary, FcrCounts,
    HandStrengthClassBucket, HistogramSpec, InlineDrilldownSpec, Matrix13x13,
    PostflopCategoryBreakdown, PostflopDiagram19, SizingBasis, SizingBucket, SizingBucketDef,
    SizingHistogram, H2N_STRENGTH_META, H2N_STRENGTH_SLOTS,
};
pub use drilldown::{
    audit_branch_closure_hands, collect_stat_sample_uids_batch,
    collect_stat_sample_uids_batch_cancellable, drilldown_entry_to_api_json,
    hand_drilldown_result_to_api_json, query_stat_hands, query_stat_hands_cancellable,
    query_stat_hands_with_minus_set, query_stat_hands_with_minus_set_and_cache,
    query_stat_hands_with_minus_set_cancellable,
    validate_branch_closure, BranchClosureAudit, BranchClosureReport, BranchSummary,
    DrilldownEntry, DrilldownFilter, HandDrilldownResult, HandSet,
};
pub use error::{Result, StatsError};
pub use pot_report::{
    collect_cached_pot_export_hands, collect_pot_report_export_hands_cancellable,
    collect_tournament_hands, collect_tournament_hands_with_tail, compute_pot_report,
    compute_pot_report_with_index,
    compute_pot_report_with_index_cancellable, pot_report_to_dashboard_json,
    query_cached_pot_hand_uids, query_cached_pot_hands, query_pot_report_hand_uids_cancellable,
    query_pot_report_hands, query_pot_report_hands_cancellable, CachedPotHand,
    CachedPotHandIndex, FlopPlayersFilter, HandStrengthStreet, MttTournamentRow, NetThresholdScope,
    PotBucketDrill, PotBucketRow, PotExportHand, PotHandsPageResult, PotHandsSort, PotReportResult,
    PotReportSections, PotReportSpec, PotReportStackBasis, PotTopHand, PotTypeFilter,
    StasFilterTag, TriFilter, MAX_CACHED_POT_HANDS,
};
pub use query::{
    canonical_hero_position, canonical_table_position, canonical_table_position_parts, AliasMember,
    AllInMode, CompiledFilter,
    QueryFilter, StackBasis, StackFilter, Subject,
};
pub use stage_filter::{
    hand_passes_mystery_phase, hand_passes_stage_x, resolve_export_stage_mystery_ctx,
    ExportStageMysteryCtx,
};
pub use vm::{
    evaluate_expression_formula, hand_matches_decision_stacks, parse_expression, pos_bit,
    redact_stat_map_for_pending_ev, redact_stat_result_for_pending_ev, stat_result_to_api_json,
    stats_pool, ActionMask, ArithExpr, CmpOp, EvScopeArg, ExprAst, ExprBinOp, ExpressionStatDef,
    HeroPrevMatch, LineAction, LineActor, LineAnchor, LinePattern, LineStep, NumericField,
    PlainStatDef, PotType, Pred, StatAccumulator, StatDef, StatEngine, StatRegistry, StatResult,
    StatScope, StatValueMode, StreetLineMatch, StreetRole, BLINDS_POS_MASK,
    CANONICAL_NUMERIC_FIELDS, STEAL_POS_MASK, STRADDLE_POS_BIT,
};

#[cfg(test)]
mod tests {
    mod regress_stats;
    use super::*;
    use pd_equity::classify::{enrich_hand, PostflopCategory};
    use pd_model::{
        canonicalize_and_verify, ActionKind, BoardSet, CanonicalHand, Card, Currency, GameFormat,
        GameType, HoleCards, Position, RawEvent, RawParsedHand, RawSeat, Room, Street, UNIT_SCALE,
    };
    use pd_storage::Database;
    use std::path::PathBuf;
    use std::time::{Instant, SystemTime, UNIX_EPOCH};

    fn temp_db_dir(tag: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        std::env::temp_dir().join(format!(
            "pd_stats_test_{tag}_{}_{nanos}",
            std::process::id()
        ))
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

    fn mk_hand(
        hand_id: &str,
        ts: i64,
        room: Room,
        format: GameFormat,
        bb: i64,
        seats: Vec<RawSeat>,
        events: Vec<RawEvent>,
        board_str: &str,
        rake: i64,
    ) -> CanonicalHand {
        let mut bs = BoardSet::EMPTY;
        if !board_str.is_empty() {
            let cards: Vec<Card> = board_str
                .split_whitespace()
                .map(|s| Card::parse(s).unwrap())
                .collect();
            bs.set_board(0, &cards);
        }
        let raw = RawParsedHand {
            room,
            room_hand_id: hand_id.to_string(),
            tournament_id: None,
            table_name: "T1".into(),
            game_type: GameType::Nlh,
            format,
            currency: Currency::Usd,
            table_max: 6,
            button_seat: seats[0].seat_no,
            timestamp_utc: ts,
            sb_units: bb / 2,
            bb_units: bb,
            ante_units: 0,
            straddle_units: 0,
            buyin_cents: if format.is_tournament() { 10_900 } else { 0 },
            bounty_pool_cents: 0,
            tournament_level: 0,
            rake_units: rake,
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
            seats,
            events,
            boards: bs,
            raw_text: format!("Hand #{hand_id}"),
        };
        let mut ch = canonicalize_and_verify(raw, 1, 1).expect("synthetic hand must verify");
        enrich_hand(&mut ch);
        ch
    }

    fn seat(no: u8, name: &str, stack: i64, cards: &str) -> RawSeat {
        RawSeat {
            seat_no: no,
            player_name: name.into(),
            starting_stack: stack,
            bounty: 0,
            hole_cards: if cards.is_empty() {
                HoleCards::EMPTY
            } else {
                HoleCards::parse_tokens(cards)
            },
            is_hero: name == "Hero",
            is_sitting_out: false,
            showed_hand: !cards.is_empty(),
            mucked_hand: false,
        }
    }

    #[test]
    fn ev_from_node_zero_on_fold_to_check_raise_and_exact_on_call() {
        let dir = temp_db_dir("ev_node");
        let mut db = Database::open_or_create(&dir).unwrap();
        let bb = 10_000; // $1.00

        // Hand 1: BTN Hero opens 2.5bb, BB calls. Flop pot = 5.5bb ($5.50).
        // BB checks, Hero cbets 2.5bb, BB check-raises to 7bb, Hero FOLDS!
        // Hero full-hand net = -5.00 bb, EV from flop start = -2.50 bb, EV from decision node = 0.00 bb!
        let h_fold_xr = mk_hand(
            "xr_fold",
            1_700_000_100,
            Room::PokerStars,
            GameFormat::Cash,
            bb,
            vec![
                seat(1, "Hero", 100 * bb, "Ah Kh"),
                seat(2, "SbV", 100 * bb, ""),
                seat(3, "BbV", 100 * bb, ""),
            ],
            vec![
                RawEvent::simple(2, Street::Preflop, ActionKind::PostSb, bb / 2),
                RawEvent::simple(3, Street::Preflop, ActionKind::PostBb, bb),
                raise_ev(1, Street::Preflop, 25_000),
                RawEvent::simple(2, Street::Preflop, ActionKind::Fold, 0),
                RawEvent::simple(3, Street::Preflop, ActionKind::Call, 15_000),
                RawEvent::simple(3, Street::Flop, ActionKind::Check, 0),
                RawEvent::simple(1, Street::Flop, ActionKind::Bet, 25_000),
                raise_ev(3, Street::Flop, 70_000),
                RawEvent::simple(1, Street::Flop, ActionKind::Fold, 0),
                RawEvent::simple(3, Street::Flop, ActionKind::UncalledReturn, 45_000),
                RawEvent::simple(3, Street::Flop, ActionKind::Collect, 105_000),
            ],
            "7c 6d 2s",
            0,
        );

        // Hand 2: Same check-raise spot, Hero CALLS 4.5bb and WINS at showdown (pot 19.5bb)!
        // Hero put in 2.5 (pre) + 2.5 (cbet) + 4.5 (call XR) = 9.5bb; collects 19.5bb -> full-hand net = +10.00 bb!
        // invested_before = 5.00 bb => ev_from_node = +10.00 + 5.00 = +15.00 bb (19.5bb won - 4.5bb call)!
        let h_call_xr = mk_hand(
            "xr_call",
            1_700_000_200,
            Room::PokerStars,
            GameFormat::Cash,
            bb,
            vec![
                seat(1, "Hero", 100 * bb, "As Ac"),
                seat(2, "SbV", 100 * bb, ""),
                seat(3, "BbV", 100 * bb, "Ks Qd"),
            ],
            vec![
                RawEvent::simple(2, Street::Preflop, ActionKind::PostSb, bb / 2),
                RawEvent::simple(3, Street::Preflop, ActionKind::PostBb, bb),
                raise_ev(1, Street::Preflop, 25_000),
                RawEvent::simple(2, Street::Preflop, ActionKind::Fold, 0),
                RawEvent::simple(3, Street::Preflop, ActionKind::Call, 15_000),
                RawEvent::simple(3, Street::Flop, ActionKind::Check, 0),
                RawEvent::simple(1, Street::Flop, ActionKind::Bet, 25_000),
                raise_ev(3, Street::Flop, 70_000),
                RawEvent::simple(1, Street::Flop, ActionKind::Call, 45_000),
                RawEvent::simple(3, Street::Turn, ActionKind::Check, 0),
                RawEvent::simple(1, Street::Turn, ActionKind::Check, 0),
                RawEvent::simple(3, Street::River, ActionKind::Check, 0),
                RawEvent::simple(1, Street::River, ActionKind::Check, 0),
                RawEvent::simple(1, Street::Showdown, ActionKind::Collect, 195_000),
            ],
            "7c 6d 2s 9h 3c",
            0,
        );

        db.ingest_hands("ev_node", vec![h_fold_xr, h_call_xr], vec![])
            .unwrap();
        let hero_id = db
            .resolve_player_id(Room::PokerStars, "Hero")
            .unwrap()
            .unwrap();

        let mut reg = canonical_pack();
        reg.register_plain(PlainStatDef::freq(
            "CALL_XR_FLOP",
            StatScope::Flop,
            Pred::line("O1.x H.b O1.r").unwrap(),
            Pred::ActionIs(ActionMask::CALL),
            "Called flop check-raise",
        ));
        reg.register_expression(
            ExpressionStatDef::parse("EV_FOLD_XR_NODE", "EVFromNodeBB(FOLD_TO_XR_FLOP)").unwrap(),
        );
        reg.register_expression(
            ExpressionStatDef::parse("EV_FOLD_XR_FLOP_START", "EVTotalNetBB(FOLD_TO_XR_FLOP, \"flop\")")
                .unwrap(),
        );
        reg.register_expression(
            ExpressionStatDef::parse("EV_FOLD_XR_HAND", "EVTotalNetBB(FOLD_TO_XR_FLOP)").unwrap(),
        );
        reg.register_expression(
            ExpressionStatDef::parse("EV_CALL_XR_NODE", "EVFromNodeBB(CALL_XR_FLOP)").unwrap(),
        );

        let res = StatEngine::compute(
            &db,
            &reg,
            &Subject::player(hero_id),
            &QueryFilter::new(),
            &[
                "FOLD_TO_XR_FLOP",
                "CALL_XR_FLOP",
                "EV_FOLD_XR_NODE",
                "EV_FOLD_XR_FLOP_START",
                "EV_FOLD_XR_HAND",
                "EV_CALL_XR_NODE",
            ],
        )
        .unwrap();

        let fold_xr = &res["FOLD_TO_XR_FLOP"];
        assert_eq!(fold_xr.actions, 1);
        assert_eq!(fold_xr.opps, 2);
        assert_eq!(fold_xr.ev_from_node_bb_total, 0.0, "fold to XR must be EXACT 0.00 bb from node!");
        assert!((fold_xr.net_bb_total - (-5.0)).abs() < 1e-9);
        assert_eq!(res["EV_FOLD_XR_NODE"].value, Some(0.0));
        assert!((res["EV_FOLD_XR_FLOP_START"].value.unwrap() - (-2.5)).abs() < 1e-9);
        assert!((res["EV_FOLD_XR_HAND"].value.unwrap() - (-5.0)).abs() < 1e-9);
        assert!((res["EV_CALL_XR_NODE"].value.unwrap() - 15.0).abs() < 1e-9);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn sizing_histogram_55pct_exact_bp_13x13_and_6_categories() {
        let dir = temp_db_dir("dist_55");
        let mut db = Database::open_or_create(&dir).unwrap();
        let bb = 100 * UNIT_SCALE; // 100 chips per BB

        // Pot before flop bet = 1080 chips (10.80 bb):
        // BTN opens to 540 (5.4 bb), SB folds (0? Let's post SB=50, BB=100, BTN raises to 515, SB folds, BB calls 415 => pot = 50 + 515 + 515 = 1080!).
        // Flop: BB checks, BTN bets EXACTLY 594 chips => 594 / 1080 = 55.00% = 5500 bp!
        // In IEEE 754 float: 594.0 / 1080.0 * 100.0 = 55.00000000000001 (classic PokerLens bug!).
        // With integer ratio_bp: EXACT 5500 bp -> NOT in [45%, 55%), IN [55%, 67%)!
        let h1 = mk_hand(
            "exact55_monster",
            1_700_001_000,
            Room::GGPoker,
            GameFormat::Cash,
            bb,
            vec![
                seat(1, "Hero", 10_000 * UNIT_SCALE, "7s 7h"), // Set on 7c 6d 2s -> Monster!
                seat(2, "SbV", 10_000 * UNIT_SCALE, ""),
                seat(3, "BbV", 10_000 * UNIT_SCALE, ""),
            ],
            vec![
                RawEvent::simple(2, Street::Preflop, ActionKind::PostSb, 50 * UNIT_SCALE),
                RawEvent::simple(3, Street::Preflop, ActionKind::PostBb, 100 * UNIT_SCALE),
                raise_ev(1, Street::Preflop, 515 * UNIT_SCALE),
                RawEvent::simple(2, Street::Preflop, ActionKind::Fold, 0),
                RawEvent::simple(3, Street::Preflop, ActionKind::Call, 415 * UNIT_SCALE),
                // Flop pot = 1080 * UNIT_SCALE
                RawEvent::simple(3, Street::Flop, ActionKind::Check, 0),
                RawEvent::simple(1, Street::Flop, ActionKind::Bet, 594 * UNIT_SCALE),
                RawEvent::simple(3, Street::Flop, ActionKind::Fold, 0),
                RawEvent::simple(1, Street::Flop, ActionKind::UncalledReturn, 594 * UNIT_SCALE),
                RawEvent::simple(1, Street::Flop, ActionKind::Collect, 1_080 * UNIT_SCALE),
            ],
            "7c 6d 2s",
            0,
        );

        // Hand 2: Hero has As Ks on Qs 8s 2d -> Flush Draw (Draw category!), checks flop (miss on CBET_FLOP)
        let h2 = mk_hand(
            "draw_check",
            1_700_001_100,
            Room::GGPoker,
            GameFormat::Cash,
            bb,
            vec![
                seat(1, "Hero", 10_000 * UNIT_SCALE, "As Ks"),
                seat(2, "SbV", 10_000 * UNIT_SCALE, ""),
                seat(3, "BbV", 10_000 * UNIT_SCALE, "Qd Jc"),
            ],
            vec![
                RawEvent::simple(2, Street::Preflop, ActionKind::PostSb, 50 * UNIT_SCALE),
                RawEvent::simple(3, Street::Preflop, ActionKind::PostBb, 100 * UNIT_SCALE),
                raise_ev(1, Street::Preflop, 250 * UNIT_SCALE),
                RawEvent::simple(2, Street::Preflop, ActionKind::Fold, 0),
                RawEvent::simple(3, Street::Preflop, ActionKind::Call, 150 * UNIT_SCALE),
                RawEvent::simple(3, Street::Flop, ActionKind::Check, 0),
                RawEvent::simple(1, Street::Flop, ActionKind::Check, 0),
                RawEvent::simple(3, Street::Turn, ActionKind::Check, 0),
                RawEvent::simple(1, Street::Turn, ActionKind::Check, 0),
                RawEvent::simple(3, Street::River, ActionKind::Check, 0),
                RawEvent::simple(1, Street::River, ActionKind::Check, 0),
                RawEvent::simple(3, Street::Showdown, ActionKind::Collect, 550 * UNIT_SCALE),
            ],
            "Qs 8s 2d 4c 9h",
            0,
        );

        // Hand 3: Hero has Ac Kd on Ah 9c 3d -> Top Pair Strong Kicker (Strong category!), cbets 33% pot
        let h3 = mk_hand(
            "strong_33",
            1_700_001_200,
            Room::GGPoker,
            GameFormat::Cash,
            bb,
            vec![
                seat(1, "Hero", 10_000 * UNIT_SCALE, "Ac Kd"),
                seat(2, "SbV", 10_000 * UNIT_SCALE, ""),
                seat(3, "BbV", 10_000 * UNIT_SCALE, ""),
            ],
            vec![
                RawEvent::simple(2, Street::Preflop, ActionKind::PostSb, 50 * UNIT_SCALE),
                RawEvent::simple(3, Street::Preflop, ActionKind::PostBb, 100 * UNIT_SCALE),
                raise_ev(1, Street::Preflop, 275 * UNIT_SCALE),
                RawEvent::simple(2, Street::Preflop, ActionKind::Fold, 0),
                RawEvent::simple(3, Street::Preflop, ActionKind::Call, 175 * UNIT_SCALE),
                // Flop pot = 600 * UNIT_SCALE, bet 198 = 33.00% (3300 bp -> [25%, 35%))
                RawEvent::simple(3, Street::Flop, ActionKind::Check, 0),
                RawEvent::simple(1, Street::Flop, ActionKind::Bet, 198 * UNIT_SCALE),
                RawEvent::simple(3, Street::Flop, ActionKind::Fold, 0),
                RawEvent::simple(1, Street::Flop, ActionKind::UncalledReturn, 198 * UNIT_SCALE),
                RawEvent::simple(1, Street::Flop, ActionKind::Collect, 600 * UNIT_SCALE),
            ],
            "Ah 9c 3d",
            0,
        );

        db.ingest_hands("dist_test", vec![h1, h2, h3], vec![])
            .unwrap();
        let hero_id = db
            .resolve_player_id(Room::GGPoker, "Hero")
            .unwrap()
            .unwrap();
        let reg = canonical_pack();

        let dist = compute_cell_distribution(
            &db,
            &reg,
            &Subject::player(hero_id),
            &QueryFilter::new(),
            "CBET_FLOP",
            &CellDistributionRequest::default(),
        )
        .unwrap();

        assert_eq!(dist.stat.opps, 3);
        assert_eq!(dist.stat.actions, 2);

        // Verify exact [lo, hi) sizing histogram on 594/1080 = 5500 bp!
        let pot_hist = dist.histogram(SizingBasis::AmountToPot).unwrap();
        assert_eq!(pot_hist.total_sized_actions, 2);
        let b_25_35 = pot_hist.buckets.iter().find(|b| b.lo_bp == 2500).unwrap();
        let b_45_55 = pot_hist.buckets.iter().find(|b| b.lo_bp == 4500).unwrap();
        let b_55_67 = pot_hist.buckets.iter().find(|b| b.lo_bp == 5500).unwrap();
        assert_eq!(b_25_35.count, 1, "198/600 = 3300 bp must land in [25%, 35%)");
        assert_eq!(b_45_55.count, 0, "594/1080 = 5500 bp must NOT land in [45%, 55%)");
        assert_eq!(b_55_67.count, 1, "594/1080 = 5500 bp MUST land in [55%, 67%)");
        assert_eq!(b_55_67.min_size_bp, Some(5500));
        assert_eq!(b_55_67.max_size_bp, Some(5500));
        assert!((b_55_67.share_of_street.unwrap() - 50.0).abs() < 1e-9);

        // Verify 13x13 matrix accumulation
        assert_eq!(dist.matrix.known_hands, 3);
        assert_eq!(dist.matrix.unknown_hands, 0);
        let idx_77 = parse_combo_169_label("77").unwrap();
        let idx_aks = parse_combo_169_label("AKs").unwrap();
        let idx_ako = parse_combo_169_label("AKo").unwrap();
        assert_eq!(dist.matrix.cell(idx_77).bet_raise, 1);
        assert_eq!(dist.matrix.cell(idx_77).opps, 1);
        assert_eq!(dist.matrix.cell(idx_aks).check, 1);
        assert_eq!(dist.matrix.cell(idx_aks).actions, 0);
        assert_eq!(dist.matrix.cell(idx_ako).bet_raise, 1);

        // Verify 6 postflop categories
        assert_eq!(dist.categories.classified_count, 3);
        assert_eq!(dist.categories.get(PostflopCategory::Monster).count, 1);
        assert_eq!(dist.categories.get(PostflopCategory::Monster).bet_raise, 1);
        assert_eq!(dist.categories.get(PostflopCategory::Draw).count, 1);
        assert_eq!(dist.categories.get(PostflopCategory::Draw).check, 1);
        assert_eq!(dist.categories.get(PostflopCategory::Strong).count, 1);
        assert_eq!(dist.categories.get(PostflopCategory::Strong).bet_raise, 1);

        // Verify 1-click drilldown by sizing bucket, combo169, and category + Action/Miss/Opp + A minus B
        let dd_bucket = query_stat_hands(
            &db,
            &reg,
            &Subject::player(hero_id),
            &QueryFilter::new(),
            "CBET_FLOP",
            HandSet::Action,
            None,
            &DrilldownFilter::bucket(SizingBasis::AmountToPot, b_55_67.index),
            10,
            0,
        )
        .unwrap();
        assert_eq!(dd_bucket.total_count, 1);
        assert_eq!(dd_bucket.hands[0].sizing_bp, Some(5500));

        let dd_miss = query_stat_hands(
            &db,
            &reg,
            &Subject::player(hero_id),
            &QueryFilter::new(),
            "CBET_FLOP",
            HandSet::Miss,
            None,
            &DrilldownFilter::none(),
            10,
            0,
        )
        .unwrap();
        assert_eq!(dd_miss.total_count, 1);
        assert_eq!(dd_miss.hands[0].combo_169, Some(idx_aks));
        assert_eq!(dd_miss.hands[0].postflop_category, Some(PostflopCategory::Draw));

        let dd_cat = query_stat_hands(
            &db,
            &reg,
            &Subject::player(hero_id),
            &QueryFilter::new(),
            "CBET_FLOP",
            HandSet::Opportunity,
            None,
            &DrilldownFilter::category(PostflopCategory::Monster),
            10,
            0,
        )
        .unwrap();
        assert_eq!(dd_cat.total_count, 1);
        assert_eq!(dd_cat.hands[0].combo_169, Some(idx_77));

        // Multi-combo 13x13 selection (union of 77 + AKs, excluding AKo)
        let dd_multi = query_stat_hands(
            &db,
            &reg,
            &Subject::player(hero_id),
            &QueryFilter::new(),
            "CBET_FLOP",
            HandSet::Opportunity,
            None,
            &DrilldownFilter::combos(&[idx_77, idx_aks]),
            10,
            0,
        )
        .unwrap();
        assert_eq!(dd_multi.total_count, 2);
        let multi_combos: std::collections::BTreeSet<Option<u8>> =
            dd_multi.hands.iter().map(|h| h.combo_169).collect();
        assert!(multi_combos.contains(&Some(idx_77)));
        assert!(multi_combos.contains(&Some(idx_aks)));
        assert!(!multi_combos.contains(&Some(idx_ako)));

        // Pagination zero-duplicate test across pages of size 1
        let p0 = query_stat_hands(
            &db,
            &reg,
            &Subject::player(hero_id),
            &QueryFilter::new(),
            "CBET_FLOP",
            HandSet::Opportunity,
            None,
            &DrilldownFilter::none(),
            1,
            0,
        )
        .unwrap();
        let p1 = query_stat_hands(
            &db,
            &reg,
            &Subject::player(hero_id),
            &QueryFilter::new(),
            "CBET_FLOP",
            HandSet::Opportunity,
            None,
            &DrilldownFilter::none(),
            1,
            1,
        )
        .unwrap();
        let p2 = query_stat_hands(
            &db,
            &reg,
            &Subject::player(hero_id),
            &QueryFilter::new(),
            "CBET_FLOP",
            HandSet::Opportunity,
            None,
            &DrilldownFilter::none(),
            1,
            2,
        )
        .unwrap();
        assert_eq!(p0.total_count, 3);
        let uids: std::collections::HashSet<u64> = [
            p0.hands[0].hand_uid,
            p1.hands[0].hand_uid,
            p2.hands[0].hand_uid,
        ]
        .into_iter()
        .collect();
        assert_eq!(uids.len(), 3, "pagination must have ZERO duplicate hands");

        // A minus B test: CBET_FLOP Opportunity minus CBET_FLOP Action == CBET_FLOP Miss!
        let a_minus_b = query_stat_hands_with_minus_set(
            &db,
            &reg,
            &Subject::player(hero_id),
            &QueryFilter::new(),
            "CBET_FLOP",
            HandSet::Opportunity,
            Some(("CBET_FLOP", HandSet::Action)),
            &DrilldownFilter::none(),
            10,
            0,
        )
        .unwrap();
        assert_eq!(a_minus_b.total_count, 1);
        assert_eq!(a_minus_b.hands[0].hand_uid, dd_miss.hands[0].hand_uid);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn expression_engine_all_functions_unrounded_nodata_and_drilldown() {
        let dir = temp_db_dir("expr");
        let mut db = Database::open_or_create(&dir).unwrap();
        let bb = 10_000;

        // 3 hands:
        // H1: Hero BTN raises 2.5bb, SB folds, BB folds -> won without SD (+1.5bb)
        // H2: Hero BTN raises 2.5bb, SB folds, BB calls, checked down, Hero wins SD (+3.0bb)
        // H3: Hero BTN folds (0bb)
        let h1 = mk_hand(
            "e1",
            1_700_002_000,
            Room::Poker888,
            GameFormat::Cash,
            bb,
            vec![
                seat(1, "Hero", 100 * bb, "Ah Qh"),
                seat(2, "Sb", 100 * bb, ""),
                seat(3, "Bb", 100 * bb, ""),
            ],
            vec![
                RawEvent::simple(2, Street::Preflop, ActionKind::PostSb, 5_000),
                RawEvent::simple(3, Street::Preflop, ActionKind::PostBb, 10_000),
                raise_ev(1, Street::Preflop, 25_000),
                RawEvent::simple(2, Street::Preflop, ActionKind::Fold, 0),
                RawEvent::simple(3, Street::Preflop, ActionKind::Fold, 0),
                RawEvent::simple(1, Street::Preflop, ActionKind::UncalledReturn, 15_000),
                RawEvent::simple(1, Street::Preflop, ActionKind::Collect, 25_000),
            ],
            "",
            0,
        );
        let h2 = mk_hand(
            "e2",
            1_700_002_100,
            Room::Poker888,
            GameFormat::Cash,
            bb,
            vec![
                seat(1, "Hero", 100 * bb, "As Ks"),
                seat(2, "Sb", 100 * bb, ""),
                seat(3, "Bb", 100 * bb, "9c 8c"),
            ],
            vec![
                RawEvent::simple(2, Street::Preflop, ActionKind::PostSb, 5_000),
                RawEvent::simple(3, Street::Preflop, ActionKind::PostBb, 10_000),
                raise_ev(1, Street::Preflop, 25_000),
                RawEvent::simple(2, Street::Preflop, ActionKind::Fold, 0),
                RawEvent::simple(3, Street::Preflop, ActionKind::Call, 15_000),
                RawEvent::simple(3, Street::Flop, ActionKind::Check, 0),
                RawEvent::simple(1, Street::Flop, ActionKind::Check, 0),
                RawEvent::simple(3, Street::Turn, ActionKind::Check, 0),
                RawEvent::simple(1, Street::Turn, ActionKind::Check, 0),
                RawEvent::simple(3, Street::River, ActionKind::Check, 0),
                RawEvent::simple(1, Street::River, ActionKind::Check, 0),
                RawEvent::simple(1, Street::Showdown, ActionKind::Collect, 55_000),
            ],
            "Ad 7d 2c 4h 3s",
            0,
        );
        let h3 = mk_hand(
            "e3",
            1_700_002_200,
            Room::Poker888,
            GameFormat::Cash,
            bb,
            vec![
                seat(1, "Hero", 100 * bb, "7c 2d"),
                seat(2, "Sb", 100 * bb, ""),
                seat(3, "Bb", 100 * bb, ""),
            ],
            vec![
                RawEvent::simple(2, Street::Preflop, ActionKind::PostSb, 5_000),
                RawEvent::simple(3, Street::Preflop, ActionKind::PostBb, 10_000),
                RawEvent::simple(1, Street::Preflop, ActionKind::Fold, 0),
                RawEvent::simple(2, Street::Preflop, ActionKind::Fold, 0),
                RawEvent::simple(3, Street::Preflop, ActionKind::UncalledReturn, 5_000),
                RawEvent::simple(3, Street::Preflop, ActionKind::Collect, 10_000),
            ],
            "",
            0,
        );

        db.ingest_hands("expr", vec![h1, h2, h3], vec![]).unwrap();
        let hero_id = db
            .resolve_player_id(Room::Poker888, "Hero")
            .unwrap()
            .unwrap();

        let mut reg = default_registry();
        // Register stat with dots and special characters!
        reg.register_plain(PlainStatDef::freq(
            "CL.RFI.BTN-v1",
            StatScope::Preflop,
            Pred::and(vec![Pred::Unopened, Pred::HeroPosIn(pos_bit(Position::Btn))]),
            Pred::ActionIs(ActionMask::BET_OR_RAISE),
            "dotted test stat",
        ));
        reg.register_expression(
            ExpressionStatDef::parse(
                "EXPR_EXACT_UNROUNDED",
                "value(cl.rfi.btn-v1) * 3.0",
            )
            .unwrap(),
        );
        reg.register_expression(
            ExpressionStatDef::parse(
                "EXPR_COMBO",
                "if(Opps(VPIP) >= 3, Cases(VPIP) + WonAnyPotCases(HANDS) + WentToSDCases(HANDS) + WonAtSDCases(HANDS) + LostAtSDCases(HANDS), 0)",
            )
            .unwrap(),
        );
        reg.register_expression(
            ExpressionStatDef::parse(
                "EXPR_ARGMIN",
                "ArgMinIndex(Value(VPIP), 12.5, max(Value(W$SD), 50), min(99, 100))",
            )
            .unwrap(),
        );
        reg.register_expression(
            ExpressionStatDef::parse(
                "EXPR_MONEY",
                "AmountWon(HANDS) + AmountWonCurrency(HANDS)",
            )
            .unwrap(),
        );
        reg.register_expression(
            ExpressionStatDef::parse("EXPR_DIV_ZERO", "Cases(VPIP) / Opps(FIVEBET)").unwrap(),
        );

        let res = StatEngine::compute(
            &db,
            &reg,
            &Subject::player(hero_id),
            &QueryFilter::new(),
            &[
                "CL.RFI.BTN-v1",
                "FIVEBET",
                "EXPR_EXACT_UNROUNDED",
                "EXPR_COMBO",
                "EXPR_ARGMIN",
                "EXPR_MONEY",
                "EXPR_DIV_ZERO",
            ],
        )
        .unwrap();

        // 2/3 = 66.66666666666667% -> * 3.0 MUST be exact 200.0 (proves NO intermediate rounding!)
        assert!((res["EXPR_EXACT_UNROUNDED"].value.unwrap() - 200.0).abs() < 1e-12);
        // VPIP cases=2 + WonAnyPot=2 + WentToSD=1 + WonAtSD=1 + LostAtSD=0 => 6
        assert_eq!(res["EXPR_COMBO"].value, Some(6.0));
        // ArgMinIndex(66.667, 12.5, 100.0, 99.0) => index 1!
        assert_eq!(res["EXPR_ARGMIN"].value, Some(1.0));
        // Net BB = +1.5 + +3.0 + 0 = +4.5 bb; Net Currency = +$4.50 => sum = 9.0
        assert!((res["EXPR_MONEY"].value.unwrap() - 9.0).abs() < 1e-9);
        // Honest NO_DATA rule: FIVEBET has 0 opps -> pct=None, display="--", div-by-zero=None!
        assert_eq!(res["FIVEBET"].opps, 0);
        assert_eq!(res["FIVEBET"].pct, None);
        assert_eq!(res["FIVEBET"].display_value(1), "--");
        assert_eq!(res["EXPR_DIV_ZERO"].value, None);

        // Identity wrapper expression drilldown resolves dependency plain stat `CL.RFI.BTN-v1` and returns its hands,
        // while transformed/inverted expressions (`* 3.0`, `100 - Value(X)`) report dependencies without dumping misleading hands!
        reg.register_expression(
            ExpressionStatDef::parse("EXPR_IDENTITY_WRAPPER", "Value(CL.RFI.BTN-v1)").unwrap(),
        );
        reg.register_expression(
            ExpressionStatDef::parse("EXPR_INVERTED", "100 - Value(CL.RFI.BTN-v1)").unwrap(),
        );
        let id_dd = query_stat_hands(
            &db,
            &reg,
            &Subject::player(hero_id),
            &QueryFilter::new(),
            "EXPR_IDENTITY_WRAPPER",
            HandSet::Action,
            None,
            &DrilldownFilter::none(),
            10,
            0,
        )
        .unwrap();
        assert_eq!(id_dd.resolved_dependency_stats, vec!["CL.RFI.BTN-v1".to_string()]);
        assert_eq!(id_dd.total_count, 2);

        let expr_dd = query_stat_hands(
            &db,
            &reg,
            &Subject::player(hero_id),
            &QueryFilter::new(),
            "EXPR_EXACT_UNROUNDED",
            HandSet::Action,
            None,
            &DrilldownFilter::none(),
            10,
            0,
        )
        .unwrap();
        assert_eq!(expr_dd.resolved_dependency_stats, vec!["CL.RFI.BTN-v1".to_string()]);
        assert_eq!(expr_dd.total_count, 0);

        let inv_dd = query_stat_hands(
            &db,
            &reg,
            &Subject::player(hero_id),
            &QueryFilter::new(),
            "EXPR_INVERTED",
            HandSet::Action,
            None,
            &DrilldownFilter::none(),
            10,
            0,
        )
        .unwrap();
        assert_eq!(inv_dd.resolved_dependency_stats, vec!["CL.RFI.BTN-v1".to_string()]);
        assert_eq!(inv_dd.total_count, 0);

        // Cycle detection check
        reg.register_expression(ExpressionStatDef::parse("CYC_A", "Value(CYC_B) + 1").unwrap());
        reg.register_expression(ExpressionStatDef::parse("CYC_B", "Value(CYC_A) + 1").unwrap());
        let cyc_err = StatEngine::compute(
            &db,
            &reg,
            &Subject::player(hero_id),
            &QueryFilter::new(),
            &["CYC_A"],
        );
        assert!(matches!(cyc_err, Err(StatsError::CyclicExpression(_))));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn field_vs_field_predicates_unlimited_cross_street_line_and_allin_modes() {
        let dir = temp_db_dir("advanced_vm");
        let mut db = Database::open_or_create(&dir).unwrap();
        let bb = 10_000;

        // Deep 16-step multi-street hand (ZERO 12-step limit!) with exact cross-street actor_seat binding
        // AND Hero facing an open with `2*open - bb <= 0.5*eff_stack`!
        // Open = 3bb, eff_stack = 100bb -> 2*3 - 1 = 5 <= 50 (TRUE!).
        // 16 non-fold steps across Preflop(4) + Flop(4) + Turn(4) + River(4) = 16 steps!
        let h_long = mk_hand(
            "long16",
            1_700_003_000,
            Room::CoinPoker,
            GameFormat::Cash,
            bb,
            vec![
                seat(1, "Hero", 100 * bb, "Ah Kh"),
                seat(2, "Villain1", 100 * bb, "Qd Qc"),
                seat(3, "BbPass", 100 * bb, ""),
            ],
            vec![
                RawEvent::simple(2, Street::Preflop, ActionKind::PostSb, 5_000),
                RawEvent::simple(3, Street::Preflop, ActionKind::PostBb, 10_000),
                // Pre (4 non-fold steps): H raises 3bb, O1 raises 9bb, Bb folds, H raises 20bb, O1 calls 11bb
                raise_ev(1, Street::Preflop, 30_000),
                raise_ev(2, Street::Preflop, 90_000),
                RawEvent::simple(3, Street::Preflop, ActionKind::Fold, 0),
                raise_ev(1, Street::Preflop, 200_000),
                RawEvent::simple(2, Street::Preflop, ActionKind::Call, 110_000),
                // Flop (4 non-fold steps): O1 checks, H bets 5bb, O1 raises 12bb, H calls 7bb
                RawEvent::simple(2, Street::Flop, ActionKind::Check, 0),
                RawEvent::simple(1, Street::Flop, ActionKind::Bet, 50_000),
                raise_ev(2, Street::Flop, 120_000),
                RawEvent::simple(1, Street::Flop, ActionKind::Call, 70_000),
                // Turn (4 non-fold steps): O1 checks, H bets 5bb, O1 raises 12bb, H calls 7bb
                RawEvent::simple(2, Street::Turn, ActionKind::Check, 0),
                RawEvent::simple(1, Street::Turn, ActionKind::Bet, 50_000),
                raise_ev(2, Street::Turn, 120_000),
                RawEvent::simple(1, Street::Turn, ActionKind::Call, 70_000),
                // River (4 non-fold steps): O1 checks, H bets 5bb, O1 raises 12bb, H calls 7bb
                RawEvent::simple(2, Street::River, ActionKind::Check, 0),
                RawEvent::simple(1, Street::River, ActionKind::Bet, 50_000),
                raise_ev(2, Street::River, 120_000),
                RawEvent::simple(1, Street::River, ActionKind::Call, 70_000),
                RawEvent::simple(1, Street::Showdown, ActionKind::Collect, 1_130_000),
            ],
            "As 7c 2d 9h 3s",
            0,
        );

        // Hand 2: H2N 1.5bb all-in toggle test: Hero has 11.0bb, opens to 10.0bb (leaves 1.0bb <= 1.5bb!)
        // Under AllInMode::Strict => NOT all-in; under AllInMode::H2n15Bb => IS all-in!
        let h_15bb = mk_hand(
            "h2n_15bb",
            1_700_003_100,
            Room::CoinPoker,
            GameFormat::Mtt,
            bb,
            vec![
                seat(1, "Hero", 110_000, "Ad Kd"), // 11.0 bb
                seat(2, "Sb", 100 * bb, ""),
                seat(3, "Bb", 100 * bb, ""),
            ],
            vec![
                RawEvent::simple(2, Street::Preflop, ActionKind::PostSb, 5_000),
                RawEvent::simple(3, Street::Preflop, ActionKind::PostBb, 10_000),
                raise_ev(1, Street::Preflop, 100_000), // leaves 1.0 bb behind!
                RawEvent::simple(2, Street::Preflop, ActionKind::Fold, 0),
                RawEvent::simple(3, Street::Preflop, ActionKind::Fold, 0),
                RawEvent::simple(1, Street::Preflop, ActionKind::UncalledReturn, 90_000),
                RawEvent::simple(1, Street::Preflop, ActionKind::Collect, 25_000),
            ],
            "",
            0,
        );

        db.ingest_hands("adv", vec![h_long, h_15bb], vec![])
            .unwrap();
        let hero_id = db
            .resolve_player_id(Room::CoinPoker, "Hero")
            .unwrap()
            .unwrap();

        let mut reg = canonical_pack();
        // 15-step cross-street pattern before Hero's final river call (16th step!), binding O1 across all 4 streets!
        let pat15 = LinePattern::parse_dsl(
            "pre:H.r O1.r H.r O1.c flop:O1.x H.b O1.r H.c turn:O1.x H.b O1.r H.c river:O1.x H.b O1.r",
            None,
            LineAnchor::Exact,
        )
        .unwrap();
        assert_eq!(pat15.steps.len(), 15, "must allow > 12 steps with zero cap");
        reg.register_plain(PlainStatDef::freq(
            "CROSS_STREET_15",
            StatScope::River,
            Pred::LineMatch(pat15),
            Pred::ActionIs(ActionMask::CALL),
            "15-step cross-street bound actor line",
        ));
        reg.register_plain(PlainStatDef::freq(
            "FIELD_VS_FIELD_4BET",
            StatScope::Preflop,
            Pred::and(vec![
                Pred::cmp_expr("2*open - bb <= 0.5*eff_stack").unwrap(),
                Pred::cmp_expr("spr >= 1.0").unwrap(),
                Pred::cmp_field(NumericField::NBets, CmpOp::Eq, 2.0),
            ]),
            Pred::ActionIs(ActionMask::BET_OR_RAISE),
            "Field-vs-field arithmetic predicate",
        ));
        reg.register_plain(PlainStatDef::freq(
            "OPEN_AI_MODE",
            StatScope::Preflop,
            Pred::Unopened,
            Pred::and(vec![Pred::ActionIs(ActionMask::BET_OR_RAISE), Pred::IsModeAllIn]),
            "Open all-in respecting AllInMode toggle",
        ));

        let strict_res = StatEngine::compute(
            &db,
            &reg,
            &Subject::player(hero_id),
            &QueryFilter::new().with_allin_mode(AllInMode::Strict),
            &["CROSS_STREET_15", "FIELD_VS_FIELD_4BET", "OPEN_AI_MODE"],
        )
        .unwrap();
        assert_eq!(strict_res["CROSS_STREET_15"].opps, 1);
        assert_eq!(strict_res["CROSS_STREET_15"].actions, 1);
        assert_eq!(strict_res["FIELD_VS_FIELD_4BET"].opps, 1);
        assert_eq!(strict_res["FIELD_VS_FIELD_4BET"].actions, 1);
        assert_eq!(strict_res["OPEN_AI_MODE"].opps, 2);
        assert_eq!(strict_res["OPEN_AI_MODE"].actions, 0, "1bb remaining is NOT strict all-in");

        let h2n_res = StatEngine::compute(
            &db,
            &reg,
            &Subject::player(hero_id),
            &QueryFilter::new().with_allin_mode(AllInMode::H2n15Bb),
            &["OPEN_AI_MODE"],
        )
        .unwrap();
        assert_eq!(h2n_res["OPEN_AI_MODE"].actions, 1, "1bb remaining IS H2N <=1.5bb all-in");

        // Stack filter test: OwnStack in [10, 15] bb should match ONLY h_15bb
        let stack_res = StatEngine::compute(
            &db,
            &reg,
            &Subject::player(hero_id),
            &QueryFilter::new().with_stack_filter(StackFilter::between(
                StackBasis::OwnStack,
                Some(10.0),
                Some(15.0),
            )),
            &["HANDS"],
        )
        .unwrap();
        assert_eq!(stack_res["HANDS"].opps, 1);

        // Alias with date window test
        let alias = Subject::alias(
            "HeroAlias",
            vec![AliasMember::with_range(
                hero_id,
                Some(1_700_003_050),
                Some(1_700_003_200),
            )],
        );
        let alias_res = StatEngine::compute(&db, &reg, &alias, &QueryFilter::new(), &["HANDS"]).unwrap();
        assert_eq!(alias_res["HANDS"].opps, 1);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn builtin_packs_counts_and_branch_closure_invariant() {
        let canon = canonical_pack();
        assert!(
            canon.len() >= 73,
            "canonical pack must have >= 73 stats, got {}",
            canon.len()
        );
        for required in [
            "HANDS",
            "HANDS_NO_WALK",
            "VPIP",
            "PFR",
            "VPIP_H2N",
            "WTSD",
            "WTSD_ALL_FLOPS",
            "WSD",
            "WSD_ALL",
            "WWSF",
            "BB_PER_100",
            "BB_PER_100_NO_WALK",
            "EV_BB_PER_100",
            "RFI",
            "RFI_UTG",
            "RFI_BTN",
            "RFI_SB",
            "OPEN_LIMP",
            "LIMP",
            "LIMP_H2N",
            "STEAL",
            "ISO_RAISE",
            "COLD_CALL",
            "THREEBET",
            "SQUEEZE",
            "FOLD_TO_3BET",
            "CALL_3BET",
            "FOURBET",
            "FOLD_TO_4BET_OF_OPENER",
            "FIVEBET",
            "CBET_FLOP",
            "CBET_TURN",
            "CBET_RIVER",
            "DELAYED_CBET_TURN",
            "FOLD_TO_CBET_FLOP",
            "RAISE_CBET_FLOP",
            "DONK_FLOP",
            "PROBE_TURN",
            "BET_VS_MISSED_CBET_FLOP",
            "CHECK_RAISE_FLOP",
            "AFQ",
        ] {
            assert!(canon.get(required).is_some(), "missing canonical stat {required}");
        }

        let cubes = portrait_cubes_pack();
        assert_eq!(cubes.axis_count(), 94, "portrait-cubes must contain all 94 clean HUD axes");
        assert_eq!(cubes.groups.len(), 6);
        assert_eq!(
            cubes.groups.iter().map(|g| g.stat_keys.len()).sum::<usize>(),
            94
        );
        for key in &cubes.stat_keys {
            assert!(
                cubes.registry.get(key).is_some(),
                "portrait-cubes axis '{key}' missing from registry"
            );
        }

        // Verify branch closure invariant on Fold + Call + Raise vs CBet Flop (and HU outcomes WS+LS+WN+LN)
        let dir = temp_db_dir("closure");
        let mut db = Database::open_or_create(&dir).unwrap();
        let bb = 10_000;

        // 3 hands facing CBet Flop (Hero in BB called BTN open):
        // Hand 1: Hero folds to cbet -> LN HU
        // Hand 2: Hero calls cbet and wins SD -> WS HU
        // Hand 3: Hero raises cbet, BTN folds -> WN HU
        let h_fold = mk_hand(
            "cl1",
            1_700_004_000,
            Room::PokerStars,
            GameFormat::Cash,
            bb,
            vec![
                seat(1, "BtnV", 100 * bb, ""),
                seat(2, "SbV", 100 * bb, ""),
                seat(3, "Hero", 100 * bb, "Jh Td"),
            ],
            vec![
                RawEvent::simple(2, Street::Preflop, ActionKind::PostSb, 5_000),
                RawEvent::simple(3, Street::Preflop, ActionKind::PostBb, 10_000),
                raise_ev(1, Street::Preflop, 25_000),
                RawEvent::simple(2, Street::Preflop, ActionKind::Fold, 0),
                RawEvent::simple(3, Street::Preflop, ActionKind::Call, 15_000),
                RawEvent::simple(3, Street::Flop, ActionKind::Check, 0),
                RawEvent::simple(1, Street::Flop, ActionKind::Bet, 20_000),
                RawEvent::simple(3, Street::Flop, ActionKind::Fold, 0),
                RawEvent::simple(1, Street::Flop, ActionKind::UncalledReturn, 20_000),
                RawEvent::simple(1, Street::Flop, ActionKind::Collect, 55_000),
            ],
            "As 8c 3d",
            0,
        );
        let h_call = mk_hand(
            "cl2",
            1_700_004_100,
            Room::PokerStars,
            GameFormat::Cash,
            bb,
            vec![
                seat(1, "BtnV", 100 * bb, "Kd Jc"),
                seat(2, "SbV", 100 * bb, ""),
                seat(3, "Hero", 100 * bb, "Ah 8h"),
            ],
            vec![
                RawEvent::simple(2, Street::Preflop, ActionKind::PostSb, 5_000),
                RawEvent::simple(3, Street::Preflop, ActionKind::PostBb, 10_000),
                raise_ev(1, Street::Preflop, 25_000),
                RawEvent::simple(2, Street::Preflop, ActionKind::Fold, 0),
                RawEvent::simple(3, Street::Preflop, ActionKind::Call, 15_000),
                RawEvent::simple(3, Street::Flop, ActionKind::Check, 0),
                RawEvent::simple(1, Street::Flop, ActionKind::Bet, 20_000),
                RawEvent::simple(3, Street::Flop, ActionKind::Call, 20_000),
                RawEvent::simple(3, Street::Turn, ActionKind::Check, 0),
                RawEvent::simple(1, Street::Turn, ActionKind::Check, 0),
                RawEvent::simple(3, Street::River, ActionKind::Check, 0),
                RawEvent::simple(1, Street::River, ActionKind::Check, 0),
                RawEvent::simple(3, Street::Showdown, ActionKind::Collect, 95_000),
            ],
            "As 8c 3d 5s 2c",
            0,
        );
        let h_raise = mk_hand(
            "cl3",
            1_700_004_200,
            Room::PokerStars,
            GameFormat::Cash,
            bb,
            vec![
                seat(1, "BtnV", 100 * bb, ""),
                seat(2, "SbV", 100 * bb, ""),
                seat(3, "Hero", 100 * bb, "3h 3c"),
            ],
            vec![
                RawEvent::simple(2, Street::Preflop, ActionKind::PostSb, 5_000),
                RawEvent::simple(3, Street::Preflop, ActionKind::PostBb, 10_000),
                raise_ev(1, Street::Preflop, 25_000),
                RawEvent::simple(2, Street::Preflop, ActionKind::Fold, 0),
                RawEvent::simple(3, Street::Preflop, ActionKind::Call, 15_000),
                RawEvent::simple(3, Street::Flop, ActionKind::Check, 0),
                RawEvent::simple(1, Street::Flop, ActionKind::Bet, 20_000),
                raise_ev(3, Street::Flop, 65_000),
                RawEvent::simple(1, Street::Flop, ActionKind::Fold, 0),
                RawEvent::simple(3, Street::Flop, ActionKind::UncalledReturn, 45_000),
                RawEvent::simple(3, Street::Flop, ActionKind::Collect, 95_000),
            ],
            "As 8c 3d",
            0,
        );

        db.ingest_hands("closure", vec![h_fold, h_call, h_raise], vec![])
            .unwrap();
        let hero_id = db
            .resolve_player_id(Room::PokerStars, "Hero")
            .unwrap()
            .unwrap();

        let reg = default_registry();
        let audit_cbet = audit_branch_closure_hands(
            &db,
            &reg,
            &Subject::player(hero_id),
            &QueryFilter::new(),
            &["FOLD_TO_CBET_FLOP", "CALL_CBET_FLOP", "RAISE_CBET_FLOP"],
        )
        .unwrap();
        assert!(audit_cbet.report.is_closed);
        assert!(audit_cbet.report.shared_denominator);
        assert_eq!(audit_cbet.report.sum_actions, 3);
        assert_eq!(audit_cbet.report.expected_opps, 3);
        assert!((audit_cbet.report.sum_pct.unwrap() - 100.0).abs() < 1e-9);
        assert!(audit_cbet.uncovered_hand_uids.is_empty());
        assert!(audit_cbet.overlapped_hand_uids.is_empty());

        let audit_hu = audit_branch_closure_hands(
            &db,
            &reg,
            &Subject::player(hero_id),
            &QueryFilter::new(),
            &["WS HU", "LS HU", "WN HU", "LN HU"],
        )
        .unwrap();
        assert!(audit_hu.report.is_closed);
        assert_eq!(audit_hu.report.sum_actions, 3);
        assert!(audit_hu.uncovered_hand_uids.is_empty());
        assert!(audit_hu.overlapped_hand_uids.is_empty());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn benchmark_100k_hands_single_player_under_50ms() {
        let dir = temp_db_dir("bench100k");
        let mut db = Database::open_or_create(&dir).unwrap();
        let bb = 10_000;

        // Build 4 realistic hand templates (preflop fold, RFI steal, SRP flop cbet fold, SRP flop cbet->call->SD)
        // and clone into 100,000 unique hands for a single player!
        let tpl_fold = mk_hand(
            "t0",
            1_700_100_000,
            Room::Poker888,
            GameFormat::Cash,
            bb,
            vec![
                seat(1, "Hero", 100 * bb, "7c 2d"),
                seat(2, "SbV", 100 * bb, ""),
                seat(3, "BbV", 100 * bb, ""),
            ],
            vec![
                RawEvent::simple(2, Street::Preflop, ActionKind::PostSb, 5_000),
                RawEvent::simple(3, Street::Preflop, ActionKind::PostBb, 10_000),
                RawEvent::simple(1, Street::Preflop, ActionKind::Fold, 0),
                RawEvent::simple(2, Street::Preflop, ActionKind::Fold, 0),
                RawEvent::simple(3, Street::Preflop, ActionKind::UncalledReturn, 5_000),
                RawEvent::simple(3, Street::Preflop, ActionKind::Collect, 10_000),
            ],
            "",
            0,
        );
        let tpl_steal = mk_hand(
            "t1",
            1_700_100_001,
            Room::Poker888,
            GameFormat::Cash,
            bb,
            vec![
                seat(1, "Hero", 100 * bb, "As Jd"),
                seat(2, "SbV", 100 * bb, ""),
                seat(3, "BbV", 100 * bb, ""),
            ],
            vec![
                RawEvent::simple(2, Street::Preflop, ActionKind::PostSb, 5_000),
                RawEvent::simple(3, Street::Preflop, ActionKind::PostBb, 10_000),
                raise_ev(1, Street::Preflop, 25_000),
                RawEvent::simple(2, Street::Preflop, ActionKind::Fold, 0),
                RawEvent::simple(3, Street::Preflop, ActionKind::Fold, 0),
                RawEvent::simple(1, Street::Preflop, ActionKind::UncalledReturn, 15_000),
                RawEvent::simple(1, Street::Preflop, ActionKind::Collect, 25_000),
            ],
            "",
            0,
        );
        let tpl_cbet = mk_hand(
            "t2",
            1_700_100_002,
            Room::Poker888,
            GameFormat::Cash,
            bb,
            vec![
                seat(1, "Hero", 100 * bb, "Kh Qh"),
                seat(2, "SbV", 100 * bb, ""),
                seat(3, "BbV", 100 * bb, ""),
            ],
            vec![
                RawEvent::simple(2, Street::Preflop, ActionKind::PostSb, 5_000),
                RawEvent::simple(3, Street::Preflop, ActionKind::PostBb, 10_000),
                raise_ev(1, Street::Preflop, 25_000),
                RawEvent::simple(2, Street::Preflop, ActionKind::Fold, 0),
                RawEvent::simple(3, Street::Preflop, ActionKind::Call, 15_000),
                RawEvent::simple(3, Street::Flop, ActionKind::Check, 0),
                RawEvent::simple(1, Street::Flop, ActionKind::Bet, 18_000),
                RawEvent::simple(3, Street::Flop, ActionKind::Fold, 0),
                RawEvent::simple(1, Street::Flop, ActionKind::UncalledReturn, 18_000),
                RawEvent::simple(1, Street::Flop, ActionKind::Collect, 55_000),
            ],
            "Ks 7d 2c",
            0,
        );
        let tpl_sd = mk_hand(
            "t3",
            1_700_100_003,
            Room::Poker888,
            GameFormat::Cash,
            bb,
            vec![
                seat(1, "Hero", 100 * bb, "Ac Kc"),
                seat(2, "SbV", 100 * bb, ""),
                seat(3, "BbV", 100 * bb, "Qs Jd"),
            ],
            vec![
                RawEvent::simple(2, Street::Preflop, ActionKind::PostSb, 5_000),
                RawEvent::simple(3, Street::Preflop, ActionKind::PostBb, 10_000),
                raise_ev(1, Street::Preflop, 25_000),
                RawEvent::simple(2, Street::Preflop, ActionKind::Fold, 0),
                RawEvent::simple(3, Street::Preflop, ActionKind::Call, 15_000),
                RawEvent::simple(3, Street::Flop, ActionKind::Check, 0),
                RawEvent::simple(1, Street::Flop, ActionKind::Bet, 20_000),
                RawEvent::simple(3, Street::Flop, ActionKind::Call, 20_000),
                RawEvent::simple(3, Street::Turn, ActionKind::Check, 0),
                RawEvent::simple(1, Street::Turn, ActionKind::Check, 0),
                RawEvent::simple(3, Street::River, ActionKind::Check, 0),
                RawEvent::simple(1, Street::River, ActionKind::Check, 0),
                RawEvent::simple(1, Street::Showdown, ActionKind::Collect, 95_000),
            ],
            "Ah 9c 4d 2s 6h",
            0,
        );
        let templates = [tpl_fold, tpl_steal, tpl_cbet, tpl_sd];

        let total_hands: usize = 100_000;
        let mut batch: Vec<CanonicalHand> = Vec::with_capacity(total_hands);
        for i in 0..total_hands {
            let mut ch = templates[i & 3].clone();
            ch.hand_rec.dedup_key = (i as u64).wrapping_add(1);
            ch.hand_rec.timestamp_utc = 1_700_100_000 + i as i64;
            ch.room_hand_id.clear();
            ch.raw_text.clear();
            batch.push(ch);
        }
        db.ingest_hands("bench100k", batch, vec![]).unwrap();
        let hero_id = db
            .resolve_player_id(Room::Poker888, "Hero")
            .unwrap()
            .unwrap();

        let reg = canonical_pack();
        let core_stats = [
            "HANDS",
            "VPIP",
            "PFR",
            "RFI",
            "RFI_BTN",
            "STEAL",
            "THREEBET",
            "FOLD_TO_3BET",
            "CBET_FLOP",
            "CBET_FLOP_SRP_HU_IP",
            "CBET_TURN",
            "WTSD",
            "WSD",
            "WWSF",
            "AFQ",
            "BB_PER_100",
            "EV_BB_PER_100",
        ];

        // Warm up thread pool once
        let warmup = StatEngine::compute(
            &db,
            &reg,
            &Subject::player(hero_id),
            &QueryFilter::new(),
            &core_stats,
        )
        .unwrap();
        assert_eq!(warmup["HANDS"].opps, 100_000);
        assert_eq!(warmup["VPIP"].actions, 75_000);
        assert_eq!(warmup["RFI_BTN"].actions, 75_000);
        assert_eq!(warmup["CBET_FLOP"].opps, 50_000);
        assert_eq!(warmup["CBET_FLOP"].actions, 50_000);
        assert_eq!(warmup["WTSD"].actions, 25_000);
        assert_eq!(warmup["WSD"].actions, 25_000);

        let n_runs = 5usize;
        let mut times_ms = Vec::with_capacity(n_runs);
        for _ in 0..n_runs {
            let t0 = Instant::now();
            let r = StatEngine::compute(
                &db,
                &reg,
                &Subject::player(hero_id),
                &QueryFilter::new(),
                &core_stats,
            )
            .unwrap();
            let elapsed_ms = t0.elapsed().as_secs_f64() * 1_000.0;
            assert_eq!(r["HANDS"].opps, 100_000);
            times_ms.push(elapsed_ms);
        }
        let mean_ms = times_ms.iter().sum::<f64>() / (n_runs as f64);
        let min_ms = times_ms.iter().copied().fold(f64::INFINITY, f64::min);
        let max_ms = times_ms.iter().copied().fold(f64::NEG_INFINITY, f64::max);
        eprintln!(
            "[pd-stats bench 100k hands x {} core stats] n={n_runs}, mean={mean_ms:.2} ms, min..max={min_ms:.2}..{max_ms:.2} ms",
            core_stats.len()
        );
        #[cfg(not(debug_assertions))]
        assert!(
            mean_ms < 50.0,
            "100k single-player scan exceeded 50ms target: mean={mean_ms:.2}ms (min..max={min_ms:.2}..{max_ms:.2}ms)"
        );

        // Also benchmark all 102 portrait-cubes HUD axes + single-pass cell distribution (histograms + 13x13 + 6 categories)!
        let cubes = portrait_cubes_pack();
        let cube_refs: Vec<&str> = cubes.stat_keys.iter().map(|s| s.as_str()).collect();
        let mut cube_times = Vec::with_capacity(n_runs);
        for _ in 0..n_runs {
            let t0 = Instant::now();
            let r = StatEngine::compute(
                &db,
                &cubes.registry,
                &Subject::player(hero_id),
                &QueryFilter::new(),
                &cube_refs,
            )
            .unwrap();
            assert_eq!(r["VPIP"].opps, 100_000);
            cube_times.push(t0.elapsed().as_secs_f64() * 1_000.0);
        }
        let cube_mean = cube_times.iter().sum::<f64>() / (n_runs as f64);
        let cube_min = cube_times.iter().copied().fold(f64::INFINITY, f64::min);
        let cube_max = cube_times.iter().copied().fold(f64::NEG_INFINITY, f64::max);
        eprintln!(
            "[pd-stats bench 100k hands x {} portrait-cubes] n={n_runs}, mean={cube_mean:.2} ms, min..max={cube_min:.2}..{cube_max:.2} ms",
            cube_refs.len()
        );

        let mut dist_times = Vec::with_capacity(n_runs);
        for _ in 0..n_runs {
            let t0 = Instant::now();
            let d = compute_cell_distribution(
                &db,
                &reg,
                &Subject::player(hero_id),
                &QueryFilter::new(),
                "CBET_FLOP",
                &CellDistributionRequest::default(),
            )
            .unwrap();
            assert_eq!(d.stat.opps, 50_000);
            assert_eq!(d.matrix.known_hands, 50_000);
            assert_eq!(d.categories.classified_count, 50_000);
            dist_times.push(t0.elapsed().as_secs_f64() * 1_000.0);
        }
        let dist_mean = dist_times.iter().sum::<f64>() / (n_runs as f64);
        let dist_min = dist_times.iter().copied().fold(f64::INFINITY, f64::min);
        let dist_max = dist_times.iter().copied().fold(f64::NEG_INFINITY, f64::max);
        eprintln!(
            "[pd-stats bench 100k hands cell-dist (5 hists + 13x13 + 6 cats)] n={n_runs}, mean={dist_mean:.2} ms, min..max={dist_min:.2}..{dist_max:.2} ms"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn vpip_preflop_only_wtsd_all_flops_preflop_allin_and_hh888_position_parity() {
        let dir = temp_db_dir("wave2_regressions");
        let mut db = Database::open_or_create(&dir).unwrap();
        let bb = 10_000;

        // 1. BB checks preflop, calls flop bet -> VPIP MUST be FALSE (postflop call must NOT leak into VPIP!)
        let h_bb_check_call_flop = mk_hand(
            "reg_vpip",
            1_700_200_000,
            Room::Poker888,
            GameFormat::Cash,
            bb,
            vec![
                seat(1, "BtnV", 100 * bb, ""),
                seat(2, "SbV", 100 * bb, ""),
                seat(3, "Hero", 100 * bb, "9h 8h"),
            ],
            vec![
                RawEvent::simple(2, Street::Preflop, ActionKind::PostSb, 5_000),
                RawEvent::simple(3, Street::Preflop, ActionKind::PostBb, 10_000),
                RawEvent::simple(1, Street::Preflop, ActionKind::Call, 10_000),
                RawEvent::simple(2, Street::Preflop, ActionKind::Fold, 0),
                RawEvent::simple(3, Street::Preflop, ActionKind::Check, 0),
                RawEvent::simple(3, Street::Flop, ActionKind::Check, 0),
                RawEvent::simple(1, Street::Flop, ActionKind::Bet, 15_000),
                RawEvent::simple(3, Street::Flop, ActionKind::Call, 15_000),
                RawEvent::simple(3, Street::Turn, ActionKind::Check, 0),
                RawEvent::simple(1, Street::Turn, ActionKind::Bet, 25_000),
                RawEvent::simple(3, Street::Turn, ActionKind::Fold, 0),
                RawEvent::simple(1, Street::Turn, ActionKind::UncalledReturn, 25_000),
                RawEvent::simple(1, Street::Turn, ActionKind::Collect, 55_000),
            ],
            "As 8d 2c Kd",
            0,
        );

        // 2. Preflop all-in with 0 Street::Flop events but full 5-card board -> WTSD_ALL_FLOPS MUST be 1/1!
        let h_preflop_allin_sd = mk_hand(
            "reg_allin_sd",
            1_700_200_100,
            Room::Poker888,
            GameFormat::Cash,
            bb,
            vec![
                seat(1, "Hero", 20 * bb, "As Ac"),
                seat(2, "BbV", 20 * bb, "Ks Kc"),
            ],
            vec![
                RawEvent::simple(1, Street::Preflop, ActionKind::PostSb, 5_000),
                RawEvent::simple(2, Street::Preflop, ActionKind::PostBb, 10_000),
                RawEvent {
                    actor_seat: 1,
                    street: Street::Preflop,
                    action: ActionKind::AllIn,
                    amount: 195_000,
                    is_raise_to: false,
                    is_allin_marked: true,
                    board_idx: 0,
                    time_ms: 0,
                    synthesized: false,
                },
                RawEvent {
                    actor_seat: 2,
                    street: Street::Preflop,
                    action: ActionKind::AllIn,
                    amount: 190_000,
                    is_raise_to: false,
                    is_allin_marked: true,
                    board_idx: 0,
                    time_ms: 0,
                    synthesized: false,
                },
                RawEvent::simple(1, Street::Showdown, ActionKind::Collect, 400_000),
            ],
            "7c 6d 2s 9h 3c",
            0,
        );

        // 3. 7-max hand where Hero is first to act (m=4 non-blinds -> UTG+2 under hh888 canon!)
        let h_7max = mk_hand(
            "reg_7max",
            1_700_200_200,
            Room::Poker888,
            GameFormat::Mtt,
            bb,
            vec![
                seat(1, "BtnV", 100 * bb, ""),
                seat(2, "SbV", 100 * bb, ""),
                seat(3, "BbV", 100 * bb, ""),
                seat(4, "Hero", 100 * bb, "Ah Kh"),
                seat(5, "LjV", 100 * bb, ""),
                seat(6, "HjV", 100 * bb, ""),
                seat(7, "CoV", 100 * bb, ""),
            ],
            vec![
                RawEvent::simple(2, Street::Preflop, ActionKind::PostSb, 5_000),
                RawEvent::simple(3, Street::Preflop, ActionKind::PostBb, 10_000),
                raise_ev(4, Street::Preflop, 25_000),
                RawEvent::simple(5, Street::Preflop, ActionKind::Fold, 0),
                RawEvent::simple(6, Street::Preflop, ActionKind::Fold, 0),
                RawEvent::simple(7, Street::Preflop, ActionKind::Fold, 0),
                RawEvent::simple(1, Street::Preflop, ActionKind::Fold, 0),
                RawEvent::simple(2, Street::Preflop, ActionKind::Fold, 0),
                RawEvent::simple(3, Street::Preflop, ActionKind::Fold, 0),
                RawEvent::simple(4, Street::Preflop, ActionKind::UncalledReturn, 15_000),
                RawEvent::simple(4, Street::Preflop, ActionKind::Collect, 25_000),
            ],
            "",
            0,
        );

        db.ingest_hands(
            "wave2_reg",
            vec![h_bb_check_call_flop, h_preflop_allin_sd, h_7max],
            vec![],
        )
        .unwrap();
        let hero_id = db
            .resolve_player_id(Room::Poker888, "Hero")
            .unwrap()
            .unwrap();

        let reg = canonical_pack();
        let res = StatEngine::compute(
            &db,
            &reg,
            &Subject::player(hero_id),
            &QueryFilter::new(),
            &[
                "VPIP",
                "WTSD",
                "WTSD_ALL_FLOPS",
                "RFI_HU",
                "RFI_SB",
                "RFI_BTN",
                "RFI_UTG",
                "RFI_MP",
                "RFI_UTG+2",
            ],
        )
        .unwrap();

        // H1 (BB check + flop call) is NOT VPIP; H2 & H3 are VPIP => 2/3!
        assert_eq!(res["VPIP"].opps, 3);
        assert_eq!(res["VPIP"].actions, 2, "postflop call after BB check must NOT count as VPIP");
        // H1 saw flop + acted flop (folded turn -> not wtsd); H2 all-in preflop -> saw_flop=true & wtsd=true, acted_flop=false!
        assert_eq!(res["WTSD"].opps, 1);
        assert_eq!(res["WTSD"].actions, 0);
        assert_eq!(res["WTSD_ALL_FLOPS"].opps, 2, "preflop all-in with board must count in WTSD_ALL_FLOPS");
        assert_eq!(res["WTSD_ALL_FLOPS"].actions, 1);
        // HU button in H2 maps to RFI_HU (excluded from RFI_SB / RFI_BTN); 7-max first seat in H3 maps to RFI_MP (and legacy RFI_UTG+2)!
        assert_eq!(res["RFI_HU"].actions, 1);
        assert_eq!(res["RFI_SB"].opps, 0);
        assert_eq!(res["RFI_BTN"].opps, 0);
        assert_eq!(res["RFI_MP"].actions, 1);
        assert_eq!(res["RFI_UTG+2"].actions, 1);
        assert_eq!(res["RFI_UTG"].opps, 0);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn compute_per_player_matches_single_player_and_known_cards_filter() {
        let dir = temp_db_dir("per_player_known");
        let mut db = Database::open_or_create(&dir).unwrap();
        let bb = 10_000;

        // H1: Hero has known cards [Ah Kh], opens BTN, BB calls & checks, Hero cbets, BB folds
        let h1 = mk_hand(
            "pp1",
            1_700_050_100,
            Room::CoinPoker,
            GameFormat::Cash,
            bb,
            vec![
                seat(1, "Hero", 100 * bb, "Ah Kh"),
                seat(2, "SbV", 100 * bb, ""),
                seat(3, "BbV", 100 * bb, ""),
            ],
            vec![
                RawEvent::simple(2, Street::Preflop, ActionKind::PostSb, 5_000),
                RawEvent::simple(3, Street::Preflop, ActionKind::PostBb, 10_000),
                raise_ev(1, Street::Preflop, 25_000),
                RawEvent::simple(2, Street::Preflop, ActionKind::Fold, 0),
                RawEvent::simple(3, Street::Preflop, ActionKind::Call, 15_000),
                RawEvent::simple(3, Street::Flop, ActionKind::Check, 0),
                RawEvent::simple(1, Street::Flop, ActionKind::Bet, 20_000),
                RawEvent::simple(3, Street::Flop, ActionKind::Fold, 0),
                RawEvent::simple(1, Street::Flop, ActionKind::UncalledReturn, 20_000),
                RawEvent::simple(1, Street::Flop, ActionKind::Collect, 55_000),
            ],
            "As 7d 2c",
            0,
        );
        // H2: Hero has NO known hole cards (mucked / observer database!), still opens BTN and cbets
        let h2 = mk_hand(
            "pp2",
            1_700_050_200,
            Room::CoinPoker,
            GameFormat::Cash,
            bb,
            vec![
                seat(1, "Hero", 100 * bb, ""),
                seat(2, "SbV", 100 * bb, ""),
                seat(3, "BbV", 100 * bb, ""),
            ],
            vec![
                RawEvent::simple(2, Street::Preflop, ActionKind::PostSb, 5_000),
                RawEvent::simple(3, Street::Preflop, ActionKind::PostBb, 10_000),
                raise_ev(1, Street::Preflop, 25_000),
                RawEvent::simple(2, Street::Preflop, ActionKind::Fold, 0),
                RawEvent::simple(3, Street::Preflop, ActionKind::Call, 15_000),
                RawEvent::simple(3, Street::Flop, ActionKind::Check, 0),
                RawEvent::simple(1, Street::Flop, ActionKind::Bet, 20_000),
                RawEvent::simple(3, Street::Flop, ActionKind::Fold, 0),
                RawEvent::simple(1, Street::Flop, ActionKind::UncalledReturn, 20_000),
                RawEvent::simple(1, Street::Flop, ActionKind::Collect, 55_000),
            ],
            "Ks 8d 3c",
            0,
        );

        db.ingest_hands("pp_test", vec![h1, h2], vec![]).unwrap();
        let hero_id = db.resolve_player_id(Room::CoinPoker, "Hero").unwrap().unwrap();
        let bb_id = db.resolve_player_id(Room::CoinPoker, "BbV").unwrap().unwrap();

        let mut reg = canonical_pack();
        reg.register_expression(
            ExpressionStatDef::parse("PFR_X_2", "Value(PFR) * 2.0").unwrap(),
        );

        let all_by_player = StatEngine::compute_per_player(
            &db,
            &reg,
            &QueryFilter::new(),
            &["VPIP", "PFR", "CBET_FLOP", "PFR_X_2"],
            2,
            None,
        )
        .unwrap();

        assert!(all_by_player.contains_key(&hero_id));
        assert!(all_by_player.contains_key(&bb_id));

        for pid in [hero_id, bb_id] {
            let single = StatEngine::compute(
                &db,
                &reg,
                &Subject::player(pid),
                &QueryFilter::new(),
                &["VPIP", "PFR", "CBET_FLOP", "PFR_X_2"],
            )
            .unwrap();
            let batch = &all_by_player[&pid];
            for k in ["VPIP", "PFR", "CBET_FLOP", "PFR_X_2"] {
                assert_eq!(batch[k].actions, single[k].actions, "mismatch actions for {k}");
                assert_eq!(batch[k].opps, single[k].opps, "mismatch opps for {k}");
                assert_eq!(batch[k].value, single[k].value, "mismatch value for {k}");
            }
        }

        // Known hole cards filter: all action hands = 2, known-cards-only = 1 (H1 with Ah Kh!)
        let dd_all = query_stat_hands(
            &db,
            &reg,
            &Subject::player(hero_id),
            &QueryFilter::new(),
            "CBET_FLOP",
            HandSet::Action,
            None,
            &DrilldownFilter::none(),
            10,
            0,
        )
        .unwrap();
        assert_eq!(dd_all.total_count, 2);

        let mut known_only = DrilldownFilter::none();
        known_only.only_with_hole_cards = true;
        let dd_known = query_stat_hands(
            &db,
            &reg,
            &Subject::player(hero_id),
            &QueryFilter::new(),
            "CBET_FLOP",
            HandSet::Action,
            None,
            &known_only,
            10,
            0,
        )
        .unwrap();
        assert_eq!(dd_known.total_count, 1);
        assert_eq!(dd_known.hands[0].hole_len, 2);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn disjoint_room_filter_and_own_vs_facing_sizing_consistency() {
        let dir = temp_db_dir("disjoint_and_sizing_v507");
        let mut db = Database::open_or_create(&dir).unwrap();
        let bb = 10_000;

        // CoinPoker hand where Hero (50bb) opens BTN and checks back flop (0 cbet actions, 1 cbet opp!)
        let h1 = mk_hand(
            "ds1",
            1_700_060_100,
            Room::CoinPoker,
            GameFormat::Cash,
            bb,
            vec![
                seat(1, "Hero", 50 * bb, "Ah Kh"),
                seat(2, "SbV", 100 * bb, ""),
                seat(3, "BbV", 100 * bb, ""),
            ],
            vec![
                RawEvent::simple(2, Street::Preflop, ActionKind::PostSb, 5_000),
                RawEvent::simple(3, Street::Preflop, ActionKind::PostBb, 10_000),
                raise_ev(1, Street::Preflop, 25_000),
                RawEvent::simple(2, Street::Preflop, ActionKind::Fold, 0),
                RawEvent::simple(3, Street::Preflop, ActionKind::Call, 15_000),
                RawEvent::simple(3, Street::Flop, ActionKind::Check, 0),
                RawEvent::simple(1, Street::Flop, ActionKind::Check, 0),
                RawEvent::simple(3, Street::Turn, ActionKind::Check, 0),
                RawEvent::simple(1, Street::Turn, ActionKind::Bet, 30_000),
                RawEvent::simple(3, Street::Turn, ActionKind::Fold, 0),
                RawEvent::simple(1, Street::Turn, ActionKind::UncalledReturn, 30_000),
                RawEvent::simple(1, Street::Turn, ActionKind::Collect, 55_000),
            ],
            "As 7d 2c 4h",
            0,
        );
        db.ingest_hands("ds_test", vec![h1], vec![]).unwrap();
        let hero_id = db.resolve_player_id(Room::CoinPoker, "Hero").unwrap().unwrap();
        let reg = canonical_pack();

        // 1) Disjoint Subject::RoomFilter(PokerStars) + QueryFilter.rooms=[CoinPoker] MUST return 0 opps!
        let mut qf_coin = QueryFilter::new();
        qf_coin.rooms = vec![Room::CoinPoker];
        let res_disjoint = StatEngine::compute(
            &db,
            &reg,
            &Subject::RoomFilter(vec![Room::PokerStars]),
            &qf_coin,
            &["VPIP", "PFR"],
        )
        .unwrap();
        assert_eq!(res_disjoint["VPIP"].opps, 0);
        assert_eq!(res_disjoint["PFR"].opps, 0);

        // 2) Own-bet stat CBET_FLOP with 0 actions MUST keep is_facing_bet == false (never flip to facing!)
        let dist = compute_cell_distribution(
            &db,
            &reg,
            &Subject::player(hero_id),
            &QueryFilter::new(),
            "CBET_FLOP",
            &CellDistributionRequest::default(),
        )
        .unwrap();
        assert_eq!(dist.stat.opps, 1);
        assert_eq!(dist.stat.actions, 0);
        assert!(
            dist.histograms.iter().all(|h| !h.is_facing_bet),
            "own-bet stat CBET_FLOP must never flip to facing-bet histogram on 0 actions"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn h2n3_parity_vm_invariants() {
        let dir = temp_db_dir("h2n3_parity_vm_w3");
        let mut db = Database::open_or_create(&dir).unwrap();
        let bb = 10_000;

        // Hand 1: Unpaired broadway flop Ks Qs Ts; Flop B -> O:R -> H:3B -> O:4B -> H:Call!
        // Tests: (a) distinct board ranks (Flop_bbb matches Ks Qs Ts), (b) once-per-hand any_opp/any_act
        // on `O:Raise -> H:Call` across compute, drilldown, and distributions, (c) HeroLastActionOnStreet (p4).
        let h1 = mk_hand(
            "w3_h1",
            1_700_070_001,
            Room::PokerStars,
            GameFormat::Mtt,
            bb,
            vec![
                seat(1, "Hero", 100 * bb, "As Js"),
                seat(2, "Villain", 100 * bb, "Kc Qh"),
            ],
            vec![
                RawEvent::simple(1, Street::Preflop, ActionKind::PostSb, 5_000),
                RawEvent::simple(2, Street::Preflop, ActionKind::PostBb, 10_000),
                raise_ev(1, Street::Preflop, 25_000),
                RawEvent::simple(2, Street::Preflop, ActionKind::Call, 15_000),
                RawEvent::simple(2, Street::Flop, ActionKind::Check, 0),
                RawEvent::simple(1, Street::Flop, ActionKind::Bet, 20_000),
                raise_ev(2, Street::Flop, 60_000),
                raise_ev(1, Street::Flop, 120_000),
                raise_ev(2, Street::Flop, 240_000),
                RawEvent::simple(1, Street::Flop, ActionKind::Call, 120_000),
                RawEvent::simple(2, Street::Turn, ActionKind::Check, 0),
                RawEvent::simple(1, Street::Turn, ActionKind::Check, 0),
                RawEvent::simple(2, Street::River, ActionKind::Check, 0),
                RawEvent::simple(1, Street::River, ActionKind::Check, 0),
                RawEvent::simple(1, Street::Showdown, ActionKind::Collect, 530_000),
            ],
            "Ks Qs Ts 2d 3c",
            0,
        );

        // Hand 2: Paired broadway flop Ks Kd Js (only 2 distinct ranks -> MUST NOT match Flop_bbb ThirdCard Q..T!)
        // Also tests CallIsAllIn: Hero (50bb) faces 45bb shove from SB? Wait: 3-player hand where
        // UTG (45bb) shoves, Hero on BTN (50bb) calls, BB (30bb) folds -> eff_stack_at_decision == 45bb <= to_call (45bb)!
        let h2 = mk_hand(
            "w3_h2",
            1_700_070_002,
            Room::PokerStars,
            GameFormat::Mtt,
            bb,
            vec![
                seat(1, "Hero", 50 * bb, "Ad Ac"),
                seat(2, "UtgShover", 45 * bb, "Kh Qd"),
                seat(3, "BbShort", 30 * bb, "7c 2d"),
            ],
            vec![
                RawEvent::simple(2, Street::Preflop, ActionKind::PostSb, 5_000),
                RawEvent::simple(3, Street::Preflop, ActionKind::PostBb, 10_000),
                // Seat 1 is BTN (acts first preflop in 3-handed!), let's make Seat 1 BB? Wait:
                // Let's keep standard order: BTN=1 (50bb), SB=2 (45bb), BB=3 (30bb).
                // BTN limps? No: make 4-handed or let SB=2 shove after BTN folds? Wait: Hero must face the shove with BB behind!
                // In 3-handed: BTN acts 1st, SB acts 2nd, BB acts 3rd. So if BTN=2 shoves 45bb, SB=1 (Hero, 50bb) calls, BB=3 (30bb) folds!
                RawEvent::simple(1, Street::Preflop, ActionKind::Fold, 0),
                RawEvent::simple(2, Street::Preflop, ActionKind::Call, 5_000),
                RawEvent::simple(3, Street::Preflop, ActionKind::Check, 0),
                RawEvent::simple(2, Street::Flop, ActionKind::Check, 0),
                RawEvent::simple(3, Street::Flop, ActionKind::Check, 0),
                RawEvent::simple(2, Street::Turn, ActionKind::Check, 0),
                RawEvent::simple(3, Street::Turn, ActionKind::Check, 0),
                RawEvent::simple(2, Street::River, ActionKind::Check, 0),
                RawEvent::simple(3, Street::River, ActionKind::Check, 0),
                RawEvent::simple(2, Street::Showdown, ActionKind::Collect, 20_000),
            ],
            "Ks Kd Js 4d 5c",
            0,
        );

        // Hand 3: Exact 3-player effective all-in Call test:
        // Seat 1 = BTN (45bb, shoves 45bb), Seat 2 = SB (Hero, 50bb, calls 44.5bb), Seat 3 = BB (30bb, folds).
        // At Hero's decision, BB is still live (other_active_opps == 1), Hero has 49.5bb > 44.5bb,
        // YET eff_stack_at_decision = 44.5bb <= to_call (44.5bb) => CallIsAllIn MUST be true!
        let h3 = mk_hand(
            "w3_h3",
            1_700_070_003,
            Room::PokerStars,
            GameFormat::Mtt,
            bb,
            vec![
                seat(1, "BtnShover", 45 * bb, "Qh Jd"),
                seat(2, "Hero", 50 * bb, "Ad Ac"),
                seat(3, "BbShort", 30 * bb, "7c 2d"),
            ],
            vec![
                RawEvent::simple(2, Street::Preflop, ActionKind::PostSb, 5_000),
                RawEvent::simple(3, Street::Preflop, ActionKind::PostBb, 10_000),
                raise_ev(1, Street::Preflop, 45 * bb),
                RawEvent::simple(2, Street::Preflop, ActionKind::Call, 445_000),
                RawEvent::simple(3, Street::Preflop, ActionKind::Fold, 0),
                RawEvent::simple(2, Street::Showdown, ActionKind::Collect, 910_000),
            ],
            "Ks Kd Js 4d 5c",
            0,
        );

        // Hand 4: Short Hero (3.5bb) facing non-allin 2bb open (leaving 1.5bb behind) with deep BB (50bb):
        // Even in H2n15Bb mode, CallIsAllIn MUST be false (villain did NOT shove!).
        let h4 = mk_hand(
            "w3_h4",
            1_700_070_004,
            Room::PokerStars,
            GameFormat::Mtt,
            bb,
            vec![
                seat(1, "BtnOpen", 50 * bb, "Qh Jh"),
                seat(2, "Hero", 35_000, "9s 9c"),
                seat(3, "BbDeep", 50 * bb, "2c 3d"),
            ],
            vec![
                RawEvent::simple(2, Street::Preflop, ActionKind::PostSb, 5_000),
                RawEvent::simple(3, Street::Preflop, ActionKind::PostBb, 10_000),
                raise_ev(1, Street::Preflop, 20_000),
                RawEvent::simple(2, Street::Preflop, ActionKind::Fold, 0),
                RawEvent::simple(3, Street::Preflop, ActionKind::Fold, 0),
                RawEvent::simple(1, Street::Preflop, ActionKind::UncalledReturn, 10_000),
                RawEvent::simple(1, Street::Preflop, ActionKind::Collect, 25_000),
            ],
            "",
            0,
        );

        db.ingest_hands("w3_test", vec![h1, h2, h3, h4], vec![]).unwrap();
        let hero_id = db.resolve_player_id(Room::PokerStars, "Hero").unwrap().unwrap();

        let mut reg = StatRegistry::new();
        // 1) Flop_bbb: HighCard A..T (bits 11..=15) & SecondCard K..T (bits 19..=22) & ThirdCard Q..T (bits 26..=28)
        let bbb_mask = (0b11111u64 << 11) | (0b1111u64 << 19) | (0b111u64 << 26);
        reg.register_plain(PlainStatDef::freq(
            "FLOP_BBB",
            StatScope::Hand,
            Pred::True,
            Pred::H2nFlopBoardMask(bbb_mask),
            "Unpaired 3-broadway flop",
        ));
        // 2) Flop Call vs Raise (once-per-hand, no p3)
        reg.register_plain(PlainStatDef::freq(
            "FLOP_CALL_VS_RAISE",
            StatScope::Flop,
            Pred::and(vec![
                Pred::line_on(Street::Flop, "O.r", LineAnchor::Suffix).unwrap(),
                Pred::cmp_field(NumericField::ToCallBb, CmpOp::Gt, 0.0),
            ]),
            Pred::ActionIs(ActionMask::CALL),
            "Flop call vs raise (once-per-hand any_act)",
        ));
        // 3) Flop Bet with HeroLastActionOnStreet (p4) — Hero bet flop then 3-bet then called, so Bet is NOT last!
        reg.register_plain(PlainStatDef::freq(
            "FLOP_BET_LAST",
            StatScope::Flop,
            Pred::cmp_field(NumericField::ToCallBb, CmpOp::Eq, 0.0),
            Pred::and(vec![
                Pred::ActionIs(ActionMask::BET),
                Pred::HeroLastActionOnStreet,
            ]),
            "Flop bet that is Hero's last action on flop",
        ));
        // 4) Call vs Push (p34 CallIsAllIn)
        reg.register_plain(PlainStatDef::freq(
            "CV_PUSH",
            StatScope::Preflop,
            Pred::and(vec![
                Pred::cmp_field(NumericField::ToCallBb, CmpOp::Gt, 0.0),
                Pred::CallIsAllIn,
            ]),
            Pred::ActionIs(ActionMask::CALL),
            "Call vs push (effective all-in)",
        ));
        // 5) Zero-action stat used inside compound EV formula (must evaluate to 0.0, not NO_DATA!)
        reg.register_plain(PlainStatDef::freq(
            "ZERO_ACT_STAT",
            StatScope::Preflop,
            Pred::True,
            Pred::False,
            "Always 0 actions",
        ));
        reg.register_expression(
            ExpressionStatDef::parse(
                "COMPOUND_EV_ZERO",
                "EVFromNodeBB(ZERO_ACT_STAT) / (Cases(ZERO_ACT_STAT) + 0.0001) + AmountWon(ZERO_ACT_STAT) + 42.0",
            )
            .unwrap(),
        );

        let mut qf_h2n = QueryFilter::new();
        qf_h2n.allin_mode = AllInMode::H2n15Bb;
        let res = StatEngine::compute(
            &db,
            &reg,
            &Subject::player(hero_id),
            &qf_h2n,
            &[
                "FLOP_BBB",
                "FLOP_CALL_VS_RAISE",
                "FLOP_BET_LAST",
                "CV_PUSH",
                "ZERO_ACT_STAT",
                "COMPOUND_EV_ZERO",
            ],
        )
        .unwrap();

        // Only h1 (Ks Qs Ts) matches Flop_bbb; h2 & h3 (Ks Kd Js) are paired and MUST NOT match!
        assert_eq!(res["FLOP_BBB"].actions, 1, "paired Ks Kd Js must not match Flop_bbb");
        // h1 had B -> O:R -> H:3B -> O:4B -> H:Call => 1 opp, 1 action!
        assert_eq!(res["FLOP_CALL_VS_RAISE"].opps, 1);
        assert_eq!(res["FLOP_CALL_VS_RAISE"].actions, 1);
        // h1 Hero bet flop then acted twice more => HeroLastActionOnStreet is false on that Bet!
        assert_eq!(res["FLOP_BET_LAST"].opps, 1);
        assert_eq!(res["FLOP_BET_LAST"].actions, 0);
        // Only h3 (45bb shove with 30bb BB behind) is CallIsAllIn; h4 (3.5bb vs 2bb non-allin open) is NOT!
        assert_eq!(res["CV_PUSH"].opps, 1);
        assert_eq!(res["CV_PUSH"].actions, 1);
        // 0-action ActionProfit/AmountWon must return 0.0 instead of NO_DATA poisoning compound formulas!
        assert_eq!(res["COMPOUND_EV_ZERO"].value, Some(42.0));

        // Verify drilldown & distributions agree 100% with StatEngine::compute on FLOP_CALL_VS_RAISE!
        let drill_act = query_stat_hands(
            &db,
            &reg,
            &Subject::player(hero_id),
            &qf_h2n,
            "FLOP_CALL_VS_RAISE",
            HandSet::Action,
            None,
            &DrilldownFilter::default(),
            50,
            0,
        )
        .unwrap();
        let drill_miss = query_stat_hands(
            &db,
            &reg,
            &Subject::player(hero_id),
            &qf_h2n,
            "FLOP_CALL_VS_RAISE",
            HandSet::Miss,
            None,
            &DrilldownFilter::default(),
            50,
            0,
        )
        .unwrap();
        assert_eq!(drill_act.total_count, 1, "drilldown Action must find the 2nd-raise Call hand");
        assert_eq!(drill_miss.total_count, 0, "drilldown Miss must NOT include a hand that called the 2nd raise");

        let dist = compute_cell_distribution(
            &db,
            &reg,
            &Subject::player(hero_id),
            &qf_h2n,
            "FLOP_CALL_VS_RAISE",
            &CellDistributionRequest::default(),
        )
        .unwrap();
        assert_eq!(dist.stat.opps, 1);
        assert_eq!(dist.stat.actions, 1);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn inline_drilldown_and_cached_3d_dispatch_parity() {
        let dir = temp_db_dir("inline_dd_3d_parity_v5025");
        let mut db = Database::open_or_create(&dir).unwrap();
        let bb = 10_000;

        // Build 6 segments (triggers segment-parallel streaming paths!) with varied Preflop/Flop/Turn/River lines
        for seg_i in 0..6u32 {
            let mut seg_hands = Vec::new();
            for j in 0..8u32 {
                let idx = seg_i * 8 + j;
                let ts = 1_700_800_000 + (idx as i64) * 30;
                let hero_cards = if idx % 2 == 0 { "Ah Kh" } else { "" };
                let hero_raises_river = idx % 3 == 0;
                let mut evs = vec![
                    RawEvent::simple(2, Street::Preflop, ActionKind::PostSb, 5_000),
                    RawEvent::simple(3, Street::Preflop, ActionKind::PostBb, 10_000),
                    raise_ev(1, Street::Preflop, 25_000),
                    RawEvent::simple(2, Street::Preflop, ActionKind::Fold, 0),
                    RawEvent::simple(3, Street::Preflop, ActionKind::Call, 15_000),
                    RawEvent::simple(3, Street::Flop, ActionKind::Check, 0),
                    RawEvent::simple(1, Street::Flop, ActionKind::Bet, 20_000),
                    RawEvent::simple(3, Street::Flop, ActionKind::Call, 20_000),
                    RawEvent::simple(3, Street::Turn, ActionKind::Check, 0),
                    RawEvent::simple(1, Street::Turn, ActionKind::Check, 0),
                    RawEvent::simple(3, Street::River, ActionKind::Bet, 40_000),
                ];
                if hero_raises_river {
                    evs.push(raise_ev(1, Street::River, 120_000));
                    evs.push(RawEvent::simple(3, Street::River, ActionKind::Fold, 0));
                    evs.push(RawEvent::simple(1, Street::River, ActionKind::UncalledReturn, 80_000));
                    evs.push(RawEvent::simple(1, Street::River, ActionKind::Collect, 175_000));
                } else {
                    evs.push(RawEvent::simple(1, Street::River, ActionKind::Call, 40_000));
                    evs.push(RawEvent::simple(1, Street::River, ActionKind::Show, 0));
                    evs.push(RawEvent::simple(3, Street::River, ActionKind::Show, 0));
                    evs.push(RawEvent::simple(1, Street::River, ActionKind::Collect, 175_000));
                }
                seg_hands.push(mk_hand(
                    &format!("par_{idx}"),
                    ts,
                    Room::PokerStars,
                    GameFormat::Cash,
                    bb,
                    vec![
                        seat(1, if idx % 2 == 0 { "HeroA" } else { "HeroB" }, 100 * bb, hero_cards),
                        seat(2, "SbV", 100 * bb, ""),
                        seat(3, "BbV", 100 * bb, "Qs Js"),
                    ],
                    evs,
                    "As 7d 2c 9h 4s",
                    0,
                ));
            }
            db.ingest_hands(&format!("seg_{seg_i}.txt"), seg_hands, vec![]).unwrap();
        }
        assert_eq!(db.segments().len(), 6);

        let hero_a = db.resolve_player_id(Room::PokerStars, "HeroA").unwrap().unwrap();
        let hero_b = db.resolve_player_id(Room::PokerStars, "HeroB").unwrap().unwrap();
        let alias = Subject::Alias {
            name: "TwoHeroes".into(),
            members: vec![AliasMember::unbounded(hero_a), AliasMember::unbounded(hero_b)],
        };

        let mut reg = canonical_pack();
        // Add H2N-style positional + Exact/Contiguous LineMatch stats across Preflop, Flop, Turn, River!
        let pf_open_btn = LinePattern {
            street: Some(Street::Preflop),
            cross_street: false,
            anchor: LineAnchor::Exact,
            steps: vec![],
        };
        let pf_r_vs_bb = LinePattern {
            street: Some(Street::Preflop),
            cross_street: false,
            anchor: LineAnchor::Contiguous,
            steps: vec![
                LineStep::simple(LineActor::Hero, LineAction::Raise),
                LineStep::simple(LineActor::AnyOpp, LineAction::Call),
            ],
        };
        let flop_x_b_c = LinePattern {
            street: Some(Street::Flop),
            cross_street: false,
            anchor: LineAnchor::Contiguous,
            steps: vec![
                LineStep::simple(LineActor::AnyOpp, LineAction::Check),
                LineStep::simple(LineActor::Hero, LineAction::Bet),
                LineStep::simple(LineActor::AnyOpp, LineAction::Call),
            ],
        };
        reg.register_plain(PlainStatDef::freq(
            "H2N_BTN_RFI_EXACT",
            StatScope::Preflop,
            Pred::and(vec![
                Pred::HeroPosIn(pos_bit(Position::Btn)),
                Pred::LineMatch(pf_open_btn),
            ]),
            Pred::ActionIs(ActionMask::RAISE),
            "Exact unopened BTN preflop line",
        ));
        reg.register_plain(PlainStatDef::freq(
            "H2N_RIVER_RAISE_VS_PROBE_BTN",
            StatScope::River,
            Pred::and(vec![
                Pred::HeroPosIn(pos_bit(Position::Btn)),
                Pred::cmp_field(NumericField::ToCallBb, CmpOp::Gt, 0.0),
                Pred::RaiseAvail,
                Pred::LineMatch(pf_r_vs_bb.clone()),
                Pred::LineMatch(flop_x_b_c.clone()),
            ]),
            Pred::ActionIs(ActionMask::RAISE),
            "River raise vs probe after RvsBB + Flop x-b-c",
        ));
        reg.register_plain(PlainStatDef::freq(
            "H2N_RIVER_CALL_VS_PROBE_BTN",
            StatScope::River,
            Pred::and(vec![
                Pred::HeroPosIn(pos_bit(Position::Btn)),
                Pred::cmp_field(NumericField::ToCallBb, CmpOp::Gt, 0.0),
                Pred::LineMatch(pf_r_vs_bb),
                Pred::LineMatch(flop_x_b_c),
            ]),
            Pred::ActionIs(ActionMask::CALL),
            "River call vs probe after RvsBB + Flop x-b-c",
        ));

        let qf = QueryFilter::new();
        let dist_req = CellDistributionRequest::default();

        // 1. Verify single-pass `compute_cell_distribution_with_hands` matches `query_stat_hands_with_minus_set`
        //    AND `StatEngine::compute` 100% across Alias & AllPlayers, Hand & Decision scopes, Action/Miss/Opp & only_with_hole_cards!
        for subject in [&alias, &Subject::AllPlayers] {
            let batch_res = StatEngine::compute(
                &db,
                &reg,
                subject,
                &qf,
                &[
                    "HANDS",
                    "VPIP",
                    "CBET_FLOP",
                    "H2N_BTN_RFI_EXACT",
                    "H2N_RIVER_RAISE_VS_PROBE_BTN",
                    "H2N_RIVER_CALL_VS_PROBE_BTN",
                ],
            )
            .unwrap();
            assert_eq!(batch_res["H2N_BTN_RFI_EXACT"].actions, 48);
            assert_eq!(batch_res["H2N_RIVER_RAISE_VS_PROBE_BTN"].opps, 48);
            assert_eq!(batch_res["H2N_RIVER_RAISE_VS_PROBE_BTN"].actions, 16);
            assert_eq!(batch_res["H2N_RIVER_CALL_VS_PROBE_BTN"].actions, 32);

            for stat_id in ["VPIP", "CBET_FLOP", "H2N_RIVER_RAISE_VS_PROBE_BTN"] {
                for set in [HandSet::Action, HandSet::Miss, HandSet::Opportunity] {
                    for only_cards in [false, true] {
                        let spec = InlineDrilldownSpec {
                            set,
                            only_with_hole_cards: only_cards,
                            sizing_basis: SizingBasis::AmountToPot,
                            is_facing_bet: None,
                            limit: 20,
                            offset: 5,
                        };
                        let (dist, dd_inline_opt) = compute_cell_distribution_with_hands(
                            &db,
                            &reg,
                            subject,
                            &qf,
                            stat_id,
                            &dist_req,
                            Some(&spec),
                        )
                        .unwrap();
                        let dd_inline = dd_inline_opt.unwrap();
                        assert_eq!(dist.stat.actions, batch_res[stat_id].actions);
                        assert_eq!(dist.stat.opps, batch_res[stat_id].opps);

                        let use_facing = dist
                            .histograms
                            .iter()
                            .find(|h| h.basis == SizingBasis::AmountToPot)
                            .or_else(|| dist.histograms.first())
                            .map(|h| h.is_facing_bet);
                        let dd_filter = DrilldownFilter {
                            sizing_basis: Some(SizingBasis::AmountToPot),
                            only_with_hole_cards: only_cards,
                            is_facing_bet: use_facing,
                            ..Default::default()
                        };
                        let dd_ref = query_stat_hands_with_minus_set(
                            &db,
                            &reg,
                            subject,
                            &qf,
                            stat_id,
                            set,
                            None,
                            &dd_filter,
                            20,
                            5,
                        )
                        .unwrap();
                        assert_eq!(
                            dd_inline.total_count, dd_ref.total_count,
                            "total_count mismatch stat={stat_id} set={set:?} cards={only_cards}"
                        );
                        assert_eq!(dd_inline.hands.len(), dd_ref.hands.len());
                        for (a, b) in dd_inline.hands.iter().zip(dd_ref.hands.iter()) {
                            assert_eq!(a.hand_uid, b.hand_uid);
                            assert_eq!(a.player_id, b.player_id);
                            assert_eq!(a.seat_idx, b.seat_idx);
                            assert_eq!(a.sizing_bp, b.sizing_bp);
                            assert_eq!(a.is_action, b.is_action);
                            assert_eq!(a.postflop_category, b.postflop_category);
                        }
                    }
                }
            }
        }

        // 2. Verify `CompiledBatch` with `enable_line_cache = true` vs `false` produces 100% identical results!
        let plain_defs: Vec<PlainStatDef> = [
            "H2N_BTN_RFI_EXACT",
            "H2N_RIVER_RAISE_VS_PROBE_BTN",
            "H2N_RIVER_CALL_VS_PROBE_BTN",
        ]
        .iter()
        .map(|id| reg.get_plain(id).unwrap().clone())
        .collect();
        let b_cached = vm::CompiledBatch::compile_with_options(&plain_defs, 0, true);
        let b_plain = vm::CompiledBatch::compile_with_options(&plain_defs, 0, false);
        let cf = qf.compile(&Subject::AllPlayers);
        let mut acc_c = vec![vm::StatAccumulator::default(); plain_defs.len()];
        let mut acc_p = vec![vm::StatAccumulator::default(); plain_defs.len()];
        let mut sc_c = vm::HandScratch::new();
        let mut sc_p = vm::HandScratch::new();
        let mut f_c = vec![0u32; plain_defs.len()];
        let mut f_p = vec![0u32; plain_defs.len()];
        let mut lc = vec![0u32; b_cached.cached_lines.len()];
        let mut ep = 0u32;
        for seg in db.segments() {
            let hands = seg.hands();
            for rec in seg.read_all_player_hands_ephemeral().unwrap() {
                let h = &hands[rec.hand_local_idx as usize];
                let evs = seg.read_hand_events(h).unwrap();
                ep += 1;
                b_cached.eval_hand_into_cached(h, &rec, &evs, &cf, &mut sc_c, &mut f_c, &mut lc, ep, &mut acc_c);
                b_plain.eval_hand_into(h, &rec, &evs, &cf, &mut sc_p, &mut f_p, ep, &mut acc_p);
            }
        }
        for i in 0..plain_defs.len() {
            assert_eq!(acc_c[i].actions, acc_p[i].actions);
            assert_eq!(acc_c[i].opps, acc_p[i].opps);
            assert!((acc_c[i].ev_from_node_bb_total - acc_p[i].ev_from_node_bb_total).abs() < 1e-9);
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn vm_river_straight_gap_unknown_board_bits_straddle_and_hero_nick() {
        let dir = temp_db_dir("v5034_vm_fixes");
        let mut db = Database::open_or_create(&dir).unwrap();
        let bb = 10_000;

        let make_river_hand = |id: &str, ts: i64, board: &str| {
            mk_hand(
                id,
                ts,
                Room::PokerStars,
                GameFormat::Cash,
                bb,
                vec![
                    seat(1, "Hero", 100 * bb, "As Kc"),
                    seat(2, "Villain", 100 * bb, ""),
                ],
                vec![
                    RawEvent::simple(1, Street::Preflop, ActionKind::PostSb, bb / 2),
                    RawEvent::simple(2, Street::Preflop, ActionKind::PostBb, bb),
                    RawEvent::simple(1, Street::Preflop, ActionKind::Call, bb / 2),
                    RawEvent::simple(2, Street::Preflop, ActionKind::Check, 0),
                    RawEvent::simple(2, Street::Flop, ActionKind::Check, 0),
                    RawEvent::simple(1, Street::Flop, ActionKind::Check, 0),
                    RawEvent::simple(2, Street::Turn, ActionKind::Check, 0),
                    RawEvent::simple(1, Street::Turn, ActionKind::Check, 0),
                    RawEvent::simple(2, Street::River, ActionKind::Check, 0),
                    RawEvent::simple(1, Street::River, ActionKind::Bet, bb),
                    RawEvent::simple(2, Street::River, ActionKind::Fold, 0),
                    RawEvent::simple(1, Street::River, ActionKind::UncalledReturn, bb),
                    RawEvent::simple(1, Street::River, ActionKind::Collect, 2 * bb),
                ],
                board,
                0,
            )
        };

        // 4 cards in a row on river (5-6-7-8-K): bit 33 MUST match, bit 8 MUST NOT match.
        let h_4row = make_river_hand("r4row", 1_700_010_000, "5s 6h 7d 8c Kh");
        // 4-in-5 with 1 gap on river (5-6-8-9-K): bit 8 MUST match, bit 33 MUST NOT match.
        let h_4gap = make_river_hand("r4gap", 1_700_010_100, "5s 6h 8d 9c Kh");
        // 5-card straight on river (5-6-7-8-9): bit 7 MUST match, bits 8 and 33 MUST NOT match.
        let h_5str = make_river_hand("r5str", 1_700_010_200, "5s 6h 7d 8c 9h");

        // Button straddle hand: BTN (seat 1, Hero) posts 2bb straddle, CO (seat 4, Opp) raises to 5bb,
        // Hero 3-bets to 12bb, CO calls; Flop checks through so Hero straddler can be tested on both preflop + postflop!
        let mut bs_str = BoardSet::EMPTY;
        bs_str.set_board(
            0,
            &[
                Card::parse("2c").unwrap(),
                Card::parse("7d").unwrap(),
                Card::parse("Jh").unwrap(),
                Card::parse("4s").unwrap(),
                Card::parse("9d").unwrap(),
            ],
        );
        let h_straddle = canonicalize_and_verify(
            RawParsedHand {
                room: Room::PokerStars,
                room_hand_id: "btn_straddle".into(),
                tournament_id: None,
                table_name: "T_STR".into(),
                game_type: GameType::Nlh,
                format: GameFormat::Cash,
                currency: Currency::Usd,
                table_max: 6,
                button_seat: 1,
                timestamp_utc: 1_700_010_300,
                sb_units: bb / 2,
                bb_units: bb,
                ante_units: 0,
                straddle_units: 2 * bb,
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
                    seat(1, "Hero", 100 * bb, "Ah Ad"),
                    seat(2, "SbV", 100 * bb, ""),
                    seat(3, "BbV", 100 * bb, ""),
                    seat(4, "CoV", 100 * bb, "Ks Qs"),
                ],
                events: vec![
                    RawEvent::simple(2, Street::Preflop, ActionKind::PostSb, bb / 2),
                    RawEvent::simple(3, Street::Preflop, ActionKind::PostBb, bb),
                    RawEvent::simple(1, Street::Preflop, ActionKind::PostStraddle, 2 * bb),
                    raise_ev(4, Street::Preflop, 5 * bb),
                    RawEvent::simple(2, Street::Preflop, ActionKind::Fold, 0),
                    RawEvent::simple(3, Street::Preflop, ActionKind::Fold, 0),
                    raise_ev(1, Street::Preflop, 12 * bb),
                    RawEvent::simple(4, Street::Preflop, ActionKind::Call, 7 * bb),
                    RawEvent::simple(4, Street::Flop, ActionKind::Check, 0),
                    RawEvent::simple(1, Street::Flop, ActionKind::Bet, 6 * bb),
                    RawEvent::simple(4, Street::Flop, ActionKind::Fold, 0),
                    RawEvent::simple(1, Street::Flop, ActionKind::UncalledReturn, 6 * bb),
                    RawEvent::simple(1, Street::Flop, ActionKind::Collect, 255_000),
                ],
                boards: bs_str,
                raw_text: "Hand #btn_straddle".into(),
            },
            1,
            2,
        )
        .unwrap();

        db.ingest_hands("vm_fixes", vec![h_4row, h_4gap, h_5str, h_straddle], vec![])
            .unwrap();
        let hero_id = db.resolve_player_id(Room::PokerStars, "Hero").unwrap().unwrap();
        let co_id = db.resolve_player_id(Room::PokerStars, "CoV").unwrap().unwrap();

        let mut reg = StatRegistry::new();
        let act_bet = Pred::ActionIs(ActionMask::BET);

        // River mask checks
        reg.register_plain(PlainStatDef::freq(
            "RIV_4ROW",
            StatScope::River,
            Pred::H2nRiverBoardMask(1u64 << 33),
            act_bet.clone(),
            "River FourCardsInARow",
        ));
        reg.register_plain(PlainStatDef::freq(
            "RIV_4GAP",
            StatScope::River,
            Pred::H2nRiverBoardMask(1u64 << 8),
            act_bet.clone(),
            "River FourCardInRowWith1Gap",
        ));
        reg.register_plain(PlainStatDef::freq(
            "RIV_5STR",
            StatScope::River,
            Pred::H2nRiverBoardMask(1u64 << 7),
            act_bet.clone(),
            "River StraightOnBoard",
        ));
        // Unknown bits must fail closed on all streets
        reg.register_plain(PlainStatDef::freq(
            "UNK_FLOP_ONLY",
            StatScope::River,
            Pred::H2nFlopBoardMask(1u64 << 40),
            act_bet.clone(),
            "Unknown flop bit",
        ));
        reg.register_plain(PlainStatDef::freq(
            "UNK_FLOP_MIXED",
            StatScope::River,
            Pred::H2nFlopBoardMask((1u64 << 11) | (1u64 << 40)),
            act_bet.clone(),
            "Mixed valid+unknown flop bits",
        ));
        reg.register_plain(PlainStatDef::freq(
            "UNK_TURN",
            StatScope::River,
            Pred::H2nTurnBoardMask(1u64 << 40),
            act_bet.clone(),
            "Unknown turn bit",
        ));
        reg.register_plain(PlainStatDef::freq(
            "UNK_RIVER",
            StatScope::River,
            Pred::H2nRiverBoardMask((1u64 << 7) | (1u64 << 40)),
            act_bet.clone(),
            "Mixed valid+unknown river bits",
        ));

        // Straddle + IsHeroByNickname on both Decision and Hand scopes
        reg.register_plain(PlainStatDef::freq(
            "DEC_STRADDLE_OR_CO",
            StatScope::Preflop,
            Pred::HeroPosIn(pos_bit(Position::Co) | STRADDLE_POS_BIT),
            Pred::ActionIs(ActionMask::RAISE),
            "Preflop raise on Straddle or CO",
        ));
        reg.register_plain(PlainStatDef::freq(
            "DEC_STRADDLE_ONLY",
            StatScope::Preflop,
            Pred::HeroPosIn(STRADDLE_POS_BIT),
            Pred::ActionIs(ActionMask::RAISE),
            "Preflop raise strictly on Straddle",
        ));
        reg.register_plain(PlainStatDef::freq(
            "HAND_STRADDLE_ONLY",
            StatScope::Hand,
            Pred::HeroPosIn(STRADDLE_POS_BIT),
            Pred::True,
            "Hand on Straddle",
        ));
        let mut straddle_opp_step = LineStep::simple(LineActor::AnyOpp, LineAction::Raise);
        straddle_opp_step.street = Some(Street::Preflop);
        straddle_opp_step.position_mask = Some(STRADDLE_POS_BIT);
        straddle_opp_step.posted_straddle = Some(true);
        reg.register_plain(PlainStatDef::freq(
            "FLOP_VS_STRADDLE_RAISER",
            StatScope::Flop,
            Pred::LineMatch(LinePattern {
                street: Some(Street::Preflop),
                cross_street: false,
                anchor: LineAnchor::Contiguous,
                steps: vec![straddle_opp_step],
            }),
            Pred::ActionIs(ActionMask::CHECK),
            "Flop check after preflop raise by straddler",
        ));
        reg.register_plain(PlainStatDef::freq(
            "DEC_IS_HERO_NICK",
            StatScope::Preflop,
            Pred::IsHeroByNickname,
            Pred::ActionIs(ActionMask::RAISE),
            "Decision for is_hero seat",
        ));
        reg.register_plain(PlainStatDef::freq(
            "HAND_IS_HERO_NICK",
            StatScope::Hand,
            Pred::IsHeroByNickname,
            Pred::True,
            "Hand for is_hero seat",
        ));

        let stat_ids = [
            "RIV_4ROW",
            "RIV_4GAP",
            "RIV_5STR",
            "UNK_FLOP_ONLY",
            "UNK_FLOP_MIXED",
            "UNK_TURN",
            "UNK_RIVER",
            "DEC_STRADDLE_OR_CO",
            "DEC_STRADDLE_ONLY",
            "HAND_STRADDLE_ONLY",
            "FLOP_VS_STRADDLE_RAISER",
            "DEC_IS_HERO_NICK",
            "HAND_IS_HERO_NICK",
        ];
        let res_hero =
            StatEngine::compute(&db, &reg, &Subject::player(hero_id), &QueryFilter::new(), &stat_ids)
                .unwrap();

        assert_eq!(res_hero["RIV_4ROW"].actions, 1, "only 5-6-7-8-K must match FourCardsInARow");
        assert_eq!(res_hero["RIV_4GAP"].actions, 1, "only 5-6-8-9-K must match FourCardInRowWith1Gap");
        assert_eq!(res_hero["RIV_5STR"].actions, 1, "only 5-6-7-8-9 must match StraightOnBoard");
        assert_eq!(res_hero["UNK_FLOP_ONLY"].opps, 0);
        assert_eq!(res_hero["UNK_FLOP_MIXED"].opps, 0);
        assert_eq!(res_hero["UNK_TURN"].opps, 0);
        assert_eq!(res_hero["UNK_RIVER"].opps, 0);

        // Hero posted BTN straddle in 1 of 4 hands
        assert_eq!(res_hero["DEC_STRADDLE_ONLY"].actions, 1);
        assert_eq!(res_hero["DEC_STRADDLE_ONLY"].opps, 1);
        assert_eq!(res_hero["DEC_STRADDLE_OR_CO"].actions, 1);
        assert_eq!(res_hero["DEC_STRADDLE_OR_CO"].opps, 1);
        assert_eq!(res_hero["HAND_STRADDLE_ONLY"].opps, 1);
        assert_eq!(res_hero["FLOP_VS_STRADDLE_RAISER"].opps, 0, "Hero is the straddler, not opp");
        assert_eq!(res_hero["DEC_IS_HERO_NICK"].opps, 4);
        assert_eq!(res_hero["DEC_IS_HERO_NICK"].actions, 1);
        assert_eq!(res_hero["HAND_IS_HERO_NICK"].opps, 4);

        let res_co =
            StatEngine::compute(&db, &reg, &Subject::player(co_id), &QueryFilter::new(), &stat_ids)
                .unwrap();
        assert_eq!(res_co["DEC_STRADDLE_ONLY"].opps, 0);
        assert_eq!(res_co["DEC_STRADDLE_OR_CO"].opps, 1, "CO matches Co bit");
        assert_eq!(res_co["HAND_STRADDLE_ONLY"].opps, 0);
        assert_eq!(res_co["FLOP_VS_STRADDLE_RAISER"].opps, 1, "CO faces preflop straddler Hero raise");
        assert_eq!(res_co["FLOP_VS_STRADDLE_RAISER"].actions, 1);
        assert_eq!(res_co["DEC_IS_HERO_NICK"].opps, 0);
        assert_eq!(res_co["HAND_IS_HERO_NICK"].opps, 0);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn plo_vm_hand_masks_and_distributions() {
        let dir = temp_db_dir("plo_hand_masks");
        let mut db = Database::open_or_create(&dir).unwrap();
        let bb = 10_000;

        let mk_plo = |id: &str, ts: i64, gt: GameType, hero_cards: &str, board_str: &str, do_enrich: bool| {
            let mut bs = BoardSet::EMPTY;
            let bcards: Vec<Card> = board_str
                .split_whitespace()
                .map(|s| Card::parse(s).unwrap())
                .collect();
            bs.set_board(0, &bcards);
            let mut events = vec![
                RawEvent::simple(1, Street::Preflop, ActionKind::PostSb, bb / 2),
                RawEvent::simple(2, Street::Preflop, ActionKind::PostBb, bb),
                RawEvent::simple(1, Street::Preflop, ActionKind::Call, bb / 2),
                RawEvent::simple(2, Street::Preflop, ActionKind::Check, 0),
                RawEvent::simple(2, Street::Flop, ActionKind::Check, 0),
                RawEvent::simple(1, Street::Flop, ActionKind::Check, 0),
            ];
            let mut winner_collect = 2 * bb;
            if bcards.len() >= 4 {
                events.push(RawEvent::simple(2, Street::Turn, ActionKind::Check, 0));
                events.push(RawEvent::simple(1, Street::Turn, ActionKind::Check, 0));
            }
            if bcards.len() == 5 {
                events.push(RawEvent::simple(2, Street::River, ActionKind::Check, 0));
                events.push(RawEvent::simple(1, Street::River, ActionKind::Bet, bb));
                events.push(RawEvent::simple(2, Street::River, ActionKind::Fold, 0));
                events.push(RawEvent::simple(1, Street::River, ActionKind::UncalledReturn, bb));
                winner_collect = 2 * bb;
            }
            let win_st = match bcards.len() {
                3 => Street::Flop,
                4 => Street::Turn,
                _ => Street::River,
            };
            if bcards.len() < 5 {
                events.push(RawEvent::simple(1, win_st, ActionKind::Collect, winner_collect));
            } else {
                events.push(RawEvent::simple(1, win_st, ActionKind::Collect, winner_collect));
            }
            let raw = RawParsedHand {
                room: Room::PokerStars,
                room_hand_id: id.into(),
                tournament_id: None,
                table_name: "PLO".into(),
                game_type: gt,
                format: GameFormat::Cash,
                currency: Currency::Usd,
                table_max: 6,
                button_seat: 1,
                timestamp_utc: ts,
                sb_units: bb / 2,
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
                    seat(1, "Hero", 100 * bb, hero_cards),
                    seat(2, "Villain", 100 * bb, ""),
                ],
                events,
                boards: bs,
                raw_text: format!("Hand #{id}"),
            };
            let mut ch = canonicalize_and_verify(raw, ts as u64, 1).unwrap();
            if do_enrich {
                enrich_hand(&mut ch);
            }
            ch
        };

        // 1) PLO4 cards #3 & #4 give TopPair + TPTK + FD on flop [Th 6d 2d]
        let h_plo4_tp = mk_plo("plo4_tp", 1_700_020_000, GameType::Plo4, "As Kh Td 9d", "Th 6d 2d 4h 8s", true);
        // 2) PLO5 card #5 gives TopPair + TPTK + Nut FD on flop [Kh 9d 2d]
        let h_plo5_nfd = mk_plo("plo5_nfd", 1_700_020_100, GameType::Plo5, "6c 3h 4s Kd Ad", "Kh 9d 2d 5c 8h", true);
        // 3) PLO6 cards #5 & #6 make Set on flop [Kh 9d 6s]
        let h_plo6_set = mk_plo("plo6_set", 1_700_020_200, GameType::Plo6, "2c 3h 4s 5c Ks Kd", "Kh 9d 6s Jc Ah", true);
        // 4) Trap: 4-flush board on turn [Qs 9s 4s 2s] with 1 spade in hand -> Air (NOT Flush!)
        let h_1c_flush_trap = mk_plo("plo4_1c_trap", 1_700_020_300, GameType::Plo4, "As Kh 7c 6d", "Qs 9s 4s 2s Tc", true);
        // 5) Trap: board trips on turn [Ks Kd Kc 7h] with As Qs 5d 4c -> Air (NOT Trips!)
        let h_board_trips = mk_plo("plo4_btrips", 1_700_020_400, GameType::Plo4, "As Qs 5d 4c", "Ks Kd Kc 7h 2s", true);
        // 6) Trap: board trips [Ks Kd Kc 2h] with 2s 2c 5d 4h -> FullHouseOrQuads (NOT PocketLowPair!)
        let h_fh_not_weak = mk_plo("plo4_fh", 1_700_020_500, GameType::Plo4, "2s 2c 5d 4h", "Ks Kd Kc 2h 8d", true);
        // 7) Paired board [Ks Kd 7c 4h] + 7h 4d 3c 2s -> MiddlePair (NOT TwoPairs!)
        let h_paired_mp = mk_plo("plo4_mp", 1_700_020_600, GameType::Plo4, "7h 4d 3c 2s", "Ks Kd 7c 4h Jh", true);
        // 8) ComboDrawWithPair on flop [9d 7d 2s] + Jd Td 9h 8c
        let h_cd_pair = mk_plo("plo4_cdp", 1_700_020_700, GameType::Plo4, "Jd Td 9h 8c", "9d 7d 2s Ac 3c", true);
        // 9) ComboDrawWithoutPair + MissedDraw: on flop [2s 9d 6d] & turn [Kc], Hero has FD + SD; river [3c] stays Air
        let h_missed_draw = mk_plo("plo4_mdraw", 1_700_020_800, GameType::Plo4, "Jd Td 8h 7c", "2s 9d 6d Kc 3c", true);
        // 10) Missed Trash: [Ah 7d 3c Qs 2h] with Ks Jh 9d 4c (Turn Air & no FD/SD; River Air -> MISSED TRASH!)
        let h_missed_trash = mk_plo("plo4_mtrash", 1_700_020_900, GameType::Plo4, "Ks Jh 9d 4c", "Ah 7d 3c Qs 2h", true);
        // 11) 4-straight turn [9s 8c 7d 6h] + As 5h 2c 2d -> PocketLowPair (NOT Straight!)
        let h_4str_trap = mk_plo("plo4_4str", 1_700_021_000, GameType::Plo4, "As 5h 2c 2d", "9s 8c 7d 6h Kd", true);
        // 12) Partial PLO4 showdown (only 2 hole cards stored -> must fail closed even if those 2 pair the top board card!)
        let h_partial_plo = mk_plo("plo4_part", 1_700_021_100, GameType::Plo4, "Qs Kh", "Qd Td 2c 3h 4s", false);

        // Verify resolve_postflop_strength_slot fails closed on un-enriched partial PLO4 (hole_len = 2)
        assert_eq!(
            distributions::resolve_postflop_strength_slot(
                &h_partial_plo.hand_rec,
                &h_partial_plo.players[0].rec,
                Street::Flop,
            ),
            None
        );
        // Also verify un-enriched full PLO5 uses exact Omaha path via distributions fallback
        let h_plo5_unenriched = mk_plo("plo5_un", 1_700_021_200, GameType::Plo5, "6c 3h 4s Kd Ad", "Kh 9d 2d 5c 8h", false);
        assert_eq!(
            distributions::resolve_postflop_strength_slot(
                &h_plo5_unenriched.hand_rec,
                &h_plo5_unenriched.players[0].rec,
                Street::Flop,
            ),
            Some(11) // TopPairStrongKicker
        );

        db.ingest_hands(
            "plo_masks",
            vec![
                h_plo4_tp,
                h_plo5_nfd,
                h_plo6_set,
                h_1c_flush_trap,
                h_board_trips,
                h_fh_not_weak,
                h_paired_mp,
                h_cd_pair,
                h_missed_draw,
                h_missed_trash,
                h_4str_trap,
                h_partial_plo,
            ],
            vec![],
        )
        .unwrap();

        let hero_id = db.resolve_player_id(Room::PokerStars, "Hero").unwrap().unwrap();
        let mut reg = StatRegistry::new();

        // Exact H2N3 Omaha bitmasks from real `.filter2` definitions:
        const OMAHA_TOP_PAIR: u64 = 1u64 << 8;
        const OMAHA_WEAK_PAIR: u64 = (1u64 << 9) | (1u64 << 10) | (1u64 << 16) | (1u64 << 17);
        const OMAHA_DRAW: u64 = (1u64 << 24) | (1u64 << 25);
        const OMAHA_TRASH: u64 = 1u64 << 0;
        const OMAHA_MADE_OR_TP: u64 =
            (1u64 << 8) | (1u64 << 18) | (1u64 << 19) | (1u64 << 20) | (1u64 << 21) | (1u64 << 34) | (1u64 << 35);

        let reg_id = |reg: &mut StatRegistry, id: &str, pred: Pred| {
            reg.register_plain(PlainStatDef::freq(id, StatScope::Hand, pred, Pred::True, id));
        };

        reg_id(&mut reg, "FLOP_TOP_PAIR_OMAHA", Pred::H2nHandMask { street: Street::Flop, mask: OMAHA_TOP_PAIR });
        reg_id(&mut reg, "FLOP_TPTK_OMAHA", Pred::H2nHandMask { street: Street::Flop, mask: 1u64 << 11 });
        reg_id(&mut reg, "FLOP_DRAW_OMAHA", Pred::H2nHandMask { street: Street::Flop, mask: OMAHA_DRAW });
        reg_id(&mut reg, "FLOP_NUT_FD_OMAHA", Pred::H2nHandMask { street: Street::Flop, mask: 1u64 << 26 });
        reg_id(&mut reg, "FLOP_SET_OMAHA", Pred::H2nHandMask { street: Street::Flop, mask: 1u64 << 35 });
        reg_id(&mut reg, "FLOP_COMBO_PAIR", Pred::H2nHandMask { street: Street::Flop, mask: 1u64 << 22 });
        reg_id(&mut reg, "FLOP_COMBO_NOPAIR", Pred::H2nHandMask { street: Street::Flop, mask: 1u64 << 23 });
        reg_id(&mut reg, "TURN_TRASH_OMAHA", Pred::H2nHandMask { street: Street::Turn, mask: OMAHA_TRASH });
        reg_id(&mut reg, "TURN_WEAK_PAIR_OMAHA", Pred::H2nHandMask { street: Street::Turn, mask: OMAHA_WEAK_PAIR });
        reg_id(&mut reg, "TURN_FLUSH_OMAHA", Pred::H2nHandMask { street: Street::Turn, mask: 1u64 << 20 });
        reg_id(&mut reg, "TURN_STRAIGHT_OMAHA", Pred::H2nHandMask { street: Street::Turn, mask: 1u64 << 19 });
        reg_id(&mut reg, "TURN_TRIPS_OMAHA", Pred::H2nHandMask { street: Street::Turn, mask: 1u64 << 34 });
        reg_id(&mut reg, "TURN_TWO_PAIR_OMAHA", Pred::H2nHandMask { street: Street::Turn, mask: 1u64 << 18 });
        reg_id(&mut reg, "TURN_FH_OMAHA", Pred::H2nHandMask { street: Street::Turn, mask: 1u64 << 21 });
        reg_id(&mut reg, "RIVER_DRAW_MUST_BE_ZERO", Pred::H2nHandMask { street: Street::River, mask: 0x7Fu64 << 22 });
        reg_id(
            &mut reg,
            "RIVER_MISSED_DRAW_OMAHA",
            Pred::and(vec![
                Pred::H2nHandMask { street: Street::Turn, mask: OMAHA_DRAW },
                Pred::not(Pred::H2nHandMask { street: Street::River, mask: OMAHA_MADE_OR_TP }),
            ]),
        );
        reg_id(
            &mut reg,
            "RIVER_MISSED_TRASH_OMAHA",
            Pred::and(vec![
                Pred::and(vec![
                    Pred::H2nHandMask { street: Street::Turn, mask: OMAHA_TRASH },
                    Pred::not(Pred::H2nHandMask { street: Street::Turn, mask: OMAHA_DRAW }),
                ]),
                Pred::H2nHandMask { street: Street::River, mask: OMAHA_TRASH },
            ]),
        );

        let all_ids = [
            "FLOP_TOP_PAIR_OMAHA",
            "FLOP_TPTK_OMAHA",
            "FLOP_DRAW_OMAHA",
            "FLOP_NUT_FD_OMAHA",
            "FLOP_SET_OMAHA",
            "FLOP_COMBO_PAIR",
            "FLOP_COMBO_NOPAIR",
            "TURN_TRASH_OMAHA",
            "TURN_WEAK_PAIR_OMAHA",
            "TURN_FLUSH_OMAHA",
            "TURN_STRAIGHT_OMAHA",
            "TURN_TRIPS_OMAHA",
            "TURN_TWO_PAIR_OMAHA",
            "TURN_FH_OMAHA",
            "RIVER_DRAW_MUST_BE_ZERO",
            "RIVER_MISSED_DRAW_OMAHA",
            "RIVER_MISSED_TRASH_OMAHA",
        ];

        // Check isolated per-game-type subsets as well as combined Omaha hand checks
        let res_all =
            StatEngine::compute(&db, &reg, &Subject::player(hero_id), &QueryFilter::new(), &all_ids)
                .unwrap();

        // PLO4 TopPair + TPTK (h_plo4_tp, h_cd_pair) + PLO5 TopPair (h_plo5_nfd) = 3 TopPair hands on flop!
        assert_eq!(res_all["FLOP_TOP_PAIR_OMAHA"].opps, 3);
        assert_eq!(res_all["FLOP_TPTK_OMAHA"].opps, 2, "h_plo4_tp (Td+As) + h_plo5_nfd (Kd+Ad)");
        assert_eq!(res_all["FLOP_NUT_FD_OMAHA"].opps, 1, "only h_plo5_nfd holds Ad+Kd on Kh 9d 2d");
        assert_eq!(res_all["FLOP_SET_OMAHA"].opps, 1, "h_plo6_set cards #5 & #6 make Set of Kings");
        assert_eq!(res_all["FLOP_COMBO_PAIR"].opps, 1, "only h_cd_pair");
        assert_eq!(res_all["FLOP_COMBO_NOPAIR"].opps, 1, "only h_missed_draw");
        assert_eq!(res_all["TURN_FLUSH_OMAHA"].opps, 0, "1-spade trap on 4-spade board MUST NOT be Flush!");
        assert_eq!(res_all["TURN_STRAIGHT_OMAHA"].opps, 0, "1-connector trap on 4-straight board MUST NOT be Straight!");
        assert_eq!(res_all["TURN_TRIPS_OMAHA"].opps, 0, "board trips Ks Kd Kc 7h with As Qs 5d 4c MUST NOT be Trips!");
        assert_eq!(res_all["TURN_TWO_PAIR_OMAHA"].opps, 0, "paired board Ks Kd 7c 4h + 7h 4d 3c 2s MUST NOT be TwoPairs!");
        assert_eq!(res_all["TURN_FH_OMAHA"].opps, 1, "h_fh_not_weak makes KKK22 on turn");
        assert_eq!(res_all["RIVER_DRAW_MUST_BE_ZERO"].opps, 0, "draw bits never fire on river");
        assert_eq!(
            res_all["RIVER_MISSED_DRAW_OMAHA"].opps, 2,
            "h_missed_draw (Turn FD+SD -> River Air) and h_cd_pair (Turn FD+SD -> River MiddlePair only)"
        );
        assert_eq!(
            res_all["RIVER_MISSED_TRASH_OMAHA"].opps, 3,
            "h_1c_flush_trap + h_board_trips + h_missed_trash"
        );

        // Weak pair on turn: h_paired_mp (MiddlePair 7s on KK74) + h_cd_pair (MiddlePair 9s on A972)
        // + h_4str_trap (PocketLowPair 22 on 9876) = 3 (h_fh_not_weak makes KKK22 -> FullHouse, NOT Weak Pair!)
        assert_eq!(res_all["TURN_WEAK_PAIR_OMAHA"].opps, 3);

        // Turn Trash: h_1c_flush_trap + h_board_trips + h_missed_draw + h_missed_trash = 4
        assert_eq!(res_all["TURN_TRASH_OMAHA"].opps, 4);

        // Check PLO4-only query filter ensures partial 2-card PLO4 showdown (h_partial_plo) never triggers false bits
        let res_plo4 = StatEngine::compute(
            &db,
            &reg,
            &Subject::player(hero_id),
            &QueryFilter::new().with_game_type(GameType::Plo4),
            &all_ids,
        )
        .unwrap();
        assert_eq!(res_plo4["FLOP_TOP_PAIR_OMAHA"].opps, 2, "partial 2-card PLO4 must not match TopPair");
        assert_eq!(res_plo4["FLOP_DRAW_OMAHA"].opps, 3, "h_plo4_tp + h_cd_pair + h_missed_draw");

        let _ = std::fs::remove_dir_all(&dir);
    }

    fn verify_deterministic_pagination_for_subject(
        db: &Database,
        reg: &StatRegistry,
        subject: &Subject,
        label: &str,
    ) {
        let qf = QueryFilter::new();
        let dd_filter = DrilldownFilter::none();
        let full = query_stat_hands(
            db,
            reg,
            subject,
            &qf,
            "CBET_FLOP",
            HandSet::Action,
            None,
            &dd_filter,
            0,
            0,
        )
        .unwrap();
        assert_eq!(full.total_count, 720, "{label}: full scan must see all 720 CBET_FLOP hands");
        let full_keys: Vec<(u64, u64, u8)> = full
            .hands
            .iter()
            .map(|h| (h.hand_uid, h.player_id, h.seat_idx))
            .collect();

        for (offset, limit) in [(0usize, 15usize), (15usize, 15usize), (490usize, 30usize)] {
            let expected = &full_keys[offset..offset + limit];
            let mut prev_page: Option<Vec<(u64, u64, u8)>> = None;
            for rep in 0..10 {
                let res = query_stat_hands(
                    db,
                    reg,
                    subject,
                    &qf,
                    "CBET_FLOP",
                    HandSet::Action,
                    None,
                    &dd_filter,
                    limit,
                    offset,
                )
                .unwrap();
                let keys: Vec<(u64, u64, u8)> = res
                    .hands
                    .iter()
                    .map(|h| (h.hand_uid, h.player_id, h.seat_idx))
                    .collect();
                assert_eq!(
                    keys.as_slice(),
                    expected,
                    "{label} rep={rep} offset={offset} limit={limit} drifted from full global sort"
                );
                if let Some(ref prev) = prev_page {
                    assert_eq!(&keys, prev, "{label} rep={rep} unstable across repeats");
                }
                prev_page = Some(keys);
            }
        }

        // Explicitly check zero overlap across adjacent pages (offset=0..50 vs 50..100).
        let p0 = query_stat_hands(db, reg, subject, &qf, "CBET_FLOP", HandSet::Action, None, &dd_filter, 50, 0).unwrap();
        let p1 = query_stat_hands(db, reg, subject, &qf, "CBET_FLOP", HandSet::Action, None, &dd_filter, 50, 50).unwrap();
        let set0: std::collections::HashSet<u64> = p0.hands.iter().map(|h| h.hand_uid).collect();
        let set1: std::collections::HashSet<u64> = p1.hands.iter().map(|h| h.hand_uid).collect();
        assert_eq!(set0.len(), 50);
        assert_eq!(set1.len(), 50);
        assert!(set0.is_disjoint(&set1), "{label}: adjacent pages must never overlap");
    }

    fn ingest_overlapping_cbet_segments(db: &mut Database, n_segments: u32, hands_per_seg: u32) {
        let bb = 10_000;
        let base_ts = 1_700_900_000i64;
        for seg_i in 0..n_segments {
            let mut seg_hands = Vec::with_capacity(hands_per_seg as usize);
            for j in 0..hands_per_seg {
                let g_idx = seg_i * hands_per_seg + j;
                // Deliberately interleave & overlap timestamp ranges across segments AND out-of-order within segment!
                let scrambled = ((j * 7 + seg_i * 3) % hands_per_seg) as i64;
                let ts = base_ts + ((seg_i as i64) * 20 + scrambled) * 60 + ((j % 3) as i64);
                let evs = vec![
                    RawEvent::simple(2, Street::Preflop, ActionKind::PostSb, 5_000),
                    RawEvent::simple(3, Street::Preflop, ActionKind::PostBb, 10_000),
                    raise_ev(1, Street::Preflop, 25_000),
                    RawEvent::simple(2, Street::Preflop, ActionKind::Fold, 0),
                    RawEvent::simple(3, Street::Preflop, ActionKind::Call, 15_000),
                    RawEvent::simple(3, Street::Flop, ActionKind::Check, 0),
                    RawEvent::simple(1, Street::Flop, ActionKind::Bet, 20_000),
                    RawEvent::simple(3, Street::Flop, ActionKind::Fold, 0),
                    RawEvent::simple(1, Street::Flop, ActionKind::UncalledReturn, 20_000),
                    RawEvent::simple(1, Street::Flop, ActionKind::Collect, 55_000),
                ];
                seg_hands.push(mk_hand(
                    &format!("ov_{n_segments}_{g_idx}"),
                    ts,
                    Room::PokerStars,
                    GameFormat::Cash,
                    bb,
                    vec![
                        seat(1, "HeroDet", 100 * bb, "Ah Kd"),
                        seat(2, "SbV", 100 * bb, ""),
                        seat(3, "BbV", 100 * bb, ""),
                    ],
                    evs,
                    "As 7d 2c",
                    0,
                ));
            }
            db.ingest_hands(&format!("ov_{n_segments}_{seg_i}.txt"), seg_hands, vec![])
                .unwrap();
        }
    }

    #[test]
    fn drilldown_pagination_deterministic_across_all_three_scan_paths() {
        let reg = canonical_pack();

        // Path A (`> 8` segments player) and Path C (`AllPlayers` pool) with 12 overlapping segments x 60 = 720 hands (> 500 cap!).
        let dir12 = temp_db_dir("dd_det_gt8");
        let mut db12 = Database::open_or_create(&dir12).unwrap();
        ingest_overlapping_cbet_segments(&mut db12, 12, 60);
        assert_eq!(db12.segments().len(), 12);
        let hero12 = db12.resolve_player_id(Room::PokerStars, "HeroDet").unwrap().unwrap();
        verify_deterministic_pagination_for_subject(&db12, &reg, &Subject::player(hero12), "player>8segs");
        verify_deterministic_pagination_for_subject(&db12, &reg, &Subject::AllPlayers, "pool12segs");
        let _ = std::fs::remove_dir_all(&dir12);

        // Path B (`<= 8` segments player) with 4 overlapping segments x 180 = 720 hands (> 500 cap!).
        let dir4 = temp_db_dir("dd_det_le8");
        let mut db4 = Database::open_or_create(&dir4).unwrap();
        ingest_overlapping_cbet_segments(&mut db4, 4, 180);
        assert_eq!(db4.segments().len(), 4);
        let hero4 = db4.resolve_player_id(Room::PokerStars, "HeroDet").unwrap().unwrap();
        verify_deterministic_pagination_for_subject(&db4, &reg, &Subject::player(hero4), "player<=8segs");
        let _ = std::fs::remove_dir_all(&dir4);
    }

    #[test]
    fn custom_spec_and_line_dsl_arrows_allin_prior_street_and_two_pass() {
        // 1. LinePattern::parse_dsl handles arrows `->`, `ANY` actor, `allin` / `ai` action
        let pat_arrow = LinePattern::parse_dsl(
            "O1.c -> ANY.x -> H.allin",
            None,
            LineAnchor::Suffix,
        )
        .unwrap();
        assert_eq!(pat_arrow.steps.len(), 3);
        assert_eq!(pat_arrow.steps[1].actor, LineActor::Any);
        assert_eq!(pat_arrow.steps[2].action, LineAction::BetOrRaise);
        assert_eq!(pat_arrow.steps[2].allin, Some(true));

        let pat_ai = LinePattern::parse_dsl("O.ai", None, LineAnchor::Contains).unwrap();
        assert_eq!(pat_ai.steps[0].actor, LineActor::AnyOpp);
        assert_eq!(pat_ai.steps[0].allin, Some(true));

        // 2. Prior-street line on Flop stat routes to completed Preflop street cleanly
        let spec_prior = PlainBuilderSpec {
            id: Some("TEST_PRIOR_PRE".into()),
            scope: Some("Flop".into()),
            line_dsl: Some("pre:H.r -> pre:O1.c".into()),
            line_anchor: Some("Suffix".into()),
            action_kinds: vec!["bet".into()],
            ..Default::default()
        };
        let def_prior = build_plain_stat_from_spec(&spec_prior).unwrap();
        if let Pred::LineMatch(ref p) = def_prior.opp {
            assert_eq!(p.street, Some(Street::Preflop));
            assert!(!p.cross_street);
        } else {
            panic!("expected Pred::LineMatch, got {:?}", def_prior.opp);
        }

        // 3. Cross-street line spanning preflop + flop + turn preserves `cross_street = true`
        let spec_cross = PlainBuilderSpec {
            id: Some("TEST_CROSS".into()),
            scope: Some("Turn".into()),
            line_dsl: Some("pre:H.r pre:O1.c flop:H.b flop:O1.c turn:O1.x".into()),
            line_anchor: Some("Suffix".into()),
            cross_street: true,
            action_kinds: vec!["bet".into()],
            ..Default::default()
        };
        let def_cross = build_plain_stat_from_spec(&spec_cross).unwrap();
        if let Pred::LineMatch(ref p) = def_cross.opp {
            assert!(p.cross_street);
        } else {
            panic!("expected Pred::LineMatch");
        }

        // 4. Evaluate real hands with HU + villain position + board texture + hand classes/draws
        let bb = 10_000;
        let hand_match = mk_hand(
            "cs_1",
            1_700_000_001,
            Room::PokerStars,
            GameFormat::Cash,
            bb,
            vec![
                seat(1, "HeroSpec", 100 * bb, "As Qh"),
                seat(2, "SbFold", 100 * bb, ""),
                seat(3, "BbSpec", 100 * bb, "Kd Td"),
            ],
            vec![
                RawEvent::simple(2, Street::Preflop, ActionKind::PostSb, 5_000),
                RawEvent::simple(3, Street::Preflop, ActionKind::PostBb, 10_000),
                raise_ev(1, Street::Preflop, 25_000),
                RawEvent::simple(2, Street::Preflop, ActionKind::Fold, 0),
                RawEvent::simple(3, Street::Preflop, ActionKind::Call, 15_000),
                RawEvent::simple(3, Street::Flop, ActionKind::Check, 0),
                RawEvent::simple(1, Street::Flop, ActionKind::Bet, 20_000),
                RawEvent::simple(3, Street::Flop, ActionKind::Call, 20_000),
                RawEvent::simple(3, Street::Turn, ActionKind::Check, 0),
                RawEvent::simple(1, Street::Turn, ActionKind::Bet, 40_000),
                RawEvent::simple(3, Street::Turn, ActionKind::Fold, 0),
                RawEvent::simple(1, Street::Turn, ActionKind::UncalledReturn, 40_000),
                RawEvent::simple(1, Street::Turn, ActionKind::Collect, 95_000),
            ],
            "Ac 7d 2s 9h",
            0,
        );
        let hand_miss = mk_hand(
            "cs_2",
            1_700_000_002,
            Room::PokerStars,
            GameFormat::Cash,
            bb,
            vec![
                seat(1, "HeroSpec", 100 * bb, "Qc Jc"),
                seat(2, "SbFold", 100 * bb, ""),
                seat(3, "BbSpec", 100 * bb, "Kd Td"),
            ],
            vec![
                RawEvent::simple(2, Street::Preflop, ActionKind::PostSb, 5_000),
                RawEvent::simple(3, Street::Preflop, ActionKind::PostBb, 10_000),
                raise_ev(1, Street::Preflop, 25_000),
                RawEvent::simple(2, Street::Preflop, ActionKind::Fold, 0),
                RawEvent::simple(3, Street::Preflop, ActionKind::Call, 15_000),
                RawEvent::simple(3, Street::Flop, ActionKind::Check, 0),
                RawEvent::simple(1, Street::Flop, ActionKind::Check, 0),
                RawEvent::simple(3, Street::Turn, ActionKind::Check, 0),
                RawEvent::simple(1, Street::Turn, ActionKind::Check, 0),
                RawEvent::simple(3, Street::Turn, ActionKind::Collect, 55_000),
            ],
            "Ac 7d 2s 9h",
            0,
        );

        let dir = temp_db_dir("custom_spec");
        let mut db = Database::open_or_create(&dir).unwrap();
        db.ingest_hands("cs.txt", vec![hand_match, hand_miss], vec![])
            .unwrap();
        let hero_id = db.resolve_player_id(Room::PokerStars, "HeroSpec").unwrap().unwrap();

        let plain_rich = serde_json::json!({
            "kind": "plain",
            "plain": {
                "scope": "Flop",
                "positions": ["BTN"],
                "villain_positions": ["BB"],
                "players_mode": "hu",
                "pot_types": ["Srp"],
                "ip_mode": "ip",
                "is_pfa": true,
                "game_format": "cash",
                "line_dsl": "pre:H.r -> pre:O1.c",
                "line_anchor": "Suffix",
                "board_textures": ["ace_high", "rainbow"],
                "hand_classes": ["top_pair", "flush_draw"],
                "action_kinds": ["bet"]
            }
        })
        .to_string();
        let expr_before_plain = serde_json::json!({
            "kind": "expression",
            "expression": { "formula": "100 - Value(CS_RICH_CBET)" }
        })
        .to_string();

        // Pass expression FIRST to verify two-pass compilation resolves `CS_RICH_CBET`!
        let mut reg = default_registry();
        compile_custom_stats_two_pass(
            &mut reg,
            &[
                ("CS_COMPLEMENT", &expr_before_plain),
                ("CS_RICH_CBET", &plain_rich),
                ("CS_CROSS_TURN", &serde_json::to_string(&CustomStatStoredSpec {
                    kind: "plain".into(),
                    plain: Some(spec_cross),
                    expression: None,
                }).unwrap()),
            ],
        );

        let res = StatEngine::compute(
            &db,
            &reg,
            &Subject::player(hero_id),
            &QueryFilter::default(),
            &["CS_RICH_CBET", "CS_COMPLEMENT", "CS_CROSS_TURN"],
        )
        .unwrap();
        // Hand 1 matches top_pair & bets (action=1, opp=1); Hand 2 is air QcJc -> skipped by `top_pair`!
        assert_eq!(res["CS_RICH_CBET"].actions, 1);
        assert_eq!(res["CS_RICH_CBET"].opps, 1);
        assert!((res["CS_RICH_CBET"].value.unwrap() - 100.0).abs() < 1e-6);
        assert!((res["CS_COMPLEMENT"].value.unwrap() - 0.0).abs() < 1e-6);
        assert_eq!(res["CS_CROSS_TURN"].actions, 1);
        assert_eq!(res["CS_CROSS_TURN"].opps, 1);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn custom_spec_action_kinds_allin_is_or_union_not_and() {
        let bb = 10_000;
        let allin_ev = |seat_no: u8, amount: i64| RawEvent {
            actor_seat: seat_no,
            street: Street::Preflop,
            action: ActionKind::AllIn,
            amount,
            is_raise_to: false,
            is_allin_marked: true,
            board_idx: 0,
            time_ms: 0,
            synthesized: false,
        };

        // Hand 1: Hero non-all-in 3-bet raise preflop
        let h_raise = mk_hand(
            "ak_r",
            1_700_000_010,
            Room::PokerStars,
            GameFormat::Cash,
            bb,
            vec![
                seat(1, "Villain", 100 * bb, ""),
                seat(2, "HeroAk", 100 * bb, "Ah Kh"),
            ],
            vec![
                RawEvent::simple(1, Street::Preflop, ActionKind::PostSb, 5_000),
                RawEvent::simple(2, Street::Preflop, ActionKind::PostBb, 10_000),
                raise_ev(1, Street::Preflop, 25_000),
                raise_ev(2, Street::Preflop, 80_000),
                RawEvent::simple(1, Street::Preflop, ActionKind::Fold, 0),
                RawEvent::simple(2, Street::Preflop, ActionKind::UncalledReturn, 55_000),
                RawEvent::simple(2, Street::Preflop, ActionKind::Collect, 50_000),
            ],
            "",
            0,
        );

        // Hand 2: Hero calls an open all-in shove (short 15bb stack -> AllIn call!)
        let h_allin_call = mk_hand(
            "ak_aic",
            1_700_000_020,
            Room::PokerStars,
            GameFormat::Cash,
            bb,
            vec![
                seat(1, "Villain", 20 * bb, "As Kd"),
                seat(2, "HeroAk", 15 * bb, "Qh Qc"),
            ],
            vec![
                RawEvent::simple(1, Street::Preflop, ActionKind::PostSb, 5_000),
                RawEvent::simple(2, Street::Preflop, ActionKind::PostBb, 10_000),
                allin_ev(1, 195_000),
                allin_ev(2, 140_000),
                RawEvent::simple(1, Street::Preflop, ActionKind::UncalledReturn, 50_000),
                RawEvent::simple(2, Street::Showdown, ActionKind::Collect, 300_000),
            ],
            "2c 5d 9s Jh 4c",
            0,
        );

        // Hand 3: Hero raises all-in (shove)
        let h_allin_raise = mk_hand(
            "ak_air",
            1_700_000_030,
            Room::PokerStars,
            GameFormat::Cash,
            bb,
            vec![
                seat(1, "Villain", 20 * bb, "Ac Qd"),
                seat(2, "HeroAk", 20 * bb, "Ad As"),
            ],
            vec![
                RawEvent::simple(1, Street::Preflop, ActionKind::PostSb, 5_000),
                RawEvent::simple(2, Street::Preflop, ActionKind::PostBb, 10_000),
                raise_ev(1, Street::Preflop, 25_000),
                allin_ev(2, 190_000),
                RawEvent::simple(1, Street::Preflop, ActionKind::Fold, 0),
                RawEvent::simple(2, Street::Preflop, ActionKind::UncalledReturn, 175_000),
                RawEvent::simple(2, Street::Preflop, ActionKind::Collect, 50_000),
            ],
            "",
            0,
        );

        // Hand 4: Hero just calls non-all-in
        let h_call = mk_hand(
            "ak_c",
            1_700_000_040,
            Room::PokerStars,
            GameFormat::Cash,
            bb,
            vec![
                seat(1, "Villain", 100 * bb, ""),
                seat(2, "HeroAk", 100 * bb, "Jc Tc"),
            ],
            vec![
                RawEvent::simple(1, Street::Preflop, ActionKind::PostSb, 5_000),
                RawEvent::simple(2, Street::Preflop, ActionKind::PostBb, 10_000),
                raise_ev(1, Street::Preflop, 25_000),
                RawEvent::simple(2, Street::Preflop, ActionKind::Call, 15_000),
                RawEvent::simple(2, Street::Flop, ActionKind::Check, 0),
                RawEvent::simple(1, Street::Flop, ActionKind::Bet, 25_000),
                RawEvent::simple(2, Street::Flop, ActionKind::Fold, 0),
                RawEvent::simple(1, Street::Flop, ActionKind::UncalledReturn, 25_000),
                RawEvent::simple(1, Street::Flop, ActionKind::Collect, 50_000),
            ],
            "2s 7d 9h",
            0,
        );

        let dir = temp_db_dir("action_kinds_allin_union");
        let mut db = Database::open_or_create(&dir).unwrap();
        db.ingest_hands(
            "ak.txt",
            vec![h_raise, h_allin_call, h_allin_raise, h_call],
            vec![],
        )
        .unwrap();
        let hero_id = db.resolve_player_id(Room::PokerStars, "HeroAk").unwrap().unwrap();

        let union_spec = PlainBuilderSpec {
            id: Some("PF_RAISE_OR_ALLIN".into()),
            scope: Some("Preflop".into()),
            action_kinds: vec!["raise".into(), "allin".into()],
            ..Default::default()
        };
        let only_allin_raise_spec = PlainBuilderSpec {
            id: Some("PF_ALLIN_RAISE_ONLY".into()),
            scope: Some("Preflop".into()),
            action_kinds: vec!["raise".into()],
            only_allin: true,
            ..Default::default()
        };

        let mut reg = default_registry();
        reg.register_plain(build_plain_stat_from_spec(&union_spec).unwrap());
        reg.register_plain(build_plain_stat_from_spec(&only_allin_raise_spec).unwrap());

        let res = StatEngine::compute(
            &db,
            &reg,
            &Subject::player(hero_id),
            &QueryFilter::default(),
            &["PF_RAISE_OR_ALLIN", "PF_ALLIN_RAISE_ONLY"],
        )
        .unwrap();

        // Raise OR All-in: matches h_raise (non-all-in raise) + h_allin_call (all-in call) + h_allin_raise (all-in raise) = 3 / 4!
        assert_eq!(res["PF_RAISE_OR_ALLIN"].actions, 3);
        assert_eq!(res["PF_RAISE_OR_ALLIN"].opps, 4);

        // Raise + only_allin: matches ONLY h_allin_raise (not h_raise and not h_allin_call) = 1 / 4!
        assert_eq!(res["PF_ALLIN_RAISE_ONLY"].actions, 1);
        assert_eq!(res["PF_ALLIN_RAISE_ONLY"].opps, 4);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_v5042_canonical_numeric_fields_all_parse() {
        assert_eq!(CANONICAL_NUMERIC_FIELDS.len(), 87);
        let mut seen = std::collections::HashSet::new();
        for &field in CANONICAL_NUMERIC_FIELDS {
            assert!(seen.insert(field), "duplicate canonical field '{field}'");
            assert!(
                ArithExpr::parse(field).is_ok(),
                "CANONICAL_NUMERIC_FIELDS entry '{field}' failed ArithExpr::parse"
            );
        }
    }

    #[test]
    fn test_v5042_cell_dist_extended_showdown_counts() {
        let bb = 10_000;
        let h_sd = mk_hand(
            "sd_win_1",
            1_700_200_001,
            Room::PokerStars,
            GameFormat::Cash,
            bb,
            vec![
                seat(1, "HeroSd", 100 * bb, "As Kd"),
                seat(2, "SbV", 100 * bb, ""),
                seat(3, "BbV", 100 * bb, "Qs Js"),
            ],
            vec![
                RawEvent::simple(2, Street::Preflop, ActionKind::PostSb, 5_000),
                RawEvent::simple(3, Street::Preflop, ActionKind::PostBb, 10_000),
                raise_ev(1, Street::Preflop, 25_000),
                RawEvent::simple(2, Street::Preflop, ActionKind::Fold, 0),
                RawEvent::simple(3, Street::Preflop, ActionKind::Call, 15_000),
                RawEvent::simple(3, Street::Flop, ActionKind::Check, 0),
                RawEvent::simple(1, Street::Flop, ActionKind::Bet, 20_000),
                RawEvent::simple(3, Street::Flop, ActionKind::Call, 20_000),
                RawEvent::simple(3, Street::Turn, ActionKind::Check, 0),
                RawEvent::simple(1, Street::Turn, ActionKind::Check, 0),
                RawEvent::simple(3, Street::River, ActionKind::Bet, 40_000),
                RawEvent::simple(1, Street::River, ActionKind::Call, 40_000),
                RawEvent::simple(1, Street::River, ActionKind::Show, 0),
                RawEvent::simple(3, Street::River, ActionKind::Show, 0),
                RawEvent::simple(1, Street::River, ActionKind::Collect, 175_000),
            ],
            "Ac 7d 2c 9h 4s",
            0,
        );
        let dir = temp_db_dir("v5042_sd_dist");
        let mut db = Database::open_or_create(&dir).unwrap();
        db.ingest_hands("sd.txt", vec![h_sd], vec![]).unwrap();
        let hero_id = db.resolve_player_id(Room::PokerStars, "HeroSd").unwrap().unwrap();
        let reg = default_registry();
        let dist = compute_cell_distribution(
            &db,
            &reg,
            &Subject::player(hero_id),
            &QueryFilter::default(),
            "VPIP",
            &CellDistributionRequest::default(),
        )
        .unwrap();
        assert_eq!(dist.stat.actions, 1);
        assert_eq!(dist.stat.won_any_pot_cases, 1);
        assert_eq!(dist.stat.went_to_sd_cases, 1);
        assert_eq!(dist.stat.won_at_sd_cases, 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_v5042_custom_spec_new_predicates_and_validation() {
        let bit_on = |mask: [u64; 3], idx: u8| -> bool {
            (mask[(idx as usize) / 64] & (1u64 << ((idx as usize) % 64))) != 0
        };
        let count_bits = |mask: [u64; 3]| -> u32 {
            mask[0].count_ones() + mask[1].count_ones() + mask[2].count_ones()
        };

        let m_ak = parse_combo_169_ranges(&["AK".into()]).unwrap();
        assert_eq!(count_bits(m_ak), 2);
        assert!(bit_on(m_ak, distributions::parse_combo_169_label("AKs").unwrap()));
        assert!(bit_on(m_ak, distributions::parse_combo_169_label("AKo").unwrap()));

        let m_pairs = parse_combo_169_ranges(&["77+".into()]).unwrap();
        assert_eq!(count_bits(m_pairs), 8);
        assert!(bit_on(m_pairs, 0)); // AA
        assert!(bit_on(m_pairs, 7 * 13 + 7)); // 77

        let m_ats = parse_combo_169_ranges(&["ATs+, 77-JJ, A2s-A5s, T9s-65s".into()]).unwrap();
        assert!(bit_on(m_ats, 4)); // ATs = 0*13 + 4
        assert!(bit_on(m_ats, 1)); // AKs
        assert!(bit_on(m_ats, 12)); // A2s
        assert!(bit_on(m_ats, 5 * 13 + 6)); // 98s
        assert!(bit_on(m_ats, 8 * 13 + 9)); // 65s

        assert!(parse_combo_169_ranges(&["AAs".into()]).is_err());
        assert!(parse_combo_169_ranges(&["ZZ".into()]).is_err());
        assert!(parse_combo_169_ranges(&["A2s-K5o".into()]).is_err());

        // Strict deny_unknown_fields on all spec structs
        assert!(serde_json::from_str::<PlainBuilderSpec>(r#"{"typo_field":1}"#).is_err());
        assert!(
            serde_json::from_str::<ExpressionBuilderSpec>(r#"{"formula":"Value(VPIP)","x":1}"#)
                .is_err()
        );
        assert!(
            serde_json::from_str::<CustomStatStoredSpec>(r#"{"kind":"plain","extra":2}"#).is_err()
        );
        assert!(serde_json::from_str::<SizeRangeSpec>(r#"{"min_bp":100,"foo":true}"#).is_err());

        // MP2 -> HJ alias
        let mp2_def = build_plain_stat_from_spec(&PlainBuilderSpec {
            id: Some("MP2_TEST".into()),
            scope: Some("Preflop".into()),
            positions: vec!["MP2".into()],
            ..Default::default()
        })
        .unwrap();
        assert_eq!(mp2_def.opp, Pred::HeroPosIn(pos_bit(Position::Hj)));

        // Invalid size range (min_bp > max_bp) must fail
        assert!(build_plain_stat_from_spec(&PlainBuilderSpec {
            scope: Some("Flop".into()),
            size_ranges_bp: vec![SizeRangeSpec {
                min_bp: Some(8000),
                max_bp: Some(3000),
                basis: None,
            }],
            ..Default::default()
        })
        .is_err());

        // All newly exposed predicates compile cleanly
        let full_spec = PlainBuilderSpec {
            id: Some("FULL_PRED_SPEC".into()),
            scope: Some("Flop".into()),
            unopened: Some(true),
            open_first_in: Some(false),
            aggr_is_pfa: Some(true),
            hero_prev_on_street: Some("empty_or_check".into()),
            raise_nonallin_available: Some(true),
            has_hole_cards: Some(true),
            board_textures: vec!["paired".into(), "monotone".into()],
            board_textures_mode: Some("any".into()),
            exclude_board_textures: vec!["ace_high".into()],
            hand_classes: vec!["top_pair".into(), "flush_draw".into()],
            hand_classes_mode: Some("all".into()),
            exclude_hand_classes: vec!["monster".into()],
            combo_ranges: vec!["ATs+".into(), "77-JJ".into()],
            exclude_combo_ranges: vec!["AA".into()],
            action_kinds: vec!["bet".into()],
            size_ranges_bp: vec![
                SizeRangeSpec {
                    min_bp: Some(2000),
                    max_bp: Some(4000),
                    basis: Some("amount_to_pot".into()),
                },
                SizeRangeSpec {
                    min_bp: Some(8000),
                    max_bp: None,
                    basis: Some("amount_to_pot".into()),
                },
            ],
            ..Default::default()
        };
        let def = build_plain_stat_from_spec(&full_spec).unwrap();
        let opp_dbg = format!("{:?}", def.opp);
        assert!(opp_dbg.contains("Unopened"));
        assert!(opp_dbg.contains("OpenFirstIn"));
        assert!(opp_dbg.contains("AggrIsPfa"));
        assert!(opp_dbg.contains("HeroPrevOnStreet(EmptyOrCheck)"));
        assert!(opp_dbg.contains("NaiRaiseAvail"));
        assert!(opp_dbg.contains("HasHoleCards"));
        assert!(opp_dbg.contains("BoardTextureAny"));
        assert!(opp_dbg.contains("BoardTextureNone"));
        assert!(opp_dbg.contains("Combo169In"));
        assert!(opp_dbg.contains("HasFlushDraw"));
        assert!(format!("{:?}", def.act).contains("Or("));

        // Custom group preservation in two-pass and single-stat registry compilation
        let plain_json = serde_json::to_string(&CustomStatStoredSpec {
            kind: "plain".into(),
            plain: Some(PlainBuilderSpec {
                scope: Some("Preflop".into()),
                action_kinds: vec!["raise".into()],
                ..Default::default()
            }),
            expression: None,
        })
        .unwrap();
        let expr_json = serde_json::to_string(&CustomStatStoredSpec {
            kind: "expression".into(),
            plain: None,
            expression: Some(ExpressionBuilderSpec {
                id: None,
                formula: "Value(CS_GRP_BASE) * 2".into(),
            }),
        })
        .unwrap();
        let mut reg = StatRegistry::new();
        compile_custom_stats_two_pass_with_groups(
            &mut reg,
            &[
                ("CS_GRP_EXPR", "", &expr_json),
                ("CS_GRP_BASE", "Exploits", &plain_json),
            ],
        );
        assert_eq!(reg.get_plain("CS_GRP_BASE").unwrap().group, "Exploits");
        assert_eq!(reg.get_expression("CS_GRP_EXPR").unwrap().group, "Custom");
    }

    #[test]
    fn wave2_deep_nested_pred_and_arith_stacks_do_not_panic() {
        let bb = 10_000;
        let h1 = mk_hand(
            "deep_1",
            1_700_100_001,
            Room::PokerStars,
            GameFormat::Cash,
            bb,
            vec![
                seat(1, "Villain", 100 * bb, ""),
                seat(2, "HeroDeep", 100 * bb, "As Ks"),
            ],
            vec![
                RawEvent::simple(1, Street::Preflop, ActionKind::PostSb, 5_000),
                RawEvent::simple(2, Street::Preflop, ActionKind::PostBb, 10_000),
                raise_ev(1, Street::Preflop, 25_000),
                RawEvent::simple(2, Street::Preflop, ActionKind::Call, 15_000),
                RawEvent::simple(2, Street::Flop, ActionKind::Check, 0),
                RawEvent::simple(1, Street::Flop, ActionKind::Check, 0),
                RawEvent::simple(2, Street::Turn, ActionKind::Check, 0),
                RawEvent::simple(1, Street::Turn, ActionKind::Check, 0),
                RawEvent::simple(2, Street::River, ActionKind::Check, 0),
                RawEvent::simple(1, Street::River, ActionKind::Check, 0),
                RawEvent::simple(2, Street::Showdown, ActionKind::Collect, 50_000),
            ],
            "2d 7c 9h 4s Jd",
            0,
        );
        let h2 = mk_hand(
            "deep_2",
            1_700_100_002,
            Room::PokerStars,
            GameFormat::Cash,
            bb,
            vec![
                seat(1, "Villain", 100 * bb, ""),
                seat(2, "HeroDeep", 100 * bb, "Ah Qh"),
            ],
            vec![
                RawEvent::simple(1, Street::Preflop, ActionKind::PostSb, 5_000),
                RawEvent::simple(2, Street::Preflop, ActionKind::PostBb, 10_000),
                raise_ev(1, Street::Preflop, 25_000),
                RawEvent::simple(2, Street::Preflop, ActionKind::Fold, 0),
                RawEvent::simple(1, Street::Preflop, ActionKind::UncalledReturn, 15_000),
                RawEvent::simple(1, Street::Preflop, ActionKind::Collect, 20_000),
            ],
            "",
            0,
        );

        let dir = temp_db_dir("wave2_deep_stacks");
        let mut db = Database::open_or_create(&dir).unwrap();
        db.ingest_hands("deep.txt", vec![h1, h2], vec![]).unwrap();
        let hero_id = db
            .resolve_player_id(Room::PokerStars, "HeroDeep")
            .unwrap()
            .unwrap();

        // > 24 right-heavy ArithExpr nesting (`SmallF64Stack` spill) + > 32 Pred::Or nesting (`SmallBoolStack` spill).
        let mut expr = ArithExpr::Const(1.0);
        for _ in 0..35 {
            expr = ArithExpr::Add(Box::new(ArithExpr::Const(1.0)), Box::new(expr));
        }
        let mut opp = Pred::ArithCmp {
            lhs: expr,
            op: CmpOp::Ge,
            rhs: ArithExpr::Const(30.0),
        };
        for _ in 0..45 {
            opp = Pred::Or(vec![Pred::StreetIs(Street::Flop), opp]);
        }

        let mut reg = StatRegistry::new();
        reg.register_plain(PlainStatDef::freq(
            "DEEP_STACK_TEST",
            StatScope::Preflop,
            opp,
            Pred::ActionIs(ActionMask::ANY),
            "Deeply nested arith + bool predicate",
        ));

        let res = StatEngine::compute_cancellable(
            &db,
            &reg,
            &Subject::player(hero_id),
            &QueryFilter::default(),
            &["DEEP_STACK_TEST"],
            &|| false,
        )
        .unwrap();
        assert_eq!(res["DEEP_STACK_TEST"].opps, 2);
        assert_eq!(res["DEEP_STACK_TEST"].actions, 2);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn wave2_hand_scratch_reset_for_no_replay_has_no_stale_leak() {
        use crate::vm::{HandScratch, ReplayOpts};

        let bb = 10_000;
        // Hand 1: Villain limps, Hero raises preflop (PFA + opener) and bets flop -> Villain folds.
        let h1 = mk_hand(
            "noleak_1",
            1_700_200_001,
            Room::PokerStars,
            GameFormat::Cash,
            bb,
            vec![
                seat(1, "Villain", 100 * bb, ""),
                seat(2, "HeroNoLeak", 100 * bb, "Ad Kd"),
            ],
            vec![
                RawEvent::simple(1, Street::Preflop, ActionKind::PostSb, 5_000),
                RawEvent::simple(2, Street::Preflop, ActionKind::PostBb, 10_000),
                RawEvent::simple(1, Street::Preflop, ActionKind::Call, 5_000),
                raise_ev(2, Street::Preflop, 35_000),
                RawEvent::simple(1, Street::Preflop, ActionKind::Call, 25_000),
                RawEvent::simple(2, Street::Flop, ActionKind::Bet, 35_000),
                RawEvent::simple(1, Street::Flop, ActionKind::Fold, 0),
                RawEvent::simple(2, Street::Flop, ActionKind::UncalledReturn, 35_000),
                RawEvent::simple(2, Street::Flop, ActionKind::Collect, 70_000),
            ],
            "As 7d 2c",
            0,
        );
        // Hand 2: Villain raises preflop, Hero folds preflop (different stack, hits !need_replay path).
        let h2 = mk_hand(
            "noleak_2",
            1_700_200_002,
            Room::PokerStars,
            GameFormat::Cash,
            bb,
            vec![
                seat(1, "Villain", 50 * bb, ""),
                seat(2, "HeroNoLeak", 60 * bb, "7h 2s"),
            ],
            vec![
                RawEvent::simple(1, Street::Preflop, ActionKind::PostSb, 5_000),
                RawEvent::simple(2, Street::Preflop, ActionKind::PostBb, 10_000),
                raise_ev(1, Street::Preflop, 25_000),
                RawEvent::simple(2, Street::Preflop, ActionKind::Fold, 0),
                RawEvent::simple(1, Street::Preflop, ActionKind::UncalledReturn, 15_000),
                RawEvent::simple(1, Street::Preflop, ActionKind::Collect, 20_000),
            ],
            "",
            0,
        );

        let dir = temp_db_dir("wave2_no_replay_leak");
        let mut db = Database::open_or_create(&dir).unwrap();
        db.ingest_hands("noleak.txt", vec![h1, h2], vec![]).unwrap();
        let hero_id = db
            .resolve_player_id(Room::PokerStars, "HeroNoLeak")
            .unwrap()
            .unwrap();

        // Part A: Direct check on `HandScratch::reset_for_no_replay`.
        let seg = &db.segments()[0];
        let hands = seg.hands();
        let mut recs = seg
            .read_multi_player_hands_ephemeral(&[(hero_id, None, None)], 0, true, |_, _, _| true)
            .unwrap();
        recs.sort_by_key(|r| r.hand_local_idx);
        assert_eq!(recs.len(), 2);

        let hand1 = &hands[recs[0].hand_local_idx as usize];
        let rec1 = recs[0];
        let rec2 = recs[1];
        let ev1 = seg.read_hand_events(hand1).unwrap();

        let mut scratch = HandScratch::new();
        scratch.replay_with_opts(hand1, &rec1, &ev1, ReplayOpts::FULL);
        assert_ne!(scratch.pfa_seat, 0xFF);
        assert_ne!(scratch.opener_seat, 0xFF);
        assert!(scratch.pf_raises > 0);
        assert!(scratch.acted_pre);
        assert!(scratch.acted_flop);
        assert!(!scratch.decisions.is_empty());
        assert!(scratch.first_dec_own_stack > 0);
        assert!(scratch.starting_eff_stack > 0);

        scratch.reset_for_no_replay(&rec2);
        assert!(!scratch.acted_pre);
        assert!(!scratch.acted_flop);
        assert_eq!(scratch.pfa_seat, 0xFF);
        assert_eq!(scratch.opener_seat, 0xFF);
        assert_eq!(scratch.pf_raises, 0);
        assert_eq!(scratch.n_street_start, [0; 4]);
        assert_eq!(scratch.first_dec_own_stack, 0);
        assert_eq!(scratch.starting_eff_stack, 0);
        assert!(scratch.decisions.is_empty());

        // Part B: End-to-end StatEngine batch forcing Hand 1 replay + Hand 2 !need_replay.
        let reg = canonical_pack();
        let res = StatEngine::compute(
            &db,
            &reg,
            &Subject::player(hero_id),
            &QueryFilter::default(),
            &["CBET_FLOP", "HANDS", "VPIP", "WTSD", "WWSF"],
        )
        .unwrap();
        assert_eq!(res["HANDS"].opps, 2);
        assert_eq!(res["VPIP"].actions, 1);
        assert_eq!(res["VPIP"].opps, 2);
        assert_eq!(res["CBET_FLOP"].actions, 1);
        assert_eq!(res["CBET_FLOP"].opps, 1);
        assert_eq!(res["WTSD"].actions, 0);
        assert_eq!(res["WTSD"].opps, 1);
        assert_eq!(res["WWSF"].actions, 1);
        assert_eq!(res["WWSF"].opps, 1);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn wave2_hand_scope_per_stat_stack_filter_parity_across_engines() {
        let bb = 10_000;
        let h_deep = mk_hand(
            "pstack_100bb",
            1_700_300_001,
            Room::PokerStars,
            GameFormat::Cash,
            bb,
            vec![
                seat(1, "Villain", 100 * bb, ""),
                seat(2, "HeroStack", 100 * bb, "As Qh"),
            ],
            vec![
                RawEvent::simple(1, Street::Preflop, ActionKind::PostSb, 5_000),
                RawEvent::simple(2, Street::Preflop, ActionKind::PostBb, 10_000),
                raise_ev(1, Street::Preflop, 25_000),
                RawEvent::simple(2, Street::Preflop, ActionKind::Call, 15_000),
                RawEvent::simple(2, Street::Flop, ActionKind::Check, 0),
                RawEvent::simple(1, Street::Flop, ActionKind::Check, 0),
                RawEvent::simple(2, Street::Turn, ActionKind::Check, 0),
                RawEvent::simple(1, Street::Turn, ActionKind::Check, 0),
                RawEvent::simple(2, Street::River, ActionKind::Check, 0),
                RawEvent::simple(1, Street::River, ActionKind::Check, 0),
                RawEvent::simple(2, Street::Showdown, ActionKind::Collect, 50_000),
            ],
            "2s 7d 9c Jd 4h",
            0,
        );
        let h_short = mk_hand(
            "pstack_20bb",
            1_700_300_002,
            Room::PokerStars,
            GameFormat::Cash,
            bb,
            vec![
                seat(1, "Villain", 100 * bb, ""),
                seat(2, "HeroStack", 20 * bb, "Kc Qd"),
            ],
            vec![
                RawEvent::simple(1, Street::Preflop, ActionKind::PostSb, 5_000),
                RawEvent::simple(2, Street::Preflop, ActionKind::PostBb, 10_000),
                raise_ev(1, Street::Preflop, 25_000),
                RawEvent::simple(2, Street::Preflop, ActionKind::Call, 15_000),
                RawEvent::simple(2, Street::Flop, ActionKind::Check, 0),
                RawEvent::simple(1, Street::Flop, ActionKind::Check, 0),
                RawEvent::simple(2, Street::Turn, ActionKind::Check, 0),
                RawEvent::simple(1, Street::Turn, ActionKind::Check, 0),
                RawEvent::simple(2, Street::River, ActionKind::Check, 0),
                RawEvent::simple(1, Street::River, ActionKind::Check, 0),
                RawEvent::simple(1, Street::Showdown, ActionKind::Collect, 50_000),
            ],
            "2h 7c 9s Td 3s",
            0,
        );

        let dir = temp_db_dir("wave2_per_stat_hand_stack");
        let mut db = Database::open_or_create(&dir).unwrap();
        db.ingest_hands("pstack.txt", vec![h_deep, h_short], vec![])
            .unwrap();
        let hero_id = db
            .resolve_player_id(Room::PokerStars, "HeroStack")
            .unwrap()
            .unwrap();

        let mut stat_def = PlainStatDef::freq(
            "HAND_PER_STAT_STACK_50BB",
            StatScope::Hand,
            Pred::True,
            Pred::True,
            "Hand-scope per-stat >=50bb stack filter",
        );
        stat_def.filter = Some(QueryFilter {
            stack_filters: vec![StackFilter::between(
                StackBasis::StartingOwnStack,
                Some(50.0),
                None,
            )],
            ..Default::default()
        });

        let mut reg = StatRegistry::new();
        reg.register_plain(stat_def);

        let subj = Subject::player(hero_id);
        let qf = QueryFilter::default();

        let vm_res =
            StatEngine::compute_cancellable(&db, &reg, &subj, &qf, &["HAND_PER_STAT_STACK_50BB"], &|| false)
                .unwrap();
        assert_eq!(vm_res["HAND_PER_STAT_STACK_50BB"].actions, 1);
        assert_eq!(vm_res["HAND_PER_STAT_STACK_50BB"].opps, 1);

        let dd_res = query_stat_hands_cancellable(
            &db,
            &reg,
            &subj,
            &qf,
            "HAND_PER_STAT_STACK_50BB",
            HandSet::Action,
            None,
            &DrilldownFilter::none(),
            20,
            0,
            &|| false,
        )
        .unwrap();
        assert_eq!(dd_res.total_count, 1);
        assert_eq!(dd_res.hands.len(), 1);
        assert_eq!(dd_res.hands[0].timestamp_utc, 1_700_300_001);

        let dist_res = compute_cell_distribution_cancellable(
            &db,
            &reg,
            &subj,
            &qf,
            "HAND_PER_STAT_STACK_50BB",
            &CellDistributionRequest::default(),
            &|| false,
        )
        .unwrap();
        assert_eq!(dist_res.stat.actions, 1);
        assert_eq!(dist_res.stat.opps, 1);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn wave2_cancellation_propagates_across_all_engines_and_storage_error() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        assert!(matches!(
            StatsError::from(pd_storage::StorageError::Cancelled),
            StatsError::Cancelled
        ));

        let bb = 10_000;
        let hands: Vec<_> = (0..200)
            .map(|i| {
                mk_hand(
                    &format!("cancel_{i}"),
                    1_700_400_000 + i,
                    Room::PokerStars,
                    GameFormat::Cash,
                    bb,
                    vec![
                        seat(1, "Villain", 100 * bb, ""),
                        seat(2, "HeroCancel", 100 * bb, "As Kd"),
                    ],
                    vec![
                        RawEvent::simple(1, Street::Preflop, ActionKind::PostSb, 5_000),
                        RawEvent::simple(2, Street::Preflop, ActionKind::PostBb, 10_000),
                        raise_ev(1, Street::Preflop, 25_000),
                        RawEvent::simple(2, Street::Preflop, ActionKind::Call, 15_000),
                        RawEvent::simple(2, Street::Flop, ActionKind::Check, 0),
                        RawEvent::simple(1, Street::Flop, ActionKind::Bet, 25_000),
                        RawEvent::simple(2, Street::Flop, ActionKind::Call, 25_000),
                        RawEvent::simple(2, Street::Turn, ActionKind::Check, 0),
                        RawEvent::simple(1, Street::Turn, ActionKind::Check, 0),
                        RawEvent::simple(2, Street::River, ActionKind::Check, 0),
                        RawEvent::simple(1, Street::River, ActionKind::Check, 0),
                        RawEvent::simple(2, Street::Showdown, ActionKind::Collect, 100_000),
                    ],
                    "Ac 7d 2h Js 4c",
                    0,
                )
            })
            .collect();

        let dir = temp_db_dir("wave2_cancel_all");
        let mut db = Database::open_or_create(&dir).unwrap();
        db.ingest_hands("cancel.txt", hands, vec![]).unwrap();
        let hero_id = db
            .resolve_player_id(Room::PokerStars, "HeroCancel")
            .unwrap()
            .unwrap();

        let reg = canonical_pack();
        let subj = Subject::player(hero_id);
        let qf = QueryFilter::default();
        let dist_req = CellDistributionRequest::default();
        let pot_spec = PotReportSpec::default();

        // Pre-cancelled (&|| true) + mid-scan cancelled (trip after first poll).
        for mid_scan in [false, true] {
            let assert_cancelled = |name: &str, run: &dyn Fn(&(dyn Fn() -> bool + Sync)) -> bool| {
                if !mid_scan {
                    assert!(run(&|| true), "{name} should return Cancelled when pre-cancelled");
                } else {
                    let polls = AtomicUsize::new(0);
                    let cancel_mid = || polls.fetch_add(1, Ordering::Relaxed) >= 1;
                    assert!(
                        run(&cancel_mid),
                        "{name} should return Cancelled mid-scan (polls={})",
                        polls.load(Ordering::Relaxed)
                    );
                }
            };

            assert_cancelled("StatEngine::compute_cancellable", &|c| {
                matches!(
                    StatEngine::compute_cancellable(&db, &reg, &subj, &qf, &["VPIP", "CBET_FLOP"], &|| c()),
                    Err(StatsError::Cancelled)
                )
            });
            assert_cancelled("StatEngine::compute_per_player_cancellable", &|c| {
                matches!(
                    StatEngine::compute_per_player_cancellable(
                        &db,
                        &reg,
                        &qf,
                        &["VPIP", "CBET_FLOP"],
                        1,
                        None,
                        &|| c(),
                    ),
                    Err(StatsError::Cancelled)
                )
            });
            assert_cancelled("query_stat_hands_cancellable", &|c| {
                matches!(
                    query_stat_hands_cancellable(
                        &db,
                        &reg,
                        &subj,
                        &qf,
                        "CBET_FLOP",
                        HandSet::Opportunity,
                        None,
                        &DrilldownFilter::none(),
                        50,
                        0,
                        &|| c(),
                    ),
                    Err(StatsError::Cancelled)
                )
            });
            assert_cancelled("compute_cell_distribution_cancellable", &|c| {
                matches!(
                    compute_cell_distribution_cancellable(&db, &reg, &subj, &qf, "CBET_FLOP", &dist_req, &|| c()),
                    Err(StatsError::Cancelled)
                )
            });
            assert_cancelled("compute_pot_report_with_index_cancellable", &|c| {
                matches!(
                    compute_pot_report_with_index_cancellable(
                        &db,
                        &subj,
                        "HeroCancel",
                        &pot_spec,
                        None,
                        &|| c(),
                    ),
                    Err(StatsError::Cancelled)
                )
            });
            assert_cancelled("query_pot_report_hands_cancellable", &|c| {
                matches!(
                    query_pot_report_hands_cancellable(
                        &db,
                        &subj,
                        &pot_spec,
                        None,
                        PotHandsSort::WonDesc,
                        0,
                        50,
                        &|| c(),
                    ),
                    Err(StatsError::Cancelled)
                )
            });
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn wave2_pot_report_inline_mtt_stubs_parity() {
        let bb = 10_000;
        let mk_mtt_hand =
            |hid: &str, tid: &str, ts: i64, hero_stack: i64, hero_loses_all: bool| -> CanonicalHand {
                let mut bs = BoardSet::EMPTY;
                bs.set_board(
                    0,
                    &[
                        Card::parse("As").unwrap(),
                        Card::parse("Kd").unwrap(),
                        Card::parse("7c").unwrap(),
                        Card::parse("2h").unwrap(),
                        Card::parse("9s").unwrap(),
                    ],
                );
                let opp_stack = hero_stack * 2;
                let events = if hero_loses_all {
                    vec![
                        RawEvent::simple(1, Street::Preflop, ActionKind::PostSb, bb / 2),
                        RawEvent::simple(2, Street::Preflop, ActionKind::PostBb, bb),
                        RawEvent {
                            actor_seat: 1,
                            street: Street::Preflop,
                            action: ActionKind::Raise,
                            amount: hero_stack,
                            is_raise_to: true,
                            is_allin_marked: true,
                            board_idx: 0,
                            time_ms: 0,
                            synthesized: false,
                        },
                        RawEvent::simple(2, Street::Preflop, ActionKind::Call, hero_stack - bb),
                        RawEvent::simple(2, Street::Showdown, ActionKind::Collect, hero_stack * 2),
                    ]
                } else {
                    vec![
                        RawEvent::simple(1, Street::Preflop, ActionKind::PostSb, bb / 2),
                        RawEvent::simple(2, Street::Preflop, ActionKind::PostBb, bb),
                        RawEvent::simple(1, Street::Preflop, ActionKind::Call, bb / 2),
                        RawEvent::simple(2, Street::Preflop, ActionKind::Check, 0),
                        RawEvent::simple(2, Street::Flop, ActionKind::Check, 0),
                        RawEvent::simple(1, Street::Flop, ActionKind::Check, 0),
                        RawEvent::simple(2, Street::Turn, ActionKind::Check, 0),
                        RawEvent::simple(1, Street::Turn, ActionKind::Check, 0),
                        RawEvent::simple(2, Street::River, ActionKind::Check, 0),
                        RawEvent::simple(1, Street::River, ActionKind::Check, 0),
                        RawEvent::simple(1, Street::Showdown, ActionKind::Collect, bb * 2),
                    ]
                };
                let (hero_cards, opp_cards) = if hero_loses_all {
                    ("Qc Qd", "Ah Kh")
                } else {
                    ("Ah Kh", "Qc Qd")
                };
                let raw = RawParsedHand {
                    room: Room::PokerStars,
                    room_hand_id: hid.to_string(),
                    tournament_id: Some(tid.to_string()),
                    table_name: "MTT1".into(),
                    game_type: GameType::Nlh,
                    format: GameFormat::Mtt,
                    currency: Currency::Chips,
                    table_max: 2,
                    button_seat: 1,
                    timestamp_utc: ts,
                    sb_units: bb / 2,
                    bb_units: bb,
                    ante_units: 0,
                    straddle_units: 0,
                    buyin_cents: 10_900,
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
                        seat(1, "HeroMtt", hero_stack, hero_cards),
                        seat(2, "VillainMtt", opp_stack, opp_cards),
                    ],
                    events,
                    boards: bs,
                    raw_text: format!("MTT Hand #{hid}"),
                };
                let mut ch = canonicalize_and_verify(raw, 1, 1).expect("mtt hand must verify");
                enrich_hand(&mut ch);
                ch
            };

        let dir = temp_db_dir("wave2_pot_mtt_inline");
        let mut db = Database::open_or_create(&dir).unwrap();
        let hands = vec![
            // T100: initial entry -> bust -> re-entry
            mk_mtt_hand("mtt_1", "T100", 1_700_500_000, 100 * bb, false),
            mk_mtt_hand("mtt_2", "T100", 1_700_500_120, 20 * bb, true),
            mk_mtt_hand("mtt_3", "T100", 1_700_500_300, 100 * bb, false),
            // T200: single entry
            mk_mtt_hand("mtt_4", "T200", 1_700_501_000, 100 * bb, false),
        ];
        db.ingest_hands("mtt.txt", hands, vec![]).unwrap();
        let hero_id = db
            .resolve_player_id(Room::PokerStars, "HeroMtt")
            .unwrap()
            .unwrap();
        let subj = Subject::player(hero_id);

        // Spec 1: default spec -> uses `collect_mtt_inline` (`mtt_stubs`).
        let spec_inline = PotReportSpec::default();
        // Spec 2: explicit timestamp lower bound matching all hands -> forces `compute_mtt_entries_with_tombstones`.
        let mut spec_fallback = PotReportSpec::default();
        spec_fallback.filter.min_timestamp_utc = Some(1);

        let (r_inline, _) = compute_pot_report_with_index_cancellable(
            &db,
            &subj,
            "HeroMtt",
            &spec_inline,
            None,
            &|| false,
        )
        .unwrap();
        let (r_fallback, _) = compute_pot_report_with_index_cancellable(
            &db,
            &subj,
            "HeroMtt",
            &spec_fallback,
            None,
            &|| false,
        )
        .unwrap();

        assert_eq!(r_inline.matched_hands, 4);
        assert_eq!(r_inline.matched_hands, r_fallback.matched_hands);
        assert!((r_inline.summary.net_bb - r_fallback.summary.net_bb).abs() < 1e-9);
        assert!((r_inline.summary.ev_bb - r_fallback.summary.ev_bb).abs() < 1e-9);

        let m_in = r_inline.mtt_entries.expect("inline mtt_entries must be Some");
        let m_fb = r_fallback
            .mtt_entries
            .expect("fallback mtt_entries must be Some");
        assert_eq!(m_in.unique_tournaments, 2);
        assert_eq!(m_in.total_reentries, 1);
        assert_eq!(m_in.total_entries, 3);
        assert_eq!(m_in.unique_tournaments, m_fb.unique_tournaments);
        assert_eq!(m_in.tournaments_with_reentry, m_fb.tournaments_with_reentry);
        assert_eq!(m_in.total_reentries, m_fb.total_reentries);
        assert_eq!(m_in.total_entries, m_fb.total_entries);
        assert_eq!(m_in.initial_entries.n, m_fb.initial_entries.n);
        assert_eq!(m_in.reentries.n, m_fb.reentries.n);
        assert_eq!(m_in.all_entries.n, m_fb.all_entries.n);
        assert_eq!(m_in.all_entries.hands, m_fb.all_entries.hands);
        assert_eq!(m_in.all_entries.bb_per_100, m_fb.all_entries.bb_per_100);
        assert_eq!(m_in.all_entries.ev_bb_per_100, m_fb.all_entries.ev_bb_per_100);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_v5043_meta_observer_enter_and_after_hero_fold_solo_vs_batched() {
        let bb = 10_000;
        let base_events = vec![
            RawEvent::simple(5, Street::Preflop, ActionKind::PostSb, 5_000),
            RawEvent::simple(6, Street::Preflop, ActionKind::PostBb, 10_000),
            raise_ev(1, Street::Preflop, 25_000), // UTG opens
            RawEvent::simple(2, Street::Preflop, ActionKind::Fold, 0), // HJ (Hero) folds
            raise_ev(3, Street::Preflop, 80_000), // CO 3-bets -> PotType is ThreeBet (not Srp)
            RawEvent::simple(4, Street::Preflop, ActionKind::Fold, 0),
            RawEvent::simple(5, Street::Preflop, ActionKind::Fold, 0),
            RawEvent::simple(6, Street::Preflop, ActionKind::Fold, 0),
            RawEvent::simple(1, Street::Preflop, ActionKind::Call, 55_000),
            RawEvent::simple(1, Street::Flop, ActionKind::Check, 0),
            RawEvent::simple(3, Street::Flop, ActionKind::Bet, 60_000),
            RawEvent::simple(1, Street::Flop, ActionKind::Fold, 0),
            RawEvent::simple(3, Street::Flop, ActionKind::UncalledReturn, 60_000),
            RawEvent::simple(3, Street::Flop, ActionKind::Collect, 175_000),
        ];

        // Same hand plus Street::Meta observer events interspersed before blinds & between streets
        let mut with_meta_events = vec![RawEvent::simple(1, Street::Meta, ActionKind::ObserverEnter, 0)];
        with_meta_events.extend(base_events.clone());
        with_meta_events.insert(5, RawEvent::simple(3, Street::Meta, ActionKind::ObserverSitDown, 0));

        // 2nd hand where UTG (Seat 1) opens, calls flop cbet, Hero HJ calls, reaches flop cbet
        let cbet_events = vec![
            RawEvent::simple(5, Street::Preflop, ActionKind::PostSb, 5_000),
            RawEvent::simple(6, Street::Preflop, ActionKind::PostBb, 10_000),
            RawEvent::simple(1, Street::Preflop, ActionKind::Fold, 0),
            raise_ev(2, Street::Preflop, 25_000), // HJ opens
            RawEvent::simple(3, Street::Preflop, ActionKind::Fold, 0),
            RawEvent::simple(4, Street::Preflop, ActionKind::Fold, 0),
            RawEvent::simple(5, Street::Preflop, ActionKind::Fold, 0),
            RawEvent::simple(6, Street::Preflop, ActionKind::Call, 15_000),
            RawEvent::simple(6, Street::Flop, ActionKind::Check, 0),
            RawEvent::simple(2, Street::Flop, ActionKind::Bet, 30_000),
            RawEvent::simple(6, Street::Flop, ActionKind::Fold, 0),
            RawEvent::simple(2, Street::Flop, ActionKind::UncalledReturn, 30_000),
            RawEvent::simple(2, Street::Flop, ActionKind::Collect, 55_000),
        ];
        let mut cbet_meta_events = vec![RawEvent::simple(2, Street::Meta, ActionKind::ObserverEnter, 0)];
        cbet_meta_events.extend(cbet_events.clone());

        let mk_seats = || {
            vec![
                seat(1, "UtgP", 100 * bb, ""),
                seat(2, "HeroHj", 100 * bb, "As Ks"),
                seat(3, "CoP", 100 * bb, ""),
                seat(4, "BtnP", 100 * bb, ""),
                seat(5, "SbP", 100 * bb, ""),
                seat(6, "BbP", 100 * bb, ""),
            ]
        };

        let dir1 = temp_db_dir("v5043_no_meta");
        let dir2 = temp_db_dir("v5043_with_meta");
        let mut db1 = Database::open_or_create(&dir1).unwrap();
        let mut db2 = Database::open_or_create(&dir2).unwrap();
        db1.ingest_hands(
            "a.txt",
            vec![
                mk_hand("h1", 1_700_300_001, Room::ClubGG, GameFormat::Cash, bb, mk_seats(), base_events, "Ac 7d 2c", 0),
                mk_hand("h2", 1_700_300_002, Room::ClubGG, GameFormat::Cash, bb, mk_seats(), cbet_events, "Qs 4d 8c", 0),
            ],
            vec![],
        ).unwrap();
        db2.ingest_hands(
            "b.txt",
            vec![
                mk_hand("h1", 1_700_300_001, Room::ClubGG, GameFormat::Cash, bb, mk_seats(), with_meta_events, "Ac 7d 2c", 0),
                mk_hand("h2", 1_700_300_002, Room::ClubGG, GameFormat::Cash, bb, mk_seats(), cbet_meta_events, "Qs 4d 8c", 0),
            ],
            vec![],
        ).unwrap();

        let h1_id = db1.resolve_player_id(Room::ClubGG, "HeroHj").unwrap().unwrap();
        let h2_id = db2.resolve_player_id(Room::ClubGG, "HeroHj").unwrap().unwrap();

        let mut reg = default_registry();
        reg.register_plain(PlainStatDef::freq(
            "PF_SRP_CHECK",
            StatScope::Preflop,
            Pred::PotTypeIs(PotType::Srp),
            Pred::ActionIs(ActionMask::RAISE),
            "Preflop SRP Check",
        ));

        let r1 = StatEngine::compute_cancellable(&db1, &reg, &Subject::player(h1_id), &QueryFilter::default(), &["VPIP", "CBET_FLOP"], &|| false).unwrap();
        let r2 = StatEngine::compute_cancellable(&db2, &reg, &Subject::player(h2_id), &QueryFilter::default(), &["VPIP", "CBET_FLOP"], &|| false).unwrap();
        assert_eq!(r1["VPIP"].opps, r2["VPIP"].opps);
        assert_eq!(r1["VPIP"].actions, r2["VPIP"].actions);
        assert_eq!(r1["CBET_FLOP"].opps, r2["CBET_FLOP"].opps);
        assert_eq!(r1["CBET_FLOP"].actions, r2["CBET_FLOP"].actions);
        assert_eq!(r1["CBET_FLOP"].actions, 1);

        // Solo vs batched with Hand-scope WWSF: h1 is ThreeBet pot after Hero folded, so h1 must NOT count as SRP opp in EITHER run
        let solo = StatEngine::compute_cancellable(&db1, &reg, &Subject::player(h1_id), &QueryFilter::default(), &["PF_SRP_CHECK"], &|| false).unwrap();
        let batched = StatEngine::compute_cancellable(&db1, &reg, &Subject::player(h1_id), &QueryFilter::default(), &["PF_SRP_CHECK", "WWSF"], &|| false).unwrap();
        assert_eq!(solo["PF_SRP_CHECK"].opps, 1);
        assert_eq!(batched["PF_SRP_CHECK"].opps, 1);
        assert_eq!(solo["PF_SRP_CHECK"].actions, batched["PF_SRP_CHECK"].actions);

        let _ = std::fs::remove_dir_all(&dir1);
        let _ = std::fs::remove_dir_all(&dir2);
    }

    #[cfg(windows)]
    fn bench_proc_mem_mb() -> (f64, f64) {
        #[repr(C)]
        #[derive(Default)]
        #[allow(non_snake_case)]
        struct ProcessMemoryCounters {
            cb: u32,
            PageFaultCount: u32,
            PeakWorkingSetSize: usize,
            WorkingSetSize: usize,
            QuotaPeakPagedPoolUsage: usize,
            QuotaPagedPoolUsage: usize,
            QuotaPeakNonPagedPoolUsage: usize,
            QuotaNonPagedPoolUsage: usize,
            PagefileUsage: usize,
            PeakPagefileUsage: usize,
        }
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn GetCurrentProcess() -> isize;
            fn K32GetProcessMemoryInfo(
                process: isize,
                ppsmem_counters: *mut ProcessMemoryCounters,
                cb: u32,
            ) -> i32;
        }
        let mut pmc = ProcessMemoryCounters {
            cb: std::mem::size_of::<ProcessMemoryCounters>() as u32,
            ..Default::default()
        };
        let ok = unsafe { K32GetProcessMemoryInfo(GetCurrentProcess(), &mut pmc, pmc.cb) };
        if ok != 0 {
            (
                pmc.WorkingSetSize as f64 / (1024.0 * 1024.0),
                pmc.PagefileUsage as f64 / (1024.0 * 1024.0),
            )
        } else {
            (0.0, 0.0)
        }
    }

    #[cfg(not(windows))]
    fn bench_proc_mem_mb() -> (f64, f64) {
        (0.0, 0.0)
    }

    #[test]
    fn matrix_13x13_splits_action_miss_and_opp_ev_honestly() {
        let dir = temp_db_dir("matrix_action_miss_ev");
        let _cleanup = std::fs::remove_dir_all(&dir);
        let mut db = Database::open_or_create(&dir).unwrap();
        let bb = 100 * UNIT_SCALE;

        // K2o Hand 1 (matched Action on CBET_FLOP): Hero cbets 100 chips and folds to check-raise -> node EV = -1.00 bb
        let h1 = mk_hand(
            "k2o_act1",
            1_700_005_001,
            Room::PokerStars,
            GameFormat::Cash,
            bb,
            vec![
                seat(1, "Hero", 10_000 * UNIT_SCALE, "Ks 2d"),
                seat(2, "SbV", 10_000 * UNIT_SCALE, ""),
                seat(3, "BbV", 10_000 * UNIT_SCALE, ""),
            ],
            vec![
                RawEvent::simple(2, Street::Preflop, ActionKind::PostSb, 50 * UNIT_SCALE),
                RawEvent::simple(3, Street::Preflop, ActionKind::PostBb, 100 * UNIT_SCALE),
                raise_ev(1, Street::Preflop, 250 * UNIT_SCALE),
                RawEvent::simple(2, Street::Preflop, ActionKind::Fold, 0),
                RawEvent::simple(3, Street::Preflop, ActionKind::Call, 150 * UNIT_SCALE),
                RawEvent::simple(3, Street::Flop, ActionKind::Check, 0),
                RawEvent::simple(1, Street::Flop, ActionKind::Bet, 100 * UNIT_SCALE),
                raise_ev(3, Street::Flop, 400 * UNIT_SCALE),
                RawEvent::simple(1, Street::Flop, ActionKind::Fold, 0),
                RawEvent::simple(3, Street::Flop, ActionKind::UncalledReturn, 300 * UNIT_SCALE),
                RawEvent::simple(3, Street::Flop, ActionKind::Collect, 750 * UNIT_SCALE),
            ],
            "Ah 9c 4s",
            0,
        );

        // K2o Hand 2 (matched Action on CBET_FLOP): Hero cbets 200 chips and folds to check-raise -> node EV = -2.00 bb
        let h2 = mk_hand(
            "k2o_act2",
            1_700_005_002,
            Room::PokerStars,
            GameFormat::Cash,
            bb,
            vec![
                seat(1, "Hero", 10_000 * UNIT_SCALE, "Kh 2c"),
                seat(2, "SbV", 10_000 * UNIT_SCALE, ""),
                seat(3, "BbV", 10_000 * UNIT_SCALE, ""),
            ],
            vec![
                RawEvent::simple(2, Street::Preflop, ActionKind::PostSb, 50 * UNIT_SCALE),
                RawEvent::simple(3, Street::Preflop, ActionKind::PostBb, 100 * UNIT_SCALE),
                raise_ev(1, Street::Preflop, 250 * UNIT_SCALE),
                RawEvent::simple(2, Street::Preflop, ActionKind::Fold, 0),
                RawEvent::simple(3, Street::Preflop, ActionKind::Call, 150 * UNIT_SCALE),
                RawEvent::simple(3, Street::Flop, ActionKind::Check, 0),
                RawEvent::simple(1, Street::Flop, ActionKind::Bet, 200 * UNIT_SCALE),
                raise_ev(3, Street::Flop, 600 * UNIT_SCALE),
                RawEvent::simple(1, Street::Flop, ActionKind::Fold, 0),
                RawEvent::simple(3, Street::Flop, ActionKind::UncalledReturn, 400 * UNIT_SCALE),
                RawEvent::simple(3, Street::Flop, ActionKind::Collect, 950 * UNIT_SCALE),
            ],
            "Qs 8d 3c",
            0,
        );

        // K2o Hand 3 (Miss on CBET_FLOP): Hero checks flop, wins 550 pot at showdown after investing 250 -> node EV = +5.50 bb
        let h3 = mk_hand(
            "k2o_miss1",
            1_700_005_003,
            Room::PokerStars,
            GameFormat::Cash,
            bb,
            vec![
                seat(1, "Hero", 10_000 * UNIT_SCALE, "Kd 2s"),
                seat(2, "SbV", 10_000 * UNIT_SCALE, ""),
                seat(3, "BbV", 10_000 * UNIT_SCALE, "Jc 7s"),
            ],
            vec![
                RawEvent::simple(2, Street::Preflop, ActionKind::PostSb, 50 * UNIT_SCALE),
                RawEvent::simple(3, Street::Preflop, ActionKind::PostBb, 100 * UNIT_SCALE),
                raise_ev(1, Street::Preflop, 250 * UNIT_SCALE),
                RawEvent::simple(2, Street::Preflop, ActionKind::Fold, 0),
                RawEvent::simple(3, Street::Preflop, ActionKind::Call, 150 * UNIT_SCALE),
                RawEvent::simple(3, Street::Flop, ActionKind::Check, 0),
                RawEvent::simple(1, Street::Flop, ActionKind::Check, 0),
                RawEvent::simple(3, Street::Turn, ActionKind::Check, 0),
                RawEvent::simple(1, Street::Turn, ActionKind::Check, 0),
                RawEvent::simple(3, Street::River, ActionKind::Check, 0),
                RawEvent::simple(1, Street::River, ActionKind::Check, 0),
                RawEvent::simple(1, Street::Showdown, ActionKind::Collect, 550 * UNIT_SCALE),
            ],
            "Ks Td 6h 4c 2h",
            0,
        );

        db.ingest_hands("k2o_ev.txt", vec![h1, h2, h3], vec![])
            .unwrap();
        let hero_id = db
            .resolve_player_id(Room::PokerStars, "Hero")
            .unwrap()
            .unwrap();
        let reg = canonical_pack();
        let dist = compute_cell_distribution(
            &db,
            &reg,
            &Subject::player(hero_id),
            &QueryFilter::new(),
            "CBET_FLOP",
            &CellDistributionRequest::default(),
        )
        .unwrap();

        let idx_k2o = parse_combo_169_label("K2o").unwrap();
        let k2o = dist.matrix.cell(idx_k2o);
        assert_eq!(k2o.opps, 3);
        assert_eq!(k2o.actions, 2);
        let action_mean = k2o.action_ev_bb_sum / (k2o.actions as f64);
        let miss_mean = (k2o.ev_bb_sum - k2o.action_ev_bb_sum) / ((k2o.opps - k2o.actions) as f64);
        let opp_mean = k2o.ev_bb_sum / (k2o.opps as f64);
        assert!((action_mean - (-1.5)).abs() < 1e-6, "action_mean={action_mean}");
        assert!((miss_mean - 5.5).abs() < 1e-6, "miss_mean={miss_mean}");
        assert!((opp_mean - (2.5 / 3.0)).abs() < 1e-6, "opp_mean={opp_mean}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn custom_stat_spec_combines_primary_and_extra_sizing_ranges_with_or() {
        let dir = temp_db_dir("custom_or_sizing");
        let _ = std::fs::remove_dir_all(&dir);
        let mut db = Database::open_or_create(&dir).unwrap();
        let bb = 100 * UNIT_SCALE;

        // Pot on flop = 550 * UNIT_SCALE (SB 50 + Hero BTN 250 + BB 250)
        // h1: bet 220 -> 40.0% pot (matches 33-50% primary)
        let h1 = mk_hand(
            "or_40pct",
            1_700_006_001,
            Room::GGPoker,
            GameFormat::Cash,
            bb,
            vec![
                seat(1, "Hero", 10_000 * UNIT_SCALE, "As Ks"),
                seat(2, "SbV", 10_000 * UNIT_SCALE, ""),
                seat(3, "BbV", 10_000 * UNIT_SCALE, ""),
            ],
            vec![
                RawEvent::simple(2, Street::Preflop, ActionKind::PostSb, 50 * UNIT_SCALE),
                RawEvent::simple(3, Street::Preflop, ActionKind::PostBb, 100 * UNIT_SCALE),
                raise_ev(1, Street::Preflop, 250 * UNIT_SCALE),
                RawEvent::simple(2, Street::Preflop, ActionKind::Fold, 0),
                RawEvent::simple(3, Street::Preflop, ActionKind::Call, 150 * UNIT_SCALE),
                RawEvent::simple(3, Street::Flop, ActionKind::Check, 0),
                RawEvent::simple(1, Street::Flop, ActionKind::Bet, 220 * UNIT_SCALE),
                RawEvent::simple(3, Street::Flop, ActionKind::Fold, 0),
                RawEvent::simple(1, Street::Flop, ActionKind::UncalledReturn, 220 * UNIT_SCALE),
                RawEvent::simple(1, Street::Flop, ActionKind::Collect, 550 * UNIT_SCALE),
            ],
            "Ah 7c 2s",
            0,
        );
        // h2: bet 330 -> 60.0% pot (in the gap between 33-50% and 75-120% -> should MISS)
        let h2 = mk_hand(
            "or_60pct",
            1_700_006_002,
            Room::GGPoker,
            GameFormat::Cash,
            bb,
            vec![
                seat(1, "Hero", 10_000 * UNIT_SCALE, "Qs Qd"),
                seat(2, "SbV", 10_000 * UNIT_SCALE, ""),
                seat(3, "BbV", 10_000 * UNIT_SCALE, ""),
            ],
            vec![
                RawEvent::simple(2, Street::Preflop, ActionKind::PostSb, 50 * UNIT_SCALE),
                RawEvent::simple(3, Street::Preflop, ActionKind::PostBb, 100 * UNIT_SCALE),
                raise_ev(1, Street::Preflop, 250 * UNIT_SCALE),
                RawEvent::simple(2, Street::Preflop, ActionKind::Fold, 0),
                RawEvent::simple(3, Street::Preflop, ActionKind::Call, 150 * UNIT_SCALE),
                RawEvent::simple(3, Street::Flop, ActionKind::Check, 0),
                RawEvent::simple(1, Street::Flop, ActionKind::Bet, 330 * UNIT_SCALE),
                RawEvent::simple(3, Street::Flop, ActionKind::Fold, 0),
                RawEvent::simple(1, Street::Flop, ActionKind::UncalledReturn, 330 * UNIT_SCALE),
                RawEvent::simple(1, Street::Flop, ActionKind::Collect, 550 * UNIT_SCALE),
            ],
            "Kh 8c 3s",
            0,
        );
        // h3: bet 550 -> 100.0% pot (matches 75-120% secondary OR range)
        let h3 = mk_hand(
            "or_100pct",
            1_700_006_003,
            Room::GGPoker,
            GameFormat::Cash,
            bb,
            vec![
                seat(1, "Hero", 10_000 * UNIT_SCALE, "Ac Kd"),
                seat(2, "SbV", 10_000 * UNIT_SCALE, ""),
                seat(3, "BbV", 10_000 * UNIT_SCALE, ""),
            ],
            vec![
                RawEvent::simple(2, Street::Preflop, ActionKind::PostSb, 50 * UNIT_SCALE),
                RawEvent::simple(3, Street::Preflop, ActionKind::PostBb, 100 * UNIT_SCALE),
                raise_ev(1, Street::Preflop, 250 * UNIT_SCALE),
                RawEvent::simple(2, Street::Preflop, ActionKind::Fold, 0),
                RawEvent::simple(3, Street::Preflop, ActionKind::Call, 150 * UNIT_SCALE),
                RawEvent::simple(3, Street::Flop, ActionKind::Check, 0),
                RawEvent::simple(1, Street::Flop, ActionKind::Bet, 550 * UNIT_SCALE),
                RawEvent::simple(3, Street::Flop, ActionKind::Fold, 0),
                RawEvent::simple(1, Street::Flop, ActionKind::UncalledReturn, 550 * UNIT_SCALE),
                RawEvent::simple(1, Street::Flop, ActionKind::Collect, 550 * UNIT_SCALE),
            ],
            "Ad 9h 4s",
            0,
        );

        db.ingest_hands("or_size.txt", vec![h1, h2, h3], vec![]).unwrap();
        let hero_id = db.resolve_player_id(Room::GGPoker, "Hero").unwrap().unwrap();

        let mut pspec = PlainBuilderSpec::default();
        pspec.id = Some("FLOP_OR_SIZE".to_string());
        pspec.scope = Some("flop".to_string());
        pspec.action_kinds = vec!["bet".to_string()];
        pspec.sizing_basis = Some("amount_to_pot".to_string());
        pspec.min_size_bp = Some(3300);
        pspec.max_size_bp = Some(5000);
        pspec.size_ranges_bp = vec![SizeRangeSpec {
            min_bp: Some(7500),
            max_bp: Some(12000),
            basis: None,
        }];
        let def = build_plain_stat_from_spec(&pspec).unwrap();
        let mut reg = StatRegistry::new();
        reg.register_plain(def);
        let res = StatEngine::compute(
            &db,
            &reg,
            &Subject::player(hero_id),
            &QueryFilter::new(),
            &["FLOP_OR_SIZE"],
        )
        .unwrap();
        let sr = &res["FLOP_OR_SIZE"];
        assert_eq!(sr.opps, 3);
        assert_eq!(sr.actions, 2, "must match both 40% (primary) and 100% (extra OR), excluding 60%");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    #[ignore = "external large .pddb player benchmark (set PD_BENCH_DB_PATH and PD_BENCH_PLAYER)"]
    fn bench_external_db_player_wave2() {
        let Ok(raw_path) = std::env::var("PD_BENCH_DB_PATH") else {
            eprintln!("SKIP: PD_BENCH_DB_PATH not set");
            return;
        };
        let Ok(player_name) = std::env::var("PD_BENCH_PLAYER") else {
            eprintln!("SKIP: PD_BENCH_PLAYER not set");
            return;
        };
        let path = std::path::Path::new(&raw_path);
        if !path.is_dir() {
            eprintln!("SKIP: {} not found", path.display());
            return;
        }
        let (ws0, priv0) = bench_proc_mem_mb();
        let t_open = Instant::now();
        let db = Database::open_read_only(path).unwrap();
        let open_ms = t_open.elapsed().as_secs_f64() * 1000.0;
        let (ws_open, priv_open) = bench_proc_mem_mb();

        let candidates = db
            .list_players(None, Some(player_name.as_str()), 50, 0)
            .unwrap();
        let exact: Vec<_> = candidates
            .into_iter()
            .filter(|p| p.name.eq_ignore_ascii_case(player_name.as_str()))
            .collect();
        assert!(
            !exact.is_empty(),
            "{player_name} not found in {}",
            path.display()
        );
        let total_indexed_hands: u64 = exact.iter().map(|p| db.player_hand_count(p.player_id)).sum();
        let member_desc: Vec<String> = exact
            .iter()
            .map(|p| {
                format!(
                    "room={} id={} name={} hands={}",
                    p.room_id,
                    p.player_id,
                    p.name,
                    db.player_hand_count(p.player_id)
                )
            })
            .collect();
        let subject = if exact.len() == 1 {
            Subject::player(exact[0].player_id)
        } else {
            Subject::alias(
                player_name.as_str(),
                exact
                    .iter()
                    .map(|p| AliasMember::unbounded(p.player_id))
                    .collect(),
            )
        };

        let summarize = |times_ms: &[f64]| -> (f64, f64, f64) {
            let mean = times_ms.iter().sum::<f64>() / times_ms.len() as f64;
            let min = times_ms.iter().copied().fold(f64::INFINITY, f64::min);
            let max = times_ms.iter().copied().fold(f64::NEG_INFINITY, f64::max);
            (mean, min, max)
        };

        let reg = canonical_pack();
        let qf = QueryFilter::default();
        let core5 = ["HANDS", "VPIP", "PFR", "BB_PER_100", "EV_BB_PER_100"];
        let canon_ids: Vec<&str> = reg.all_ids();

        let mut core_ms = Vec::with_capacity(3);
        let mut core_hands = 0u64;
        for _ in 0..3 {
            let t = Instant::now();
            let res = StatEngine::compute_cancellable(&db, &reg, &subject, &qf, &core5, &|| false)
                .unwrap();
            core_ms.push(t.elapsed().as_secs_f64() * 1000.0);
            core_hands = res["HANDS"].opps;
        }
        let (ws_core, priv_core) = bench_proc_mem_mb();

        let mut canon_ms = Vec::with_capacity(3);
        let mut canon_hands = 0u64;
        for _ in 0..3 {
            let t = Instant::now();
            let res =
                StatEngine::compute_cancellable(&db, &reg, &subject, &qf, &canon_ids, &|| false)
                    .unwrap();
            canon_ms.push(t.elapsed().as_secs_f64() * 1000.0);
            canon_hands = res["HANDS"].opps;
        }
        let (ws_canon, priv_canon) = bench_proc_mem_mb();

        let pot_spec = PotReportSpec::default();
        let mut pot_ms = Vec::with_capacity(3);
        let mut pot_matched = 0u64;
        for _ in 0..3 {
            let t = Instant::now();
            let (pot_res, _) = compute_pot_report_with_index_cancellable(
                &db,
                &subject,
                player_name.as_str(),
                &pot_spec,
                None,
                &|| false,
            )
            .unwrap();
            pot_ms.push(t.elapsed().as_secs_f64() * 1000.0);
            pot_matched = pot_res.matched_hands;
        }
        let (ws_pot, priv_pot) = bench_proc_mem_mb();

        let t_cancel = Instant::now();
        let cancel_res = StatEngine::compute_cancellable(&db, &reg, &subject, &qf, &canon_ids, &|| {
            t_cancel.elapsed() >= std::time::Duration::from_millis(100)
        });
        let cancel_ms = t_cancel.elapsed().as_secs_f64() * 1000.0;
        let cancel_status = match cancel_res {
            Err(StatsError::Cancelled) => "Cancelled".to_string(),
            Ok(_) => "CompletedUnder100ms".to_string(),
            Err(e) => panic!("unexpected cancel error: {e}"),
        };
        let (ws_end, priv_end) = bench_proc_mem_mb();

        let (c_mean, c_min, c_max) = summarize(&core_ms);
        let (k_mean, k_min, k_max) = summarize(&canon_ms);
        let (p_mean, p_min, p_max) = summarize(&pot_ms);
        eprintln!(
            "[External DB Wave2 Bench] members=[{}] indexed_hands={total_indexed_hands} | open={open_ms:.1} ms | \
            core5(n=3, hands={core_hands}): mean={c_mean:.1} ms ({c_min:.1}..{c_max:.1}) | \
            canon({} stats, n=3, hands={canon_hands}): mean={k_mean:.1} ms ({k_min:.1}..{k_max:.1}) | \
            pot_report(n=3, matched={pot_matched}): mean={p_mean:.1} ms ({p_min:.1}..{p_max:.1}) | \
            cancel_100ms={cancel_status} ({cancel_ms:.1} ms) | \
            WS(MB): {ws0:.1}->{ws_open:.1}->{ws_core:.1}->{ws_canon:.1}->{ws_pot:.1}->{ws_end:.1} | \
            Priv(MB): {priv0:.1}->{priv_open:.1}->{priv_core:.1}->{priv_canon:.1}->{priv_pot:.1}->{priv_end:.1}",
            member_desc.join("; "),
            canon_ids.len(),
        );
    }

    #[test]
    fn custom_spec_missing_scope_infers_preflop_and_rejects_ambiguous() {
        let mut rfi_btn_no_scope: PlainBuilderSpec = serde_json::from_str(
            r#"{"id":"NO_SCOPE_RFI_BTN","positions":["BTN"],"unopened":true,"raise_available":true,"action_kinds":["raise"]}"#,
        )
        .unwrap();
        let def = build_plain_stat_from_spec(&rfi_btn_no_scope).unwrap();
        assert_eq!(def.scope, StatScope::Preflop);

        let ambiguous: PlainBuilderSpec = serde_json::from_str(
            r#"{"positions":["BTN"],"action_kinds":["raise"]}"#,
        )
        .unwrap();
        let err = build_plain_stat_from_spec(&ambiguous).unwrap_err();
        assert!(
            err.to_string().contains("scope"),
            "expected error mentioning missing scope, got: {err}"
        );

        let postflop_no_scope: PlainBuilderSpec = serde_json::from_str(
            r#"{"board_textures":["rainbow"],"action_kinds":["bet"]}"#,
        )
        .unwrap();
        let post_def = build_plain_stat_from_spec(&postflop_no_scope).unwrap();
        assert_eq!(post_def.scope, StatScope::Flop);

        let dir = temp_db_dir("pd_stats_rfi_no_scope");
        let _ = std::fs::remove_dir_all(&dir);
        let mut db = Database::open_or_create(&dir).unwrap();
        let bb = 10_000;
        let h_rfi = mk_hand(
            "rfi_ns_1",
            1_700_009_001,
            Room::PokerStars,
            GameFormat::Cash,
            bb,
            vec![
                seat(1, "HeroBTN", 100 * bb, "As Ks"),
                seat(2, "VillainSB", 100 * bb, ""),
                seat(3, "VillainBB", 100 * bb, ""),
            ],
            vec![
                RawEvent::simple(2, Street::Preflop, ActionKind::PostSb, 5_000),
                RawEvent::simple(3, Street::Preflop, ActionKind::PostBb, 10_000),
                raise_ev(1, Street::Preflop, 25_000),
                RawEvent::simple(2, Street::Preflop, ActionKind::Fold, 0),
                RawEvent::simple(3, Street::Preflop, ActionKind::Fold, 0),
                RawEvent::simple(1, Street::Preflop, ActionKind::UncalledReturn, 15_000),
                RawEvent::simple(1, Street::Preflop, ActionKind::Collect, 25_000),
            ],
            "",
            0,
        );
        let h_vs_open = mk_hand(
            "rfi_ns_2",
            1_700_009_002,
            Room::PokerStars,
            GameFormat::Cash,
            bb,
            vec![
                seat(1, "HeroBTN", 100 * bb, "Qs Qd"),
                seat(2, "VillainSB", 100 * bb, ""),
                seat(3, "VillainBB", 100 * bb, ""),
                seat(4, "OpenerCO", 100 * bb, ""),
            ],
            vec![
                RawEvent::simple(2, Street::Preflop, ActionKind::PostSb, 5_000),
                RawEvent::simple(3, Street::Preflop, ActionKind::PostBb, 10_000),
                raise_ev(4, Street::Preflop, 22_000),
                raise_ev(1, Street::Preflop, 70_000),
                RawEvent::simple(2, Street::Preflop, ActionKind::Fold, 0),
                RawEvent::simple(3, Street::Preflop, ActionKind::Fold, 0),
                RawEvent::simple(4, Street::Preflop, ActionKind::Fold, 0),
                RawEvent::simple(1, Street::Preflop, ActionKind::UncalledReturn, 48_000),
                RawEvent::simple(1, Street::Preflop, ActionKind::Collect, 59_000),
            ],
            "",
            0,
        );

        db.ingest_hands("rfi_ns.txt", vec![h_rfi, h_vs_open], vec![])
            .unwrap();
        let hero_id = db
            .resolve_player_id(Room::PokerStars, "HeroBTN")
            .unwrap()
            .unwrap();

        let mut reg = default_registry();
        reg.register_plain(def);
        rfi_btn_no_scope.scope = Some("Preflop".into());
        rfi_btn_no_scope.id = Some("EXPLICIT_PRE_RFI_BTN".into());
        reg.register_plain(build_plain_stat_from_spec(&rfi_btn_no_scope).unwrap());

        let res = StatEngine::compute(
            &db,
            &reg,
            &Subject::player(hero_id),
            &QueryFilter::default(),
            &["RFI_BTN", "NO_SCOPE_RFI_BTN", "EXPLICIT_PRE_RFI_BTN"],
        )
        .unwrap();
        assert_eq!(res["NO_SCOPE_RFI_BTN"].actions, res["RFI_BTN"].actions);
        assert_eq!(res["NO_SCOPE_RFI_BTN"].opps, res["RFI_BTN"].opps);
        assert_eq!(
            res["NO_SCOPE_RFI_BTN"].actions,
            res["EXPLICIT_PRE_RFI_BTN"].actions
        );
        assert_eq!(res["NO_SCOPE_RFI_BTN"].opps, 1);
        assert_eq!(res["NO_SCOPE_RFI_BTN"].actions, 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn ps_sitout_allin_post_forced_fold_has_zero_vpip_opp_and_solo_matches_batched_on_corrupt_legacy() {
        let dir = temp_db_dir("pd_stats_v5048_invariants");
        let _ = std::fs::remove_dir_all(&dir);
        let mut db = Database::open_or_create(&dir).unwrap();
        let bb = 3_000 * UNIT_SCALE;

        // 1. Sit-out all-in on ante + room forced fold on Preflop must yield VPIP opps == 0 for sit-out seat
        let mut ante_allin = RawEvent::simple(1, Street::Preflop, ActionKind::PostAnte, 278 * UNIT_SCALE);
        ante_allin.is_allin_marked = true;
        let h_sitout = mk_hand(
            "sitout_254295448218",
            1_736_517_778,
            Room::PokerStars,
            GameFormat::Mtt,
            bb,
            vec![
                seat(1, "SitOutHero", 278 * UNIT_SCALE, ""),
                seat(2, "VillainSB", 50_000 * UNIT_SCALE, ""),
                seat(3, "VillainBB", 50_000 * UNIT_SCALE, ""),
                seat(4, "ActiveCO", 50_000 * UNIT_SCALE, ""),
            ],
            vec![
                ante_allin,
                RawEvent::simple(2, Street::Preflop, ActionKind::PostAnte, 375 * UNIT_SCALE),
                RawEvent::simple(3, Street::Preflop, ActionKind::PostAnte, 375 * UNIT_SCALE),
                RawEvent::simple(4, Street::Preflop, ActionKind::PostAnte, 375 * UNIT_SCALE),
                RawEvent::simple(2, Street::Preflop, ActionKind::PostSb, 1_500 * UNIT_SCALE),
                RawEvent::simple(3, Street::Preflop, ActionKind::PostBb, bb),
                raise_ev(4, Street::Preflop, 6_000 * UNIT_SCALE),
                RawEvent::simple(1, Street::Preflop, ActionKind::Fold, 0),
                RawEvent::simple(2, Street::Preflop, ActionKind::Fold, 0),
                RawEvent::simple(3, Street::Preflop, ActionKind::Fold, 0),
                RawEvent::simple(4, Street::Preflop, ActionKind::UncalledReturn, 3_000 * UNIT_SCALE),
                RawEvent::simple(4, Street::Preflop, ActionKind::Collect, 8_903 * UNIT_SCALE),
            ],
            "",
            0,
        );

        // 2. Legacy 5.0.40 corrupt hand: Preflop -> TURN -> FLOP out-of-order streets
        let mut h_corrupt_order = mk_hand(
            "legacy_turn_before_flop",
            1_736_517_800,
            Room::PokerStars,
            GameFormat::Cash,
            10_000,
            vec![
                seat(1, "HeroLegacy", 100 * 10_000, "As Kd"),
                seat(2, "SbLeg", 100 * 10_000, ""),
                seat(3, "BbLeg", 100 * 10_000, ""),
            ],
            vec![
                RawEvent::simple(2, Street::Preflop, ActionKind::PostSb, 5_000),
                RawEvent::simple(3, Street::Preflop, ActionKind::PostBb, 10_000),
                raise_ev(1, Street::Preflop, 25_000),
                RawEvent::simple(2, Street::Preflop, ActionKind::Fold, 0),
                RawEvent::simple(3, Street::Preflop, ActionKind::Call, 15_000),
                RawEvent::simple(3, Street::Flop, ActionKind::Check, 0),
                RawEvent::simple(1, Street::Flop, ActionKind::Bet, 20_000),
                RawEvent::simple(3, Street::Flop, ActionKind::Call, 20_000),
                RawEvent::simple(3, Street::Turn, ActionKind::Check, 0),
                RawEvent::simple(1, Street::Turn, ActionKind::Check, 0),
                RawEvent::simple(1, Street::Showdown, ActionKind::Collect, 95_000),
            ],
            "Ac 7d 2s Jh",
            0,
        );
        // Flip FLOP and TURN events in-place to simulate pre-5.0.46 out-of-order ingestion
        for ev in &mut h_corrupt_order.events {
            if ev.street == Street::Flop as u8 {
                ev.street = Street::Turn as u8;
            } else if ev.street == Street::Turn as u8 {
                ev.street = Street::Flop as u8;
            }
        }
        let turn_first_pos = h_corrupt_order
            .events
            .iter()
            .position(|e| e.street == Street::Turn as u8)
            .unwrap();
        let turn_end_pos = h_corrupt_order
            .events
            .iter()
            .rposition(|e| e.street == Street::Turn as u8)
            .unwrap();
        let flop_first_pos = h_corrupt_order
            .events
            .iter()
            .position(|e| e.street == Street::Flop as u8)
            .unwrap();
        assert!(turn_first_pos <= turn_end_pos && turn_end_pos < flop_first_pos);

        // 3. Legacy 5.0.40 corrupt hand: River actions with missing FLOP (`SAW_FLOP == 0`, `board_lens[0] == 3`)
        let mut h_corrupt_river = mk_hand(
            "legacy_river_missing_flop",
            1_736_517_810,
            Room::PokerStars,
            GameFormat::Cash,
            10_000,
            vec![
                seat(1, "HeroLegacy", 100 * 10_000, "Kh Qh"),
                seat(2, "SbLeg", 100 * 10_000, ""),
                seat(3, "BbLeg", 100 * 10_000, ""),
            ],
            vec![
                RawEvent::simple(2, Street::Preflop, ActionKind::PostSb, 5_000),
                RawEvent::simple(3, Street::Preflop, ActionKind::PostBb, 10_000),
                raise_ev(1, Street::Preflop, 25_000),
                RawEvent::simple(2, Street::Preflop, ActionKind::Fold, 0),
                RawEvent::simple(3, Street::Preflop, ActionKind::Call, 15_000),
                RawEvent::simple(3, Street::Flop, ActionKind::Check, 0),
                RawEvent::simple(1, Street::Flop, ActionKind::Check, 0),
                RawEvent::simple(3, Street::Turn, ActionKind::Check, 0),
                RawEvent::simple(1, Street::Turn, ActionKind::Check, 0),
                RawEvent::simple(3, Street::River, ActionKind::Check, 0),
                RawEvent::simple(1, Street::River, ActionKind::Check, 0),
                RawEvent::simple(1, Street::Showdown, ActionKind::Collect, 55_000),
            ],
            "Ac 7d 2s Jh 4s",
            0,
        );
        // Simulate legacy 5.0.40 missing-FLOP/TURN DB row by dropping Flop/Turn events & lowering board_lens[0]
        h_corrupt_river.events.retain(|e| {
            e.street != Street::Flop as u8 && e.street != Street::Turn as u8
        });
        h_corrupt_river.hand_rec.event_count = h_corrupt_river.events.len() as u16;
        h_corrupt_river.hand_rec.board_lens[0] = 3;
        for p in &mut h_corrupt_river.players {
            p.rec.preflop_flags &= !pd_model::pf_flags::SAW_FLOP;
        }

        db.ingest_hands(
            "v5048_invariants.txt",
            vec![h_sitout, h_corrupt_order, h_corrupt_river],
            vec![],
        )
        .unwrap();

        let sitout_id = db
            .resolve_player_id(Room::PokerStars, "SitOutHero")
            .unwrap()
            .unwrap();
        let active_id = db
            .resolve_player_id(Room::PokerStars, "ActiveCO")
            .unwrap()
            .unwrap();
        let legacy_hero_id = db
            .resolve_player_id(Room::PokerStars, "HeroLegacy")
            .unwrap()
            .unwrap();

        let mut reg = default_registry();
        reg.register_plain(PlainStatDef::freq(
            "HERO_CHECK_RIVER",
            StatScope::River,
            Pred::True,
            Pred::ActionIs(ActionMask::CHECK),
            "River check test",
        ));

        let sitout_res = StatEngine::compute(
            &db,
            &reg,
            &Subject::player(sitout_id),
            &QueryFilter::default(),
            &["VPIP", "PFR"],
        )
        .unwrap();
        assert_eq!(sitout_res["VPIP"].opps, 0, "forced fold after ante all-in must not count VPIP opp");
        assert_eq!(sitout_res["VPIP"].actions, 0);

        let active_res = StatEngine::compute(
            &db,
            &reg,
            &Subject::player(active_id),
            &QueryFilter::default(),
            &["VPIP", "PFR"],
        )
        .unwrap();
        assert_eq!(active_res["VPIP"].opps, 1);
        assert_eq!(active_res["VPIP"].actions, 1);

        let solo_cbet = StatEngine::compute(
            &db,
            &reg,
            &Subject::player(legacy_hero_id),
            &QueryFilter::default(),
            &["CBET_FLOP"],
        )
        .unwrap();
        let batched_cbet = StatEngine::compute(
            &db,
            &reg,
            &Subject::player(legacy_hero_id),
            &QueryFilter::default(),
            &["CBET_FLOP", "CBET_TURN"],
        )
        .unwrap();
        assert_eq!(solo_cbet["CBET_FLOP"].actions, batched_cbet["CBET_FLOP"].actions);
        assert_eq!(solo_cbet["CBET_FLOP"].opps, batched_cbet["CBET_FLOP"].opps);

        let solo_river = StatEngine::compute(
            &db,
            &reg,
            &Subject::player(legacy_hero_id),
            &QueryFilter::default(),
            &["HERO_CHECK_RIVER"],
        )
        .unwrap();
        let batched_river = StatEngine::compute(
            &db,
            &reg,
            &Subject::player(legacy_hero_id),
            &QueryFilter::default(),
            &["HERO_CHECK_RIVER", "VPIP"],
        )
        .unwrap();
        assert_eq!(solo_river["HERO_CHECK_RIVER"].actions, 0);
        assert_eq!(solo_river["HERO_CHECK_RIVER"].opps, 0);
        assert_eq!(
            solo_river["HERO_CHECK_RIVER"].actions,
            batched_river["HERO_CHECK_RIVER"].actions
        );
        assert_eq!(
            solo_river["HERO_CHECK_RIVER"].opps,
            batched_river["HERO_CHECK_RIVER"].opps
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn v5050_vm_positions_no_postbb_incomplete_allin_aggr_and_board_texture_axes() {
        let dir = temp_db_dir("pd_stats_v5050_fixes");
        let _ = std::fs::remove_dir_all(&dir);
        let mut db = Database::open_or_create(&dir).unwrap();
        let bb = 10_000;

        // 1. Hand with NO PostBb event (BB all-in on ante), UTG (seat 4, canonical HJ in 5p) limps, Hero CO folds
        let mut h_no_bb_real = mk_hand(
            "no_postbb_real",
            1_740_000_002,
            Room::Poker888,
            GameFormat::Mtt,
            bb,
            vec![
                seat(1, "BtnZero", 100 * bb, ""),
                seat(2, "SbPost", 100 * bb, ""),
                seat(3, "BbZero", 0, ""),
                seat(4, "LimperHJ", 100 * bb, ""),
                seat(5, "HeroCO", 100 * bb, "Ks Qd"),
            ],
            vec![
                RawEvent::simple(2, Street::Preflop, ActionKind::PostSb, 5_000),
                RawEvent::simple(4, Street::Preflop, ActionKind::Call, 10_000),
                RawEvent::simple(5, Street::Preflop, ActionKind::Fold, 0),
                RawEvent::simple(1, Street::Preflop, ActionKind::Fold, 0),
                RawEvent::simple(2, Street::Preflop, ActionKind::Fold, 0),
                RawEvent::simple(4, Street::Preflop, ActionKind::UncalledReturn, 5_000),
                RawEvent::simple(4, Street::Preflop, ActionKind::Collect, 10_000),
            ],
            "",
            0,
        );
        // Set LimperHJ as Hj, HeroCO as Co
        h_no_bb_real.players[3].rec.position = pd_model::Position::Hj as u8;
        h_no_bb_real.players[4].rec.position = pd_model::Position::Co as u8;

        // 2. Incomplete all-in raise by SB over HeroCO's open -> aggr_seat must update to SB!
        let mut h_inc_ai = mk_hand(
            "inc_allin_aggr",
            1_740_000_003,
            Room::Poker888,
            GameFormat::Mtt,
            bb,
            vec![
                seat(1, "BtnAi", 100 * bb, ""),
                seat(2, "SbShort", 25_300, "Kh 7d"),
                seat(3, "BbAi", 100 * bb, ""),
                seat(4, "HeroCO", 100 * bb, "Ad Kc"),
            ],
            vec![
                RawEvent::simple(2, Street::Preflop, ActionKind::PostSb, 5_000),
                RawEvent::simple(3, Street::Preflop, ActionKind::PostBb, 10_000),
                raise_ev(4, Street::Preflop, 20_000),
                RawEvent::simple(1, Street::Preflop, ActionKind::Fold, 0),
                RawEvent::simple(2, Street::Preflop, ActionKind::AllIn, 20_300),
                RawEvent::simple(3, Street::Preflop, ActionKind::Fold, 0),
                RawEvent::simple(4, Street::Preflop, ActionKind::Call, 5_300),
                RawEvent::simple(4, Street::Showdown, ActionKind::Collect, 60_600),
            ],
            "Ac 4h Ks Jc 2d",
            0,
        );
        h_inc_ai.players[3].rec.position = pd_model::Position::Co as u8;

        // 3. Flop / Turn / River texture hands for virtual tags & axis-aware grouping:
        //    - h_ak_unpaired_turn_blank: Ah Kd 7c (A-high rainbow unpaired) + 2s (turn_blank, brings_fd only) + 3h (river_blank)
        //    - h_king_paired: Ks Kh 4c (K-high paired rainbow) + Qc (turn_pairs? no, Qs = neither overcard nor flush)
        //    - h_preflop_fold: Hero folds preflop (board_texture_bits == 0) -> must NOT match `unpaired`!
        let h_ah_blank = mk_hand(
            "tex_ah_blank",
            1_740_000_004,
            Room::PokerStars,
            GameFormat::Cash,
            bb,
            vec![
                seat(1, "HeroCO", 100 * bb, "As Qh"),
                seat(2, "SbTex", 100 * bb, ""),
                seat(3, "BbTex", 100 * bb, "Jh Th"),
            ],
            vec![
                RawEvent::simple(2, Street::Preflop, ActionKind::PostSb, 5_000),
                RawEvent::simple(3, Street::Preflop, ActionKind::PostBb, 10_000),
                raise_ev(1, Street::Preflop, 25_000),
                RawEvent::simple(2, Street::Preflop, ActionKind::Fold, 0),
                RawEvent::simple(3, Street::Preflop, ActionKind::Call, 15_000),
                RawEvent::simple(3, Street::Flop, ActionKind::Check, 0),
                RawEvent::simple(1, Street::Flop, ActionKind::Bet, 20_000),
                RawEvent::simple(3, Street::Flop, ActionKind::Call, 20_000),
                RawEvent::simple(3, Street::Turn, ActionKind::Check, 0),
                RawEvent::simple(1, Street::Turn, ActionKind::Check, 0),
                RawEvent::simple(3, Street::River, ActionKind::Check, 0),
                RawEvent::simple(1, Street::River, ActionKind::Bet, 30_000),
                RawEvent::simple(3, Street::River, ActionKind::Fold, 0),
                RawEvent::simple(1, Street::River, ActionKind::UncalledReturn, 30_000),
                RawEvent::simple(1, Street::Showdown, ActionKind::Collect, 95_000),
            ],
            "Ah Kd 7c 2s 9h",
            0,
        );
        let h_kh_paired_turn_overcard = mk_hand(
            "tex_kh_paired",
            1_740_000_005,
            Room::PokerStars,
            GameFormat::Cash,
            bb,
            vec![
                seat(1, "HeroCO", 100 * bb, "Kd Jd"),
                seat(2, "SbTex2", 100 * bb, ""),
                seat(3, "BbTex2", 100 * bb, "9c 8c"),
            ],
            vec![
                RawEvent::simple(2, Street::Preflop, ActionKind::PostSb, 5_000),
                RawEvent::simple(3, Street::Preflop, ActionKind::PostBb, 10_000),
                raise_ev(1, Street::Preflop, 25_000),
                RawEvent::simple(2, Street::Preflop, ActionKind::Fold, 0),
                RawEvent::simple(3, Street::Preflop, ActionKind::Call, 15_000),
                RawEvent::simple(3, Street::Flop, ActionKind::Check, 0),
                RawEvent::simple(1, Street::Flop, ActionKind::Bet, 20_000),
                RawEvent::simple(3, Street::Flop, ActionKind::Call, 20_000),
                RawEvent::simple(3, Street::Turn, ActionKind::Check, 0),
                RawEvent::simple(1, Street::Turn, ActionKind::Bet, 40_000),
                RawEvent::simple(3, Street::Turn, ActionKind::Fold, 0),
                RawEvent::simple(1, Street::Turn, ActionKind::UncalledReturn, 40_000),
                RawEvent::simple(1, Street::Showdown, ActionKind::Collect, 95_000),
            ],
            "Ks Kh 4c Ad 9s",
            0,
        );

        let h_no_flop_only = mk_hand(
            "tex_noflop_only",
            1_740_000_006,
            Room::PokerStars,
            GameFormat::Cash,
            bb,
            vec![
                seat(1, "HeroNoFlop", 100 * bb, "7c 2d"),
                seat(2, "SbNf", 100 * bb, ""),
                seat(3, "BbNf", 100 * bb, ""),
            ],
            vec![
                RawEvent::simple(2, Street::Preflop, ActionKind::PostSb, 5_000),
                RawEvent::simple(3, Street::Preflop, ActionKind::PostBb, 10_000),
                RawEvent::simple(1, Street::Preflop, ActionKind::Fold, 0),
                RawEvent::simple(2, Street::Preflop, ActionKind::Fold, 0),
                RawEvent::simple(3, Street::Preflop, ActionKind::UncalledReturn, 5_000),
                RawEvent::simple(3, Street::Preflop, ActionKind::Collect, 10_000),
            ],
            "",
            0,
        );

        db.ingest_hands(
            "v5050_tests.txt",
            vec![
                h_no_bb_real,
                h_inc_ai,
                h_ah_blank,
                h_kh_paired_turn_overcard,
                h_no_flop_only,
            ],
            vec![],
        )
        .unwrap();
        let hero_id = db
            .resolve_player_id(Room::Poker888, "HeroCO")
            .unwrap()
            .unwrap();
        let tex_hero_id = db
            .resolve_player_id(Room::PokerStars, "HeroCO")
            .unwrap()
            .unwrap();
        let noflop_hero_id = db
            .resolve_player_id(Room::PokerStars, "HeroNoFlop")
            .unwrap()
            .unwrap();

        let mut reg = StatRegistry::new();
        // Stat 1 (Step 2): Hero CO folds vs EP..CO limp when BB posted 0
        let mut iso_pat = LinePattern::parse_dsl("pre:O1.c", Some(Street::Preflop), LineAnchor::Suffix).unwrap();
        iso_pat.steps[0].position_mask = Some(
            pos_bit(pd_model::Position::Utg)
                | pos_bit(pd_model::Position::Utg1)
                | pos_bit(pd_model::Position::Utg2)
                | pos_bit(pd_model::Position::Lj)
                | pos_bit(pd_model::Position::Hj)
                | pos_bit(pd_model::Position::Co),
        );
        let iso_vs_hj = PlainStatDef::freq(
            "ISO_VS_HJ_NO_POSTBB",
            StatScope::Preflop,
            Pred::and(vec![
                Pred::HeroPosIn(pos_bit(pd_model::Position::Co)),
                Pred::LineMatch(iso_pat),
            ]),
            Pred::ActionIs(ActionMask::RAISE),
            "ISO vs EP-CO limp without PostBb",
        );
        // Stat 2 (Step 3): Hero opens then calls incomplete all-in raise from SB|BB with AggrPosIn
        let mut inc_pat = LinePattern::parse_dsl("pre:H.r -> pre:O1.r", Some(Street::Preflop), LineAnchor::Suffix).unwrap();
        inc_pat.steps[1].position_mask =
            Some(pos_bit(pd_model::Position::Sb) | pos_bit(pd_model::Position::Bb));
        let call_vs_sb_bb = PlainStatDef::freq(
            "CALL_VS_INC_ALLIN_SB_BB",
            StatScope::Preflop,
            Pred::and(vec![
                Pred::AggrPosIn(pos_bit(pd_model::Position::Sb) | pos_bit(pd_model::Position::Bb)),
                Pred::LineMatch(inc_pat),
            ]),
            Pred::ActionIs(ActionMask::CALL),
            "Call vs incomplete allin raise from SB|BB",
        );
        // Stat 3 (Step 7): Axis-aware OR on A-high / K-high, plus unpaired virtual tag
        let axis_or = build_plain_stat_from_spec(
            &serde_json::from_value(serde_json::json!({
                "id": "TEX_AK_OR",
                "scope": "Flop",
                "board_textures": ["ace_high", "king_high"],
                "action_kinds": ["bet"]
            }))
            .unwrap(),
        )
        .unwrap();
        let axis_unpaired = build_plain_stat_from_spec(
            &serde_json::from_value(serde_json::json!({
                "id": "TEX_AK_UNPAIRED_RAINBOW",
                "scope": "Flop",
                "board_textures": ["ace_high", "king_high", "rainbow", "two_tone", "unpaired", "not_monotone"],
                "action_kinds": ["bet"]
            }))
            .unwrap(),
        )
        .unwrap();
        let turn_blank_bet = build_plain_stat_from_spec(
            &serde_json::from_value(serde_json::json!({
                "id": "TEX_TURN_BLANK",
                "scope": "Turn",
                "board_textures": ["turn_blank"],
                "action_kinds": ["check"]
            }))
            .unwrap(),
        )
        .unwrap();
        let river_blank_bet = build_plain_stat_from_spec(
            &serde_json::from_value(serde_json::json!({
                "id": "TEX_RIVER_BLANK",
                "scope": "River",
                "board_textures": ["river_blank"],
                "action_kinds": ["bet"]
            }))
            .unwrap(),
        )
        .unwrap();
        // Preflop-only hand must NEVER falsely match `unpaired`
        let preflop_never_unpaired = build_plain_stat_from_spec(
            &serde_json::from_value(serde_json::json!({
                "id": "TEX_NOFLOP_UNPAIRED",
                "scope": "Preflop",
                "board_textures": ["unpaired"],
                "action_kinds": ["fold"]
            }))
            .unwrap(),
        )
        .unwrap();

        reg.register_plain(iso_vs_hj);
        reg.register_plain(call_vs_sb_bb);
        reg.register_plain(axis_or);
        reg.register_plain(axis_unpaired);
        reg.register_plain(turn_blank_bet);
        reg.register_plain(river_blank_bet);
        reg.register_plain(preflop_never_unpaired);

        let r_888 = StatEngine::compute(
            &db,
            &reg,
            &Subject::player(hero_id),
            &QueryFilter::default(),
            &["ISO_VS_HJ_NO_POSTBB", "CALL_VS_INC_ALLIN_SB_BB"],
        )
        .unwrap();
        assert_eq!(r_888["ISO_VS_HJ_NO_POSTBB"].opps, 1, "PostBb[0] must infer LimperHJ=HJ");
        assert_eq!(r_888["ISO_VS_HJ_NO_POSTBB"].actions, 0);
        assert_eq!(r_888["CALL_VS_INC_ALLIN_SB_BB"].opps, 1, "incomplete all-in SB must set aggr_seat=SB");
        assert_eq!(r_888["CALL_VS_INC_ALLIN_SB_BB"].actions, 1);

        let r_tex = StatEngine::compute(
            &db,
            &reg,
            &Subject::player(tex_hero_id),
            &QueryFilter::default(),
            &[
                "TEX_AK_OR",
                "TEX_AK_UNPAIRED_RAINBOW",
                "TEX_TURN_BLANK",
                "TEX_RIVER_BLANK",
                "TEX_NOFLOP_UNPAIRED",
            ],
        )
        .unwrap();
        assert_eq!(r_tex["TEX_AK_OR"].actions, 2, "ace_high + king_high in default mode must OR within axis");
        assert_eq!(r_tex["TEX_AK_UNPAIRED_RAINBOW"].actions, 1, "unpaired excludes Ks Kh 4c");
        assert_eq!(r_tex["TEX_TURN_BLANK"].opps, 1, "2s turn on AhKd7c is blank, Ad on KsKh4c is overcard");
        assert_eq!(r_tex["TEX_TURN_BLANK"].actions, 1);
        assert_eq!(r_tex["TEX_RIVER_BLANK"].actions, 1, "3h river on AhKd7c2s is blank");

        let r_noflop = StatEngine::compute(
            &db,
            &reg,
            &Subject::player(noflop_hero_id),
            &QueryFilter::default(),
            &["TEX_NOFLOP_UNPAIRED"],
        )
        .unwrap();
        assert_eq!(r_noflop["TEX_NOFLOP_UNPAIRED"].opps, 0, "preflop fold with no flop must never match unpaired");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn v5057_builtin_stats_audit_and_parity() {
        let dir = temp_db_dir("pd_stats_v5057_audit");
        let _ = std::fs::remove_dir_all(&dir);
        let mut db = Database::open_or_create(&dir).unwrap();
        let bb = 10_000;

        // 1A) Flop Donk-Bet by BB + incomplete short all-in by PFA BTN (25k left after 25k open, inc 5k < 20k):
        //     Hero in SB checks flop and folds facing BB donk + PFA short all-in -> NOT vs CBet!
        let h_donk_inc_flop = mk_hand(
            "donk_inc_flop",
            1_745_000_001,
            Room::PokerStars,
            GameFormat::Mtt,
            bb,
            vec![
                seat(1, "BtnPfaFlop", 50_000, "Kh Qh"),
                seat(2, "HeroVsDonkFlop", 1_000_000, ""),
                seat(3, "BbDonkFlop", 1_000_000, "7c 7d"),
            ],
            vec![
                RawEvent::simple(2, Street::Preflop, ActionKind::PostSb, 5_000),
                RawEvent::simple(3, Street::Preflop, ActionKind::PostBb, 10_000),
                raise_ev(1, Street::Preflop, 25_000),
                RawEvent::simple(2, Street::Preflop, ActionKind::Call, 20_000),
                RawEvent::simple(3, Street::Preflop, ActionKind::Call, 15_000),
                RawEvent::simple(2, Street::Flop, ActionKind::Check, 0),
                RawEvent::simple(3, Street::Flop, ActionKind::Bet, 20_000),
                RawEvent::simple(1, Street::Flop, ActionKind::AllIn, 25_000),
                RawEvent::simple(2, Street::Flop, ActionKind::Fold, 0),
                RawEvent::simple(3, Street::Flop, ActionKind::Call, 5_000),
                RawEvent::simple(3, Street::Showdown, ActionKind::Collect, 125_000),
            ],
            "7s 6d 2c Ac Td",
            0,
        );

        // 1B) Turn Donk-Bet by BB + incomplete short all-in by PFA BTN (called flop CBet cleanly, then BB donks turn):
        let h_donk_inc_turn = mk_hand(
            "donk_inc_turn",
            1_745_000_002,
            Room::PokerStars,
            GameFormat::Mtt,
            bb,
            vec![
                seat(1, "BtnPfaTurn", 75_000, "Ah Kh"),
                seat(2, "HeroVsDonkTurn", 1_000_000, ""),
                seat(3, "BbDonkTurn", 1_000_000, "6s 6d"),
            ],
            vec![
                RawEvent::simple(2, Street::Preflop, ActionKind::PostSb, 5_000),
                RawEvent::simple(3, Street::Preflop, ActionKind::PostBb, 10_000),
                raise_ev(1, Street::Preflop, 25_000),
                RawEvent::simple(2, Street::Preflop, ActionKind::Call, 20_000),
                RawEvent::simple(3, Street::Preflop, ActionKind::Call, 15_000),
                RawEvent::simple(2, Street::Flop, ActionKind::Check, 0),
                RawEvent::simple(3, Street::Flop, ActionKind::Check, 0),
                RawEvent::simple(1, Street::Flop, ActionKind::Bet, 20_000),
                RawEvent::simple(2, Street::Flop, ActionKind::Call, 20_000),
                RawEvent::simple(3, Street::Flop, ActionKind::Call, 20_000),
                RawEvent::simple(2, Street::Turn, ActionKind::Check, 0),
                RawEvent::simple(3, Street::Turn, ActionKind::Bet, 25_000),
                RawEvent::simple(1, Street::Turn, ActionKind::AllIn, 30_000),
                RawEvent::simple(2, Street::Turn, ActionKind::Fold, 0),
                RawEvent::simple(3, Street::Turn, ActionKind::Call, 5_000),
                RawEvent::simple(3, Street::Showdown, ActionKind::Collect, 195_000),
            ],
            "As 6c 2d Th Jc",
            0,
        );

        // 1C) River Donk-Bet by BB + incomplete short all-in by PFA BTN (called flop+turn cbets, then BB donks river):
        let h_donk_inc_river = mk_hand(
            "donk_inc_river",
            1_745_000_003,
            Room::PokerStars,
            GameFormat::Mtt,
            bb,
            vec![
                seat(1, "BtnPfaRiver", 95_000, "Ad Qd"),
                seat(2, "HeroVsDonkRiver", 1_000_000, ""),
                seat(3, "BbDonkRiver", 1_000_000, "2s 2d"),
            ],
            vec![
                RawEvent::simple(2, Street::Preflop, ActionKind::PostSb, 5_000),
                RawEvent::simple(3, Street::Preflop, ActionKind::PostBb, 10_000),
                raise_ev(1, Street::Preflop, 25_000),
                RawEvent::simple(2, Street::Preflop, ActionKind::Call, 20_000),
                RawEvent::simple(3, Street::Preflop, ActionKind::Call, 15_000),
                RawEvent::simple(2, Street::Flop, ActionKind::Check, 0),
                RawEvent::simple(3, Street::Flop, ActionKind::Check, 0),
                RawEvent::simple(1, Street::Flop, ActionKind::Bet, 20_000),
                RawEvent::simple(2, Street::Flop, ActionKind::Call, 20_000),
                RawEvent::simple(3, Street::Flop, ActionKind::Call, 20_000),
                RawEvent::simple(2, Street::Turn, ActionKind::Check, 0),
                RawEvent::simple(3, Street::Turn, ActionKind::Check, 0),
                RawEvent::simple(1, Street::Turn, ActionKind::Bet, 25_000),
                RawEvent::simple(2, Street::Turn, ActionKind::Call, 25_000),
                RawEvent::simple(3, Street::Turn, ActionKind::Call, 25_000),
                RawEvent::simple(2, Street::River, ActionKind::Check, 0),
                RawEvent::simple(3, Street::River, ActionKind::Bet, 20_000),
                RawEvent::simple(1, Street::River, ActionKind::AllIn, 25_000),
                RawEvent::simple(2, Street::River, ActionKind::Fold, 0),
                RawEvent::simple(3, Street::River, ActionKind::Call, 5_000),
                RawEvent::simple(3, Street::Showdown, ActionKind::Collect, 260_000),
            ],
            "Ah 6c 2h Ts Jd",
            0,
        );

        // 2) Mirror: PFA (CO) CBets flop 20k, BTN short-stack goes incomplete all-in 25k (inc 5k < 20k), BB HeroCbetMirror folds
        //    -> aggr_is_pfa must stay TRUE (opps=1, actions=1), while aggr_pos is BTN and facing_short_allin is true!
        let h_cbet_then_inc = mk_hand(
            "cbet_plus_inc_ai",
            1_745_000_004,
            Room::PokerStars,
            GameFormat::Mtt,
            bb,
            vec![
                seat(1, "BtnShort", 50_000, "Kc 8d"),
                seat(2, "SbFold", 1_000_000, ""),
                seat(3, "BbMirrorHero", 1_000_000, ""),
                seat(4, "CoPfa", 1_000_000, "Ac Jc"),
            ],
            vec![
                RawEvent::simple(2, Street::Preflop, ActionKind::PostSb, 5_000),
                RawEvent::simple(3, Street::Preflop, ActionKind::PostBb, 10_000),
                raise_ev(4, Street::Preflop, 25_000),
                RawEvent::simple(1, Street::Preflop, ActionKind::Call, 25_000),
                RawEvent::simple(2, Street::Preflop, ActionKind::Fold, 0),
                RawEvent::simple(3, Street::Preflop, ActionKind::Call, 15_000),
                RawEvent::simple(3, Street::Flop, ActionKind::Check, 0),
                RawEvent::simple(4, Street::Flop, ActionKind::Bet, 20_000),
                RawEvent::simple(1, Street::Flop, ActionKind::AllIn, 25_000),
                RawEvent::simple(3, Street::Flop, ActionKind::Fold, 0),
                RawEvent::simple(4, Street::Flop, ActionKind::Call, 5_000),
                RawEvent::simple(4, Street::Showdown, ActionKind::Collect, 130_000),
            ],
            "Ad 9s 3c 4d 5h",
            0,
        );

        // 3A) DONK_TURN guard: Hero check-raises flop (`NbFlop == 2`), then bets Turn first -> NOT DONK_TURN!
        let h_xr_flop_bet_turn = mk_hand(
            "xr_flop_not_donk_turn",
            1_745_000_005,
            Room::PokerStars,
            GameFormat::Cash,
            bb,
            vec![
                seat(1, "BtnOpp", 1_000_000, ""),
                seat(2, "SbOut", 1_000_000, ""),
                seat(3, "HeroDonkGuard", 1_000_000, ""),
            ],
            vec![
                RawEvent::simple(2, Street::Preflop, ActionKind::PostSb, 5_000),
                RawEvent::simple(3, Street::Preflop, ActionKind::PostBb, 10_000),
                raise_ev(1, Street::Preflop, 25_000),
                RawEvent::simple(2, Street::Preflop, ActionKind::Fold, 0),
                RawEvent::simple(3, Street::Preflop, ActionKind::Call, 15_000),
                RawEvent::simple(3, Street::Flop, ActionKind::Check, 0),
                RawEvent::simple(1, Street::Flop, ActionKind::Bet, 20_000),
                raise_ev(3, Street::Flop, 60_000),
                RawEvent::simple(1, Street::Flop, ActionKind::Call, 40_000),
                RawEvent::simple(3, Street::Turn, ActionKind::Bet, 50_000),
                RawEvent::simple(1, Street::Turn, ActionKind::Fold, 0),
                RawEvent::simple(3, Street::Turn, ActionKind::UncalledReturn, 50_000),
                RawEvent::simple(3, Street::Turn, ActionKind::Collect, 175_000),
            ],
            "Ks 7d 2c 9h",
            0,
        );

        // 3B) DONK_TURN positive + DONK_RIVER guard:
        //     Hero calls flop CBet (`NbFlop == 1`), donk-bets Turn (`DONK_TURN` = 1/1), gets raised (`NbTurn == 2`), bets River -> NOT DONK_RIVER!
        let h_donk_turn_xr_river = mk_hand(
            "donk_turn_plus_xr_not_donk_river",
            1_745_000_006,
            Room::PokerStars,
            GameFormat::Cash,
            bb,
            vec![
                seat(1, "BtnOpp", 1_000_000, ""),
                seat(2, "SbOut", 1_000_000, ""),
                seat(3, "HeroDonkGuard", 1_000_000, ""),
            ],
            vec![
                RawEvent::simple(2, Street::Preflop, ActionKind::PostSb, 5_000),
                RawEvent::simple(3, Street::Preflop, ActionKind::PostBb, 10_000),
                raise_ev(1, Street::Preflop, 25_000),
                RawEvent::simple(2, Street::Preflop, ActionKind::Fold, 0),
                RawEvent::simple(3, Street::Preflop, ActionKind::Call, 15_000),
                RawEvent::simple(3, Street::Flop, ActionKind::Check, 0),
                RawEvent::simple(1, Street::Flop, ActionKind::Bet, 20_000),
                RawEvent::simple(3, Street::Flop, ActionKind::Call, 20_000),
                RawEvent::simple(3, Street::Turn, ActionKind::Bet, 30_000),
                raise_ev(1, Street::Turn, 90_000),
                RawEvent::simple(3, Street::Turn, ActionKind::Call, 60_000),
                RawEvent::simple(3, Street::River, ActionKind::Bet, 100_000),
                RawEvent::simple(1, Street::River, ActionKind::Fold, 0),
                RawEvent::simple(3, Street::River, ActionKind::UncalledReturn, 100_000),
                RawEvent::simple(3, Street::River, ActionKind::Collect, 275_000),
            ],
            "Ks 7d 2c 9h 3s",
            0,
        );

        // 3C) DONK_RIVER positive control: Hero calls flop CBet, checks & calls Turn bet (`NbTurn == 1`, Turn first bettor = PFA), donk-bets River -> DONK_RIVER = 1/1!
        let h_donk_river_pos = mk_hand(
            "donk_river_positive",
            1_745_000_007,
            Room::PokerStars,
            GameFormat::Cash,
            bb,
            vec![
                seat(1, "BtnOpp", 1_000_000, ""),
                seat(2, "SbOut", 1_000_000, ""),
                seat(3, "HeroDonkRiver", 1_000_000, ""),
            ],
            vec![
                RawEvent::simple(2, Street::Preflop, ActionKind::PostSb, 5_000),
                RawEvent::simple(3, Street::Preflop, ActionKind::PostBb, 10_000),
                raise_ev(1, Street::Preflop, 25_000),
                RawEvent::simple(2, Street::Preflop, ActionKind::Fold, 0),
                RawEvent::simple(3, Street::Preflop, ActionKind::Call, 15_000),
                RawEvent::simple(3, Street::Flop, ActionKind::Check, 0),
                RawEvent::simple(1, Street::Flop, ActionKind::Bet, 20_000),
                RawEvent::simple(3, Street::Flop, ActionKind::Call, 20_000),
                RawEvent::simple(3, Street::Turn, ActionKind::Check, 0),
                RawEvent::simple(1, Street::Turn, ActionKind::Bet, 30_000),
                RawEvent::simple(3, Street::Turn, ActionKind::Call, 30_000),
                RawEvent::simple(3, Street::River, ActionKind::Bet, 40_000),
                RawEvent::simple(1, Street::River, ActionKind::Fold, 0),
                RawEvent::simple(3, Street::River, ActionKind::UncalledReturn, 40_000),
                RawEvent::simple(3, Street::River, ActionKind::Collect, 155_000),
            ],
            "Ks 7d 2c 9h 3s",
            0,
        );

        // 4A) Free BB check in limped pot: SB completes, BB checks (`Fold Preflop` opps == 0, `BB Check` 1/1)
        let h_bb_free_check = mk_hand(
            "bb_free_check",
            1_745_000_008,
            Room::PokerStars,
            GameFormat::Cash,
            bb,
            vec![
                seat(1, "BtnFold", 1_000_000, ""),
                seat(2, "SbComplete", 1_000_000, ""),
                seat(3, "HeroBbPre", 1_000_000, ""),
            ],
            vec![
                RawEvent::simple(2, Street::Preflop, ActionKind::PostSb, 5_000),
                RawEvent::simple(3, Street::Preflop, ActionKind::PostBb, 10_000),
                RawEvent::simple(1, Street::Preflop, ActionKind::Fold, 0),
                RawEvent::simple(2, Street::Preflop, ActionKind::Call, 5_000),
                RawEvent::simple(3, Street::Preflop, ActionKind::Check, 0),
                RawEvent::simple(2, Street::Flop, ActionKind::Check, 0),
                RawEvent::simple(3, Street::Flop, ActionKind::Bet, 10_000),
                RawEvent::simple(2, Street::Flop, ActionKind::Fold, 0),
                RawEvent::simple(3, Street::Flop, ActionKind::UncalledReturn, 10_000),
                RawEvent::simple(3, Street::Flop, ActionKind::Collect, 20_000),
            ],
            "As Kc Qd",
            0,
        );

        // 4B) BB faces incomplete short all-in in unraised pot (UTG goes all-in 15k -> NBets == 0 yet ToCallBb == 0.5 > 0!):
        //     `BB Check` MUST have opps == 0; `Fold Preflop` has opps == 1!
        let h_bb_short_ai_pre = mk_hand(
            "bb_faces_short_ai_pre",
            1_745_000_009,
            Room::PokerStars,
            GameFormat::Mtt,
            bb,
            vec![
                seat(1, "BtnFold2", 1_000_000, ""),
                seat(2, "SbFold2", 1_000_000, ""),
                seat(3, "HeroBbShortPre", 1_000_000, "Qd Qc"),
                seat(4, "UtgShort15k", 15_000, "9h 8h"),
            ],
            vec![
                RawEvent::simple(2, Street::Preflop, ActionKind::PostSb, 5_000),
                RawEvent::simple(3, Street::Preflop, ActionKind::PostBb, 10_000),
                RawEvent::simple(4, Street::Preflop, ActionKind::AllIn, 15_000),
                RawEvent::simple(1, Street::Preflop, ActionKind::Fold, 0),
                RawEvent::simple(2, Street::Preflop, ActionKind::Fold, 0),
                RawEvent::simple(3, Street::Preflop, ActionKind::Call, 5_000),
                RawEvent::simple(3, Street::Showdown, ActionKind::Collect, 35_000),
            ],
            "Kh 5d 2c 7s 3d",
            0,
        );

        // 5) Limp effective all-in (Hero stack 10k == 1bb calls preflop -> NOT LIMP / NOT Limp!)
        let h_limp_eff_ai = mk_hand(
            "limp_eff_ai_1bb",
            1_745_000_010,
            Room::PokerStars,
            GameFormat::Mtt,
            bb,
            vec![
                seat(1, "HeroLimpShort", 10_000, "Ah Kd"),
                seat(2, "SbL", 1_000_000, ""),
                seat(3, "BbL", 1_000_000, "2c 7s"),
            ],
            vec![
                RawEvent::simple(2, Street::Preflop, ActionKind::PostSb, 5_000),
                RawEvent::simple(3, Street::Preflop, ActionKind::PostBb, 10_000),
                RawEvent::simple(1, Street::Preflop, ActionKind::AllIn, 10_000),
                RawEvent::simple(2, Street::Preflop, ActionKind::Fold, 0),
                RawEvent::simple(3, Street::Preflop, ActionKind::Check, 0),
                RawEvent::simple(1, Street::Showdown, ActionKind::Collect, 25_000),
            ],
            "Ac 4s 9d Td 3h",
            0,
        );

        // 6A) Open + caller -> BB squeezes (`Fold to Open` / `Call vs Open` / `Fold BB to Open` = 0, `SQUEEZE`/`Squeeze` = 1/1)
        let h_squeeze_real = mk_hand(
            "squeeze_with_caller",
            1_745_000_011,
            Room::PokerStars,
            GameFormat::Cash,
            bb,
            vec![
                seat(1, "BtnOpen", 1_000_000, ""),
                seat(2, "SbCaller", 1_000_000, ""),
                seat(3, "HeroPreClean", 1_000_000, ""),
            ],
            vec![
                RawEvent::simple(2, Street::Preflop, ActionKind::PostSb, 5_000),
                RawEvent::simple(3, Street::Preflop, ActionKind::PostBb, 10_000),
                raise_ev(1, Street::Preflop, 25_000),
                RawEvent::simple(2, Street::Preflop, ActionKind::Call, 20_000),
                raise_ev(3, Street::Preflop, 90_000),
                RawEvent::simple(1, Street::Preflop, ActionKind::Fold, 0),
                RawEvent::simple(2, Street::Preflop, ActionKind::Fold, 0),
                RawEvent::simple(3, Street::Preflop, ActionKind::UncalledReturn, 65_000),
                RawEvent::simple(3, Street::Preflop, ActionKind::Collect, 75_000),
            ],
            "",
            0,
        );

        // 6B) Open + incomplete short all-in (0 real callers!) -> SB faces Open + short AI -> NOT Squeeze, NOT Fold SB to Open!
        let h_open_short_ai = mk_hand(
            "open_plus_short_ai",
            1_745_000_012,
            Room::PokerStars,
            GameFormat::Mtt,
            bb,
            vec![
                seat(1, "BtnShortAi", 30_000, "Qh Js"),
                seat(2, "HeroPreClean", 1_000_000, ""),
                seat(3, "BbFoldPre", 1_000_000, ""),
                seat(4, "CoOpener", 1_000_000, "Ad Kc"),
            ],
            vec![
                RawEvent::simple(2, Street::Preflop, ActionKind::PostSb, 5_000),
                RawEvent::simple(3, Street::Preflop, ActionKind::PostBb, 10_000),
                raise_ev(4, Street::Preflop, 25_000),
                RawEvent::simple(1, Street::Preflop, ActionKind::AllIn, 30_000),
                RawEvent::simple(2, Street::Preflop, ActionKind::Fold, 0),
                RawEvent::simple(3, Street::Preflop, ActionKind::Fold, 0),
                RawEvent::simple(4, Street::Preflop, ActionKind::Call, 5_000),
                RawEvent::simple(4, Street::Showdown, ActionKind::Collect, 75_000),
            ],
            "As 7h 2d 9c 4s",
            0,
        );

        // 6C) Limp-3bet facing 4-bet -> excluded from BOTH FOLD_TO_4BET and Fold to 4Bet!
        let h_limp_3bet_vs_4bet = mk_hand(
            "limp_3bet_vs_4bet",
            1_745_000_013,
            Room::PokerStars,
            GameFormat::Cash,
            bb,
            vec![
                seat(1, "BtnF", 1_000_000, ""),
                seat(2, "SbF", 1_000_000, ""),
                seat(3, "BbF", 1_000_000, ""),
                seat(4, "HeroLimp3b", 1_000_000, ""),
                seat(5, "Co4b", 1_000_000, ""),
            ],
            vec![
                RawEvent::simple(2, Street::Preflop, ActionKind::PostSb, 5_000),
                RawEvent::simple(3, Street::Preflop, ActionKind::PostBb, 10_000),
                RawEvent::simple(4, Street::Preflop, ActionKind::Call, 10_000),
                raise_ev(5, Street::Preflop, 30_000),
                RawEvent::simple(1, Street::Preflop, ActionKind::Fold, 0),
                RawEvent::simple(2, Street::Preflop, ActionKind::Fold, 0),
                RawEvent::simple(3, Street::Preflop, ActionKind::Fold, 0),
                raise_ev(4, Street::Preflop, 90_000),
                raise_ev(5, Street::Preflop, 220_000),
                RawEvent::simple(4, Street::Preflop, ActionKind::Fold, 0),
                RawEvent::simple(5, Street::Preflop, ActionKind::UncalledReturn, 130_000),
                RawEvent::simple(5, Street::Preflop, ActionKind::Collect, 195_000),
            ],
            "",
            0,
        );

        db.ingest_hands(
            "v5057_builtin_audit.txt",
            vec![
                h_donk_inc_flop,
                h_donk_inc_turn,
                h_donk_inc_river,
                h_cbet_then_inc,
                h_xr_flop_bet_turn,
                h_donk_turn_xr_river,
                h_donk_river_pos,
                h_bb_free_check,
                h_bb_short_ai_pre,
                h_limp_eff_ai,
                h_squeeze_real,
                h_open_short_ai,
                h_limp_3bet_vs_4bet,
            ],
            vec![],
        )
        .unwrap();

        let reg = default_registry();
        let pid = |name: &str| db.resolve_player_id(Room::PokerStars, name).unwrap().unwrap();
        let qf = QueryFilter::default();

        // Check 1: Separate heroes per street verify ZERO vs-CBet opps on Donk+short-AI-PFA
        // while positive controls confirm real earlier-street CBets were recorded properly.
        let r_vs_donk_flop = StatEngine::compute(
            &db,
            &reg,
            &Subject::player(pid("HeroVsDonkFlop")),
            &qf,
            &[
                "FOLD_TO_CBET_FLOP",
                "CALL_CBET_FLOP",
                "RAISE_CBET_FLOP",
                "Fold to CBet",
                "Call CBet",
                "Raise CBet",
            ],
        )
        .unwrap();
        for (id, st) in &r_vs_donk_flop {
            assert_eq!(st.opps, 0, "{id} must NOT count Flop Donk+short-AI-PFA as facing CBet");
        }

        let r_vs_donk_turn = StatEngine::compute(
            &db,
            &reg,
            &Subject::player(pid("HeroVsDonkTurn")),
            &qf,
            &[
                "CALL_CBET_FLOP",
                "Call CBet",
                "FOLD_TO_CBET_TURN",
                "CALL_CBET_TURN",
                "RAISE_CBET_TURN",
                "Fold to DBarrel",
                "Call DBarrel",
                "Raise DBarrel",
            ],
        )
        .unwrap();
        assert_eq!((r_vs_donk_turn["CALL_CBET_FLOP"].opps, r_vs_donk_turn["CALL_CBET_FLOP"].actions), (1, 1));
        assert_eq!((r_vs_donk_turn["Call CBet"].opps, r_vs_donk_turn["Call CBet"].actions), (1, 1));
        for id in [
            "FOLD_TO_CBET_TURN",
            "CALL_CBET_TURN",
            "RAISE_CBET_TURN",
            "Fold to DBarrel",
            "Call DBarrel",
            "Raise DBarrel",
        ] {
            assert_eq!(r_vs_donk_turn[id].opps, 0, "{id} must NOT count Turn Donk+short-AI-PFA as facing DBarrel");
        }

        let r_vs_donk_river = StatEngine::compute(
            &db,
            &reg,
            &Subject::player(pid("HeroVsDonkRiver")),
            &qf,
            &[
                "CALL_CBET_TURN",
                "Call DBarrel",
                "FOLD_TO_CBET_RIVER",
                "CALL_CBET_RIVER",
                "RAISE_CBET_RIVER",
                "Fold to TBarrel",
                "Call TBarrel",
                "Raise TBarrel",
            ],
        )
        .unwrap();
        assert_eq!((r_vs_donk_river["CALL_CBET_TURN"].opps, r_vs_donk_river["CALL_CBET_TURN"].actions), (1, 1));
        assert_eq!((r_vs_donk_river["Call DBarrel"].opps, r_vs_donk_river["Call DBarrel"].actions), (1, 1));
        for id in [
            "FOLD_TO_CBET_RIVER",
            "CALL_CBET_RIVER",
            "RAISE_CBET_RIVER",
            "Fold to TBarrel",
            "Call TBarrel",
            "Raise TBarrel",
        ] {
            assert_eq!(r_vs_donk_river[id].opps, 0, "{id} must NOT count River Donk+short-AI-PFA as facing TBarrel");
        }

        // Check 2: Mirror case (CBet by CoPfa + incomplete short AI by BtnShort) -> BbMirrorHero MUST see CBet!
        let r_mirror = StatEngine::compute(
            &db,
            &reg,
            &Subject::player(pid("BbMirrorHero")),
            &qf,
            &["FOLD_TO_CBET_FLOP", "Fold to CBet"],
        )
        .unwrap();
        assert_eq!(r_mirror["FOLD_TO_CBET_FLOP"].opps, 1);
        assert_eq!(r_mirror["FOLD_TO_CBET_FLOP"].actions, 1);
        assert_eq!(r_mirror["Fold to CBet"].opps, 1);
        assert_eq!(r_mirror["Fold to CBet"].actions, 1);

        // Verify v5.0.50's short-AI aggressor tracking STILL sees BtnShort (BTN) + facing_short_allin on BbMirrorHero!
        let mut reg_short = reg.clone();
        reg_short.register_plain(PlainStatDef::freq(
            "TEST_SHORT_BTN_AGGR",
            StatScope::Flop,
            Pred::and(vec![
                Pred::AggrPosIn(pos_bit(Position::Btn)),
                Pred::FacingShortAllIn,
            ]),
            Pred::ActionIs(ActionMask::FOLD),
            "Mirror short-allin aggr pos/flag check",
        ));
        let r_short = StatEngine::compute(
            &db,
            &reg_short,
            &Subject::player(pid("BbMirrorHero")),
            &qf,
            &["TEST_SHORT_BTN_AGGR"],
        )
        .unwrap();
        assert_eq!(r_short["TEST_SHORT_BTN_AGGR"].opps, 1);
        assert_eq!(r_short["TEST_SHORT_BTN_AGGR"].actions, 1);

        // Check 3: DONK_TURN / DONK_RIVER guards vs check-raised prior street + positive controls
        let r_donk_guard = StatEngine::compute(
            &db,
            &reg,
            &Subject::player(pid("HeroDonkGuard")),
            &qf,
            &["DONK_TURN", "Donk Bet Turn", "DONK_RIVER", "Donk Bet River"],
        )
        .unwrap();
        assert_eq!(r_donk_guard["DONK_TURN"].opps, 1);
        assert_eq!(r_donk_guard["DONK_TURN"].actions, 1);
        assert_eq!(r_donk_guard["Donk Bet Turn"].opps, 1);
        assert_eq!(r_donk_guard["Donk Bet Turn"].actions, 1);
        assert_eq!(r_donk_guard["DONK_RIVER"].opps, 0);
        assert_eq!(r_donk_guard["Donk Bet River"].opps, 0);

        let r_donk_riv = StatEngine::compute(
            &db,
            &reg,
            &Subject::player(pid("HeroDonkRiver")),
            &qf,
            &["DONK_RIVER", "Donk Bet River"],
        )
        .unwrap();
        assert_eq!(r_donk_riv["DONK_RIVER"].opps, 1);
        assert_eq!(r_donk_riv["DONK_RIVER"].actions, 1);
        assert_eq!(r_donk_riv["Donk Bet River"].opps, 1);
        assert_eq!(r_donk_riv["Donk Bet River"].actions, 1);

        // Check 4: Fold Preflop excludes free BB check; BB Check excludes incomplete short AI (`to_call > 0`)
        let r_bb_free = StatEngine::compute(
            &db,
            &reg,
            &Subject::player(pid("HeroBbPre")),
            &qf,
            &["Fold Preflop", "BB Check"],
        )
        .unwrap();
        assert_eq!(r_bb_free["Fold Preflop"].opps, 0);
        assert_eq!(r_bb_free["BB Check"].opps, 1);
        assert_eq!(r_bb_free["BB Check"].actions, 1);

        let r_bb_short = StatEngine::compute(
            &db,
            &reg,
            &Subject::player(pid("HeroBbShortPre")),
            &qf,
            &["Fold Preflop", "BB Check"],
        )
        .unwrap();
        assert_eq!(r_bb_short["BB Check"].opps, 0);
        assert_eq!(r_bb_short["Fold Preflop"].opps, 1);
        assert_eq!(r_bb_short["Fold Preflop"].actions, 0);

        // Check 5: Effective all-in 1bb call is excluded from BOTH LIMP and Limp
        let r_limp = StatEngine::compute(
            &db,
            &reg,
            &Subject::player(pid("HeroLimpShort")),
            &qf,
            &["LIMP", "Limp"],
        )
        .unwrap();
        assert_eq!(r_limp["LIMP"].opps, 0);
        assert_eq!(r_limp["Limp"].opps, 0);

        // Check 6A+6B: Squeeze real vs Open+short-AI & vs_open guard
        let r_pre = StatEngine::compute(
            &db,
            &reg,
            &Subject::player(pid("HeroPreClean")),
            &qf,
            &[
                "SQUEEZE",
                "Squeeze",
                "Fold to Open",
                "Call vs Open",
                "Fold BB to Open",
                "Fold SB to Open",
            ],
        )
        .unwrap();
        assert_eq!(r_pre["SQUEEZE"].opps, 1);
        assert_eq!(r_pre["SQUEEZE"].actions, 1);
        assert_eq!(r_pre["Squeeze"].opps, 1);
        assert_eq!(r_pre["Squeeze"].actions, 1);
        assert_eq!(r_pre["Fold to Open"].opps, 0);
        assert_eq!(r_pre["Call vs Open"].opps, 0);
        assert_eq!(r_pre["Fold BB to Open"].opps, 0);
        assert_eq!(r_pre["Fold SB to Open"].opps, 0);

        // Check 6C: Limp-3bet vs 4-bet excluded from BOTH FOLD_TO_4BET and Fold to 4Bet
        let r_l3b = StatEngine::compute(
            &db,
            &reg,
            &Subject::player(pid("HeroLimp3b")),
            &qf,
            &[
                "FOLD_TO_4BET",
                "CALL_4BET",
                "FIVEBET",
                "Fold to 4Bet",
                "Call 4Bet",
                "5Bet",
            ],
        )
        .unwrap();
        for (id, st) in &r_l3b {
            assert_eq!(st.opps, 0, "{id} must exclude limp-3bet vs 4-bet");
        }

        // Also assert exact parity across ALL shared pairs on the full pool (`Subject::AllPlayers`)
        let shared_pairs = [
            ("RFI_UTG", "RFI UTG"),
            ("RFI_UTG+1", "RFI UTG+1"),
            ("RFI_MP", "RFI MP"),
            ("RFI_LJ", "RFI LJ"),
            ("RFI_HJ", "RFI HJ"),
            ("RFI_CO", "RFI CO"),
            ("RFI_BTN", "RFI BTN"),
            ("RFI_SB", "RFI SB"),
            ("RFI_HU", "RFI HU"),
            ("LIMP", "Limp"),
            ("ISO_RAISE", "Isolate"),
            ("COLD_CALL", "Cold Call"),
            ("FOLD_VS_OPEN", "Fold to Open"),
            ("SQUEEZE", "Squeeze"),
            ("THREEBET", "3Bet"),
            ("THREEBET_NON_ALLIN", "3Bet Non-Allin"),
            ("THREEBET_ALLIN", "3Bet Allin"),
            ("FOLD_TO_3BET", "Fold to 3Bet"),
            ("CALL_3BET", "Call 3Bet"),
            ("FOURBET", "4Bet"),
            ("FOLD_TO_4BET", "Fold to 4Bet"),
            ("CALL_4BET", "Call 4Bet"),
            ("FIVEBET", "5Bet"),
            ("FOLD_TO_CBET_FLOP", "Fold to CBet"),
            ("CALL_CBET_FLOP", "Call CBet"),
            ("RAISE_CBET_FLOP", "Raise CBet"),
            ("FOLD_TO_CBET_TURN", "Fold to DBarrel"),
            ("CALL_CBET_TURN", "Call DBarrel"),
            ("RAISE_CBET_TURN", "Raise DBarrel"),
            ("FOLD_TO_CBET_RIVER", "Fold to TBarrel"),
            ("CALL_CBET_RIVER", "Call TBarrel"),
            ("RAISE_CBET_RIVER", "Raise TBarrel"),
            ("DONK_FLOP", "Donk Bet Flop"),
            ("DONK_TURN", "Donk Bet Turn"),
            ("DONK_RIVER", "Donk Bet River"),
            ("BET_VS_MISSED_CBET_FLOP", "Bet vs Missed CBet"),
            ("BET_VS_MISSED_CBET_TURN", "Bet vs Dbl Missed CBet"),
            ("PROBE_TURN", "Probe Turn"),
            ("PROBE_RIVER", "Probe River"),
            ("FLOAT_TURN", "Float Turn"),
            ("FLOAT_RIVER", "Float River"),
            ("CHECK_RAISE_FLOP", "Check-Raise Flop"),
            ("CHECK_RAISE_TURN", "Check-Raise Turn"),
            ("CHECK_RAISE_RIVER", "Check-Raise River"),
            ("BET_FLOP", "Bet Flop"),
            ("BET_TURN", "Bet Turn"),
            ("BET_RIVER", "Bet River"),
            ("FOLD_VS_BET_FLOP", "Fold to Bet Flop"),
            ("CALL_VS_BET_FLOP", "Call Bet Flop"),
            ("FOLD_VS_BET_TURN", "Fold to Bet Turn"),
            ("CALL_VS_BET_TURN", "Call Bet Turn"),
            ("FOLD_VS_BET_RIVER", "Fold to Bet River"),
            ("CALL_VS_BET_RIVER", "Call Bet River"),
            ("FOLD_TO_RAISE_FLOP", "Fold to Raise Flop"),
            ("CALL_RAISE_FLOP", "Call Raise Flop"),
            ("RERAISE_FLOP", "Reraise Flop"),
            ("FOLD_TO_RAISE_TURN", "Fold to Raise Turn"),
            ("CALL_RAISE_TURN", "Call Raise Turn"),
            ("RERAISE_TURN", "Reraise Turn"),
            ("FOLD_TO_RAISE_RIVER", "Fold to Raise River"),
            ("CALL_RAISE_RIVER", "Call Raise River"),
            ("RERAISE_RIVER", "Reraise River"),
        ];
        let all_keys: Vec<&str> = shared_pairs.iter().flat_map(|(a, b)| [*a, *b]).collect();
        let pool_res = StatEngine::compute(&db, &reg, &Subject::AllPlayers, &qf, &all_keys).unwrap();
        for (canon_k, cube_k) in shared_pairs {
            assert_eq!(
                (pool_res[canon_k].opps, pool_res[canon_k].actions),
                (pool_res[cube_k].opps, pool_res[cube_k].actions),
                "parity mismatch between {canon_k} and {cube_k}"
            );
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn v5058_cumulative_short_allin_reopening_and_legacy_db_backfill() {
        let dir = temp_db_dir("pd_stats_v5058_reopen");
        let _ = std::fs::remove_dir_all(&dir);
        let mut db = Database::open_or_create(&dir).unwrap();
        let bb = 10_000;

        // Freshly canonicalized hand: Hero opens 3bb -> BTN allin 4bb -> SB allin 5bb -> BB calls -> Hero calls
        let mk_reopen = |id: &str| {
            mk_hand(
                id,
                1_745_100_000,
                Room::PokerStars,
                GameFormat::Mtt,
                bb,
                vec![
                    seat(1, "BtnShort", 4 * bb, ""),
                    seat(2, "SbShort", 5 * bb, ""),
                    seat(3, "BbDeep", 100 * bb, ""),
                    seat(4, "UtgFold", 100 * bb, ""),
                    seat(5, "Hero", 100 * bb, "As Kd"),
                    seat(6, "BtnFold", 100 * bb, ""),
                ],
                vec![
                    RawEvent::simple(2, Street::Preflop, ActionKind::PostSb, bb / 2),
                    RawEvent::simple(3, Street::Preflop, ActionKind::PostBb, bb),
                    RawEvent::simple(4, Street::Preflop, ActionKind::Fold, 0),
                    raise_ev(5, Street::Preflop, 3 * bb),
                    RawEvent::simple(6, Street::Preflop, ActionKind::Fold, 0),
                    RawEvent::simple(1, Street::Preflop, ActionKind::AllIn, 4 * bb),
                    RawEvent::simple(2, Street::Preflop, ActionKind::AllIn, 9 * bb / 2),
                    RawEvent::simple(3, Street::Preflop, ActionKind::Call, 4 * bb),
                    RawEvent::simple(5, Street::Preflop, ActionKind::Call, 2 * bb),
                    RawEvent::simple(3, Street::Preflop, ActionKind::Collect, 19 * bb),
                ],
                "",
                0,
            )
        };

        let h_fresh = mk_reopen("fresh_reopen");
        // Simulate legacy pre-5.0.58 DB where Hero's 2nd decision (Call 2bb after two short all-ins) had RAISE_AVAIL cleared.
        let mut h_legacy = mk_reopen("legacy_reopen");
        let mut hero_call_cleared = false;
        for ev in &mut h_legacy.events {
            if ev.actor_seat == 4 && ActionKind::from_u8(ev.action) == ActionKind::Call {
                ev.flags &= !(pd_model::ev_flags::RAISE_AVAIL | pd_model::ev_flags::RAISE_NONALLIN_AVAIL);
                hero_call_cleared = true;
            }
        }
        assert!(hero_call_cleared);

        db.ingest_hands("reopen_test", vec![h_fresh, h_legacy], vec![])
            .unwrap();
        let hero_id = db.resolve_player_id(Room::PokerStars, "Hero").unwrap().unwrap();

        let mut reg = StatRegistry::new();
        let spec_json = r#"{
            "kind": "plain",
            "plain": {
                "scope": "Preflop",
                "action_kinds": ["call"],
                "hero_prev_on_street": "acted",
                "raise_available": true,
                "raise_nonallin_available": true
            }
        }"#;
        compile_custom_stat_spec_into_registry(&mut reg, "HERO_CALL_WITH_RAISE_AVAIL", spec_json)
            .unwrap();

        let res = StatEngine::compute(
            &db,
            &reg,
            &Subject::player(hero_id),
            &QueryFilter::default(),
            &["HERO_CALL_WITH_RAISE_AVAIL"],
        )
        .unwrap();
        assert_eq!(
            res["HERO_CALL_WITH_RAISE_AVAIL"].opps, 2,
            "both fresh & legacy hands must mark Hero's 2nd decision as reopened raise_avail & raise_nonallin_avail"
        );
        assert_eq!(res["HERO_CALL_WITH_RAISE_AVAIL"].actions, 2);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn v5058_facing_raise_closure_and_limp_h2n_bb_guard() {
        let dir = temp_db_dir("pd_stats_v5058_audit");
        let _ = std::fs::remove_dir_all(&dir);
        let mut db = Database::open_or_create(&dir).unwrap();
        let bb = 10_000;

        // 1) Flop: Hero bets -> Opp raises -> Hero 3-bets -> Opp 4-bets -> Hero folds.
        // FOLD_TO_RAISE_FLOP + CALL_RAISE_FLOP + RERAISE_FLOP must equal Opps (1 / 1)!
        let h_flop_4bet = mk_hand(
            "flop_4bet_closure",
            1_745_200_000,
            Room::PokerStars,
            GameFormat::Cash,
            bb,
            vec![
                seat(1, "Hero", 200 * bb, "As Ks"),
                seat(2, "SbF", 200 * bb, ""),
                seat(3, "VillainBB", 200 * bb, ""),
            ],
            vec![
                RawEvent::simple(2, Street::Preflop, ActionKind::PostSb, bb / 2),
                RawEvent::simple(3, Street::Preflop, ActionKind::PostBb, bb),
                raise_ev(1, Street::Preflop, 3 * bb),
                RawEvent::simple(2, Street::Preflop, ActionKind::Fold, 0),
                RawEvent::simple(3, Street::Preflop, ActionKind::Call, 2 * bb),
                RawEvent::simple(3, Street::Flop, ActionKind::Check, 0),
                RawEvent::simple(1, Street::Flop, ActionKind::Bet, 3 * bb),
                raise_ev(3, Street::Flop, 9 * bb),
                raise_ev(1, Street::Flop, 22 * bb),
                raise_ev(3, Street::Flop, 60 * bb),
                RawEvent::simple(1, Street::Flop, ActionKind::Fold, 0),
                RawEvent::simple(3, Street::Flop, ActionKind::UncalledReturn, 38 * bb),
                RawEvent::simple(3, Street::Flop, ActionKind::Collect, 50 * bb + bb / 2),
            ],
            "Ah 7d 2c",
            0,
        );

        // 2) Preflop: UTG limps -> BTN limps -> SB folds -> Hero in BB iso-raises over limpers!
        // LIMP_H2N must NOT count BB iso-raising with ToCallBb == 0 as an opportunity.
        let h_bb_iso = mk_hand(
            "bb_iso_limp_h2n",
            1_745_200_100,
            Room::PokerStars,
            GameFormat::Cash,
            bb,
            vec![
                seat(1, "BtnLimp", 100 * bb, ""),
                seat(2, "SbFold", 100 * bb, ""),
                seat(3, "Hero", 100 * bb, "Qh Qs"),
                seat(4, "UtgLimp", 100 * bb, ""),
            ],
            vec![
                RawEvent::simple(2, Street::Preflop, ActionKind::PostSb, bb / 2),
                RawEvent::simple(3, Street::Preflop, ActionKind::PostBb, bb),
                RawEvent::simple(4, Street::Preflop, ActionKind::Call, bb),
                RawEvent::simple(1, Street::Preflop, ActionKind::Call, bb),
                RawEvent::simple(2, Street::Preflop, ActionKind::Fold, 0),
                raise_ev(3, Street::Preflop, 5 * bb),
                RawEvent::simple(4, Street::Preflop, ActionKind::Fold, 0),
                RawEvent::simple(1, Street::Preflop, ActionKind::Fold, 0),
                RawEvent::simple(3, Street::Preflop, ActionKind::UncalledReturn, 4 * bb),
                RawEvent::simple(3, Street::Preflop, ActionKind::Collect, 3 * bb + bb / 2),
            ],
            "",
            0,
        );

        // 3) Flop StillLearn #18084259 regression: Hero bets 5bb -> Opp raises 10bb ->
        // Hero 3-bets 30bb -> Opp short-allin 4-bets 38bb (INCOMPLETE_ALLIN keeps NBets=3) ->
        // Hero calls 8bb. Branch 1 fired on Hero's 3-bet (RERAISE_FLOP=1), so Branch 2 MUST NOT
        // fire on Hero's call of the incomplete 4-bet!
        let h_flop_short_ai_4bet = mk_hand(
            "flop_short_ai_4bet",
            1_745_200_200,
            Room::PokerStars,
            GameFormat::Cash,
            bb,
            vec![
                seat(1, "Hero", 200 * bb, "Ah Js"),
                seat(2, "SbF", 200 * bb, ""),
                seat(3, "ShortVillainBB", 41 * bb, "Ks Qs"),
            ],
            vec![
                RawEvent::simple(2, Street::Preflop, ActionKind::PostSb, bb / 2),
                RawEvent::simple(3, Street::Preflop, ActionKind::PostBb, bb),
                raise_ev(1, Street::Preflop, 3 * bb),
                RawEvent::simple(2, Street::Preflop, ActionKind::Fold, 0),
                RawEvent::simple(3, Street::Preflop, ActionKind::Call, 2 * bb),
                RawEvent::simple(3, Street::Flop, ActionKind::Check, 0),
                RawEvent::simple(1, Street::Flop, ActionKind::Bet, 5 * bb),
                raise_ev(3, Street::Flop, 10 * bb),
                raise_ev(1, Street::Flop, 30 * bb),
                RawEvent::simple(3, Street::Flop, ActionKind::AllIn, 28 * bb),
                RawEvent::simple(1, Street::Flop, ActionKind::Call, 8 * bb),
                RawEvent::simple(1, Street::Flop, ActionKind::Collect, 82 * bb + bb / 2),
            ],
            "7h Ac Tc",
            0,
        );

        // 4) Flop Check-Raise vs 3-bet: Hero checks -> Opp bets 4bb -> Hero check-raises 12bb ->
        // Opp 3-bets 28bb -> Hero calls 16bb. Must count once via Branch 2 (`CALL_RAISE_FLOP=1`).
        let h_flop_xr_vs_3bet = mk_hand(
            "flop_xr_vs_3bet",
            1_745_200_300,
            Room::PokerStars,
            GameFormat::Cash,
            bb,
            vec![
                seat(1, "BtnOpen", 100 * bb, ""),
                seat(2, "SbF", 100 * bb, ""),
                seat(3, "Hero", 100 * bb, "Kd Qd"),
            ],
            vec![
                RawEvent::simple(2, Street::Preflop, ActionKind::PostSb, bb / 2),
                RawEvent::simple(3, Street::Preflop, ActionKind::PostBb, bb),
                raise_ev(1, Street::Preflop, 3 * bb),
                RawEvent::simple(2, Street::Preflop, ActionKind::Fold, 0),
                RawEvent::simple(3, Street::Preflop, ActionKind::Call, 2 * bb),
                RawEvent::simple(3, Street::Flop, ActionKind::Check, 0),
                RawEvent::simple(1, Street::Flop, ActionKind::Bet, 4 * bb),
                raise_ev(3, Street::Flop, 12 * bb),
                raise_ev(1, Street::Flop, 28 * bb),
                RawEvent::simple(3, Street::Flop, ActionKind::Call, 16 * bb),
                RawEvent::simple(3, Street::Flop, ActionKind::Check, 0),
                RawEvent::simple(1, Street::Flop, ActionKind::Check, 0),
                RawEvent::simple(3, Street::Flop, ActionKind::Collect, 62 * bb + bb / 2),
            ],
            "Qs 9d 4c",
            0,
        );

        db.ingest_hands(
            "v5058_audit",
            vec![h_flop_4bet, h_bb_iso, h_flop_short_ai_4bet, h_flop_xr_vs_3bet],
            vec![],
        )
        .unwrap();
        let hero_id = db.resolve_player_id(Room::PokerStars, "Hero").unwrap().unwrap();
        let reg = default_registry();
        let res = StatEngine::compute(
            &db,
            &reg,
            &Subject::player(hero_id),
            &QueryFilter::default(),
            &[
                "FOLD_TO_RAISE_FLOP",
                "CALL_RAISE_FLOP",
                "RERAISE_FLOP",
                "Fold to Raise Flop",
                "Call Raise Flop",
                "Reraise Flop",
                "LIMP_H2N",
                "ISO_RAISE",
                "RFI_EP",
            ],
        )
        .unwrap();

        assert_eq!(res["FOLD_TO_RAISE_FLOP"].opps, 3);
        assert_eq!(res["FOLD_TO_RAISE_FLOP"].actions, 0);
        assert_eq!(res["CALL_RAISE_FLOP"].opps, 3);
        assert_eq!(res["CALL_RAISE_FLOP"].actions, 1);
        assert_eq!(res["RERAISE_FLOP"].actions, 2);
        assert_eq!(res["Fold to Raise Flop"].actions, 0);
        assert_eq!(res["Call Raise Flop"].actions, 1);
        assert_eq!(res["Reraise Flop"].actions, 2);
        assert_eq!(
            res["LIMP_H2N"].opps, 2,
            "only the 2 BTN opens (h_flop_4bet, h_flop_short_ai_4bet) are LIMP_H2N opps; BB iso-raise must add 0"
        );
        assert_eq!(res["LIMP_H2N"].actions, 0);
        assert_eq!(res["ISO_RAISE"].opps, 1);
        assert_eq!(res["ISO_RAISE"].actions, 1);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn decision_full_line_opp_var_distinctness_fold_fast_path_and_allin_runout() {
        let dir = temp_db_dir("vm_decision_full_line");
        let _ = std::fs::remove_dir_all(&dir);
        let mut db = Database::open_or_create(&dir).unwrap();
        let bb = 10_000;

        let post_pre_4max = || {
            vec![
                RawEvent::simple(2, Street::Preflop, ActionKind::PostSb, bb / 2),
                RawEvent::simple(3, Street::Preflop, ActionKind::PostBb, bb),
            ]
        };

        // Seats: 1=Hero(BTN, button_seat=seats[0]=1), 2=SbV(SB), 3=BbV(BB), 4=UtgV(UTG)
        // H1: UTG(O1) opens 3bb, Hero(BTN) cold-calls, SB(O2) folds, BB(O3) calls -> Flop + Turn check down
        let mut h1_evs = post_pre_4max();
        h1_evs.extend([
            raise_ev(4, Street::Preflop, 3 * bb),
            RawEvent::simple(1, Street::Preflop, ActionKind::Call, 3 * bb),
            RawEvent::simple(2, Street::Preflop, ActionKind::Fold, 0),
            RawEvent::simple(3, Street::Preflop, ActionKind::Call, 2 * bb),
            RawEvent::simple(3, Street::Flop, ActionKind::Check, 0),
            RawEvent::simple(4, Street::Flop, ActionKind::Check, 0),
            RawEvent::simple(1, Street::Flop, ActionKind::Check, 0),
            RawEvent::simple(3, Street::Turn, ActionKind::Check, 0),
            RawEvent::simple(4, Street::Turn, ActionKind::Check, 0),
            RawEvent::simple(1, Street::Turn, ActionKind::Check, 0),
            RawEvent::simple(1, Street::Turn, ActionKind::Collect, 9 * bb + bb / 2),
        ]);
        let h1 = mk_hand(
            "91001",
            1_700_000_100,
            Room::PokerStars,
            GameFormat::Cash,
            bb,
            vec![
                seat(1, "Hero", 100 * bb, "As Ks"),
                seat(2, "SbV", 100 * bb, ""),
                seat(3, "BbV", 100 * bb, ""),
                seat(4, "UtgV", 100 * bb, ""),
            ],
            h1_evs,
            "Kd 7h 2c 4s",
            0,
        );

        // H2: Same-villain across streets (UTG raises -> Hero BTN 3bets -> SB/BB fold -> UTG calls; Flop Hero bets, UTG folds)
        // Also tests Fold in street stream while checking non-fold Exact/Suffix stats!
        let mut h2_evs = post_pre_4max();
        h2_evs.extend([
            raise_ev(4, Street::Preflop, 3 * bb),
            raise_ev(1, Street::Preflop, 9 * bb),
            RawEvent::simple(2, Street::Preflop, ActionKind::Fold, 0),
            RawEvent::simple(3, Street::Preflop, ActionKind::Fold, 0),
            RawEvent::simple(4, Street::Preflop, ActionKind::Call, 6 * bb),
            RawEvent::simple(4, Street::Flop, ActionKind::Check, 0),
            RawEvent::simple(1, Street::Flop, ActionKind::Bet, 6 * bb),
            RawEvent::simple(4, Street::Flop, ActionKind::Fold, 0),
            RawEvent::simple(1, Street::Flop, ActionKind::UncalledReturn, 6 * bb),
            RawEvent::simple(1, Street::Flop, ActionKind::Collect, 19 * bb + bb / 2),
        ]);
        let h2 = mk_hand(
            "91002",
            1_700_000_101,
            Room::PokerStars,
            GameFormat::Cash,
            bb,
            vec![
                seat(1, "Hero", 100 * bb, "Qh Qc"),
                seat(2, "SbV", 100 * bb, ""),
                seat(3, "BbV", 100 * bb, ""),
                seat(4, "UtgV", 100 * bb, ""),
            ],
            h2_evs,
            "Ad Td 3s",
            0,
        );

        // H3: Preflop all-in runout (0 flop/turn/river events, 5-card board dealt!)
        let mut h3_evs = post_pre_4max();
        h3_evs.extend([
            raise_ev(4, Street::Preflop, 3 * bb),
            RawEvent {
                actor_seat: 1,
                street: Street::Preflop,
                action: ActionKind::Raise,
                amount: 10 * bb,
                is_raise_to: true,
                is_allin_marked: true,
                board_idx: 0,
                time_ms: 0,
                synthesized: false,
            },
            RawEvent::simple(2, Street::Preflop, ActionKind::Fold, 0),
            RawEvent::simple(3, Street::Preflop, ActionKind::Fold, 0),
            RawEvent::simple(4, Street::Preflop, ActionKind::Call, 7 * bb),
            RawEvent::simple(1, Street::Meta, ActionKind::Collect, 21 * bb + bb / 2),
        ]);
        let h3 = mk_hand(
            "91003",
            1_700_000_102,
            Room::PokerStars,
            GameFormat::Cash,
            bb,
            vec![
                seat(1, "Hero", 10 * bb, "Ac Kc"),
                seat(2, "SbV", 100 * bb, ""),
                seat(3, "BbV", 100 * bb, ""),
                seat(4, "UtgV", 10 * bb, "Jh Jd"),
            ],
            h3_evs,
            "Ah 8s 4d 9h Ts",
            0,
        );

        // H4: Hero folds on Flop -> UtgV and BbV check down Turn & River (SawTurn / SawRiver MUST stay false for Hero!)
        let mut h4_evs = post_pre_4max();
        h4_evs.extend([
            raise_ev(4, Street::Preflop, 3 * bb),
            RawEvent::simple(1, Street::Preflop, ActionKind::Call, 3 * bb),
            RawEvent::simple(2, Street::Preflop, ActionKind::Fold, 0),
            RawEvent::simple(3, Street::Preflop, ActionKind::Call, 2 * bb),
            RawEvent::simple(3, Street::Flop, ActionKind::Check, 0),
            RawEvent::simple(4, Street::Flop, ActionKind::Bet, 4 * bb),
            RawEvent::simple(1, Street::Flop, ActionKind::Fold, 0),
            RawEvent::simple(3, Street::Flop, ActionKind::Call, 4 * bb),
            RawEvent::simple(3, Street::Turn, ActionKind::Check, 0),
            RawEvent::simple(4, Street::Turn, ActionKind::Check, 0),
            RawEvent::simple(3, Street::River, ActionKind::Check, 0),
            RawEvent::simple(4, Street::River, ActionKind::Check, 0),
            RawEvent::simple(4, Street::River, ActionKind::Collect, 17 * bb + bb / 2),
        ]);
        let h4 = mk_hand(
            "91004",
            1_700_000_103,
            Room::PokerStars,
            GameFormat::Cash,
            bb,
            vec![
                seat(1, "Hero", 100 * bb, "6c 5c"),
                seat(2, "SbV", 100 * bb, ""),
                seat(3, "BbV", 100 * bb, "Qd Th"),
                seat(4, "UtgV", 100 * bb, "As Js"),
            ],
            h4_evs,
            "Kc 9s 4h 2d 7s",
            0,
        );

        db.ingest_hands("vm_full_line", vec![h1, h2, h3, h4], vec![])
            .unwrap();
        let hero_id = db.resolve_player_id(Room::PokerStars, "Hero").unwrap().unwrap();

        let mut reg = StatRegistry::new();

        // 1. DecisionFullLine with Fold step in stream: [O1.r H.c O2(SB).f O3(BB).c]
        let mut s_open = LineStep::simple(LineActor::OppVar(0), LineAction::Raise);
        s_open.street = Some(Street::Preflop);
        s_open.first_on_street = true;
        let mut s_hc = LineStep::simple(LineActor::Hero, LineAction::Call);
        s_hc.street = Some(Street::Preflop);
        let mut s_sbf = LineStep::simple(LineActor::OppVar(1), LineAction::Fold);
        s_sbf.street = Some(Street::Preflop);
        s_sbf.position_mask = Some(pos_bit(Position::Sb));
        let mut s_bbc = LineStep::simple(LineActor::OppVar(2), LineAction::Call);
        s_bbc.street = Some(Street::Preflop);
        s_bbc.position_mask = Some(pos_bit(Position::Bb));
        s_bbc.last_nonfold_on_street = true;

        reg.register_plain(PlainStatDef::freq(
            "DFL_CC_VS_BB",
            StatScope::Preflop,
            Pred::HeroPosIn(pos_bit(Position::Btn)),
            Pred::LineMatch(LinePattern {
                street: Some(Street::Preflop),
                cross_street: false,
                anchor: LineAnchor::DecisionFullLine { hero_step_idx: 1 },
                steps: vec![s_open.clone(), s_hc.clone(), s_sbf, s_bbc],
            }),
            "Cold call followed by SB fold + BB call",
        ));

        // 2. OppVar distinctness: require OppVar(0) Raise -> Hero Raise -> OppVar(1) Call ->
        // on H2/H3 only ONE opponent (UtgV) called, so distinct OppVar(1) != OppVar(0) must NOT match!
        let mut s_hr = LineStep::simple(LineActor::Hero, LineAction::Raise);
        s_hr.street = Some(Street::Preflop);
        let mut s_o0c = LineStep::simple(LineActor::OppVar(0), LineAction::Call);
        s_o0c.street = Some(Street::Preflop);
        let mut s_o1c = LineStep::simple(LineActor::OppVar(1), LineAction::Call);
        s_o1c.street = Some(Street::Preflop);

        reg.register_plain(PlainStatDef::freq(
            "DFL_SAME_OPP",
            StatScope::Preflop,
            Pred::HeroPosIn(pos_bit(Position::Btn)),
            Pred::LineMatch(LinePattern {
                street: Some(Street::Preflop),
                cross_street: false,
                anchor: LineAnchor::DecisionFullLine { hero_step_idx: 1 },
                steps: vec![s_open.clone(), s_hr.clone(), s_o0c],
            }),
            "Hero 3B called by original opener O1",
        ));
        reg.register_plain(PlainStatDef::freq(
            "DFL_OTHER_OPP_DISTINCT",
            StatScope::Preflop,
            Pred::HeroPosIn(pos_bit(Position::Btn)),
            Pred::LineMatch(LinePattern {
                street: Some(Street::Preflop),
                cross_street: false,
                anchor: LineAnchor::DecisionFullLine { hero_step_idx: 1 },
                steps: vec![s_open.clone(), s_hr, s_o1c],
            }),
            "Hero 3B called by DIFFERENT OppVar(1) (!= opener O1)",
        ));

        // 3. DecisionFullLine inside `opp` (simulating `has_hero_card_filter == true` + Combo169In in `act`)
        let ak_idx = Card::matrix_169_index(Card::parse("As").unwrap(), Card::parse("Ks").unwrap()).unwrap() as usize;
        let mut ak_mask = [0u64; 3];
        ak_mask[ak_idx >> 6] |= 1u64 << (ak_idx & 63);
        reg.register_plain(PlainStatDef::freq(
            "DFL_IN_OPP_CARDS",
            StatScope::Preflop,
            Pred::and(vec![
                Pred::HeroPosIn(pos_bit(Position::Btn)),
                Pred::LineMatch(LinePattern {
                    street: Some(Street::Preflop),
                    cross_street: false,
                    anchor: LineAnchor::DecisionFullLine { hero_step_idx: 1 },
                    steps: vec![
                        s_open,
                        s_hc,
                        {
                            let mut c = LineStep::simple(LineActor::AnyOpp, LineAction::Call);
                            c.street = Some(Street::Preflop);
                            c.position_mask = Some(pos_bit(Position::Bb));
                            c
                        },
                    ],
                }),
            ]),
            Pred::Combo169In(ak_mask),
            "DecisionFullLine moved into opp by hand strength filter",
        ));

        // 4. Non-fold Exact & Suffix stats evaluated WITH Fold tokens enabled in batch (tests fold-skipping fast path)
        reg.register_plain(PlainStatDef::freq(
            "FOLD_FASTPATH_EXACT",
            StatScope::Preflop,
            Pred::and(vec![
                Pred::HeroPosIn(pos_bit(Position::Btn)),
                Pred::line_on(Street::Preflop, "O1.r", LineAnchor::Exact).unwrap(),
            ]),
            Pred::ActionIs(ActionMask::CALL),
            "Exact line check when stream contains Fold tokens",
        ));
        reg.register_plain(PlainStatDef::freq(
            "FOLD_FASTPATH_SUFFIX",
            StatScope::Flop,
            Pred::and(vec![
                Pred::HeroPosIn(pos_bit(Position::Btn)),
                Pred::line_on(Street::Flop, "O1.x O2.b", LineAnchor::Suffix).unwrap(),
            ]),
            Pred::ActionIs(ActionMask::FOLD),
            "Suffix line check when Flop stream contains Fold tokens",
        ));

        // 5. All-in preflop runout NFlop == 2 + FlopInitialPotBb == 21.5bb on H3!
        reg.register_plain(PlainStatDef::freq(
            "ALLIN_RUNOUT_NFLOP2_POT",
            StatScope::Preflop,
            Pred::and(vec![
                Pred::HeroPosIn(pos_bit(Position::Btn)),
                Pred::line_on(Street::Preflop, "O1.r", LineAnchor::Exact).unwrap(),
            ]),
            Pred::and(vec![
                Pred::ActionIs(ActionMask::RAISE),
                Pred::SawFlop,
                Pred::cmp_field(NumericField::NFlop, CmpOp::Eq, 2.0),
                Pred::cmp_field(NumericField::FlopInitialPotBb, CmpOp::Ge, 21.0),
                Pred::cmp_field(NumericField::RiverInitialPotBb, CmpOp::Ge, 21.0),
            ]),
            "Preflop all-in 3bet called -> 2-player flop runout with 21.5bb initial pot",
        ));

        // 6. Hero folds on Flop -> SawTurn / SawRiver MUST remain false (H4 folded Flop; H3 saw Turn & River!)
        reg.register_plain(PlainStatDef::freq(
            "PRE_SAW_TURN_ONLY_IF_NOT_FOLDED_FLOP",
            StatScope::Preflop,
            Pred::HeroPosIn(pos_bit(Position::Btn)),
            Pred::and(vec![Pred::ActionIs(ActionMask::CALL), Pred::SawTurn]),
            "Preflop call + SawTurn must exclude H4 where Hero folded on Flop",
        ));

        let stat_ids = [
            "DFL_CC_VS_BB",
            "DFL_SAME_OPP",
            "DFL_OTHER_OPP_DISTINCT",
            "DFL_IN_OPP_CARDS",
            "FOLD_FASTPATH_EXACT",
            "FOLD_FASTPATH_SUFFIX",
            "ALLIN_RUNOUT_NFLOP2_POT",
            "PRE_SAW_TURN_ONLY_IF_NOT_FOLDED_FLOP",
        ];
        let res =
            StatEngine::compute(&db, &reg, &Subject::player(hero_id), &QueryFilter::default(), &stat_ids)
                .unwrap();

        assert_eq!((res["DFL_CC_VS_BB"].actions, res["DFL_CC_VS_BB"].opps), (2, 4));
        assert_eq!((res["DFL_SAME_OPP"].actions, res["DFL_SAME_OPP"].opps), (2, 4));
        assert_eq!(
            (res["DFL_OTHER_OPP_DISTINCT"].actions, res["DFL_OTHER_OPP_DISTINCT"].opps),
            (0, 4),
            "OppVar(1) must never bind to OppVar(0)'s seat!"
        );
        // Both H1 (As Ks) and H4 (6c 5c) match DFL_IN_OPP_CARDS opp (BB calls after BTN), only H1 matches AKs
        assert_eq!((res["DFL_IN_OPP_CARDS"].actions, res["DFL_IN_OPP_CARDS"].opps), (1, 2));
        assert_eq!(
            (res["FOLD_FASTPATH_EXACT"].actions, res["FOLD_FASTPATH_EXACT"].opps),
            (2, 4)
        );
        assert_eq!(
            (res["FOLD_FASTPATH_SUFFIX"].actions, res["FOLD_FASTPATH_SUFFIX"].opps),
            (1, 1)
        );
        assert_eq!(
            (res["ALLIN_RUNOUT_NFLOP2_POT"].actions, res["ALLIN_RUNOUT_NFLOP2_POT"].opps),
            (1, 4),
            "H3 preflop all-in runout must backfill NFlop=2 and Flop/RiverInitialPotBb=21.5!"
        );
        assert_eq!(
            (res["PRE_SAW_TURN_ONLY_IF_NOT_FOLDED_FLOP"].actions, res["PRE_SAW_TURN_ONLY_IF_NOT_FOLDED_FLOP"].opps),
            (1, 4),
            "H1 checked Turn=true, H4 folded Flop=false!"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn v5060_a2_multiway_fold_to_xr_and_b1_split_sidepot_wsd_wwsf() {
        let dir = temp_db_dir("v5060_a2_b1");
        let _ = std::fs::remove_dir_all(&dir);
        let mut db = Database::open_or_create(&dir).unwrap();
        let bb = 10_000;

        // 1) A2 Positive (#1005 style): O1(BB).x -> O2(UTG).x -> H(BTN).b -> O1(BB).r -> O2(UTG).f -> H(BTN).f
        let h_a2_pos = mk_hand(
            "a2_pos",
            1_700_001_001,
            Room::PokerStars,
            GameFormat::Cash,
            bb,
            vec![
                seat(1, "Hero", 100 * bb, "Kd Td"),
                seat(2, "SbV", 100 * bb, ""),
                seat(3, "BbV", 100 * bb, ""),
                seat(4, "UtgV", 100 * bb, ""),
            ],
            vec![
                RawEvent::simple(2, Street::Preflop, ActionKind::PostSb, bb / 2),
                RawEvent::simple(3, Street::Preflop, ActionKind::PostBb, bb),
                raise_ev(4, Street::Preflop, 3 * bb),
                raise_ev(1, Street::Preflop, 9 * bb),
                RawEvent::simple(2, Street::Preflop, ActionKind::Call, 8 * bb + bb / 2),
                RawEvent::simple(3, Street::Preflop, ActionKind::Fold, 0),
                RawEvent::simple(4, Street::Preflop, ActionKind::Call, 6 * bb),
                RawEvent::simple(2, Street::Flop, ActionKind::Check, 0),
                RawEvent::simple(4, Street::Flop, ActionKind::Check, 0),
                RawEvent::simple(1, Street::Flop, ActionKind::Bet, 8 * bb),
                raise_ev(2, Street::Flop, 24 * bb),
                RawEvent::simple(4, Street::Flop, ActionKind::Fold, 0),
                RawEvent::simple(1, Street::Flop, ActionKind::Fold, 0),
                RawEvent::simple(2, Street::Flop, ActionKind::UncalledReturn, 16 * bb),
                RawEvent::simple(2, Street::Flop, ActionKind::Collect, 44 * bb),
            ],
            "8s 3d Qd",
            0,
        );

        // 2) A2 Negative 1 (IP raise, NOT a check-raise): BbV checks, Hero(Utg) bets, Btn raises, Hero folds -> 0 opps
        let h_a2_ip = mk_hand(
            "a2_ip_raise",
            1_700_001_002,
            Room::PokerStars,
            GameFormat::Cash,
            bb,
            vec![
                seat(1, "BtnV", 100 * bb, ""),
                seat(2, "SbV", 100 * bb, ""),
                seat(3, "BbV", 100 * bb, ""),
                seat(4, "Hero", 100 * bb, "Ah Qh"),
            ],
            vec![
                RawEvent::simple(2, Street::Preflop, ActionKind::PostSb, bb / 2),
                RawEvent::simple(3, Street::Preflop, ActionKind::PostBb, bb),
                raise_ev(4, Street::Preflop, 3 * bb),
                RawEvent::simple(1, Street::Preflop, ActionKind::Call, 3 * bb),
                RawEvent::simple(2, Street::Preflop, ActionKind::Fold, 0),
                RawEvent::simple(3, Street::Preflop, ActionKind::Call, 2 * bb),
                RawEvent::simple(3, Street::Flop, ActionKind::Check, 0),
                RawEvent::simple(4, Street::Flop, ActionKind::Bet, 3 * bb),
                raise_ev(1, Street::Flop, 9 * bb),
                RawEvent::simple(3, Street::Flop, ActionKind::Fold, 0),
                RawEvent::simple(4, Street::Flop, ActionKind::Fold, 0),
                RawEvent::simple(1, Street::Flop, ActionKind::UncalledReturn, 6 * bb),
                RawEvent::simple(1, Street::Flop, ActionKind::Collect, 15 * bb + bb / 2),
            ],
            "2c 7h 9s",
            0,
        );

        // 3) A2 Negative 2 (3-bet after check-raise): BbV.x -> Hero(Utg).b -> BbV.r -> BtnV.r -> Hero folds -> 0 opps
        let h_a2_3bet = mk_hand(
            "a2_3bet",
            1_700_001_003,
            Room::PokerStars,
            GameFormat::Cash,
            bb,
            vec![
                seat(1, "BtnV", 100 * bb, ""),
                seat(2, "SbV", 100 * bb, ""),
                seat(3, "BbV", 100 * bb, ""),
                seat(4, "Hero", 100 * bb, "As Ks"),
            ],
            vec![
                RawEvent::simple(2, Street::Preflop, ActionKind::PostSb, bb / 2),
                RawEvent::simple(3, Street::Preflop, ActionKind::PostBb, bb),
                raise_ev(4, Street::Preflop, 3 * bb),
                RawEvent::simple(1, Street::Preflop, ActionKind::Call, 3 * bb),
                RawEvent::simple(2, Street::Preflop, ActionKind::Fold, 0),
                RawEvent::simple(3, Street::Preflop, ActionKind::Call, 2 * bb),
                RawEvent::simple(3, Street::Flop, ActionKind::Check, 0),
                RawEvent::simple(4, Street::Flop, ActionKind::Bet, 3 * bb),
                raise_ev(3, Street::Flop, 9 * bb),
                raise_ev(1, Street::Flop, 25 * bb),
                RawEvent::simple(4, Street::Flop, ActionKind::Fold, 0),
                RawEvent::simple(3, Street::Flop, ActionKind::Fold, 0),
                RawEvent::simple(1, Street::Flop, ActionKind::UncalledReturn, 16 * bb),
                RawEvent::simple(1, Street::Flop, ActionKind::Collect, 30 * bb + bb / 2),
            ],
            "4c 8h Js",
            0,
        );

        // 4) B1 Split with rake (`net < 0`, `collected > 0`) -> WSD, WSD_ALL, W$SD, WWSF ALL 1!
        let bb_cny = 2 * bb;
        let h_b1_split = mk_hand(
            "b1_raked_split",
            1_700_001_004,
            Room::PokerStars,
            GameFormat::Cash,
            bb_cny,
            vec![
                seat(1, "Hero", 100 * bb_cny, "8c Ad"),
                seat(2, "SbV", 100 * bb_cny, ""),
                seat(3, "BbV", 100 * bb_cny, "5s Ac"),
            ],
            vec![
                RawEvent::simple(2, Street::Preflop, ActionKind::PostSb, 10_000),
                RawEvent::simple(3, Street::Preflop, ActionKind::PostBb, 20_000),
                raise_ev(1, Street::Preflop, 50_000),
                RawEvent::simple(2, Street::Preflop, ActionKind::Fold, 0),
                RawEvent::simple(3, Street::Preflop, ActionKind::Call, 30_000),
                RawEvent::simple(3, Street::Flop, ActionKind::Check, 0),
                RawEvent::simple(1, Street::Flop, ActionKind::Bet, 30_000),
                RawEvent::simple(3, Street::Flop, ActionKind::Call, 30_000),
                RawEvent::simple(3, Street::Turn, ActionKind::Check, 0),
                RawEvent::simple(1, Street::Turn, ActionKind::Check, 0),
                RawEvent::simple(3, Street::River, ActionKind::Check, 0),
                RawEvent::simple(1, Street::River, ActionKind::Check, 0),
                RawEvent::simple(1, Street::Showdown, ActionKind::Collect, 79_900),
                RawEvent::simple(3, Street::Showdown, ActionKind::Collect, 79_900),
            ],
            "4d 3d 3c Qh Js",
            10_200,
        );

        // 5) B1 Side-pot win where Hero loses bigger main pot (`net < 0`, `collected > 0`) -> SD win!
        let h_b1_sidepot = mk_hand(
            "b1_sidepot_win",
            1_700_001_005,
            Room::PokerStars,
            GameFormat::Cash,
            bb,
            vec![
                seat(1, "Hero", 20 * bb, "Qh Qs"),
                seat(2, "SbShort", 15 * bb, "Ah Ad"),
                seat(3, "BbCover", 20 * bb, "Jh Jd"),
            ],
            vec![
                RawEvent::simple(2, Street::Preflop, ActionKind::PostSb, bb / 2),
                RawEvent::simple(3, Street::Preflop, ActionKind::PostBb, bb),
                raise_ev(1, Street::Preflop, 3 * bb),
                RawEvent::simple(2, Street::Preflop, ActionKind::Call, 2 * bb + bb / 2),
                RawEvent::simple(3, Street::Preflop, ActionKind::Call, 2 * bb),
                RawEvent::simple(2, Street::Flop, ActionKind::AllIn, 12 * bb),
                RawEvent::simple(3, Street::Flop, ActionKind::AllIn, 17 * bb),
                RawEvent::simple(1, Street::Flop, ActionKind::Call, 17 * bb),
                RawEvent::simple(2, Street::Showdown, ActionKind::Collect, 45 * bb),
                RawEvent::simple(1, Street::Showdown, ActionKind::Collect, 10 * bb),
            ],
            "2c 5d 8h 9c Ks",
            0,
        );

        db.ingest_hands(
            "v5060_test",
            vec![h_a2_pos, h_a2_ip, h_a2_3bet, h_b1_split, h_b1_sidepot],
            vec![],
        )
        .unwrap();
        let hero_id = db.resolve_player_id(Room::PokerStars, "Hero").unwrap().unwrap();
        let reg = default_registry();
        let res = StatEngine::compute(
            &db,
            &reg,
            &Subject::player(hero_id),
            &QueryFilter::default(),
            &["FOLD_TO_XR_FLOP", "WSD", "WSD_ALL", "W$SD", "WWSF"],
        )
        .unwrap();

        assert_eq!((res["FOLD_TO_XR_FLOP"].actions, res["FOLD_TO_XR_FLOP"].opps), (1, 1));
        assert_eq!((res["WSD"].actions, res["WSD"].opps), (2, 2));
        assert_eq!((res["WSD_ALL"].actions, res["WSD_ALL"].opps), (2, 2));
        assert_eq!((res["W$SD"].actions, res["W$SD"].opps), (2, 2));
        assert_eq!((res["WWSF"].actions, res["WWSF"].opps), (2, 5));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn v5064_core_builtin_pack_is_clean_48_stats_with_mp_and_hu_isolation() {
        let core = core_builtin_pack();
        assert_eq!(core.len(), 53);
        assert_eq!(CORE_BUILTIN_STAT_IDS.len(), 53);
        for &id in CORE_BUILTIN_STAT_IDS {
            assert!(is_core_builtin_stat_id(id), "expected {id} in CORE_BUILTIN_STAT_IDS");
            assert!(core.get(id).is_some(), "missing {id} in core_builtin_pack()");
        }
        assert!(is_core_builtin_stat_id("vpip"));
        for required in [
            "RFI_EP_10M",
            "RFI_MP",
            "RFI_HU",
            "OPEN_SHOVE",
            "LIMP_FOLD",
            "LIMP_CALL",
            "LIMP_RAISE",
            "AFQ",
            "COLD_CALL",
            "ISO_RAISE",
            "BB_FOLD_VS_OPEN",
            "SB_3BET_VS_OPEN",
            "CBET_FLOP",
            "PROBE_RIVER",
            "FLOAT_TURN",
            "FLOAT_RIVER",
        ] {
            assert!(is_core_builtin_stat_id(required), "{required} expected in CORE_BUILTIN_STAT_IDS");
        }
        for removed in [
            "WTSD_ALL_FLOPS",
            "WSD_ALL",
            "VPIP_H2N",
            "LIMP_H2N",
            "RFI_EP",
            "RFI_UTG+2",
            "STEAL",
            "FOLD_TO_XR_FLOP",
        ] {
            assert!(!is_core_builtin_stat_id(removed), "{removed} must NOT be in CORE_BUILTIN_STAT_IDS");
            assert!(core.get(removed).is_none(), "{removed} must NOT be in core_builtin_pack()");
        }
    }

    #[test]
    fn v5064_builtin_canon_partition_probe_float_cold_call_limp_and_short_allin() {
        let dir = temp_db_dir("pd_stats_v5064_canon");
        let _ = std::fs::remove_dir_all(&dir);
        let mut db = Database::open_or_create(&dir).unwrap();
        let bb = 10_000;

        // 1) HU open: must map to RFI_HU ONLY (never RFI_SB or STEAL); BB facing HU open must NOT enter BB_*_VS_STEAL / BB_*_VS_OPEN / Fold BB to Open
        let h_hu = mk_hand(
            "canon_hu",
            1_746_000_001,
            Room::PokerStars,
            GameFormat::Cash,
            bb,
            vec![seat(1, "HuHero", 1_000_000, ""), seat(2, "HuBb", 1_000_000, "")],
            vec![
                RawEvent::simple(1, Street::Preflop, ActionKind::PostSb, 5_000),
                RawEvent::simple(2, Street::Preflop, ActionKind::PostBb, 10_000),
                raise_ev(1, Street::Preflop, 25_000),
                RawEvent::simple(2, Street::Preflop, ActionKind::Fold, 0),
                RawEvent::simple(1, Street::Preflop, ActionKind::UncalledReturn, 15_000),
                RawEvent::simple(1, Street::Preflop, ActionKind::Collect, 20_000),
            ],
            "",
            0,
        );

        // 2) 7-max open from seat 1 -> RFI_MP (== RFI_UTG+2 alias), 6-max open from seat 1 -> RFI_LJ; BTN calls (Cold Call), BB calls (NOT Cold Call!)
        let h_7m = mk_hand(
            "canon_7m",
            1_746_000_002,
            Room::PokerStars,
            GameFormat::Cash,
            bb,
            vec![
                seat(1, "BtnCc", 1_000_000, ""),
                seat(2, "SbF", 1_000_000, ""),
                seat(3, "BbDef", 1_000_000, ""),
                seat(4, "MpOpen", 1_000_000, ""),
                seat(5, "LjF", 1_000_000, ""),
                seat(6, "HjF", 1_000_000, ""),
                seat(7, "CoF", 1_000_000, ""),
            ],
            vec![
                RawEvent::simple(2, Street::Preflop, ActionKind::PostSb, 5_000),
                RawEvent::simple(3, Street::Preflop, ActionKind::PostBb, 10_000),
                raise_ev(4, Street::Preflop, 25_000),
                RawEvent::simple(5, Street::Preflop, ActionKind::Fold, 0),
                RawEvent::simple(6, Street::Preflop, ActionKind::Fold, 0),
                RawEvent::simple(7, Street::Preflop, ActionKind::Fold, 0),
                RawEvent::simple(1, Street::Preflop, ActionKind::Call, 25_000),
                RawEvent::simple(2, Street::Preflop, ActionKind::Fold, 0),
                RawEvent::simple(3, Street::Preflop, ActionKind::Call, 15_000),
                RawEvent::simple(4, Street::Flop, ActionKind::Bet, 40_000),
                RawEvent::simple(1, Street::Flop, ActionKind::Fold, 0),
                RawEvent::simple(3, Street::Flop, ActionKind::Fold, 0),
                RawEvent::simple(4, Street::Flop, ActionKind::UncalledReturn, 40_000),
                RawEvent::simple(4, Street::Flop, ActionKind::Collect, 80_000),
            ],
            "As Kd 7c",
            0,
        );

        // 3) Probe River positive (OOP Hero calls PFA flop CBet, turn check-check, river Hero bets OOP)
        let h_probe_riv_ok = mk_hand(
            "canon_probe_riv_ok",
            1_746_000_003,
            Room::PokerStars,
            GameFormat::Cash,
            bb,
            vec![
                seat(1, "PfaCo", 1_000_000, ""),
                seat(2, "SbF2", 1_000_000, ""),
                seat(3, "ProbeRivHero", 1_000_000, ""),
            ],
            vec![
                RawEvent::simple(2, Street::Preflop, ActionKind::PostSb, 5_000),
                RawEvent::simple(3, Street::Preflop, ActionKind::PostBb, 10_000),
                raise_ev(1, Street::Preflop, 25_000),
                RawEvent::simple(2, Street::Preflop, ActionKind::Fold, 0),
                RawEvent::simple(3, Street::Preflop, ActionKind::Call, 15_000),
                RawEvent::simple(3, Street::Flop, ActionKind::Check, 0),
                RawEvent::simple(1, Street::Flop, ActionKind::Bet, 25_000),
                RawEvent::simple(3, Street::Flop, ActionKind::Call, 25_000),
                RawEvent::simple(3, Street::Turn, ActionKind::Check, 0),
                RawEvent::simple(1, Street::Turn, ActionKind::Check, 0),
                RawEvent::simple(3, Street::River, ActionKind::Bet, 60_000),
                RawEvent::simple(1, Street::River, ActionKind::Fold, 0),
                RawEvent::simple(3, Street::River, ActionKind::UncalledReturn, 60_000),
                RawEvent::simple(3, Street::River, ActionKind::Collect, 105_000),
            ],
            "As Kd 7c 2s 9h",
            0,
        );

        // 4) XXB OOP (Flop check-check, Turn check-check, River OOP Hero bets) -> Probe Turn missed, NOT Probe River!
        let h_xxb_not_probe_riv = mk_hand(
            "canon_xxb_not_probe",
            1_746_000_004,
            Room::PokerStars,
            GameFormat::Cash,
            bb,
            vec![
                seat(1, "PfaCo2", 1_000_000, ""),
                seat(2, "SbF3", 1_000_000, ""),
                seat(3, "XxbHero", 1_000_000, ""),
            ],
            vec![
                RawEvent::simple(2, Street::Preflop, ActionKind::PostSb, 5_000),
                RawEvent::simple(3, Street::Preflop, ActionKind::PostBb, 10_000),
                raise_ev(1, Street::Preflop, 25_000),
                RawEvent::simple(2, Street::Preflop, ActionKind::Fold, 0),
                RawEvent::simple(3, Street::Preflop, ActionKind::Call, 15_000),
                RawEvent::simple(3, Street::Flop, ActionKind::Check, 0),
                RawEvent::simple(1, Street::Flop, ActionKind::Check, 0),
                RawEvent::simple(3, Street::Turn, ActionKind::Check, 0),
                RawEvent::simple(1, Street::Turn, ActionKind::Check, 0),
                RawEvent::simple(3, Street::River, ActionKind::Bet, 40_000),
                RawEvent::simple(1, Street::River, ActionKind::Fold, 0),
                RawEvent::simple(3, Street::River, ActionKind::UncalledReturn, 40_000),
                RawEvent::simple(3, Street::River, ActionKind::Collect, 55_000),
            ],
            "As Kd 7c 2s 9h",
            0,
        );

        // 5) Hero donks Flop (becomes aggregator!), Turn check-check, River Hero bets OOP -> MUST NOT count as Probe River!
        let h_donk_flop_not_probe_riv = mk_hand(
            "canon_donk_not_probe",
            1_746_000_005,
            Room::PokerStars,
            GameFormat::Cash,
            bb,
            vec![
                seat(1, "PfaCo3", 1_000_000, ""),
                seat(2, "SbF4", 1_000_000, ""),
                seat(3, "DonkRivHero", 1_000_000, ""),
            ],
            vec![
                RawEvent::simple(2, Street::Preflop, ActionKind::PostSb, 5_000),
                RawEvent::simple(3, Street::Preflop, ActionKind::PostBb, 10_000),
                raise_ev(1, Street::Preflop, 25_000),
                RawEvent::simple(2, Street::Preflop, ActionKind::Fold, 0),
                RawEvent::simple(3, Street::Preflop, ActionKind::Call, 15_000),
                RawEvent::simple(3, Street::Flop, ActionKind::Bet, 30_000),
                RawEvent::simple(1, Street::Flop, ActionKind::Call, 30_000),
                RawEvent::simple(3, Street::Turn, ActionKind::Check, 0),
                RawEvent::simple(1, Street::Turn, ActionKind::Check, 0),
                RawEvent::simple(3, Street::River, ActionKind::Bet, 70_000),
                RawEvent::simple(1, Street::River, ActionKind::Fold, 0),
                RawEvent::simple(3, Street::River, ActionKind::UncalledReturn, 70_000),
                RawEvent::simple(3, Street::River, ActionKind::Collect, 115_000),
            ],
            "As Kd 7c 2s 9h",
            0,
        );

        // 6) Float Turn + Float River (IP Hero calls PFA bet, PFA checks next street, Hero bets IP)
        let h_float_turn = mk_hand(
            "canon_float_turn",
            1_746_000_006,
            Room::PokerStars,
            GameFormat::Cash,
            bb,
            vec![
                seat(1, "FloatHero", 1_000_000, ""),
                seat(2, "SbF5", 1_000_000, ""),
                seat(3, "PfaBb", 1_000_000, ""),
                seat(4, "PfaCoIp", 1_000_000, ""),
            ],
            vec![
                RawEvent::simple(2, Street::Preflop, ActionKind::PostSb, 5_000),
                RawEvent::simple(3, Street::Preflop, ActionKind::PostBb, 10_000),
                raise_ev(4, Street::Preflop, 25_000),
                RawEvent::simple(1, Street::Preflop, ActionKind::Call, 25_000),
                RawEvent::simple(2, Street::Preflop, ActionKind::Fold, 0),
                RawEvent::simple(3, Street::Preflop, ActionKind::Fold, 0),
                RawEvent::simple(4, Street::Flop, ActionKind::Bet, 30_000),
                RawEvent::simple(1, Street::Flop, ActionKind::Call, 30_000),
                RawEvent::simple(4, Street::Turn, ActionKind::Check, 0),
                RawEvent::simple(1, Street::Turn, ActionKind::Bet, 65_000),
                RawEvent::simple(4, Street::Turn, ActionKind::Fold, 0),
                RawEvent::simple(1, Street::Turn, ActionKind::UncalledReturn, 65_000),
                RawEvent::simple(1, Street::Turn, ActionKind::Collect, 125_000),
            ],
            "As Kd 7c 2s",
            0,
        );

        let h_float_river = mk_hand(
            "canon_float_river",
            1_746_000_007,
            Room::PokerStars,
            GameFormat::Cash,
            bb,
            vec![
                seat(1, "FloatHero", 1_000_000, ""),
                seat(2, "SbF6", 1_000_000, ""),
                seat(3, "PfaBb2", 1_000_000, ""),
                seat(4, "PfaCoIp2", 1_000_000, ""),
            ],
            vec![
                RawEvent::simple(2, Street::Preflop, ActionKind::PostSb, 5_000),
                RawEvent::simple(3, Street::Preflop, ActionKind::PostBb, 10_000),
                raise_ev(4, Street::Preflop, 25_000),
                RawEvent::simple(1, Street::Preflop, ActionKind::Call, 25_000),
                RawEvent::simple(2, Street::Preflop, ActionKind::Fold, 0),
                RawEvent::simple(3, Street::Preflop, ActionKind::Fold, 0),
                RawEvent::simple(4, Street::Flop, ActionKind::Bet, 30_000),
                RawEvent::simple(1, Street::Flop, ActionKind::Call, 30_000),
                RawEvent::simple(4, Street::Turn, ActionKind::Bet, 80_000),
                RawEvent::simple(1, Street::Turn, ActionKind::Call, 80_000),
                RawEvent::simple(4, Street::River, ActionKind::Check, 0),
                RawEvent::simple(1, Street::River, ActionKind::Bet, 150_000),
                RawEvent::simple(4, Street::River, ActionKind::Fold, 0),
                RawEvent::simple(1, Street::River, ActionKind::UncalledReturn, 150_000),
                RawEvent::simple(1, Street::River, ActionKind::Collect, 285_000),
            ],
            "As Kd 7c 2s 9h",
            0,
        );

        // 7) Limp 1bb stack fold -> NOT LIMP (no lookahead!), AND Turn bet-call-raise-fold -> Fold Turn + Call Turn + Raise Turn <= 100%
        let h_limp_1bb_fold = mk_hand(
            "canon_limp_1bb_fold",
            1_746_000_008,
            Room::PokerStars,
            GameFormat::Mtt,
            bb,
            vec![
                seat(1, "Limp1bbFolder", 10_000, ""),
                seat(2, "SbL", 1_000_000, ""),
                seat(3, "BbL", 1_000_000, ""),
            ],
            vec![
                RawEvent::simple(2, Street::Preflop, ActionKind::PostSb, 5_000),
                RawEvent::simple(3, Street::Preflop, ActionKind::PostBb, 10_000),
                RawEvent::simple(1, Street::Preflop, ActionKind::Fold, 0),
                RawEvent::simple(2, Street::Preflop, ActionKind::Fold, 0),
                RawEvent::simple(3, Street::Preflop, ActionKind::Collect, 15_000),
            ],
            "",
            0,
        );

        let h_turn_call_then_fold = mk_hand(
            "canon_turn_call_then_fold",
            1_746_000_009,
            Room::PokerStars,
            GameFormat::Cash,
            bb,
            vec![
                seat(1, "BtnAggr", 1_000_000, ""),
                seat(2, "SbTr", 1_000_000, ""),
                seat(3, "TurnCallFoldHero", 1_000_000, ""),
            ],
            vec![
                RawEvent::simple(2, Street::Preflop, ActionKind::PostSb, 5_000),
                RawEvent::simple(3, Street::Preflop, ActionKind::PostBb, 10_000),
                raise_ev(1, Street::Preflop, 25_000),
                RawEvent::simple(2, Street::Preflop, ActionKind::Call, 20_000),
                RawEvent::simple(3, Street::Preflop, ActionKind::Call, 15_000),
                RawEvent::simple(2, Street::Flop, ActionKind::Check, 0),
                RawEvent::simple(3, Street::Flop, ActionKind::Check, 0),
                RawEvent::simple(1, Street::Flop, ActionKind::Check, 0),
                RawEvent::simple(2, Street::Turn, ActionKind::Check, 0),
                RawEvent::simple(3, Street::Turn, ActionKind::Check, 0),
                RawEvent::simple(1, Street::Turn, ActionKind::Bet, 40_000),
                raise_ev(2, Street::Turn, 140_000),
                RawEvent::simple(3, Street::Turn, ActionKind::Call, 140_000),
                raise_ev(1, Street::Turn, 350_000),
                RawEvent::simple(2, Street::Turn, ActionKind::Fold, 0),
                RawEvent::simple(3, Street::Turn, ActionKind::Fold, 0),
                RawEvent::simple(1, Street::Turn, ActionKind::UncalledReturn, 210_000),
                RawEvent::simple(1, Street::Turn, ActionKind::Collect, 495_000),
            ],
            "As Kd 7c 2s",
            0,
        );

        // 8) Postflop incomplete `<1bb` short all-in before Hero -> MUST NOT give Hero false `first_to_bet` / `CBET_FLOP` / `opp_checked_before`
        let h_postflop_short_ai = mk_hand(
            "canon_postflop_short_ai",
            1_746_000_010,
            Room::PokerStars,
            GameFormat::Mtt,
            bb,
            vec![
                seat(1, "PostShortOpp", 30_000, ""),
                seat(2, "SbS", 1_000_000, ""),
                seat(3, "PfaPostShortHero", 1_000_000, ""),
            ],
            vec![
                RawEvent::simple(2, Street::Preflop, ActionKind::PostSb, 5_000),
                RawEvent::simple(3, Street::Preflop, ActionKind::PostBb, 10_000),
                RawEvent::simple(1, Street::Preflop, ActionKind::Call, 10_000),
                RawEvent::simple(2, Street::Preflop, ActionKind::Fold, 0),
                raise_ev(3, Street::Preflop, 25_000),
                RawEvent::simple(1, Street::Preflop, ActionKind::Call, 15_000),
                RawEvent::simple(3, Street::Flop, ActionKind::Check, 0),
                RawEvent::simple(1, Street::Flop, ActionKind::AllIn, 5_000),
                RawEvent::simple(3, Street::Flop, ActionKind::Call, 5_000),
                RawEvent::simple(3, Street::Showdown, ActionKind::Collect, 65_000),
            ],
            "As Kd 7c 2s 9h",
            0,
        );
        // Better short-AI OOP before Hero: OOP all-in 0.5bb -> IP PFA Hero acts after!
        let h_postflop_short_ai_oop = mk_hand(
            "canon_postflop_short_ai_oop",
            1_746_000_011,
            Room::PokerStars,
            GameFormat::Mtt,
            bb,
            vec![
                seat(1, "PfaIpShortHero", 1_000_000, ""),
                seat(2, "SbS2", 1_000_000, ""),
                seat(3, "BbShortOpp", 30_000, ""),
            ],
            vec![
                RawEvent::simple(2, Street::Preflop, ActionKind::PostSb, 5_000),
                RawEvent::simple(3, Street::Preflop, ActionKind::PostBb, 10_000),
                raise_ev(1, Street::Preflop, 25_000),
                RawEvent::simple(2, Street::Preflop, ActionKind::Fold, 0),
                RawEvent::simple(3, Street::Preflop, ActionKind::Call, 15_000),
                RawEvent::simple(3, Street::Flop, ActionKind::AllIn, 5_000),
                RawEvent::simple(1, Street::Flop, ActionKind::Call, 5_000),
                RawEvent::simple(1, Street::Showdown, ActionKind::Collect, 65_000),
            ],
            "As Kd 7c 2s 9h",
            0,
        );

        // 9) 6-max LJ open -> RFI_LJ == (1, 1), BB defends heads-up (no callers) -> BB_CALL_VS_OPEN == (1, 1), COLD_CALL == 0
        let h_6m_bb_defend = mk_hand(
            "canon_6m_bb_defend",
            1_746_000_012,
            Room::PokerStars,
            GameFormat::Cash,
            bb,
            vec![
                seat(1, "BtnF6", 1_000_000, ""),
                seat(2, "SbF6b", 1_000_000, ""),
                seat(3, "BbCleanDef", 1_000_000, ""),
                seat(4, "LjOpen", 1_000_000, ""),
                seat(5, "HjF6", 1_000_000, ""),
                seat(6, "CoF6", 1_000_000, ""),
            ],
            vec![
                RawEvent::simple(2, Street::Preflop, ActionKind::PostSb, 5_000),
                RawEvent::simple(3, Street::Preflop, ActionKind::PostBb, 10_000),
                raise_ev(4, Street::Preflop, 25_000),
                RawEvent::simple(5, Street::Preflop, ActionKind::Fold, 0),
                RawEvent::simple(6, Street::Preflop, ActionKind::Fold, 0),
                RawEvent::simple(1, Street::Preflop, ActionKind::Fold, 0),
                RawEvent::simple(2, Street::Preflop, ActionKind::Fold, 0),
                RawEvent::simple(3, Street::Preflop, ActionKind::Call, 15_000),
                RawEvent::simple(3, Street::Flop, ActionKind::Check, 0),
                RawEvent::simple(4, Street::Flop, ActionKind::Bet, 25_000),
                RawEvent::simple(3, Street::Flop, ActionKind::Fold, 0),
                RawEvent::simple(4, Street::Flop, ActionKind::UncalledReturn, 25_000),
                RawEvent::simple(4, Street::Flop, ActionKind::Collect, 55_000),
            ],
            "As Kd 7c",
            0,
        );

        db.ingest_hands(
            "v5064_canon.txt",
            vec![
                h_hu,
                h_7m,
                h_probe_riv_ok,
                h_xxb_not_probe_riv,
                h_donk_flop_not_probe_riv,
                h_float_turn,
                h_float_river,
                h_limp_1bb_fold,
                h_turn_call_then_fold,
                h_postflop_short_ai,
                h_postflop_short_ai_oop,
                h_6m_bb_defend,
                // 10) 6-max UTG straddle hand folding around to BB:
                //     Even though PostStraddle leaves NBets == 0 and ToCallBb > 0, BB facing a straddle is NOT RFI.
                mk_hand(
                    "canon_6m_straddle_bb",
                    1_746_000_013,
                    Room::PokerStars,
                    GameFormat::Cash,
                    bb,
                    vec![
                        seat(1, "BtnStr", 1_000_000, ""),
                        seat(2, "SbStr", 1_000_000, ""),
                        seat(3, "BbStrHero", 1_000_000, ""),
                        seat(4, "UtgStr", 1_000_000, ""),
                        seat(5, "HjStr", 1_000_000, ""),
                        seat(6, "CoStr", 1_000_000, ""),
                    ],
                    vec![
                        RawEvent::simple(2, Street::Preflop, ActionKind::PostSb, 5_000),
                        RawEvent::simple(3, Street::Preflop, ActionKind::PostBb, 10_000),
                        RawEvent::simple(4, Street::Preflop, ActionKind::PostStraddle, 20_000),
                        RawEvent::simple(5, Street::Preflop, ActionKind::Fold, 0),
                        RawEvent::simple(6, Street::Preflop, ActionKind::Fold, 0),
                        RawEvent::simple(1, Street::Preflop, ActionKind::Fold, 0),
                        RawEvent::simple(2, Street::Preflop, ActionKind::Fold, 0),
                        raise_ev(3, Street::Preflop, 50_000),
                        RawEvent::simple(4, Street::Preflop, ActionKind::Fold, 0),
                        RawEvent::simple(3, Street::Preflop, ActionKind::UncalledReturn, 30_000),
                        RawEvent::simple(3, Street::Preflop, ActionKind::Collect, 45_000),
                    ],
                    "",
                    0,
                ),
                // 11) 2-seat HU straddle hand: BB facing straddle must NOT enter RFI or RFI_HU
                mk_hand(
                    "canon_hu_straddle_bb",
                    1_746_000_014,
                    Room::PokerStars,
                    GameFormat::Cash,
                    bb,
                    vec![
                        seat(1, "SbHuStr", 1_000_000, ""),
                        seat(2, "BbHuStrHero", 1_000_000, ""),
                    ],
                    vec![
                        RawEvent::simple(1, Street::Preflop, ActionKind::PostSb, 5_000),
                        RawEvent::simple(2, Street::Preflop, ActionKind::PostBb, 10_000),
                        RawEvent::simple(1, Street::Preflop, ActionKind::PostStraddle, 20_000),
                        raise_ev(2, Street::Preflop, 50_000),
                        RawEvent::simple(1, Street::Preflop, ActionKind::Fold, 0),
                        RawEvent::simple(2, Street::Preflop, ActionKind::UncalledReturn, 30_000),
                        RawEvent::simple(2, Street::Preflop, ActionKind::Collect, 45_000),
                    ],
                    "",
                    0,
                ),
            ],
            vec![],
        )
        .unwrap();

        let reg = default_registry();
        let qf = QueryFilter::new();
        let pid = |name: &str| db.resolve_player_id(Room::PokerStars, name).unwrap().unwrap();

        // Pool RFI partition closure: sum(RFI_EP1..RFI_SB + RFI_HU) == RFI (with EP1/EP2/MP legacy alias parity)
        let r_pool = StatEngine::compute(
            &db,
            &reg,
            &Subject::AllPlayers,
            &qf,
            &[
                "RFI", "RFI_EP1", "RFI_EP2", "RFI_MP", "RFI_LJ", "RFI_HJ", "RFI_CO", "RFI_BTN",
                "RFI_SB", "RFI_HU",
            ],
        )
        .unwrap();
        let sum_pos_opps: u64 = [
            "RFI_EP1", "RFI_EP2", "RFI_MP", "RFI_LJ", "RFI_HJ", "RFI_CO", "RFI_BTN", "RFI_SB",
            "RFI_HU",
        ]
        .iter()
        .map(|k| r_pool[*k].opps)
        .sum();
        let sum_pos_acts: u64 = [
            "RFI_EP1", "RFI_EP2", "RFI_MP", "RFI_LJ", "RFI_HJ", "RFI_CO", "RFI_BTN", "RFI_SB",
            "RFI_HU",
        ]
        .iter()
        .map(|k| r_pool[*k].actions)
        .sum();
        assert_eq!((sum_pos_opps, sum_pos_acts), (r_pool["RFI"].opps, r_pool["RFI"].actions));

        // HU blind exclusion
        let r_hu_bb = StatEngine::compute(
            &db,
            &reg,
            &Subject::player(pid("HuBb")),
            &qf,
            &["BB_FOLD_VS_STEAL", "BB_FOLD_VS_OPEN", "Fold BB to Open"],
        )
        .unwrap();
        for (id, st) in &r_hu_bb {
            assert_eq!(st.opps, 0, "HU hand must be excluded from {id}");
        }

        // Cold Call excludes BB defense while counting BTN cold call; BB defense with caller != no-caller BB_CALL_VS_OPEN
        let r_btn_cc = StatEngine::compute(&db, &reg, &Subject::player(pid("BtnCc")), &qf, &["COLD_CALL", "Cold Call"]).unwrap();
        assert_eq!((r_btn_cc["COLD_CALL"].opps, r_btn_cc["COLD_CALL"].actions), (1, 1));
        assert_eq!((r_btn_cc["Cold Call"].opps, r_btn_cc["Cold Call"].actions), (1, 1));
        let r_bb_def = StatEngine::compute(&db, &reg, &Subject::player(pid("BbDef")), &qf, &["COLD_CALL", "Cold Call", "BB_CALL_VS_OPEN"]).unwrap();
        assert_eq!(r_bb_def["COLD_CALL"].opps, 0, "BB defense must NOT count in COLD_CALL");
        assert_eq!(r_bb_def["Cold Call"].opps, 0);
        assert_eq!(r_bb_def["BB_CALL_VS_OPEN"].opps, 0, "BB defense after cold-caller must NOT enter no-caller BB_CALL_VS_OPEN");
        let r_bb_clean = StatEngine::compute(&db, &reg, &Subject::player(pid("BbCleanDef")), &qf, &["COLD_CALL", "Cold Call", "BB_CALL_VS_OPEN"]).unwrap();
        assert_eq!(r_bb_clean["COLD_CALL"].opps, 0, "BB defense must NOT count in COLD_CALL");
        assert_eq!((r_bb_clean["BB_CALL_VS_OPEN"].opps, r_bb_clean["BB_CALL_VS_OPEN"].actions), (1, 1));
        let r_lj = StatEngine::compute(&db, &reg, &Subject::player(pid("LjOpen")), &qf, &["RFI_LJ", "RFI_MP"]).unwrap();
        assert_eq!((r_lj["RFI_LJ"].opps, r_lj["RFI_LJ"].actions), (1, 1));
        assert_eq!(r_lj["RFI_MP"].opps, 0);

        // Probe River positive vs XXB / Hero-donk exclusions
        let r_pr_ok = StatEngine::compute(&db, &reg, &Subject::player(pid("ProbeRivHero")), &qf, &["PROBE_RIVER", "Probe River"]).unwrap();
        assert_eq!((r_pr_ok["PROBE_RIVER"].opps, r_pr_ok["PROBE_RIVER"].actions), (1, 1));
        let r_xxb = StatEngine::compute(&db, &reg, &Subject::player(pid("XxbHero")), &qf, &["PROBE_TURN", "PROBE_RIVER", "Probe River"]).unwrap();
        assert_eq!((r_xxb["PROBE_TURN"].opps, r_xxb["PROBE_TURN"].actions), (1, 0));
        assert_eq!(r_xxb["PROBE_RIVER"].opps, 0, "XXB must NOT count as PROBE_RIVER");
        let r_donk_pr = StatEngine::compute(&db, &reg, &Subject::player(pid("DonkRivHero")), &qf, &["PROBE_RIVER", "Probe River"]).unwrap();
        assert_eq!(r_donk_pr["PROBE_RIVER"].opps, 0, "Hero flop donk must NOT count as PROBE_RIVER");

        // Float Turn & Float River positive
        let r_float = StatEngine::compute(&db, &reg, &Subject::player(pid("FloatHero")), &qf, &["FLOAT_TURN", "Float Turn", "FLOAT_RIVER", "Float River"]).unwrap();
        assert_eq!((r_float["FLOAT_TURN"].opps, r_float["FLOAT_TURN"].actions), (1, 1));
        assert_eq!((r_float["FLOAT_RIVER"].opps, r_float["FLOAT_RIVER"].actions), (1, 1));

        // Limp 1bb folder excluded without lookahead
        let r_limp1 = StatEngine::compute(&db, &reg, &Subject::player(pid("Limp1bbFolder")), &qf, &["LIMP", "Limp"]).unwrap();
        assert_eq!(r_limp1["LIMP"].opps, 0, "1bb stack fold must also be excluded from LIMP");

        // Turn Fold + Call + Raise <= 100% (`every_decision=true`)
        let r_turn_fcr = StatEngine::compute(&db, &reg, &Subject::player(pid("TurnCallFoldHero")), &qf, &["Fold Turn", "Call Turn", "Raise Turn"]).unwrap();
        assert_eq!((r_turn_fcr["Call Turn"].opps, r_turn_fcr["Call Turn"].actions), (2, 1));
        assert_eq!((r_turn_fcr["Fold Turn"].opps, r_turn_fcr["Fold Turn"].actions), (2, 1));
        let fcr_sum = r_turn_fcr["Fold Turn"].pct.unwrap_or(0.0)
            + r_turn_fcr["Call Turn"].pct.unwrap_or(0.0)
            + r_turn_fcr["Raise Turn"].pct.unwrap_or(0.0);
        assert!(fcr_sum <= 100.01, "Turn Fold+Call+Raise must not exceed 100% (got {fcr_sum})");

        // Postflop <1bb incomplete all-in does NOT trigger CBET_FLOP / BET_FLOP
        let r_short_post = StatEngine::compute(&db, &reg, &Subject::player(pid("PfaIpShortHero")), &qf, &["CBET_FLOP", "BET_FLOP", "Bet vs Opp Check Flop"]).unwrap();
        assert_eq!(r_short_post["CBET_FLOP"].opps, 0);
        assert_eq!(r_short_post["BET_FLOP"].opps, 0);
        assert_eq!(r_short_post["Bet vs Opp Check Flop"].opps, 0);

        // Straddle folded to BB must NOT enter RFI or RFI_HU (keeps exact RFI == sum(RFI_pos) + RFI_HU closure)
        let r_bb_str = StatEngine::compute(&db, &reg, &Subject::player(pid("BbStrHero")), &qf, &["RFI"]).unwrap();
        assert_eq!(r_bb_str["RFI"].opps, 0, "BB facing straddle must be excluded from RFI");
        let r_hu_bb_str = StatEngine::compute(
            &db,
            &reg,
            &Subject::player(pid("BbHuStrHero")),
            &qf,
            &["RFI", "RFI_HU"],
        )
        .unwrap();
        assert_eq!(r_hu_bb_str["RFI"].opps, 0, "HU BB facing straddle must be excluded from RFI");
        assert_eq!(r_hu_bb_str["RFI_HU"].opps, 0, "HU BB facing straddle must be excluded from RFI_HU");
        let ppack = crate::builtin_pack::portrait_cubes_pack();
        let r_hu_bb_portrait = StatEngine::compute(
            &db,
            &ppack.registry,
            &Subject::player(pid("BbHuStrHero")),
            &qf,
            &["RFI", "RFI HU"],
        )
        .unwrap();
        assert_eq!(r_hu_bb_portrait["RFI HU"].opps, 0, "portrait RFI HU must exclude HU BB straddle");

        // Custom spec "MP" maps cleanly to Position::Utg2 (aligned with built-in RFI_MP)
        let mp_spec_def = build_plain_stat_from_spec(&PlainBuilderSpec {
            id: Some("MP_CANON_TEST".into()),
            scope: Some("Preflop".into()),
            positions: vec!["MP".into()],
            ..Default::default()
        })
        .unwrap();
        assert_eq!(mp_spec_def.opp, Pred::HeroPosIn(pos_bit(Position::Utg2)));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn v5066_spin_builtin_stats_open_shove_and_limp_responses() {
        let dir = temp_db_dir("pd_stats_v5066_spin_stats");
        let _ = std::fs::remove_dir_all(&dir);
        let mut db = Database::open_or_create(&dir).unwrap();
        let bb = 10_000;

        // 1) 3-max BTN open-shoves 10bb -> OPEN_SHOVE=1/1, RFI=1/1; SB/BB fold
        let h_open_shove = mk_hand(
            "spin_open_shove",
            1_747_000_001,
            Room::PokerStars,
            GameFormat::BlastSpin,
            bb,
            vec![
                seat(1, "SpinHero", 100_000, "As Ah"),
                seat(2, "OppSb", 100_000, ""),
                seat(3, "OppBb", 100_000, ""),
            ],
            vec![
                RawEvent::simple(2, Street::Preflop, ActionKind::PostSb, 5_000),
                RawEvent::simple(3, Street::Preflop, ActionKind::PostBb, 10_000),
                RawEvent {
                    is_allin_marked: true,
                    ..RawEvent::simple(1, Street::Preflop, ActionKind::Raise, 100_000)
                },
                RawEvent::simple(2, Street::Preflop, ActionKind::Fold, 0),
                RawEvent::simple(3, Street::Preflop, ActionKind::Fold, 0),
                RawEvent::simple(1, Street::Preflop, ActionKind::UncalledReturn, 90_000),
                RawEvent::simple(1, Street::Preflop, ActionKind::Collect, 25_000),
            ],
            "",
            0,
        );

        // 2) HU SB limps 25bb -> BB iso-raises to 3.5bb -> SB folds (LIMP_FOLD=1/1, LIMP_CALL=0/1, LIMP_RAISE=0/1)
        let h_limp_fold = mk_hand(
            "spin_limp_fold",
            1_747_000_002,
            Room::PokerStars,
            GameFormat::BlastSpin,
            bb,
            vec![
                seat(1, "SpinHero", 250_000, "Kc 8d"),
                seat(2, "OppBb2", 250_000, ""),
            ],
            vec![
                RawEvent::simple(1, Street::Preflop, ActionKind::PostSb, 5_000),
                RawEvent::simple(2, Street::Preflop, ActionKind::PostBb, 10_000),
                RawEvent::simple(1, Street::Preflop, ActionKind::Call, 5_000),
                raise_ev(2, Street::Preflop, 35_000),
                RawEvent::simple(1, Street::Preflop, ActionKind::Fold, 0),
                RawEvent::simple(2, Street::Preflop, ActionKind::UncalledReturn, 25_000),
                RawEvent::simple(2, Street::Preflop, ActionKind::Collect, 20_000),
            ],
            "",
            0,
        );

        // 3) 3-max BTN limps -> BB iso-shoves ALL-IN covering BTN (Hero cannot raise!) -> BTN calls.
        //    Must count LIMP_CALL (+opp & +act), NOT dilute LIMP_RAISE opp (RaiseAvail == false)!
        let h_limp_call_vs_jam = mk_hand(
            "spin_limp_call_jam",
            1_747_000_003,
            Room::PokerStars,
            GameFormat::BlastSpin,
            bb,
            vec![
                seat(1, "SpinHero", 120_000, "Ad Qh"),
                seat(2, "OppSb3", 120_000, ""),
                seat(3, "OppBb3", 200_000, "9s 9c"),
            ],
            vec![
                RawEvent::simple(2, Street::Preflop, ActionKind::PostSb, 5_000),
                RawEvent::simple(3, Street::Preflop, ActionKind::PostBb, 10_000),
                RawEvent::simple(1, Street::Preflop, ActionKind::Call, 10_000),
                RawEvent::simple(2, Street::Preflop, ActionKind::Fold, 0),
                RawEvent {
                    is_allin_marked: true,
                    ..RawEvent::simple(3, Street::Preflop, ActionKind::Raise, 190_000)
                },
                RawEvent {
                    is_allin_marked: true,
                    ..RawEvent::simple(1, Street::Preflop, ActionKind::Call, 110_000)
                },
                RawEvent::simple(3, Street::Preflop, ActionKind::UncalledReturn, 80_000),
                RawEvent::simple(1, Street::River, ActionKind::Collect, 245_000),
            ],
            "Ah Kd 7c 4s 2d",
            0,
        );

        // 4) Cold-call open raise then fold to squeeze/3-bet MUST NOT count as LIMP_FOLD!
        let h_cc_fold = mk_hand(
            "spin_cc_fold",
            1_747_000_004,
            Room::PokerStars,
            GameFormat::BlastSpin,
            bb,
            vec![
                seat(1, "BtnOpen", 250_000, ""),
                seat(2, "SpinHero", 250_000, "Jd Ts"),
                seat(3, "BbSqueeze", 250_000, ""),
            ],
            vec![
                RawEvent::simple(2, Street::Preflop, ActionKind::PostSb, 5_000),
                RawEvent::simple(3, Street::Preflop, ActionKind::PostBb, 10_000),
                raise_ev(1, Street::Preflop, 25_000),
                RawEvent::simple(2, Street::Preflop, ActionKind::Call, 20_000),
                raise_ev(3, Street::Preflop, 90_000),
                RawEvent::simple(1, Street::Preflop, ActionKind::Fold, 0),
                RawEvent::simple(2, Street::Preflop, ActionKind::Fold, 0),
                RawEvent::simple(3, Street::Preflop, ActionKind::UncalledReturn, 65_000),
                RawEvent::simple(3, Street::Preflop, ActionKind::Collect, 75_000),
            ],
            "",
            0,
        );

        // 5) 3-max BTN limps -> BB raises non-allin -> BTN limp-raises!
        let h_limp_raise = mk_hand(
            "spin_limp_raise",
            1_747_000_005,
            Room::PokerStars,
            GameFormat::BlastSpin,
            bb,
            vec![
                seat(1, "SpinHero", 250_000, "Ac As"),
                seat(2, "OppSb5", 250_000, ""),
                seat(3, "OppBb5", 250_000, ""),
            ],
            vec![
                RawEvent::simple(2, Street::Preflop, ActionKind::PostSb, 5_000),
                RawEvent::simple(3, Street::Preflop, ActionKind::PostBb, 10_000),
                RawEvent::simple(1, Street::Preflop, ActionKind::Call, 10_000),
                RawEvent::simple(2, Street::Preflop, ActionKind::Fold, 0),
                raise_ev(3, Street::Preflop, 35_000),
                RawEvent {
                    is_allin_marked: true,
                    ..RawEvent::simple(1, Street::Preflop, ActionKind::Raise, 240_000)
                },
                RawEvent::simple(3, Street::Preflop, ActionKind::Fold, 0),
                RawEvent::simple(1, Street::Preflop, ActionKind::UncalledReturn, 215_000),
                RawEvent::simple(1, Street::Preflop, ActionKind::Collect, 75_000),
            ],
            "",
            0,
        );

        db.ingest_hands(
            "spin_stats.txt",
            vec![h_open_shove, h_limp_fold, h_limp_call_vs_jam, h_cc_fold, h_limp_raise],
            vec![],
        )
        .unwrap();
        let pid = db
            .list_players(None, Some("SpinHero"), 10, 0)
            .unwrap()
            .into_iter()
            .find(|p| p.name == "SpinHero")
            .unwrap()
            .player_id;

        let reg = core_builtin_pack();
        let res = StatEngine::compute(
            &db,
            &reg,
            &Subject::player(pid),
            &QueryFilter::new(),
            &["RFI", "OPEN_SHOVE", "LIMP", "LIMP_FOLD", "LIMP_CALL", "LIMP_RAISE"],
        )
        .unwrap();
        // Hero had 4 unopened/limp decision spots:
        // h_open_shove: BTN unopened -> RFI(1/1), OPEN_SHOVE(1/1)
        // h_limp_fold: HU SB unopened -> RFI(0/1), OPEN_SHOVE(0/1), LIMP(1/1)
        // h_limp_call_vs_jam: BTN unopened -> RFI(0/1), OPEN_SHOVE(0/1), LIMP(1/1)
        // h_limp_raise: BTN unopened -> RFI(0/1), OPEN_SHOVE(0/1), LIMP(1/1)
        // h_cc_fold: NOT unopened (faced open), NOT limp!
        assert_eq!((res["RFI"].opps, res["RFI"].actions), (4, 1));
        assert_eq!((res["OPEN_SHOVE"].opps, res["OPEN_SHOVE"].actions), (4, 1));
        assert_eq!((res["LIMP"].opps, res["LIMP"].actions), (4, 3));
        assert_eq!((res["LIMP_FOLD"].opps, res["LIMP_FOLD"].actions), (3, 1));
        assert_eq!((res["LIMP_CALL"].opps, res["LIMP_CALL"].actions), (3, 1));
        // Iso-shove hand excluded from LIMP_RAISE denominator -> only 2 opps (h_limp_fold, h_limp_raise)
        assert_eq!((res["LIMP_RAISE"].opps, res["LIMP_RAISE"].actions), (2, 1));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn v5077_positions_dead_sb_zero_sb_and_pf_rank() {
        let dir = temp_db_dir("pd_stats_v5077_dead_zero_sb");
        let _ = std::fs::remove_dir_all(&dir);
        let mut db = Database::open_or_create(&dir).unwrap();
        let bb = 10_000;

        // 1. 4-max DEAD_SB_HAND (`SB_ON_BTN`): seat 1 = BTN posts SB, seat 2 = BB posts BB, seat 3 = CO, seat 4 = HJ
        //    CO (OppCo) opens; Hero is BB; on Flop BTN (not Sb) must act LAST (be IP vs CO and BB).
        let h_dead_sb = mk_hand(
            "dead_sb_4max",
            1_748_000_001,
            Room::Poker888,
            GameFormat::Mtt,
            bb,
            vec![
                seat(1, "BtnPostsSb", 100 * bb, ""),
                seat(2, "HeroBb", 100 * bb, "Ah Qd"),
                seat(3, "HjFold", 100 * bb, ""),
                seat(4, "CoOpener", 100 * bb, ""),
            ],
            vec![
                RawEvent::simple(1, Street::Preflop, ActionKind::PostSb, 5_000),
                RawEvent::simple(2, Street::Preflop, ActionKind::PostBb, 10_000),
                RawEvent::simple(3, Street::Preflop, ActionKind::Fold, 0),
                raise_ev(4, Street::Preflop, 22_000),
                RawEvent::simple(1, Street::Preflop, ActionKind::Call, 17_000),
                RawEvent::simple(2, Street::Preflop, ActionKind::Call, 12_000),
                RawEvent::simple(2, Street::Flop, ActionKind::Check, 0),
                RawEvent::simple(4, Street::Flop, ActionKind::Check, 0),
                RawEvent::simple(1, Street::Flop, ActionKind::Bet, 30_000),
                RawEvent::simple(2, Street::Flop, ActionKind::Fold, 0),
                RawEvent::simple(4, Street::Flop, ActionKind::Fold, 0),
                RawEvent::simple(1, Street::Flop, ActionKind::UncalledReturn, 30_000),
                RawEvent::simple(1, Street::Showdown, ActionKind::Collect, 66_000),
            ],
            "Ks 7d 2c",
            0,
        );
        assert_ne!(h_dead_sb.players[1].rec.preflop_flags & pd_model::pf_flags::DEAD_SB_HAND, 0);

        // 2. 4-max Zero-SB (`!DEAD_SB_HAND`, no PostSb): seat 1 = BTN, seat 2 = SB (0), seat 3 = BB posts BB, seat 4 = Hero CO
        //    SB must act FIRST on flop (`IsOop`), BTN must stay BTN (and CO must NOT shift to HJ).
        let h_zero_sb = mk_hand(
            "zero_sb_4max",
            1_748_000_002,
            Room::ClubGG,
            GameFormat::Mtt,
            bb,
            vec![
                seat(1, "BtnZeroSb", 100 * bb, ""),
                seat(2, "SbZero", 100 * bb, ""),
                seat(3, "BbReal", 100 * bb, ""),
                seat(4, "HeroCoZero", 100 * bb, "Ac Kc"),
            ],
            vec![
                RawEvent::simple(3, Street::Preflop, ActionKind::PostBb, 10_000),
                raise_ev(4, Street::Preflop, 25_000),
                RawEvent::simple(1, Street::Preflop, ActionKind::Fold, 0),
                RawEvent::simple(2, Street::Preflop, ActionKind::Call, 25_000),
                RawEvent::simple(3, Street::Preflop, ActionKind::Fold, 0),
                RawEvent::simple(2, Street::Flop, ActionKind::Check, 0),
                RawEvent::simple(4, Street::Flop, ActionKind::Bet, 25_000),
                RawEvent::simple(2, Street::Flop, ActionKind::Fold, 0),
                RawEvent::simple(4, Street::Flop, ActionKind::UncalledReturn, 25_000),
                RawEvent::simple(4, Street::Showdown, ActionKind::Collect, 60_000),
            ],
            "Ah Td 4c",
            0,
        );
        assert_eq!(h_zero_sb.players[3].rec.preflop_flags & pd_model::pf_flags::DEAD_SB_HAND, 0);

        db.ingest_hands("dead_zero_sb.txt", vec![h_dead_sb, h_zero_sb], vec![])
            .unwrap();
        let pid_dead = db.resolve_player_id(Room::Poker888, "HeroBb").unwrap().unwrap();
        let pid_btn = db.resolve_player_id(Room::Poker888, "BtnPostsSb").unwrap().unwrap();
        let pid_zero = db.resolve_player_id(Room::ClubGG, "HeroCoZero").unwrap().unwrap();

        let mut reg = StatRegistry::new();
        // HeroBb faces CO open (`OpenerPosIn(Co)`), NOT HJ open!
        let opp_open_co = PlainStatDef::freq(
            "CALL_VS_CO_OPEN_DEAD_SB",
            StatScope::Preflop,
            Pred::OpenerPosIn(pos_bit(Position::Co)),
            Pred::ActionIs(ActionMask::CALL),
            "",
        );
        let btn_bet_ip_flop = PlainStatDef::freq(
            "BTN_BET_IP_FLOP",
            StatScope::Flop,
            Pred::and(vec![Pred::IsIpAll, Pred::HeroPosIn(pos_bit(Position::Btn))]),
            Pred::ActionIs(ActionMask::BET),
            "",
        );
        let co_bet_ip_vs_zero_sb = PlainStatDef::freq(
            "CO_BET_IP_ZERO_SB",
            StatScope::Flop,
            Pred::and(vec![Pred::IsIpAll, Pred::HeroPosIn(pos_bit(Position::Co))]),
            Pred::ActionIs(ActionMask::BET),
            "",
        );
        reg.register_plain(opp_open_co);
        reg.register_plain(btn_bet_ip_flop);
        reg.register_plain(co_bet_ip_vs_zero_sb);

        let res_dead = StatEngine::compute(
            &db,
            &reg,
            &Subject::player(pid_dead),
            &QueryFilter::new(),
            &["CALL_VS_CO_OPEN_DEAD_SB"],
        )
        .unwrap();
        assert_eq!((res_dead["CALL_VS_CO_OPEN_DEAD_SB"].opps, res_dead["CALL_VS_CO_OPEN_DEAD_SB"].actions), (1, 1));

        let res_btn = StatEngine::compute(
            &db,
            &reg,
            &Subject::player(pid_btn),
            &QueryFilter::new(),
            &["BTN_BET_IP_FLOP"],
        )
        .unwrap();
        assert_eq!((res_btn["BTN_BET_IP_FLOP"].opps, res_btn["BTN_BET_IP_FLOP"].actions), (1, 1));

        let res_zero = StatEngine::compute(
            &db,
            &reg,
            &Subject::player(pid_zero),
            &QueryFilter::new(),
            &["CO_BET_IP_ZERO_SB"],
        )
        .unwrap();
        assert_eq!((res_zero["CO_BET_IP_ZERO_SB"].opps, res_zero["CO_BET_IP_ZERO_SB"].actions), (1, 1));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn v5077_pot_report_incomplete_allin_decision_stacks_and_mtt_boundary() {
        let dir = temp_db_dir("pd_stats_v5077_pot_report");
        let _ = std::fs::remove_dir_all(&dir);
        let mut db = Database::open_or_create(&dir).unwrap();
        let bb = 10_000;

        // Hand 1 (15bb eff SRP with incomplete short shove by BB):
        // Note: Hero opens 2bb (with 15bb stack -> eff_stack_at_decision = 15bb), BB (2.5bb) shoves incomplete, Hero calls.
        let mut h_srp_inc = mk_hand(
            "pot_inc_srp",
            1_749_001_000,
            Room::PokerStars,
            GameFormat::Mtt,
            bb,
            vec![
                seat(1, "PotHero", 15 * bb, "As Kd"),
                seat(2, "VillSb", 15 * bb, ""),
                seat(3, "VillBb", 25_000, "9h 9c"),
            ],
            vec![
                RawEvent::simple(2, Street::Preflop, ActionKind::PostSb, 5_000),
                RawEvent::simple(3, Street::Preflop, ActionKind::PostBb, 10_000),
                raise_ev(1, Street::Preflop, 20_000),
                RawEvent::simple(2, Street::Preflop, ActionKind::Fold, 0),
                RawEvent {
                    is_allin_marked: true,
                    ..RawEvent::simple(3, Street::Preflop, ActionKind::AllIn, 15_000)
                },
                RawEvent::simple(1, Street::Preflop, ActionKind::Call, 5_000),
                RawEvent::simple(1, Street::Showdown, ActionKind::Collect, 55_000),
            ],
            "Ah Kc 2d 5s 8h",
            0,
        );
        h_srp_inc.tournament_id = Some("MTT_A".to_string());

        // Hand 2: 60bb eff SRP in same tournament, after midnight (and a prior carryover hand before min_ts)
        let mut h_carryover_before = mk_hand(
            "pot_carryover_before",
            1_749_000_100,
            Room::PokerStars,
            GameFormat::Mtt,
            bb,
            vec![
                seat(1, "PotHero", 60 * bb, "Ac Qc"),
                seat(2, "VillSb2", 60 * bb, ""),
                seat(3, "VillBb2", 60 * bb, "Ks Kd"),
            ],
            vec![
                RawEvent::simple(2, Street::Preflop, ActionKind::PostSb, 5_000),
                RawEvent::simple(3, Street::Preflop, ActionKind::PostBb, 10_000),
                raise_ev(1, Street::Preflop, 20_000),
                RawEvent::simple(2, Street::Preflop, ActionKind::Fold, 0),
                RawEvent {
                    is_allin_marked: true,
                    ..RawEvent::simple(3, Street::Preflop, ActionKind::Raise, 590_000)
                },
                RawEvent::simple(1, Street::Preflop, ActionKind::Call, 580_000),
                RawEvent::simple(3, Street::Showdown, ActionKind::Collect, 1_205_000),
            ],
            "2c 4d 6h 8s Td",
            0,
        );
        h_carryover_before.tournament_id = Some("MTT_A".to_string());

        // Re-entry in MTT_A inside exact window [1_749_000_500 ..]
        let mut h_reentry_in = mk_hand(
            "pot_reentry_in",
            1_749_001_500,
            Room::PokerStars,
            GameFormat::Mtt,
            bb,
            vec![
                seat(1, "PotHero", 50 * bb, "Jh Js"),
                seat(2, "VillSb3", 50 * bb, ""),
                seat(3, "VillBb3", 50 * bb, ""),
            ],
            vec![
                RawEvent::simple(2, Street::Preflop, ActionKind::PostSb, 5_000),
                RawEvent::simple(3, Street::Preflop, ActionKind::PostBb, 10_000),
                raise_ev(1, Street::Preflop, 25_000),
                RawEvent::simple(2, Street::Preflop, ActionKind::Fold, 0),
                RawEvent::simple(3, Street::Preflop, ActionKind::Fold, 0),
                RawEvent::simple(1, Street::Preflop, ActionKind::UncalledReturn, 15_000),
                RawEvent::simple(1, Street::Showdown, ActionKind::Collect, 25_000),
            ],
            "",
            0,
        );
        h_reentry_in.tournament_id = Some("MTT_A".to_string());

        // Fresh Tournament B inside exact window, 0 reentries
        let mut h_tourney_b = mk_hand(
            "pot_tourney_b",
            1_749_002_000,
            Room::PokerStars,
            GameFormat::Mtt,
            bb,
            vec![
                seat(1, "PotHero", 40 * bb, "Th Ts"),
                seat(2, "VillSb4", 40 * bb, ""),
                seat(3, "VillBb4", 40 * bb, ""),
            ],
            vec![
                RawEvent::simple(2, Street::Preflop, ActionKind::PostSb, 5_000),
                RawEvent::simple(3, Street::Preflop, ActionKind::PostBb, 10_000),
                raise_ev(1, Street::Preflop, 25_000),
                RawEvent::simple(2, Street::Preflop, ActionKind::Fold, 0),
                RawEvent::simple(3, Street::Preflop, ActionKind::Fold, 0),
                RawEvent::simple(1, Street::Preflop, ActionKind::UncalledReturn, 15_000),
                RawEvent::simple(1, Street::Showdown, ActionKind::Collect, 25_000),
            ],
            "",
            0,
        );
        h_tourney_b.tournament_id = Some("MTT_B".to_string());

        db.ingest_hands(
            "pot_rep.txt",
            vec![h_carryover_before, h_srp_inc, h_reentry_in, h_tourney_b],
            vec![],
        )
        .unwrap();
        let pid = db.resolve_player_id(Room::PokerStars, "PotHero").unwrap().unwrap();

        // 1) Incomplete all-in must classify h_srp_inc as SRP, and decision_stack_filters [10..20bb] must select ONLY h_srp_inc!
        let mut qf = QueryFilter::new();
        qf.stack_filters.push(StackFilter::between(
            StackBasis::EffStackAtDecision,
            Some(10.0),
            Some(20.0),
        ));
        let spec = PotReportSpec {
            filter: qf.clone(),
            ..PotReportSpec::default()
        };
        let rep = compute_pot_report(&db, &Subject::player(pid), "PotHero", &spec).unwrap();
        assert_eq!(rep.summary.hands, 1);
        let three_bet_hu_hands = rep
            .by_pot_type
            .iter()
            .find(|r| r.key == "three_bet_hu")
            .map_or(0, |r| r.hands);
        assert_eq!(three_bet_hu_hands, 0, "incomplete allin must NOT become 3-bet");
        let page = query_pot_report_hands(
            &db,
            &Subject::player(pid),
            &spec,
            None,
            PotHandsSort::DateDesc,
            0,
            50,
        )
        .unwrap();
        assert_eq!(page.total_count, 1);
        assert_eq!(page.items[0].pot_type, "SRP (1 Raise)");

        // 2) Midnight-straddling MttEntriesSummary consistency
        let mut qf_win = QueryFilter::new();
        qf_win.min_timestamp_utc = Some(1_749_000_500);
        let mtt_rep = compute_pot_report(
            &db,
            &Subject::player(pid),
            "PotHero",
            &PotReportSpec {
                filter: qf_win,
                ..PotReportSpec::default()
            },
        )
        .unwrap();
        let mtt = mtt_rep.mtt_entries.expect("mtt entries");
        assert_eq!(mtt.total_tournaments_count, 2);
        assert_eq!(mtt.unique_tournaments, 2);
        assert_eq!(mtt.tournaments_with_reentry, 1);
        assert_eq!(mtt.total_reentries, 1);
        assert_eq!(mtt.reentry_tourney_pct, Some(50.0));
        assert_eq!(mtt.reentry_rate_pct, Some(50.0));
        assert_eq!(mtt.avg_bullets, Some(1.5));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn v5077_distributions_stopped_early_fold_street_parity() {
        let dir = temp_db_dir("pd_stats_v5077_dist_fold");
        let _ = std::fs::remove_dir_all(&dir);
        let mut db = Database::open_or_create(&dir).unwrap();
        let bb = 10_000;

        // Hand 1: Hero has 7c 7d (WeakPair on Ah Kd Qc flop), calls flop? Wait: Hero FOLDS ON FLOP!
        // Meanwhile SB & BB run turn 2h, river 7s -> on River Hero's 77 would be a SET, on Flop it is WeakPair!
        let h_fold_flop = mk_hand(
            "dist_fold_flop",
            1_749_100_001,
            Room::PokerStars,
            GameFormat::Cash,
            bb,
            vec![
                seat(1, "DistHero", 100 * bb, "7c 7d"),
                seat(2, "VillSbD", 100 * bb, "Js Ts"),
                seat(3, "VillBbD", 100 * bb, "9s 8h"),
            ],
            vec![
                RawEvent::simple(2, Street::Preflop, ActionKind::PostSb, 5_000),
                RawEvent::simple(3, Street::Preflop, ActionKind::PostBb, 10_000),
                raise_ev(1, Street::Preflop, 25_000),
                RawEvent::simple(2, Street::Preflop, ActionKind::Call, 20_000),
                RawEvent::simple(3, Street::Preflop, ActionKind::Call, 15_000),
                RawEvent::simple(2, Street::Flop, ActionKind::Bet, 40_000),
                RawEvent::simple(3, Street::Flop, ActionKind::Call, 40_000),
                RawEvent::simple(1, Street::Flop, ActionKind::Fold, 0),
                RawEvent::simple(2, Street::Turn, ActionKind::Check, 0),
                RawEvent::simple(3, Street::Turn, ActionKind::Check, 0),
                RawEvent::simple(2, Street::River, ActionKind::Check, 0),
                RawEvent::simple(3, Street::River, ActionKind::Check, 0),
                RawEvent::simple(2, Street::Showdown, ActionKind::Collect, 155_000),
            ],
            "Ah Kd Qc 2h 7s",
            0,
        );

        // Hand 2: Hero goes all the way to showdown with 8c 8d on Ah Kd Qc 2h 8s -> MUST be Set (5-card river)!
        let h_sd_river = mk_hand(
            "dist_sd_river",
            1_749_100_002,
            Room::PokerStars,
            GameFormat::Cash,
            bb,
            vec![
                seat(1, "DistHero", 100 * bb, "8c 8d"),
                seat(2, "VillSbD", 100 * bb, ""),
                seat(3, "VillBbD", 100 * bb, "9s 6d"),
            ],
            vec![
                RawEvent::simple(2, Street::Preflop, ActionKind::PostSb, 5_000),
                RawEvent::simple(3, Street::Preflop, ActionKind::PostBb, 10_000),
                raise_ev(1, Street::Preflop, 25_000),
                RawEvent::simple(2, Street::Preflop, ActionKind::Fold, 0),
                RawEvent::simple(3, Street::Preflop, ActionKind::Call, 15_000),
                RawEvent::simple(3, Street::Flop, ActionKind::Check, 0),
                RawEvent::simple(1, Street::Flop, ActionKind::Check, 0),
                RawEvent::simple(3, Street::Turn, ActionKind::Check, 0),
                RawEvent::simple(1, Street::Turn, ActionKind::Check, 0),
                RawEvent::simple(3, Street::River, ActionKind::Check, 0),
                RawEvent::simple(1, Street::River, ActionKind::Bet, 40_000),
                RawEvent::simple(3, Street::River, ActionKind::Call, 40_000),
                RawEvent::simple(1, Street::Showdown, ActionKind::Collect, 135_000),
            ],
            "Ah Kd Qc 2h 8s",
            0,
        );

        db.ingest_hands("dist_fold.txt", vec![h_fold_flop, h_sd_river], vec![])
            .unwrap();
        let pid = db.resolve_player_id(Room::PokerStars, "DistHero").unwrap().unwrap();
        let reg = core_builtin_pack();

        let dist = compute_cell_distribution(
            &db,
            &reg,
            &Subject::player(pid),
            &QueryFilter::new(),
            "VPIP",
            &CellDistributionRequest::default(),
        )
        .unwrap();

        let monster_cnt = dist.categories.get(PostflopCategory::Monster).count;
        let weak_cnt = dist.categories.get(PostflopCategory::Weak).count;
        assert_eq!(monster_cnt, 1, "only showdown hand (88) may be Monster/Set, not flop-folded 77 on 7s river");
        assert_eq!(weak_cnt, 1, "flop-folded 77 on AKQ must be classified on Flop (Weak/Underpair)");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn v5083_fold_step_first_on_street_vm_semantics() {
        let dir = temp_db_dir("v5083_fold_first_on_st");
        let mut db = Database::open_or_create(&dir).unwrap();
        let bb = 10_000;
        let sb = 5_000;
        let ante = 1_500;
        let seats_6m = || {
            vec![
                seat(1, "VillBtn", 100 * bb, ""),
                seat(2, "VillSb", 100 * bb, ""),
                seat(3, "Hero", 100 * bb, "As Ks"),
                seat(4, "VillLj", 100 * bb, ""),
                seat(5, "VillHj", 100 * bb, ""),
                seat(6, "VillCo", 100 * bb, ""),
            ]
        };

        // 1) Pure BB walk (all opponents fold preflop before BB acts -> SB fold is first non-fold on street)
        let h_walk = mk_hand(
            "v5083_walk",
            1_750_000_001,
            Room::PokerStars,
            GameFormat::Mtt,
            bb,
            seats_6m(),
            vec![
                RawEvent::simple(2, Street::Preflop, ActionKind::PostSb, sb),
                RawEvent::simple(3, Street::Preflop, ActionKind::PostBb, bb),
                RawEvent::simple(4, Street::Preflop, ActionKind::Fold, 0),
                RawEvent::simple(5, Street::Preflop, ActionKind::Fold, 0),
                RawEvent::simple(6, Street::Preflop, ActionKind::Fold, 0),
                RawEvent::simple(1, Street::Preflop, ActionKind::Fold, 0),
                RawEvent::simple(2, Street::Preflop, ActionKind::Fold, 0),
                RawEvent::simple(3, Street::Preflop, ActionKind::UncalledReturn, sb),
                RawEvent::simple(3, Street::Preflop, ActionKind::Collect, bb),
            ],
            "",
            0,
        );
        // 2) Open raise -> SB fold (must NOT match Fold + first_on_street=true!)
        let h_open_sb_fold = mk_hand(
            "v5083_open_sb_fold",
            1_750_000_002,
            Room::PokerStars,
            GameFormat::Mtt,
            bb,
            seats_6m(),
            vec![
                RawEvent::simple(2, Street::Preflop, ActionKind::PostSb, sb),
                RawEvent::simple(3, Street::Preflop, ActionKind::PostBb, bb),
                RawEvent::simple(4, Street::Preflop, ActionKind::Fold, 0),
                RawEvent::simple(5, Street::Preflop, ActionKind::Fold, 0),
                raise_ev(6, Street::Preflop, 25_000),
                RawEvent::simple(1, Street::Preflop, ActionKind::Fold, 0),
                RawEvent::simple(2, Street::Preflop, ActionKind::Fold, 0),
                RawEvent::simple(3, Street::Preflop, ActionKind::Call, 15_000),
                RawEvent::simple(3, Street::Flop, ActionKind::Check, 0),
                RawEvent::simple(6, Street::Flop, ActionKind::Check, 0),
                RawEvent::simple(3, Street::Showdown, ActionKind::Collect, 55_000),
            ],
            "2h 7d 9c",
            0,
        );
        // 3) Limp -> SB fold (must NOT match Fold + first_on_street=true!)
        let h_limp_sb_fold = mk_hand(
            "v5083_limp_sb_fold",
            1_750_000_003,
            Room::PokerStars,
            GameFormat::Mtt,
            bb,
            seats_6m(),
            vec![
                RawEvent::simple(2, Street::Preflop, ActionKind::PostSb, sb),
                RawEvent::simple(3, Street::Preflop, ActionKind::PostBb, bb),
                RawEvent::simple(4, Street::Preflop, ActionKind::Fold, 0),
                RawEvent::simple(5, Street::Preflop, ActionKind::Fold, 0),
                RawEvent::simple(6, Street::Preflop, ActionKind::Call, bb),
                RawEvent::simple(1, Street::Preflop, ActionKind::Fold, 0),
                RawEvent::simple(2, Street::Preflop, ActionKind::Fold, 0),
                RawEvent::simple(3, Street::Preflop, ActionKind::Check, 0),
                RawEvent::simple(3, Street::Flop, ActionKind::Check, 0),
                RawEvent::simple(6, Street::Flop, ActionKind::Check, 0),
                RawEvent::simple(3, Street::Showdown, ActionKind::Collect, 25_000),
            ],
            "2h 7d 9c",
            0,
        );
        // 4) SB limp -> BB check (must NOT match SB Fold!)
        let h_sb_limp_bb_check = mk_hand(
            "v5083_sb_limp_bb_check",
            1_750_000_004,
            Room::PokerStars,
            GameFormat::Mtt,
            bb,
            seats_6m(),
            vec![
                RawEvent::simple(2, Street::Preflop, ActionKind::PostSb, sb),
                RawEvent::simple(3, Street::Preflop, ActionKind::PostBb, bb),
                RawEvent::simple(4, Street::Preflop, ActionKind::Fold, 0),
                RawEvent::simple(5, Street::Preflop, ActionKind::Fold, 0),
                RawEvent::simple(6, Street::Preflop, ActionKind::Fold, 0),
                RawEvent::simple(1, Street::Preflop, ActionKind::Fold, 0),
                RawEvent::simple(2, Street::Preflop, ActionKind::Call, sb),
                RawEvent::simple(3, Street::Preflop, ActionKind::Check, 0),
                RawEvent::simple(2, Street::Flop, ActionKind::Bet, 10_000),
                RawEvent::simple(3, Street::Flop, ActionKind::Fold, 0),
                RawEvent::simple(2, Street::Flop, ActionKind::UncalledReturn, 10_000),
                RawEvent::simple(2, Street::Flop, ActionKind::Collect, 20_000),
            ],
            "2h 7d 9c",
            0,
        );
        // 5) SB raise -> BB fold (must NOT match SB Fold!)
        let h_sb_raise_bb_fold = mk_hand(
            "v5083_sb_raise_bb_fold",
            1_750_000_005,
            Room::PokerStars,
            GameFormat::Mtt,
            bb,
            seats_6m(),
            vec![
                RawEvent::simple(1, Street::Preflop, ActionKind::PostAnte, ante),
                RawEvent::simple(2, Street::Preflop, ActionKind::PostAnte, ante),
                RawEvent::simple(3, Street::Preflop, ActionKind::PostAnte, ante),
                RawEvent::simple(4, Street::Preflop, ActionKind::PostAnte, ante),
                RawEvent::simple(5, Street::Preflop, ActionKind::PostAnte, ante),
                RawEvent::simple(6, Street::Preflop, ActionKind::PostAnte, ante),
                RawEvent::simple(2, Street::Preflop, ActionKind::PostSb, sb),
                RawEvent::simple(3, Street::Preflop, ActionKind::PostBb, bb),
                RawEvent::simple(4, Street::Preflop, ActionKind::Fold, 0),
                RawEvent::simple(5, Street::Preflop, ActionKind::Fold, 0),
                RawEvent::simple(6, Street::Preflop, ActionKind::Fold, 0),
                RawEvent::simple(1, Street::Preflop, ActionKind::Fold, 0),
                raise_ev(2, Street::Preflop, 30_000),
                RawEvent::simple(3, Street::Preflop, ActionKind::Fold, 0),
                RawEvent::simple(2, Street::Preflop, ActionKind::UncalledReturn, 20_000),
                RawEvent::simple(2, Street::Preflop, ActionKind::Collect, 20_000 + 6 * ante),
            ],
            "",
            0,
        );

        // 6) Flop open-fold (no prior non-fold on flop) vs flop fold after bet (`h_sb_limp_bb_check` has flop Bet then Fold)
        let h_flop_open_fold = mk_hand(
            "v5083_flop_open_fold",
            1_750_000_006,
            Room::PokerStars,
            GameFormat::Mtt,
            bb,
            seats_6m(),
            vec![
                RawEvent::simple(2, Street::Preflop, ActionKind::PostSb, sb),
                RawEvent::simple(3, Street::Preflop, ActionKind::PostBb, bb),
                RawEvent::simple(4, Street::Preflop, ActionKind::Fold, 0),
                RawEvent::simple(5, Street::Preflop, ActionKind::Fold, 0),
                raise_ev(6, Street::Preflop, 25_000),
                RawEvent::simple(1, Street::Preflop, ActionKind::Fold, 0),
                RawEvent::simple(2, Street::Preflop, ActionKind::Fold, 0),
                RawEvent::simple(3, Street::Preflop, ActionKind::Call, 15_000),
                RawEvent::simple(3, Street::Flop, ActionKind::Fold, 0),
                RawEvent::simple(6, Street::Flop, ActionKind::Collect, 55_000),
            ],
            "2h 7d 9c",
            0,
        );

        db.ingest_hands(
            "v5083_fold_first.txt",
            vec![
                h_walk,
                h_open_sb_fold,
                h_limp_sb_fold,
                h_sb_limp_bb_check,
                h_sb_raise_bb_fold,
                h_flop_open_fold,
            ],
            vec![],
        )
        .unwrap();
        let pid = db.resolve_player_id(Room::PokerStars, "Hero").unwrap().unwrap();

        let mut sb_fold_first = LineStep::simple(LineActor::AnyOpp, LineAction::Fold);
        sb_fold_first.street = Some(Street::Preflop);
        sb_fold_first.position_mask = Some(pos_bit(Position::Sb));
        sb_fold_first.first_for_actor = true;
        sb_fold_first.last_for_actor = true;
        sb_fold_first.first_on_street = true;

        let mut hero_flop_fold_first = LineStep::simple(LineActor::Hero, LineAction::Fold);
        hero_flop_fold_first.street = Some(Street::Flop);
        hero_flop_fold_first.first_on_street = true;

        let mut opp_open_first = LineStep::simple(LineActor::AnyOpp, LineAction::Raise);
        opp_open_first.street = Some(Street::Preflop);
        opp_open_first.first_on_street = true;

        let mut opp_any_first = LineStep::simple(LineActor::AnyOpp, LineAction::Any);
        opp_any_first.street = Some(Street::Preflop);
        opp_any_first.first_on_street = true;

        let mut reg = StatRegistry::new();
        reg.register_plain(PlainStatDef::freq(
            "TEST_SB_FOLD_FIRST",
            StatScope::Hand,
            Pred::HeroPosIn(pos_bit(Position::Bb)),
            Pred::LineMatch(LinePattern {
                street: Some(Street::Preflop),
                cross_street: false,
                anchor: LineAnchor::Contiguous,
                steps: vec![sb_fold_first],
            }),
            "TEST_SB_FOLD_FIRST",
        ));
        reg.register_plain(PlainStatDef::freq(
            "TEST_HERO_FLOP_FOLD_FIRST",
            StatScope::Hand,
            Pred::SawFlop,
            Pred::LineMatch(LinePattern {
                street: Some(Street::Flop),
                cross_street: false,
                anchor: LineAnchor::Contiguous,
                steps: vec![hero_flop_fold_first],
            }),
            "TEST_HERO_FLOP_FOLD_FIRST",
        ));
        reg.register_plain(PlainStatDef::freq(
            "TEST_OPP_RAISE_FIRST",
            StatScope::Hand,
            Pred::HeroPosIn(pos_bit(Position::Bb)),
            Pred::LineMatch(LinePattern {
                street: Some(Street::Preflop),
                cross_street: false,
                anchor: LineAnchor::Contiguous,
                steps: vec![opp_open_first],
            }),
            "TEST_OPP_RAISE_FIRST",
        ));
        reg.register_plain(PlainStatDef::freq(
            "TEST_OPP_ANY_FIRST",
            StatScope::Hand,
            Pred::HeroPosIn(pos_bit(Position::Bb)),
            Pred::LineMatch(LinePattern {
                street: Some(Street::Preflop),
                cross_street: false,
                anchor: LineAnchor::Contiguous,
                steps: vec![opp_any_first],
            }),
            "TEST_OPP_ANY_FIRST",
        ));

        let res = StatEngine::compute(
            &db,
            &reg,
            &Subject::player(pid),
            &QueryFilter::new(),
            &[
                "TEST_SB_FOLD_FIRST",
                "TEST_HERO_FLOP_FOLD_FIRST",
                "TEST_OPP_RAISE_FIRST",
                "TEST_OPP_ANY_FIRST",
            ],
        )
        .unwrap();

        let s_fold = res.get("TEST_SB_FOLD_FIRST").unwrap();
        assert_eq!(s_fold.opps, 6);
        assert_eq!(s_fold.actions, 1, "only pure walk must match Opp(SB) Fold + first_on_street");

        let s_flop_fold = res.get("TEST_HERO_FLOP_FOLD_FIRST").unwrap();
        assert_eq!(s_flop_fold.opps, 4);
        assert_eq!(
            s_flop_fold.actions, 1,
            "flop open-fold must match first_on_street while fold-after-bet must not"
        );

        let s_raise = res.get("TEST_OPP_RAISE_FIRST").unwrap();
        assert_eq!(s_raise.actions, 3, "open-raises (2 CO + 1 SB) unchanged");

        let s_any = res.get("TEST_OPP_ANY_FIRST").unwrap();
        assert_eq!(s_any.actions, 5, "LineAction::Any must still ignore Fold tokens");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn v5092_10max_ep_rfi_partition_and_mp1_lj_alias() {
        let dir = temp_db_dir("pd_stats_v5092_10m_ep");
        let _ = std::fs::remove_dir_all(&dir);
        let mut db = Database::open_or_create(&dir).unwrap();
        let bb = 10_000;

        let mut seats = Vec::with_capacity(10);
        for s in 1u8..=10 {
            seats.push(RawSeat {
                seat_no: s,
                player_name: if s == 4 { "Ep10Hero".into() } else { format!("P10_{s}") },
                starting_stack: 50 * bb,
                bounty: 0,
                is_hero: s == 4,
                is_sitting_out: false,
                hole_cards: if s == 4 {
                    HoleCards::parse_tokens("As Ks")
                } else {
                    HoleCards::EMPTY
                },
                showed_hand: false,
                mucked_hand: false,
            });
        }
        // Seat 1 = BTN, Seat 2 = SB, Seat 3 = BB, Seat 4 = EP (first to act preflop on 10-max!)
        let mut events = vec![
            RawEvent::simple(2, Street::Preflop, ActionKind::PostSb, bb / 2),
            RawEvent::simple(3, Street::Preflop, ActionKind::PostBb, bb),
            RawEvent::simple(4, Street::Preflop, ActionKind::Raise, 3 * bb),
        ];
        for s in 5u8..=10 {
            events.push(RawEvent::simple(s, Street::Preflop, ActionKind::Fold, 0));
        }
        events.push(RawEvent::simple(1, Street::Preflop, ActionKind::Fold, 0));
        events.push(RawEvent::simple(2, Street::Preflop, ActionKind::Fold, 0));
        events.push(RawEvent::simple(3, Street::Preflop, ActionKind::Fold, 0));
        events.push(RawEvent::simple(4, Street::Preflop, ActionKind::UncalledReturn, 2 * bb));
        events.push(RawEvent::simple(4, Street::Showdown, ActionKind::Collect, 2 * bb + bb / 2));

        let raw = RawParsedHand {
            room: Room::PokerStars,
            room_hand_id: "ten_max_ep".to_string(),
            tournament_id: None,
            table_name: "T10".into(),
            game_type: GameType::Nlh,
            format: GameFormat::Cash,
            currency: Currency::Usd,
            table_max: 10,
            button_seat: seats[0].seat_no,
            timestamp_utc: 1_750_000_001,
            sb_units: bb / 2,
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
            seats,
            events,
            boards: BoardSet::EMPTY,
            raw_text: "Hand #ten_max_ep".into(),
        };
        let mut h = canonicalize_and_verify(raw, 1, 1).expect("10-max synthetic hand must verify");
        enrich_hand(&mut h);
        assert_eq!(h.hand_rec.table_max, 10);
        let pid_hero = {
            db.ingest_hands("tenm.txt", vec![h], vec![]).unwrap();
            db.resolve_player_id(Room::PokerStars, "Ep10Hero").unwrap().unwrap()
        };
        let reg = default_registry();
        let res = StatEngine::compute(
            &db,
            &reg,
            &Subject::player(pid_hero),
            &QueryFilter::new(),
            &["RFI", "RFI_EP_10M", "RFI_EP1", "RFI_EP2", "RFI_MP"],
        )
        .unwrap();
        assert_eq!((res["RFI"].actions, res["RFI"].opps), (1, 1));
        assert_eq!((res["RFI_EP_10M"].actions, res["RFI_EP_10M"].opps), (1, 1));
        assert_eq!((res["RFI_EP1"].actions, res["RFI_EP1"].opps), (0, 0));

        // Verify `MP1` maps to `Position::Lj` in CustomStat `PlainBuilderSpec`
        let mp1_def = build_plain_stat_from_spec(&PlainBuilderSpec {
            id: Some("MP1_LJ_TEST".into()),
            scope: Some("Preflop".into()),
            positions: vec!["MP1".into()],
            ..Default::default()
        })
        .unwrap();
        let expected_lj = format!("{:?}", Position::Lj);
        let debug_str = format!("{:?}", mp1_def.opp);
        assert!(
            debug_str.contains(&format!("pos_bit({})", crate::vm::pos_bit(Position::Lj)))
                || debug_str.contains(&crate::vm::pos_bit(Position::Lj).to_string()),
            "expected MP1 to map to Position::Lj ({expected_lj}), got {debug_str}"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn v5109_short_bb_allin_preflop_tocall_uses_nominal_bb() {
        let u = UNIT_SCALE;
        let mk_seat = |seat_no: u8, name: &str, starting_stack: i64| RawSeat {
            seat_no,
            player_name: name.into(),
            starting_stack,
            bounty: 0,
            is_hero: false,
            is_sitting_out: false,
            hole_cards: HoleCards::EMPTY,
            showed_hand: false,
            mucked_hand: false,
        };
        let raw = RawParsedHand {
            room: Room::IPoker,
            room_hand_id: "910102".into(),
            tournament_id: None,
            table_name: "IpShortBb".into(),
            game_type: GameType::Nlh,
            format: GameFormat::Cash,
            currency: Currency::Usd,
            table_max: 5,
            button_seat: 1,
            timestamp_utc: 1_797_200_700,
            sb_units: 50 * u / 100,
            bb_units: 100 * u / 100,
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
            total_pot_reported: Some(339 * u / 100),
            is_rit: false,
            is_two_boards: false,
            is_bomb_pot: false,
            fixed_short_bb: false,
            seats: vec![
                mk_seat(1, "IpBtn", 20 * u),
                mk_seat(2, "IpSB", 20 * u),
                mk_seat(3, "IpShortBB", 39 * u / 100),
                mk_seat(4, "IpUTG", 20 * u),
                mk_seat(5, "IpCO", 20 * u),
            ],
            events: vec![
                RawEvent::simple(2, Street::Preflop, ActionKind::PostSb, 50 * u / 100),
                RawEvent::simple(3, Street::Preflop, ActionKind::PostBb, 39 * u / 100),
                RawEvent::simple(4, Street::Preflop, ActionKind::Call, 100 * u / 100),
                RawEvent::simple(5, Street::Preflop, ActionKind::Fold, 0),
                RawEvent::simple(1, Street::Preflop, ActionKind::Call, 100 * u / 100),
                RawEvent::simple(2, Street::Preflop, ActionKind::Call, 50 * u / 100),
                RawEvent::simple(1, Street::Showdown, ActionKind::Collect, 339 * u / 100),
            ],
            boards: BoardSet::EMPTY,
            raw_text: "short bb vm test".into(),
        };
        let ch = canonicalize_and_verify(raw, 910_102, 1).expect("canonicalize short bb");
        assert_eq!(ch.hand_rec.bb_units, u);

        let mut scratch = crate::vm::HandScratch::new();
        for (name, expected_to_call) in [
            ("IpUTG", u),
            ("IpCO", u),
            ("IpBtn", u),
            ("IpSB", 50 * u / 100),
        ] {
            let seat = ch.players.iter().find(|p| p.player_name == name).unwrap();
            scratch.replay(&ch.hand_rec, &seat.rec, &ch.events);
            assert_eq!(
                scratch.decisions.len(),
                1,
                "{name} must record 1 preflop decision"
            );
            assert_eq!(
                scratch.decisions[0].to_call, expected_to_call,
                "{name} preflop to_call mismatch"
            );
        }
    }

    #[test]
    fn v50122_stage_x_mystery_phase_and_opp_stack_bounty_fields() {
        let dir = temp_db_dir("v50122_features");
        let mut db = Database::open_or_create(&dir).unwrap();
        let bb = 10_000;
        let tour_mb = "T596516".to_string();
        let tour_pko = "T777001".to_string();

        let mk_t_hand = |id: &str,
                         tid: Option<String>,
                         ts: i64,
                         format: GameFormat,
                         buyin_cents: i32,
                         bounty_pool_cents: i32,
                         seats: Vec<RawSeat>,
                         events: Vec<RawEvent>,
                         raw_text: &str|
         -> CanonicalHand {
            let raw = RawParsedHand {
                room: Room::WptGlobal,
                room_hand_id: id.to_string(),
                tournament_id: tid,
                table_name: "T1".into(),
                game_type: GameType::Nlh,
                format,
                currency: Currency::Chips,
                table_max: 6,
                button_seat: 1,
                timestamp_utc: ts,
                sb_units: bb / 2,
                bb_units: bb,
                ante_units: 0,
                straddle_units: 0,
                buyin_cents,
                bounty_pool_cents,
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
                buyin_currency: Currency::Usd,
                buyin_known: true,
                fixed_short_bb: false,
                seats,
                events,
                boards: BoardSet::EMPTY,
                raw_text: raw_text.to_string(),
            };
            let mut ch = canonicalize_and_verify(raw, ts as u64, 1).expect("canonicalize t_hand");
            enrich_hand(&mut ch);
            ch
        };

        let seat_b = |no: u8, name: &str, stack: i64, bounty: i64, cards: &str| RawSeat {
            seat_no: no,
            player_name: name.into(),
            starting_stack: stack,
            bounty,
            hole_cards: if cards.is_empty() {
                HoleCards::EMPTY
            } else {
                HoleCards::parse_tokens(cards)
            },
            is_hero: name == "Hero",
            is_sitting_out: false,
            showed_hand: !cards.is_empty(),
            mucked_hand: false,
        };

        // MB hand 1 (ts=100, PreBounty): S0 = 100bb, avg = 100bb (stage_x = 1.0x)
        let mb_pre = mk_t_hand(
            "mb_1",
            Some(tour_mb.clone()),
            1_700_000_100,
            GameFormat::MysteryBounty,
            11_000,
            0,
            vec![
                seat_b(1, "Hero", 100 * bb, 0, "As Ks"),
                seat_b(2, "Sb", 100 * bb, 0, ""),
                seat_b(3, "Bb", 100 * bb, 0, ""),
            ],
            vec![
                RawEvent::simple(2, Street::Preflop, ActionKind::PostSb, bb / 2),
                RawEvent::simple(3, Street::Preflop, ActionKind::PostBb, bb),
                raise_ev(1, Street::Preflop, 3 * bb),
                RawEvent::simple(2, Street::Preflop, ActionKind::Fold, 0),
                RawEvent::simple(3, Street::Preflop, ActionKind::Fold, 0),
                RawEvent::simple(1, Street::Preflop, ActionKind::UncalledReturn, 2 * bb),
                RawEvent::simple(1, Street::Preflop, ActionKind::Collect, 5 * bb / 2),
            ],
            "Hand #mb_1",
        );
        // MB hand 2 (ts=200, Active via bounty elim line): avg = 400bb (stage_x = 4.0x)
        let mb_active_1 = mk_t_hand(
            "mb_2",
            Some(tour_mb.clone()),
            1_700_000_200,
            GameFormat::MysteryBounty,
            11_000,
            0,
            vec![
                seat_b(1, "Hero", 400 * bb, 0, "Qh Qd"),
                seat_b(2, "Sb", 400 * bb, 0, ""),
                seat_b(3, "Bb", 400 * bb, 0, ""),
            ],
            vec![
                RawEvent::simple(2, Street::Preflop, ActionKind::PostSb, bb / 2),
                RawEvent::simple(3, Street::Preflop, ActionKind::PostBb, bb),
                raise_ev(1, Street::Preflop, 2 * bb),
                RawEvent::simple(2, Street::Preflop, ActionKind::Fold, 0),
                RawEvent::simple(3, Street::Preflop, ActionKind::Fold, 0),
                RawEvent::simple(1, Street::Preflop, ActionKind::UncalledReturn, bb),
                RawEvent::simple(1, Street::Preflop, ActionKind::Collect, 5 * bb / 2),
            ],
            "Hand #mb_2\nHero wins the $100.00 bounty for eliminating Sb",
        );
        // MB hand 3 (ts=300, Active via earlier tournament elim): avg = 400bb (stage_x = 4.0x)
        let mb_active_2 = mk_t_hand(
            "mb_3",
            Some(tour_mb.clone()),
            1_700_000_300,
            GameFormat::MysteryBounty,
            11_000,
            0,
            vec![
                seat_b(1, "Hero", 400 * bb, 0, "Ac Kc"),
                seat_b(2, "Sb", 400 * bb, 0, ""),
                seat_b(3, "Bb", 400 * bb, 0, ""),
            ],
            vec![
                RawEvent::simple(2, Street::Preflop, ActionKind::PostSb, bb / 2),
                RawEvent::simple(3, Street::Preflop, ActionKind::PostBb, bb),
                RawEvent::simple(1, Street::Preflop, ActionKind::Fold, 0),
                RawEvent::simple(2, Street::Preflop, ActionKind::Fold, 0),
                RawEvent::simple(3, Street::Preflop, ActionKind::UncalledReturn, bb / 2),
                RawEvent::simple(3, Street::Preflop, ActionKind::Collect, bb),
            ],
            "Hand #mb_3",
        );

        // PKO hand: BTN (Aggressor, 30bb, $5.00 bounty, buyin $5.50 => bounty_x = 5.0 / (5.5/2.2) = 2.0x)
        // SB (Hero, 40bb, covers BTN, BB behind has 25bb) -> calls.
        // BB (25bb, covered by BTN, closes action => max_behind = 0.0).
        let pko_h = mk_t_hand(
            "pko_1",
            Some(tour_pko.clone()),
            1_700_000_400,
            GameFormat::Pko,
            550,
            0,
            vec![
                seat_b(1, "Pusher", 30 * bb, 50_000, "As Jd"),
                seat_b(2, "Hero", 40 * bb, 25_000, "Kc Qc"),
                seat_b(3, "BigBlind", 25 * bb, 25_000, ""),
            ],
            vec![
                RawEvent::simple(2, Street::Preflop, ActionKind::PostSb, bb / 2),
                RawEvent::simple(3, Street::Preflop, ActionKind::PostBb, bb),
                raise_ev(1, Street::Preflop, 30 * bb),
                RawEvent::simple(2, Street::Preflop, ActionKind::Call, 29 * bb + bb / 2),
                RawEvent::simple(3, Street::Preflop, ActionKind::Fold, 0),
                RawEvent::simple(1, Street::Showdown, ActionKind::Collect, 61 * bb),
            ],
            "Hand #pko_1",
        );
        // Non-bounty hand: aggressor_bounty_units & aggressor_bounty_x must be NaN (never 0.0).
        let mtt_h = mk_t_hand(
            "mtt_1",
            Some("T777002".to_string()),
            1_700_000_500,
            GameFormat::Mtt,
            1_100,
            0,
            vec![
                seat_b(1, "Pusher", 30 * bb, 0, ""),
                seat_b(2, "Hero", 40 * bb, 0, "Ah Kd"),
                seat_b(3, "BigBlind", 25 * bb, 0, ""),
            ],
            vec![
                RawEvent::simple(2, Street::Preflop, ActionKind::PostSb, bb / 2),
                RawEvent::simple(3, Street::Preflop, ActionKind::PostBb, bb),
                raise_ev(1, Street::Preflop, 30 * bb),
                RawEvent::simple(2, Street::Preflop, ActionKind::Fold, 0),
                RawEvent::simple(3, Street::Preflop, ActionKind::Fold, 0),
                RawEvent::simple(1, Street::Preflop, ActionKind::UncalledReturn, 29 * bb),
                RawEvent::simple(1, Street::Preflop, ActionKind::Collect, 5 * bb / 2),
            ],
            "Hand #mtt_1",
        );

        db.ingest_hands("v50122", vec![mb_pre, mb_active_1, mb_active_2, pko_h, mtt_h], vec![])
            .unwrap();
        let hero_id = db.resolve_player_id(Room::WptGlobal, "Hero").unwrap().unwrap();
        let bb_id = db.resolve_player_id(Room::WptGlobal, "BigBlind").unwrap().unwrap();
        let reg = default_registry();

        // 1. Mystery phase parity across stats, inspect, drilldown, pot_report, and export.
        let q_pre = QueryFilter::new()
            .with_game_format(GameFormat::MysteryBounty)
            .with_mystery_bounty_phase(Some(pd_model::MysteryBountyPhase::PreBounty));
        let q_act = QueryFilter::new()
            .with_game_format(GameFormat::MysteryBounty)
            .with_mystery_bounty_phase(Some(pd_model::MysteryBountyPhase::Active));
        assert_eq!(
            StatEngine::compute(&db, &reg, &Subject::player(hero_id), &q_pre, &["HANDS"]).unwrap()["HANDS"].opps,
            1
        );
        assert_eq!(
            StatEngine::compute(&db, &reg, &Subject::player(hero_id), &q_act, &["HANDS"]).unwrap()["HANDS"].opps,
            2
        );
        assert_eq!(
            compute_cell_distribution(&db, &reg, &Subject::AllPlayers, &q_act, "VPIP", &CellDistributionRequest::default())
                .unwrap()
                .stat
                .opps,
            5 // mb_2 (3 seats) + mb_3 (2 seats; BB gets a walk!)
        );
        assert_eq!(
            query_stat_hands(&db, &reg, &Subject::player(hero_id), &q_act, "VPIP", HandSet::Opportunity, None, &DrilldownFilter::none(), 10, 0)
                .unwrap()
                .total_count,
            2
        );
        let pot_act = compute_pot_report(
            &db,
            &Subject::player(hero_id),
            "Hero",
            &PotReportSpec {
                filter: q_act.clone(),
                ..PotReportSpec::default()
            },
        )
        .unwrap();
        assert_eq!(pot_act.summary.hands, 2);

        // 2. Stage-X parity across stats, inspect, drilldown, pot_report, and export ctx.
        let q_stage = QueryFilter::new()
            .with_game_format(GameFormat::MysteryBounty)
            .with_stage_x_range(Some(2.0), Some(5.0));
        assert_eq!(
            StatEngine::compute(&db, &reg, &Subject::player(hero_id), &q_stage, &["HANDS"]).unwrap()["HANDS"].opps,
            2
        );
        assert!(db.cached_subject_s0(0).is_none()); // sanity
        assert_eq!(
            compute_cell_distribution(&db, &reg, &Subject::AllPlayers, &q_stage, "VPIP", &CellDistributionRequest::default())
                .unwrap()
                .stat
                .opps,
            5 // mb_2 (3 seats) + mb_3 (2 seats; BB gets a walk!)
        );
        assert!(db.cached_tourney_s0().is_some(), "universal S0 cache must populate on pool stage_x query");
        assert_eq!(
            query_stat_hands(&db, &reg, &Subject::player(hero_id), &q_stage, "VPIP", HandSet::Opportunity, None, &DrilldownFilter::none(), 10, 0)
                .unwrap()
                .total_count,
            2
        );
        let pot_stage = compute_pot_report(
            &db,
            &Subject::player(hero_id),
            "Hero",
            &PotReportSpec {
                filter: q_stage.clone(),
                ..PotReportSpec::default()
            },
        )
        .unwrap();
        assert_eq!(pot_stage.summary.hands, 2);

        // Invalid / inverted stage_x bounds compile to impossible = true.
        assert!(QueryFilter::new().with_stage_x_range(Some(f64::NAN), None).compile(&Subject::AllPlayers).impossible);
        assert!(QueryFilter::new().with_stage_x_range(Some(-1.0), None).compile(&Subject::AllPlayers).impossible);
        assert!(QueryFilter::new().with_stage_x_range(Some(5.0), Some(2.0)).compile(&Subject::AllPlayers).impossible);

        // 3. All 5 lazy NumericFields: cover, behind, opp_max, aggressor_bounty_units, aggressor_bounty_x (buyin/2.2 fallback).
        let mut r2 = default_registry();
        r2.register_plain(PlainStatDef::freq(
            "COVER_FAT_BOUNTY",
            StatScope::Preflop,
            Pred::and(vec![
                Pred::cmp_expr("starting_stack > aggressor_starting_stack_bb").unwrap(),
                Pred::cmp_expr("max_starting_stack_behind_bb == 25").unwrap(),
                Pred::cmp_expr("max_opp_starting_stack_bb == 30").unwrap(),
                Pred::cmp_expr("aggressor_bounty_units == 5").unwrap(),
                Pred::cmp_expr("aggressor_bounty_x >= 1.99").unwrap(),
                Pred::cmp_expr("aggressor_bounty_x <= 2.01").unwrap(),
            ]),
            Pred::ActionIs(ActionMask::CALL),
            "Hero covers 2x bounty pusher with 25bb BB behind",
        ));
        r2.register_plain(PlainStatDef::freq(
            "CLOSING_ZERO_BEHIND",
            StatScope::Preflop,
            Pred::and(vec![
                Pred::cmp_expr("max_starting_stack_behind_bb == 0").unwrap(),
                Pred::cmp_expr("aggressor_starting_stack_bb == 30").unwrap(),
            ]),
            Pred::ActionIs(ActionMask::FOLD),
            "Closing seat sees max_starting_stack_behind_bb == 0",
        ));
        r2.register_plain(PlainStatDef::freq(
            "BOUNTY_GT_ZERO",
            StatScope::Preflop,
            Pred::cmp_expr("aggressor_bounty_units >= 0").unwrap(),
            Pred::ActionIs(ActionMask::CALL),
            "Must NOT match non-bounty hands (NaN != >= 0)",
        ));
        let cov = StatEngine::compute(
            &db,
            &r2,
            &Subject::player(hero_id),
            &QueryFilter::new(),
            &["COVER_FAT_BOUNTY", "BOUNTY_GT_ZERO"],
        )
        .unwrap();
        assert_eq!(cov["COVER_FAT_BOUNTY"].opps, 1);
        assert_eq!(cov["COVER_FAT_BOUNTY"].actions, 1);
        assert_eq!(cov["BOUNTY_GT_ZERO"].opps, 1, "non-bounty hand must yield NaN, not 0.0");

        let bb_cov = StatEngine::compute(
            &db,
            &r2,
            &Subject::player(bb_id),
            &QueryFilter::new().with_game_format(GameFormat::Pko),
            &["CLOSING_ZERO_BEHIND"],
        )
        .unwrap();
        assert_eq!(bb_cov["CLOSING_ZERO_BEHIND"].opps, 1);
        assert_eq!(bb_cov["CLOSING_ZERO_BEHIND"].actions, 1);

        // Pool scan (AllPlayers) matches CSR bounty lookup cleanly.
        let pool_cov = StatEngine::compute(
            &db,
            &r2,
            &Subject::AllPlayers,
            &QueryFilter::new(),
            &["COVER_FAT_BOUNTY"],
        )
        .unwrap();
        assert_eq!(pool_cov["COVER_FAT_BOUNTY"].opps, 1);
        assert_eq!(pool_cov["COVER_FAT_BOUNTY"].actions, 1);

        // CSR > 256 hands path for `build_csr_hand_bounties` (bitset-filtered bulk pass).
        let mut bulk_hands = Vec::with_capacity(260);
        for i in 0..260u64 {
            bulk_hands.push(mk_t_hand(
                &format!("pko_bulk_{i}"),
                Some("T777099".to_string()),
                1_700_100_000 + i as i64,
                GameFormat::Pko,
                550,
                0,
                vec![
                    seat_b(1, "Pusher", 30 * bb, 50_000, ""),
                    seat_b(2, "Hero", 40 * bb, 25_000, ""),
                    seat_b(3, "BigBlind", 25 * bb, 25_000, ""),
                ],
                vec![
                    RawEvent::simple(2, Street::Preflop, ActionKind::PostSb, bb / 2),
                    RawEvent::simple(3, Street::Preflop, ActionKind::PostBb, bb),
                    raise_ev(1, Street::Preflop, 30 * bb),
                    RawEvent::simple(2, Street::Preflop, ActionKind::Call, 29 * bb + bb / 2),
                    RawEvent::simple(3, Street::Preflop, ActionKind::Fold, 0),
                    RawEvent::simple(1, Street::Showdown, ActionKind::Collect, 61 * bb),
                ],
                "Hand #bulk",
            ));
        }
        db.ingest_hands("v50122_bulk", bulk_hands, vec![]).unwrap();
        let bulk_cov = StatEngine::compute(
            &db,
            &r2,
            &Subject::player(hero_id),
            &QueryFilter::new().with_game_format(GameFormat::Pko),
            &["COVER_FAT_BOUNTY"],
        )
        .unwrap();
        assert_eq!(bulk_cov["COVER_FAT_BOUNTY"].opps, 261);
        assert_eq!(bulk_cov["COVER_FAT_BOUNTY"].actions, 261);

        // 4. Astra R1 regression checks:
        // (a) `stage_x` query-order invariance: small explicit subject uses personal S0 even AFTER Pool warms tourney S0 cache.
        let mut ord_hands = Vec::new();
        // Earlier hand where OTHER player starts with 50bb; Hero starts later with 20bb.
        ord_hands.push(mk_t_hand(
            "ord_other_early",
            Some("T888001".to_string()),
            1_700_200_000,
            GameFormat::Mtt,
            1_100,
            0,
            vec![
                seat_b(1, "OtherA", 50 * bb, 0, ""),
                seat_b(2, "OtherB", 50 * bb, 0, ""),
            ],
            vec![
                RawEvent::simple(1, Street::Preflop, ActionKind::PostSb, bb / 2),
                RawEvent::simple(2, Street::Preflop, ActionKind::PostBb, bb),
                RawEvent::simple(1, Street::Preflop, ActionKind::Fold, 0),
                RawEvent::simple(2, Street::Preflop, ActionKind::UncalledReturn, bb / 2),
                RawEvent::simple(2, Street::Preflop, ActionKind::Collect, bb),
            ],
            "Hand #ord1",
        ));
        // Later hand where Hero enters at 20bb avg=40bb -> personal S0=20bb (2.0x), tourney S0=50bb (0.8x).
        ord_hands.push(mk_t_hand(
            "ord_hero_late",
            Some("T888001".to_string()),
            1_700_200_100,
            GameFormat::Mtt,
            1_100,
            0,
            vec![
                seat_b(1, "OtherA", 60 * bb, 0, ""),
                seat_b(2, "OrdHero", 20 * bb, 0, "Ah Kd"),
            ],
            vec![
                RawEvent::simple(1, Street::Preflop, ActionKind::PostSb, bb / 2),
                RawEvent::simple(2, Street::Preflop, ActionKind::PostBb, bb),
                RawEvent::simple(1, Street::Preflop, ActionKind::Fold, 0),
                RawEvent::simple(2, Street::Preflop, ActionKind::UncalledReturn, bb / 2),
                RawEvent::simple(2, Street::Preflop, ActionKind::Collect, bb),
            ],
            "Hand #ord2",
        ));
        db.ingest_hands("v50122_ord", ord_hands, vec![]).unwrap();
        let ord_hero_id = db.resolve_player_id(Room::WptGlobal, "OrdHero").unwrap().unwrap();
        let q_ord_stage = QueryFilter::new().with_stage_x_range(Some(1.5), None);
        let before_warm = StatEngine::compute(&db, &reg, &Subject::player(ord_hero_id), &q_ord_stage, &["HANDS"]).unwrap()["HANDS"].opps;
        assert_eq!(before_warm, 1, "personal S0 = 20bb => 40/20 = 2.0x >= 1.5x");
        // Warm Pool `tourney_s0_cache`.
        let _ = StatEngine::compute(&db, &reg, &Subject::AllPlayers, &q_ord_stage, &["HANDS"]).unwrap();
        assert!(db.cached_tourney_s0().is_some());
        let after_warm = StatEngine::compute(&db, &reg, &Subject::player(ord_hero_id), &q_ord_stage, &["HANDS"]).unwrap()["HANDS"].opps;
        assert_eq!(after_warm, before_warm, "stage_x for small subject must not depend on tourney cache warmup");

        // (b) CSR > 256 parity across stats, inspect, and drilldown when all seat bounties are 0 (`has_bounty() == true`).
        let mut zero_b_hands = Vec::with_capacity(260);
        for i in 0..260u64 {
            zero_b_hands.push(mk_t_hand(
                &format!("pko_zero_{i}"),
                Some("T777100".to_string()),
                1_700_300_000 + i as i64,
                GameFormat::MysteryBounty,
                1_100,
                0,
                vec![
                    seat_b(1, "ZeroPush", 20 * bb, 0, ""),
                    seat_b(2, "ZeroHero", 30 * bb, 0, "Ah Kd"),
                ],
                vec![
                    RawEvent::simple(1, Street::Preflop, ActionKind::PostSb, bb / 2),
                    RawEvent::simple(2, Street::Preflop, ActionKind::PostBb, bb),
                    raise_ev(1, Street::Preflop, 20 * bb),
                    RawEvent::simple(2, Street::Preflop, ActionKind::Call, 19 * bb),
                    RawEvent::simple(1, Street::Showdown, ActionKind::Collect, 40 * bb),
                ],
                "Hand #zero_b",
            ));
        }
        db.ingest_hands("v50122_zero_b", zero_b_hands, vec![]).unwrap();
        let zero_hero_id = db.resolve_player_id(Room::WptGlobal, "ZeroHero").unwrap().unwrap();
        let mut r3 = default_registry();
        r3.register_plain(PlainStatDef::freq(
            "AGGR_BOUNTY_EQ_ZERO",
            StatScope::Preflop,
            Pred::cmp_expr("aggressor_bounty_units == 0").unwrap(),
            Pred::ActionIs(ActionMask::CALL),
            "CSR >256 zero-bounty parity",
        ));
        let q_mb = QueryFilter::new().with_game_format(GameFormat::MysteryBounty);
        let z_stat = StatEngine::compute(&db, &r3, &Subject::player(zero_hero_id), &q_mb, &["AGGR_BOUNTY_EQ_ZERO"]).unwrap()["AGGR_BOUNTY_EQ_ZERO"].opps;
        let z_dist = compute_cell_distribution(&db, &r3, &Subject::player(zero_hero_id), &q_mb, "AGGR_BOUNTY_EQ_ZERO", &CellDistributionRequest::default()).unwrap().stat.opps;
        let z_dd = query_stat_hands(&db, &r3, &Subject::player(zero_hero_id), &q_mb, "AGGR_BOUNTY_EQ_ZERO", HandSet::Opportunity, None, &DrilldownFilter::none(), 10, 0).unwrap().total_count;
        assert_eq!(z_stat, 260);
        assert_eq!(z_dist, 260, "inspect must match stats on CSR >256 zero-bounty Mystery hands");
        assert_eq!(z_dd, 260, "drilldown must match stats on CSR >256 zero-bounty Mystery hands");

        // (c) `SpotStatRuntime` in `compute_pot_report` passes lazy seat bounties.
        let spot_spec = crate::custom_spec::PlainBuilderSpec {
            scope: Some("preflop".to_string()),
            field_comparisons: vec!["aggressor_bounty_units == 5".to_string()],
            action_kinds: vec!["call".to_string()],
            ..Default::default()
        };
        let pot_spot_csr = compute_pot_report(
            &db,
            &Subject::player(hero_id),
            "Hero",
            &PotReportSpec {
                filter: QueryFilter::new().with_game_format(GameFormat::Pko),
                spot_stat_spec: Some(spot_spec.clone()),
                spot_stat_match: Some("act".to_string()),
                ..PotReportSpec::default()
            },
        )
        .unwrap();
        assert_eq!(pot_spot_csr.summary.hands, 261, "SpotStatRuntime (CSR) must see $5 aggressor bounty");
        let pot_spot_pool = compute_pot_report(
            &db,
            &Subject::AllPlayers,
            "All",
            &PotReportSpec {
                filter: QueryFilter::new().with_game_format(GameFormat::Pko),
                spot_stat_spec: Some(spot_spec),
                spot_stat_match: Some("act".to_string()),
                ..PotReportSpec::default()
            },
        )
        .unwrap();
        assert_eq!(pot_spot_pool.summary.hands, 261, "SpotStatRuntime (Pool) must see $5 aggressor bounty");

        // 5. Astra R2 regression check: legacy segments without `hand_players.idx`.
        let seg_ids: Vec<u32> = db.segments().iter().map(|s| s.header().segment_id).collect();
        drop(db);
        for sid in seg_ids {
            let hp_idx = dir
                .join("segments")
                .join(format!("seg_{sid:06}"))
                .join("hand_players.idx");
            let _ = std::fs::remove_file(&hp_idx);
        }
        let db = Database::open_or_create(&dir).unwrap();
        let leg_pool_cov = StatEngine::compute(
            &db,
            &r2,
            &Subject::AllPlayers,
            &QueryFilter::new().with_game_format(GameFormat::Pko),
            &["COVER_FAT_BOUNTY"],
        )
        .unwrap();
        assert_eq!(leg_pool_cov["COVER_FAT_BOUNTY"].opps, 261, "legacy pool fallback must pass seat bounties");
        assert_eq!(leg_pool_cov["COVER_FAT_BOUNTY"].actions, 261);

        let leg_pp_cov = StatEngine::compute_per_player(
            &db,
            &r2,
            &QueryFilter::new().with_game_format(GameFormat::Pko),
            &["COVER_FAT_BOUNTY"],
            0,
            None,
        )
        .unwrap();
        assert_eq!(leg_pp_cov[&hero_id]["COVER_FAT_BOUNTY"].opps, 261, "legacy per-player fallback must pass seat bounties");
        assert_eq!(leg_pp_cov[&hero_id]["COVER_FAT_BOUNTY"].actions, 261);

        let leg_pp_stage = StatEngine::compute_per_player(
            &db,
            &reg,
            &q_ord_stage,
            &["HANDS"],
            0,
            None,
        )
        .unwrap();
        assert_eq!(
            leg_pp_stage.get(&ord_hero_id).map(|m| m["HANDS"].opps).unwrap_or(0),
            0,
            "legacy per-player fallback must apply stage_x filter (tourney S0=50bb => 40/50=0.8x < 1.5x)"
        );

        let leg_pp_mb = StatEngine::compute_per_player(
            &db,
            &reg,
            &q_act,
            &["HANDS"],
            0,
            None,
        )
        .unwrap();
        assert_eq!(
            leg_pp_mb[&hero_id]["HANDS"].opps, 2,
            "legacy per-player fallback must apply mystery_bounty_phase filter"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }
}
