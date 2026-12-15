//! Public-query regressions. Use small canonical hands and actual storage for
//! parity between the VM, the inspector, and the two Pots query paths.
use super::*;
use pd_model::BattleRoyaleStage;

fn with_hands(hands: Vec<CanonicalHand>, check: impl FnOnce(&Database, u64)) {
    let dir = temp_db_dir("stats_regression");
    let mut db = Database::open_or_create(&dir).unwrap();
    db.ingest_hands("hands.txt", hands, vec![]).unwrap();
    let hero = db.resolve_player_id(Room::PokerStars, "Hero").unwrap().unwrap();
    check(&db, hero);
    drop(db);
    let _ = std::fs::remove_dir_all(dir);
}

// BTN opens to 2 bb. BB calls, then folds to the flop bet. Full net +2.5 bb,
// net from the start of the flop +4.5 bb.
fn raised_pot(id: &str, bb: i64, format: GameFormat) -> CanonicalHand {
    let mut hand = mk_hand(
        id,
        1_700_000_100,
        Room::PokerStars,
        format,
        bb,
        vec![seat(1, "Hero", 15 * bb, "As Kc"), seat(2, "SB", 40 * bb, ""), seat(3, "BB", 50 * bb, "")],
        vec![
            RawEvent::simple(2, Street::Preflop, ActionKind::PostSb, bb / 2),
            RawEvent::simple(3, Street::Preflop, ActionKind::PostBb, bb),
            raise_ev(1, Street::Preflop, 2 * bb),
            RawEvent::simple(2, Street::Preflop, ActionKind::Fold, 0),
            RawEvent::simple(3, Street::Preflop, ActionKind::Call, bb),
            RawEvent::simple(3, Street::Flop, ActionKind::Check, 0),
            RawEvent::simple(1, Street::Flop, ActionKind::Bet, 2 * bb),
            RawEvent::simple(3, Street::Flop, ActionKind::Fold, 0),
            RawEvent::simple(1, Street::Flop, ActionKind::UncalledReturn, 2 * bb),
            RawEvent::simple(1, Street::Flop, ActionKind::Collect, 9 * bb / 2),
        ],
        "Ks 8h 3d",
        0,
    );
    if format.is_tournament() {
        hand.tournament_id = Some(format!("t-{id}"));
    }
    hand
}

fn hand_counts(db: &Database, hero: u64, q: &QueryFilter) -> [u64; 4] {
    let subject = Subject::player(hero);
    let reg = canonical_pack();
    let dd = query_stat_hands(
        db,
        &reg,
        &subject,
        q,
        "HANDS",
        HandSet::Action,
        None,
        &DrilldownFilter::none(),
        20,
        0,
    )
    .unwrap();
    let dist = compute_cell_distribution(db, &reg, &subject, q, "HANDS", &CellDistributionRequest::default())
        .unwrap();
    let vm = StatEngine::compute(db, &reg, &subject, q, &["HANDS"]).unwrap();
    let pots =
        compute_pot_report(db, &subject, "Hero", &PotReportSpec { filter: q.clone(), ..Default::default() })
            .unwrap();
    [dd.total_count, dist.stat.actions, vm["HANDS"].actions, pots.matched_hands]
}

#[test]
fn hand_and_decision_slots_do_not_wrap_at_65536() {
    with_hands(vec![raised_pot("wide", UNIT_SCALE, GameFormat::Cash)], |db, hero| {
        let boundary = u16::MAX as usize + 1;
        let hand = PlainStatDef::freq("", StatScope::Hand, Pred::True, Pred::True, "");
        let decision = PlainStatDef::freq("", StatScope::Preflop, Pred::True, Pred::True, "");
        let mut defs = vec![hand; boundary + 2];
        defs[1] = decision.clone();
        defs[boundary + 1] = decision;
        let results = StatEngine::compute_plain_defs(
            db, &Subject::player(hero), &QueryFilter::new(), &defs,
        ).unwrap();
        assert_eq!(results.len(), boundary + 2);
        for i in [0, 1, boundary - 1, boundary, boundary + 1] {
            assert_eq!((results[i].opps, results[i].actions), (1, 1), "slot {i}");
        }
    });
}

#[test]
fn exact_stack_endpoints_are_identical_across_engines() {
    // Multiplying by a reciprocal rounds exactly 15 bb in opposite directions.
    with_hands(
        vec![
            raised_pot("bb10", 10 * UNIT_SCALE, GameFormat::Mtt),
            raised_pot("bb350", 350 * UNIT_SCALE, GameFormat::Mtt),
        ],
        |db, hero| {
            for basis in [
                StackBasis::StartingOwnStack,
                StackBasis::OwnStack,
                StackBasis::StartingEffStack,
                StackBasis::EffStackAtDecision,
            ] {
                for (sf, expected) in [
                    (StackFilter::between(basis, Some(15.0), Some(15.0)), 2),
                    (StackFilter::half_open(basis, 0.0, 15.0), 0),
                    (StackFilter::half_open(basis, 15.0, 20.0), 2),
                ] {
                    let q = QueryFilter::new().with_stack_filter(sf);
                    assert_eq!(hand_counts(db, hero, &q), [expected; 4], "{basis:?}");
                    let mut reg = canonical_pack();
                    let mut scoped = reg.get_plain("RFI").unwrap().clone().with_filter(q.clone());
                    scoped.id = "SCOPED".into();
                    reg.register_plain(scoped);
                    for (filter, id) in [(&q, "RFI"), (&QueryFilter::default(), "SCOPED")] {
                        let result =
                            StatEngine::compute(db, &reg, &Subject::player(hero), filter, &[id]).unwrap();
                        assert_eq!(result[id].actions, expected, "{basis:?} {id}");
                    }
                }
            }
        },
    );
}

#[test]
fn starting_effective_stack_sees_players_acting_after_hero_folds() {
    let bb = UNIT_SCALE;
    let hand = mk_hand(
        "behind",
        1_700_000_200,
        Room::PokerStars,
        GameFormat::Cash,
        bb,
        vec![
            seat(1, "Button", 80 * bb, ""),
            seat(2, "SB", 10 * bb, ""),
            seat(3, "BB", 20 * bb, ""),
            seat(4, "Hero", 50 * bb, "7h 2d"),
        ],
        vec![
            RawEvent::simple(2, Street::Preflop, ActionKind::PostSb, bb / 2),
            RawEvent::simple(3, Street::Preflop, ActionKind::PostBb, bb),
            RawEvent::simple(4, Street::Preflop, ActionKind::Fold, 0),
            RawEvent::simple(1, Street::Preflop, ActionKind::Fold, 0),
            RawEvent::simple(2, Street::Preflop, ActionKind::Fold, 0),
            RawEvent::simple(3, Street::Preflop, ActionKind::UncalledReturn, bb / 2),
            RawEvent::simple(3, Street::Preflop, ActionKind::Collect, bb),
        ],
        "",
        0,
    );
    with_hands(vec![hand], |db, hero| {
        let q = QueryFilter::new().with_stack_filter(StackFilter::between(
            StackBasis::StartingEffStack,
            Some(45.0),
            None,
        ));
        assert_eq!(hand_counts(db, hero, &q), [1; 4]);
        let pairwise =
            q.with_stack_filter(StackFilter::between(StackBasis::PairwisePostflop, Some(0.0), None));
        assert_eq!(hand_counts(db, hero, &pairwise), [1; 4]);
    });
}

#[test]
fn street_ev_on_hands_is_independent_of_other_requested_stats() {
    with_hands(vec![raised_pot("ev", UNIT_SCALE, GameFormat::Cash)], |db, hero| {
        let mut reg = canonical_pack();
        reg.register_expression(ExpressionStatDef::parse("FLOP_EV", "EVTotalNetBB(HANDS, flop)").unwrap());
        let q = QueryFilter::default();
        for stats in [&["FLOP_EV", "CBET_FLOP"][..], &["FLOP_EV"]] {
            let single = StatEngine::compute(db, &reg, &Subject::player(hero), &q, stats).unwrap();
            let multi = StatEngine::compute_per_player(db, &reg, &q, stats, 0, None).unwrap();
            assert_eq!(single["FLOP_EV"].value, Some(4.5), "{stats:?}");
            assert_eq!(multi[&hero]["FLOP_EV"].value, Some(4.5), "{stats:?}");
        }
    });
}

#[test]
fn folded_player_street_ev_is_independent_of_other_requested_stats() {
    with_hands(vec![raised_pot("blind", UNIT_SCALE, GameFormat::Cash)], |db, _| {
        let sb = db.resolve_player_id(Room::PokerStars, "SB").unwrap().unwrap();
        let mut reg = canonical_pack();
        reg.register_expression(ExpressionStatDef::parse("FLOP_EV", "EVTotalNetBB(HANDS, flop)").unwrap());
        reg.register_plain(PlainStatDef::mean(
            "BETS",
            StatScope::Hand,
            Pred::True,
            NumericField::NbFlop,
            1.0,
            "",
        ));
        for ids in [&["FLOP_EV", "BETS"][..], &["FLOP_EV"]] {
            let result =
                StatEngine::compute(db, &reg, &Subject::player(sb), &QueryFilter::default(), ids).unwrap();
            // The small blind already folded, no further chips were invested.
            assert_eq!(result["FLOP_EV"].value, Some(0.0), "{ids:?}");
        }
    });
}

fn allin_runout() -> CanonicalHand {
    let bb = UNIT_SCALE;
    mk_hand(
        "runout",
        1_700_000_150,
        Room::PokerStars,
        GameFormat::Cash,
        bb,
        vec![seat(1, "Hero", 20 * bb, "As Ac"), seat(2, "BB", 20 * bb, "Ks Kc")],
        vec![
            RawEvent::simple(1, Street::Preflop, ActionKind::PostSb, bb / 2),
            RawEvent::simple(2, Street::Preflop, ActionKind::PostBb, bb),
            RawEvent::simple(1, Street::Preflop, ActionKind::AllIn, 39 * bb / 2),
            RawEvent::simple(2, Street::Preflop, ActionKind::AllIn, 19 * bb),
            RawEvent::simple(1, Street::Showdown, ActionKind::Collect, 40 * bb),
        ],
        "7c 6d 2s 9h 3c",
        0,
    )
}

#[test]
fn allin_runout_street_ev_keeps_preflop_investment() {
    with_hands(vec![allin_runout()], |db, hero| {
        let mut reg = canonical_pack();
        for street in ["flop", "turn", "river"] {
            reg.register_expression(
                ExpressionStatDef::parse(street, &format!("EVTotalNetBB(HANDS, {street})")).unwrap(),
            );
        }
        let result = StatEngine::compute(
            db,
            &reg,
            &Subject::player(hero),
            &QueryFilter::default(),
            &["HANDS", "flop", "turn", "river"],
        )
        .unwrap();
        let ev = result["HANDS"].ev_net_bb_total;
        for street in ["flop", "turn", "river"] {
            assert_eq!(result[street].value, Some(ev + 20.0), "{street}");
        }
    });
}

#[test]
fn distribution_lost_showdowns_match_vm() {
    with_hands(vec![allin_runout()], |db, _| {
        let bb = db.resolve_player_id(Room::PokerStars, "BB").unwrap().unwrap();
        let subject = Subject::player(bb);
        let mut reg = canonical_pack();
        reg.register_plain(PlainStatDef::freq("PRE", StatScope::Preflop, Pred::True, Pred::True, ""));
        let q = QueryFilter::default();
        let result = StatEngine::compute(db, &reg, &subject, &q, &["HANDS", "PRE"]).unwrap();
        for id in ["HANDS", "PRE"] {
            let dist =
                compute_cell_distribution(db, &reg, &subject, &q, id, &CellDistributionRequest::default())
                    .unwrap();
            assert_eq!(result[id].lost_at_sd_cases, 1);
            assert_eq!(dist.stat.lost_at_sd_cases, result[id].lost_at_sd_cases, "{id}");
        }
    });
}

#[test]
fn distribution_hand_street_totals_match_vm() {
    with_hands(vec![raised_pot("ev", UNIT_SCALE, GameFormat::Cash)], |db, hero| {
        let subject = Subject::player(hero);
        let mut reg = canonical_pack();
        reg.register_plain(PlainStatDef::freq("SAW", StatScope::Hand, Pred::True, Pred::SawFlop, ""));
        let q = QueryFilter::default();
        let result = StatEngine::compute(db, &reg, &subject, &q, &["SAW"]).unwrap();
        let dist =
            compute_cell_distribution(db, &reg, &subject, &q, "SAW", &CellDistributionRequest::default())
                .unwrap();
        assert_eq!(result["SAW"].ev_from_street_bb_total[..2], [2.5, 4.5]);
        assert_eq!(dist.stat.ev_from_street_bb_total, result["SAW"].ev_from_street_bb_total);
    });
}

#[test]
fn mean_fields_are_independent_of_other_requested_stats() {
    with_hands(vec![raised_pot("mean", UNIT_SCALE, GameFormat::Cash)], |db, hero| {
        let mut reg = canonical_pack();
        for (field, value) in [
            (NumericField::StartingEffStackBb, 15.0),
            (NumericField::PreflopRaises, 1.0),
            (NumericField::FlopInitialPotBb, 4.5),
            (NumericField::NbFlop, 1.0),
        ] {
            reg.register_plain(PlainStatDef::mean("FIELD", StatScope::Hand, Pred::True, field, 1.0, ""));
            for ids in [&["FIELD", "CBET_FLOP"][..], &["FIELD"]] {
                let values =
                    StatEngine::compute(db, &reg, &Subject::player(hero), &QueryFilter::default(), ids)
                        .unwrap();
                assert_eq!(values["FIELD"].value, Some(value), "{field:?} {ids:?}");
            }
        }
    });
}

#[test]
fn tournament_entries_apply_global_filters() {
    with_hands(vec![raised_pot("mtt", UNIT_SCALE, GameFormat::Mtt)], |db, hero| {
        for filter in [
            QueryFilter::new().with_players_range(Some(4), None),
            QueryFilter::new().with_table_max(None, Some(5)),
            QueryFilter::new().with_bb_range(Some(UNIT_SCALE * 2), None),
            QueryFilter::new().with_position(Position::Sb),
            QueryFilter::new().with_stack_filter(StackFilter::between(
                StackBasis::StartingOwnStack,
                Some(30.0),
                None,
            )),
        ] {
            let spec = PotReportSpec { filter, ..Default::default() };
            let report = compute_pot_report(db, &Subject::player(hero), "Hero", &spec).unwrap();
            assert_eq!(report.summary.hands, 0);
            assert!(report.mtt_entries.is_none(), "excluded hands leaked into entries: {:?}", spec.filter);
        }
        let filter = QueryFilter { only_with_hole_cards: true, ..Default::default() };
        let sb = db.resolve_player_id(Room::PokerStars, "SB").unwrap().unwrap();
        for (pid, expected) in [(hero, true), (sb, false)] {
            let entry = pot_report::compute_mtt_entries(db, &Subject::player(pid), &filter).unwrap();
            assert_eq!(entry.is_some(), expected);
        }
    });
}

#[test]
fn tournament_entry_lookback_prevents_false_first_entry() {
    let past = raised_pot("past", UNIT_SCALE, GameFormat::Mtt);
    let mut current = raised_pot("current", UNIT_SCALE, GameFormat::Mtt);
    current.tournament_id = past.tournament_id.clone();
    current.hand_rec.timestamp_utc += 60;
    let time = current.hand_rec.timestamp_utc;
    with_hands(vec![past, current], |db, hero| {
        let filter = QueryFilter::new().with_timestamp_range(Some(time), Some(time));
        let entries = pot_report::compute_mtt_entries(db, &Subject::player(hero), &filter).unwrap().unwrap();
        assert_eq!(entries.initial_entries.n, 0);
        assert_eq!(entries.all_entries.hands, 1);
        assert_eq!(entries.total_tournaments_count, 1);
    });
}

#[test]
fn tournament_entries_apply_battle_royale_stage() {
    let mut rush = raised_pot("rush", UNIT_SCALE, GameFormat::BattleRoyale);
    rush.hand_rec.table_max = 5;
    let final_table = raised_pot("ft", UNIT_SCALE, GameFormat::BattleRoyale);
    with_hands(vec![rush, final_table], |db, hero| {
        let subject = Subject::player(hero);
        let stage_only = QueryFilter::new().with_battle_royale_stage(BattleRoyaleStage::Rush);
        let entries = pot_report::compute_mtt_entries(db, &subject, &stage_only).unwrap().unwrap();
        assert_eq!(entries.all_entries.hands, 1);
        let filter = QueryFilter::new()
            .with_game_format(GameFormat::BattleRoyale)
            .with_battle_royale_stage(BattleRoyaleStage::Rush);
        let spec = PotReportSpec { filter, ..Default::default() };
        let (report, _) = compute_pot_report_with_index(db, &subject, "Hero", &spec, None).unwrap();
        assert_eq!(report.summary.hands, 1);
        let (cached, _) =
            compute_pot_report_with_index(db, &subject, "Hero", &spec, Some(report.mtt_entries.clone()))
                .unwrap();
        for r in [report, cached] {
            let entries = r.mtt_entries.unwrap();
            assert_eq!(entries.all_entries.hands, 1);
            assert_eq!(entries.total_tournaments_count, 1);
        }
    });
}

#[test]
fn uncached_uid_limit_counts_unique_hands_not_player_records() {
    let bb = UNIT_SCALE;
    let mut events = vec![
        RawEvent::simple(2, Street::Preflop, ActionKind::PostSb, bb / 2),
        RawEvent::simple(3, Street::Preflop, ActionKind::PostBb, bb),
    ];
    for seat in [4, 5, 6, 1, 2] {
        events.push(RawEvent::simple(seat, Street::Preflop, ActionKind::Fold, 0));
    }
    events.push(RawEvent::simple(3, Street::Preflop, ActionKind::UncalledReturn, bb / 2));
    events.push(RawEvent::simple(3, Street::Preflop, ActionKind::Collect, bb));
    let template = mk_hand(
        "six",
        1_700_000_000,
        Room::PokerStars,
        GameFormat::Cash,
        bb,
        vec![
            seat(1, "Hero", 100 * bb, ""),
            seat(2, "SB", 100 * bb, ""),
            seat(3, "BB", 100 * bb, ""),
            seat(4, "UTG", 100 * bb, ""),
            seat(5, "HJ", 100 * bb, ""),
            seat(6, "CO", 100 * bb, ""),
        ],
        events,
        "",
        0,
    );
    let hands = (1..=1_400)
        .map(|id| {
            let mut hand = template.clone();
            hand.hand_rec.dedup_key = id;
            hand.hand_rec.timestamp_utc += id as i64;
            hand.room_hand_id.clear();
            hand.raw_text.clear();
            hand
        })
        .collect();
    with_hands(hands, |db, _| {
        let spec = PotReportSpec::default();
        let subject = Subject::AllPlayers;
        let (_, index) = compute_pot_report_with_index(db, &subject, "All", &spec, None).unwrap();
        let index = index.unwrap();
        for sort in [PotHandsSort::DateDesc, PotHandsSort::WonDesc] {
            let (expected, count) = query_cached_pot_hand_uids(&index, None, sort, 1_000, false);
            let (actual, uncached_count) = query_pot_report_hand_uids_cancellable(
                db,
                &subject,
                &spec,
                None,
                sort,
                1_000,
                false,
                &|| false,
            )
            .unwrap();
            assert_eq!(count, 8_400);
            assert_eq!(uncached_count, count);
            assert_eq!(expected.len(), 1_000);
            assert_eq!(actual.len(), expected.len(), "{sort:?}");
            assert_eq!(actual, expected);
        }
    });
}

fn preflop_position(id: &str, opp: Pred) -> PlainStatDef {
    PlainStatDef::freq(id, StatScope::Preflop, opp, Pred::True, "")
}

#[test]
fn audit_position_filter_preserves_raw_hand_street_ev() {
    with_hands(vec![raised_pot("position-ev", UNIT_SCALE, GameFormat::Cash)], |db, hero| {
        let mut reg = canonical_pack();
        reg.register_expression(
            ExpressionStatDef::parse("EV_TOTAL_FLOP", "EVTotalNetBB(HANDS, flop)").unwrap(),
        );
        let q = QueryFilter::default();
        let subject = Subject::player(hero);
        for (id, pos, expected) in [("FLOP_BB", Position::Bb, 0), ("FLOP_BTN", Position::Btn, 1)] {
            let def = PlainStatDef::freq(
                id, StatScope::Flop, Pred::HeroPosIn(pos_bit(pos)), Pred::True, "",
            );
            reg.register_plain(def.clone());
            // `HANDS` + positional decision stat must NOT defeat `replay_pos_mask` skipping!
            let StatDef::Plain(hands_def) = reg.get("HANDS").unwrap() else {
                panic!("HANDS must be a plain stat");
            };
            let no_ev_batch = vm::CompiledBatch::compile(&[hands_def.clone(), def]);
            let seg = &db.segments()[0];
            let player = seg.player_hands_slice(hero)[0];
            assert_eq!(
                no_ev_batch.hand_needs_replay_for_hand(&seg.hands()[0], &player, &q.compile(&subject)),
                expected == 1,
            );
            // Explicitly requesting street EV forces full street replay and returns exact flop EV.
            let ids = ["EV_TOTAL_FLOP", id];
            let single = StatEngine::compute(db, &reg, &subject, &q, &ids).unwrap();
            let multi = StatEngine::compute_per_player(db, &reg, &q, &ids, 0, None).unwrap();
            for values in [&single, &multi[&hero]] {
                assert_eq!(values[id].opps, expected);
                assert_eq!(values["EV_TOTAL_FLOP"].value, Some(4.5), "{id}");
            }
        }
    });
}

#[test]
fn audit_numeric_band_prioritizes_stack_over_earlier_nstreet() {
    with_hands(vec![raised_pot("band-prio", UNIT_SCALE, GameFormat::Cash)], |db, hero| {
        let mut reg = canonical_pack();
        // raised_pot has starting Hero stack 15 bb -> flop EffTotalStreetStackBb is 13 bb (outside [1..5], inside [10..20]).
        let mw = PlainStatDef::freq(
            "MW_STACK",
            StatScope::Flop,
            Pred::And(vec![
                Pred::cmp_field(NumericField::NStreet, CmpOp::Ge, 3.0),
                Pred::cmp_field(NumericField::EffTotalStreetStackBb, CmpOp::Ge, 1.0),
                Pred::cmp_field(NumericField::EffTotalStreetStackBb, CmpOp::Le, 5.0),
            ]),
            Pred::True,
            "",
        );
        let hu = PlainStatDef::freq(
            "HU_STACK",
            StatScope::Flop,
            Pred::And(vec![
                Pred::cmp_field(NumericField::NStreet, CmpOp::Ge, 2.0),
                Pred::cmp_field(NumericField::NStreet, CmpOp::Le, 2.0),
                Pred::cmp_field(NumericField::EffTotalStreetStackBb, CmpOp::Ge, 1.0),
                Pred::cmp_field(NumericField::EffTotalStreetStackBb, CmpOp::Le, 5.0),
            ]),
            Pred::True,
            "",
        );
        let mut ids: Vec<&'static str> = Vec::new();
        for i in 0..18 {
            let sid: &'static str = Box::leak(format!("BAND_CHECK_{i}").into_boxed_str());
            let mut s = if i % 2 == 0 { mw.clone() } else { hu.clone() };
            s.id = sid.to_string();
            reg.register_plain(s);
            ids.push(sid);
        }
        let res = StatEngine::compute(db, &reg, &Subject::player(hero), &QueryFilter::default(), &ids).unwrap();
        for sid in &ids {
            assert_eq!(res[*sid].opps, 0, "{sid}");
        }
        let mut ids_hit = Vec::new();
        for i in 0..17 {
            let sid: &'static str = Box::leak(format!("BAND_HIT_{i}").into_boxed_str());
            let mut s = PlainStatDef::freq(
                sid,
                StatScope::Flop,
                Pred::And(vec![
                    Pred::cmp_field(NumericField::NStreet, CmpOp::Ge, 2.0),
                    Pred::cmp_field(NumericField::NStreet, CmpOp::Le, 2.0),
                    Pred::cmp_field(NumericField::EffTotalStreetStackBb, CmpOp::Ge, 10.0),
                    Pred::cmp_field(NumericField::EffTotalStreetStackBb, CmpOp::Le, 20.0),
                ]),
                Pred::True,
                "",
            );
            s.id = sid.to_string();
            reg.register_plain(s);
            ids_hit.push(sid);
        }
        let hit_res = StatEngine::compute(db, &reg, &Subject::player(hero), &QueryFilter::default(), &ids_hit).unwrap();
        assert_eq!(hit_res[ids_hit[0]].opps, 1);
    });
}

#[test]
fn audit_opener_after_fold_is_visible_to_the_hand_but_not_the_earlier_decision() {
    let bb = UNIT_SCALE;
    let hand = mk_hand(
        "late-open",
        1_700_000_202,
        Room::PokerStars,
        GameFormat::Cash,
        bb,
        vec![
            seat(1, "Button", 80 * bb, ""),
            seat(2, "SB", 10 * bb, ""),
            seat(3, "BB", 20 * bb, ""),
            seat(4, "Hero", 50 * bb, "7h 2d"),
        ],
        vec![
            RawEvent::simple(2, Street::Preflop, ActionKind::PostSb, bb / 2),
            RawEvent::simple(3, Street::Preflop, ActionKind::PostBb, bb),
            RawEvent::simple(4, Street::Preflop, ActionKind::Fold, 0),
            raise_ev(1, Street::Preflop, 2 * bb),
            RawEvent::simple(2, Street::Preflop, ActionKind::Fold, 0),
            RawEvent::simple(3, Street::Preflop, ActionKind::Fold, 0),
            RawEvent::simple(1, Street::Preflop, ActionKind::UncalledReturn, bb),
            RawEvent::simple(1, Street::Preflop, ActionKind::Collect, 5 * bb / 2),
        ],
        "",
        0,
    );
    with_hands(vec![hand], |db, hero| {
        let mut reg = StatRegistry::new();
        for (id, scope) in [("WHOLE", StatScope::Hand), ("FACING", StatScope::Preflop)] {
            reg.register_plain(PlainStatDef::freq(
                id, scope, Pred::OpenerPosIn(pos_bit(Position::Btn)), Pred::True, "",
            ));
        }
        reg.register_plain(PlainStatDef::mean(
            "DEPTH", StatScope::Hand, Pred::True, NumericField::StartingEffStackBb, 1.0, "",
        ));
        let q = QueryFilter::default();
        for ids in [&["WHOLE"][..], &["WHOLE", "DEPTH"]] {
            let result = StatEngine::compute(db, &reg, &Subject::player(hero), &q, ids).unwrap();
            assert_eq!((result["WHOLE"].opps, result["WHOLE"].actions), (1, 1));
        }
        let sb = db.resolve_player_id(Room::PokerStars, "SB").unwrap().unwrap();
        for (pid, expected) in [(hero, 0), (sb, 1)] {
            for ids in [&["FACING"][..], &["FACING", "DEPTH"]] {
                let result = StatEngine::compute(db, &reg, &Subject::player(pid), &q, ids).unwrap();
                assert_eq!(result["FACING"].opps, expected, "{pid} {ids:?}");
            }
        }
    });
}

#[test]
fn position_replay_empty_intersections_never_match() {
    with_hands(vec![raised_pot("disjoint", UNIT_SCALE, GameFormat::Cash)], |db, hero| {
        let btn = Pred::HeroPosIn(pos_bit(Position::Btn));
        let sb = Pred::HeroPosIn(pos_bit(Position::Sb));
        let defs = [
            preflop_position("CONFLICT", Pred::and(vec![btn, sb])),
            preflop_position("EMPTY", Pred::HeroPosIn(0)),
        ];
        let results =
            StatEngine::compute_plain_defs(db, &Subject::player(hero), &QueryFilter::default(), &defs)
                .unwrap();
        assert_eq!(results.iter().map(|r| r.opps).collect::<Vec<_>>(), [0, 0]);
    });
}

#[test]
fn position_replay_uses_union_and_canonical_seats() {
    with_hands(vec![raised_pot("positions", UNIT_SCALE, GameFormat::Cash)], |db, hero| {
        let seg = &db.segments()[0];
        let mut hand = seg.hands()[0];
        let mut player = seg.player_hands_slice(hero)[0];
        let global = QueryFilter::default().compile(&Subject::AllPlayers);
        let btn = Pred::HeroPosIn(pos_bit(Position::Btn));
        let sb = Pred::HeroPosIn(pos_bit(Position::Sb));
        let bb = Pred::HeroPosIn(pos_bit(Position::Bb));
        let blind = preflop_position("B", Pred::or(vec![sb.clone(), bb]));
        let button = preflop_position("BTN", btn);
        let either = vm::CompiledBatch::compile(&[blind.clone(), button]);
        let blinds = vm::CompiledBatch::compile(std::slice::from_ref(&blind));
        assert!(!blinds.hand_needs_replay_for_hand(&hand, &player, &global));
        assert!(either.hand_needs_replay_for_hand(&hand, &player, &global));
        let reg = canonical_pack();
        for (id, needs_replay) in [("HANDS", false), ("VPIP", true)] {
            let def = reg.get_plain(id).unwrap().clone();
            let mixed = vm::CompiledBatch::compile(&[blind.clone(), def]);
            assert_eq!(mixed.hand_needs_replay_for_hand(&hand, &player, &global), needs_replay);
        }
        // A raw button in heads-up is the canonical small blind.
        hand.n_players = 2;
        player.position = Position::Btn as u8;
        assert!(blinds.hand_needs_replay_for_hand(&hand, &player, &global));
        hand.n_players = 6;
        player.position = Position::Co as u8;
        assert!(!either.hand_needs_replay_for_hand(&hand, &player, &global));
        for unconstrained in [Pred::True, Pred::or(vec![sb, Pred::IsCash]), Pred::HeroPosIn(STRADDLE_POS_BIT)]
        {
            let batch = vm::CompiledBatch::compile(&[blind.clone(), preflop_position("X", unconstrained)]);
            assert!(batch.hand_needs_replay_for_hand(&hand, &player, &global));
        }
    });
}

#[test]
fn position_replay_preserves_hand_stats_and_players_without_decisions() {
    let bb = UNIT_SCALE;
    let walk = mk_hand(
        "walk",
        1_700_000_201,
        Room::PokerStars,
        GameFormat::Cash,
        bb,
        vec![seat(1, "SB", 10 * bb, ""), seat(2, "Hero", 20 * bb, "7h 2d")],
        vec![
            RawEvent::simple(1, Street::Preflop, ActionKind::PostSb, bb / 2),
            RawEvent::simple(2, Street::Preflop, ActionKind::PostBb, bb),
            RawEvent::simple(1, Street::Preflop, ActionKind::Fold, 0),
            RawEvent::simple(2, Street::Preflop, ActionKind::UncalledReturn, bb / 2),
            RawEvent::simple(2, Street::Preflop, ActionKind::Collect, bb),
        ],
        "",
        0,
    );
    with_hands(vec![walk, raised_pot("open", bb, GameFormat::Cash)], |db, hero| {
        let mut reg = canonical_pack();
        reg.register_plain(preflop_position("BIG", Pred::HeroPosIn(pos_bit(Position::Bb))));
        let q = QueryFilter::default();
        let mixed = StatEngine::compute(db, &reg, &Subject::player(hero), &q, &["HANDS", "BIG"]).unwrap();
        assert_eq!(mixed["HANDS"].actions, 2);
        assert_eq!(mixed["BIG"].opps, 0);
        let ids = ["HANDS", "BIG", "VPIP"];
        let all = StatEngine::compute(db, &reg, &Subject::player(hero), &q, &ids).unwrap();
        let players = StatEngine::compute_per_player(db, &reg, &q, &ids, 0, None).unwrap();
        for id in ids {
            let solo = StatEngine::compute(db, &reg, &Subject::player(hero), &q, &[id]).unwrap();
            assert_eq!(solo[id], all[id]);
            assert_eq!(players[&hero][id], all[id]);
        }
        assert_eq!(all["HANDS"].actions, 2);
        assert_eq!(all["VPIP"].actions, 1);
        assert_eq!(all["BIG"].opps, 0);
    });
}

#[test]
fn stack_bands_match_individual_predicates_on_edges_and_inside_boolean_expressions() {
    with_hands(vec![raised_pot("ranges", UNIT_SCALE, GameFormat::Cash)], |db, hero| {
        let mut defs = Vec::new();
        for field in [NumericField::OwnStackBb, NumericField::EffTotalStreetStackBb] {
            for (low, high) in [(5., 15.), (15., 15.), (15., 25.), (15.01, 17.), (16., 14.)] {
                let band = Pred::and(vec![
                    Pred::cmp_field(field, CmpOp::Ge, low),
                    Pred::cmp_field(field, CmpOp::Le, high),
                ]);
                for pred in [
                    band.clone(),
                    Pred::not(band.clone()),
                    Pred::or(vec![band, Pred::True]),
                    Pred::and(vec![
                        Pred::cmp_field(field, CmpOp::Ge, low),
                        Pred::cmp_field(field, CmpOp::Le, high),
                        Pred::False,
                    ]),
                ] {
                    defs.push(preflop_position(&format!("S{}", defs.len()), pred));
                }
            }
        }
        let q = QueryFilter::default();
        let subject = Subject::player(hero);
        let grouped = StatEngine::compute_plain_defs(db, &subject, &q, &defs).unwrap();
        assert_eq!(grouped[0].opps, 1);
        assert_eq!(grouped[4].opps, 1);
        assert_eq!(grouped[8].opps, 1);
        assert_eq!(grouped[12].opps, 0);
        for (def, actual) in defs.iter().zip(&grouped) {
            let plain = StatEngine::compute_plain_defs(db, &subject, &q, std::slice::from_ref(def)).unwrap();
            assert_eq!(*actual, plain[0], "{}", def.id);
        }
    });
}

#[test]
fn repeated_numeric_bands_preserve_ratio_boundaries_and_zero_division() {
    use ArithExpr::{Const, Div, Field};
    use NumericField::{AnteBb, PotBeforeBb, StreetInitialSpr, ToCallBb};
    with_hands(
        vec![raised_pot("ratio", 100 * UNIT_SCALE, GameFormat::Mtt)],
        |db, hero| {
            let compare = |den, op, limit| Pred::ArithCmp {
                lhs: Div(Box::new(Field(ToCallBb)), Box::new(Field(den))),
                op,
                rhs: Const(limit),
            };
            // Hero faces 1 bb into 1.5 bb. The ante is zero.
            let edge = 1.0 / 1.5;
            let ratio = |den, high| {
                Pred::and(vec![
                    compare(den, CmpOp::Ge, 0.0),
                    compare(den, CmpOp::Le, high),
                ])
            };
            let zero = ratio(AnteBb, 2.0);
            let cases = [
                (ratio(PotBeforeBb, edge), 1),
                (ratio(PotBeforeBb, edge - 1e-8), 0),
                (zero.clone(), 0),
                (Pred::not(zero.clone()), 1),
                (Pred::or(vec![zero, Pred::True]), 1),
                (
                    Pred::and(vec![
                        Pred::cmp_field(StreetInitialSpr, CmpOp::Ge, 10.0),
                        Pred::cmp_field(StreetInitialSpr, CmpOp::Le, 10.0),
                    ]),
                    1,
                ),
                (
                    Pred::and(vec![
                        compare(PotBeforeBb, CmpOp::Ge, 0.1),
                        compare(AnteBb, CmpOp::Le, 1.0),
                    ]),
                    0,
                ),
            ];
            let defs: Vec<_> = cases
                .iter()
                .cycle()
                .take(32)
                .enumerate()
                .map(|(i, (p, _))| preflop_position(&format!("R{i}"), p.clone()))
                .collect();
            let subject = Subject::player(hero);
            let q = QueryFilter::default();
            let results = StatEngine::compute_plain_defs(db, &subject, &q, &defs).unwrap();
            for (i, (def, value)) in defs.iter().zip(results).enumerate() {
                let plain =
                    StatEngine::compute_plain_defs(db, &subject, &q, std::slice::from_ref(def))
                        .unwrap();
                assert_eq!(value, plain[0], "{}", def.id);
                assert_eq!(value.opps, cases[i % cases.len()].1, "{}", def.id);
            }
        },
    );
}

#[test]
fn sparse_replay_rechecks_the_player_and_filters_and_honors_cancel() {
    let hands = vec![
        raised_pot("cash", UNIT_SCALE, GameFormat::Cash),
        raised_pot("mtt", 100 * UNIT_SCALE, GameFormat::Mtt),
    ];
    with_hands(hands, |db, hero| {
        let cache = pd_storage::segment::PlayerEventCache::default();
        let sb = db.resolve_player_id(Room::PokerStars, "SB").unwrap().unwrap();
        let registry = canonical_pack();
        let ids = ["HANDS", "CBET_FLOP", "VPIP"];
        for player in [hero, sb, hero] {
            let subject = Subject::player(player);
            for q in [
                QueryFilter::default().with_game_format(GameFormat::Cash),
                QueryFilter::default(),
                QueryFilter::default().with_game_format(GameFormat::Mtt),
            ] {
                let expected = StatEngine::compute(db, &registry, &subject, &q, &ids).unwrap();
                let actual = StatEngine::compute_cancellable_with_cache(
                    db, &registry, &subject, &q, &ids, &|| false, Some(&cache),
                ).unwrap();
                assert_eq!(expected, actual);
                assert_eq!(actual["HANDS"].actions, if q.game_formats.is_empty() { 2 } else { 1 });
                assert!(matches!(
                    StatEngine::compute_cancellable_with_cache(
                        db, &registry, &subject, &q, &ids, &|| true, Some(&cache),
                    ),
                    Err(StatsError::Cancelled)
                ));
            }
        }
    });
}

#[test]
fn cached_inspection_preserves_distribution_and_filtered_hand_pages() {
    let hands = vec![
        raised_pot("cash", UNIT_SCALE, GameFormat::Cash),
        raised_pot("mtt1", 100 * UNIT_SCALE, GameFormat::Mtt),
        raised_pot("mtt2", 200 * UNIT_SCALE, GameFormat::Mtt),
    ];
    with_hands(hands, |db, hero| {
        let cache = pd_storage::segment::PlayerEventCache::default();
        let subject = Subject::player(hero);
        let mut reg = canonical_pack();
        reg.register_expression(ExpressionStatDef::parse("C_ALIAS", "Value(CBET_FLOP)").unwrap());
        reg.register_expression(ExpressionStatDef::parse("C_INV", "100 - Value(CBET_FLOP)").unwrap());
        let q = QueryFilter::default().with_game_format(GameFormat::Mtt);
        let req = CellDistributionRequest::default();
        let inline = InlineDrilldownSpec {
            set: HandSet::Action,
            only_with_hole_cards: true,
            sizing_basis: SizingBasis::AmountToPot,
            is_facing_bet: None,
            limit: 1,
            offset: 0,
        };

        // The popup warmed all formats. The inspector must still apply its own filter.
        StatEngine::compute_cancellable_with_cache(
            db, &reg, &subject, &QueryFilter::default(), &["CBET_FLOP"], &|| false, Some(&cache),
        ).unwrap();
        let inspect = |id: &str, cancel: bool| {
            distributions::compute_cell_distribution_with_hands_and_cache(
                db, &reg, &subject, &q, id, &req, Some(&inline), &|| cancel, Some(&cache),
            )
        };
        for id in ["CBET_FLOP", "C_ALIAS", "C_INV"] {
            let expected = compute_cell_distribution_with_hands(
                db, &reg, &subject, &q, id, &req, Some(&inline),
            ).unwrap();
            let actual = inspect(id, false).unwrap();
            assert_eq!(actual, expected);
            if id != "C_INV" {
                assert_eq!(actual.0.stat.actions, 2);
                assert_eq!(actual.1.unwrap().hands.len(), 1);
            }
        }
        assert!(matches!(inspect("C_ALIAS", true), Err(StatsError::Cancelled)));

        let filter = DrilldownFilter::combo(parse_combo_169_label("AKo").unwrap());
        let page = |offset, minus, cancel: bool| {
            drilldown::query_stat_hands_with_minus_set_and_cache(
                db, &reg, &subject, &q, "CBET_FLOP", HandSet::Opportunity, minus, &filter,
                1, offset, &|| cancel, Some(&cache),
            )
        };
        let all = query_stat_hands_with_minus_set(
            db, &reg, &subject, &q, "CBET_FLOP", HandSet::Opportunity, None, &filter, 2, 0,
        ).unwrap();
        assert_eq!(all.hands.len(), 2);
        for offset in 0..2 {
            let actual = page(offset, None, false).unwrap();
            assert_eq!(actual.total_count, 2);
            assert_eq!(actual.hands, all.hands[offset..=offset]);
        }
        let miss = page(0, Some(("CBET_FLOP", HandSet::Action)), false).unwrap();
        assert_eq!(miss.total_count, 0);
        assert!(matches!(page(0, None, true), Err(StatsError::Cancelled)));
    });
}

#[test]
fn p1_11_missing_stub_propagates_no_data_through_cases_and_if() {
    with_hands(vec![raised_pot("h1", UNIT_SCALE, GameFormat::Cash)], |db, hero| {
        let mut reg = canonical_pack();
        let stub = PlainStatDef::freq("MISSING_STUB", StatScope::Hand, Pred::False, Pred::False, "stub")
            .with_missing_stub(true);
        let zero_valid = PlainStatDef::freq("ZERO_VALID", StatScope::Hand, Pred::False, Pred::False, "zero");
        reg.register_plain(stub);
        reg.register_plain(zero_valid);
        reg.register_expression(ExpressionStatDef::parse("EXPR_CASES_ADD", "Cases(MISSING_STUB) + 1").unwrap());
        reg.register_expression(ExpressionStatDef::parse("EXPR_IF_MISSING", "If(Cases(MISSING_STUB) > 0, 1, 2)").unwrap());
        reg.register_expression(ExpressionStatDef::parse("EXPR_DOWNSTREAM", "Value(EXPR_IF_MISSING) + 5").unwrap());
        reg.register_expression(ExpressionStatDef::parse("EXPR_ZERO_OK", "Cases(ZERO_VALID) + 1").unwrap());
        reg.register_expression(ExpressionStatDef::parse("EXPR_ZERO_AMT", "AmountWon(ZERO_VALID)").unwrap());

        let res = StatEngine::compute(
            db,
            &reg,
            &Subject::player(hero),
            &QueryFilter::new(),
            &["MISSING_STUB", "ZERO_VALID", "EXPR_CASES_ADD", "EXPR_IF_MISSING", "EXPR_DOWNSTREAM", "EXPR_ZERO_OK", "EXPR_ZERO_AMT"],
        )
        .unwrap();

        assert!(res["MISSING_STUB"].missing_dep);
        assert_eq!(res["EXPR_CASES_ADD"].value, None);
        assert!(res["EXPR_CASES_ADD"].missing_dep);
        assert_eq!(res["EXPR_IF_MISSING"].value, None);
        assert!(res["EXPR_IF_MISSING"].missing_dep);
        assert_eq!(res["EXPR_DOWNSTREAM"].value, None);
        assert!(res["EXPR_DOWNSTREAM"].missing_dep);

        assert!(!res["ZERO_VALID"].missing_dep);
        assert_eq!(res["EXPR_ZERO_OK"].value, Some(1.0));
        assert!(!res["EXPR_ZERO_OK"].missing_dep);
        assert_eq!(res["EXPR_ZERO_AMT"].value, Some(0.0));
        assert!(!res["EXPR_ZERO_AMT"].missing_dep);
    });
}

#[test]
fn p1_01_chunked_per_player_matches_single_pass_bit_for_bit() {
    let dir = temp_db_dir("p1_01_chunked_per_player");
    {
        let mut db = Database::open_or_create(&dir).unwrap();
        let h1 = raised_pot("h1", UNIT_SCALE, GameFormat::Cash);
        let h2 = raised_pot("h2", 2 * UNIT_SCALE, GameFormat::Mtt);
        db.ingest_hands("chunk.txt", vec![h1, h2], vec![]).unwrap();

        let reg = canonical_pack();
        let q = QueryFilter::new();
        let ids = ["HANDS", "VPIP", "PFR", "CBET_FLOP", "BB_PER_100"];
        let single_pass = StatEngine::compute_per_player_with_mem_cap_cancellable(
            &db,
            &reg,
            &q,
            &ids,
            0,
            None,
            512 * 1024 * 1024,
            &|| false,
        )
        .unwrap();
        let chunked = StatEngine::compute_per_player_with_mem_cap_cancellable(
            &db,
            &reg,
            &q,
            &ids,
            0,
            None,
            128,
            &|| false,
        )
        .unwrap();
        assert_eq!(chunked.len(), 3);
        assert_eq!(single_pass, chunked);
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn v5103_c4_ev_street_mask_player_set_and_missing_sizing_nan() {
    let sb = UNIT_SCALE / 2;
    let bb = UNIT_SCALE;
    let mut hand = mk_hand(
        "c4_all",
        1_700_001_100,
        Room::PokerStars,
        GameFormat::Cash,
        bb,
        vec![
            seat(1, "Hero", 15 * bb, "As Kc"),
            seat(2, "SB", 40 * bb, ""),
            seat(3, "BB", 50 * bb, ""),
        ],
        vec![
            RawEvent::simple(2, Street::Preflop, ActionKind::PostSb, sb),
            RawEvent::simple(3, Street::Preflop, ActionKind::PostBb, bb),
            raise_ev(1, Street::Preflop, 2 * bb),
            RawEvent::simple(2, Street::Preflop, ActionKind::Fold, 0),
            RawEvent::simple(3, Street::Preflop, ActionKind::Call, bb),
            RawEvent::simple(3, Street::Flop, ActionKind::Check, 0),
            RawEvent::simple(1, Street::Flop, ActionKind::Bet, 2 * bb),
            RawEvent::simple(3, Street::Flop, ActionKind::Fold, 0),
            RawEvent::simple(1, Street::Flop, ActionKind::UncalledReturn, 2 * bb),
            RawEvent::simple(1, Street::Flop, ActionKind::Collect, 9 * bb / 2),
        ],
        "Ks 8h 3d",
        0,
    );
    hand.players.sort_by_key(|p| p.rec.seat_no);

    with_hands(vec![hand], |db, hero| {
        let mut reg = canonical_pack();
        reg.register_expression(
            ExpressionStatDef::parse("EV_TOTAL_FLOP", "EVTotalNetBB(HANDS, flop)").unwrap(),
        );
        let sb_pid = db.resolve_player_id(Room::PokerStars, "SB").unwrap().unwrap();
        let q = QueryFilter::default();

        // C4b: SB folded preflop; querying only `CBET_FLOP` MUST still retain SB with 0/0 (same player set as `["HANDS", "CBET_FLOP"]`).
        let solo_cbet = StatEngine::compute_per_player(
            db,
            &reg,
            &q,
            &["CBET_FLOP"],
            0,
            Some(&std::iter::once(sb_pid).collect()),
        )
        .unwrap();
        assert!(
            solo_cbet.contains_key(&sb_pid),
            "C4b: SB must stay in compute_per_player map even with 0 flop opps"
        );
        assert_eq!(solo_cbet[&sb_pid]["CBET_FLOP"].opps, 0);

        // C4a: `HANDS` alone has mask bit 0 only; requesting `EV_TOTAL_FLOP` alongside `HANDS` sets flop EV bit only for flop EV,
        // and `HANDS.ev_from_street_bb_total[1]` never gets polluted across modes.
        let solo_hands = StatEngine::compute(db, &reg, &Subject::player(hero), &q, &["HANDS"]).unwrap();
        let mixed = StatEngine::compute(
            db,
            &reg,
            &Subject::player(hero),
            &q,
            &["HANDS", "EV_TOTAL_FLOP"],
        )
        .unwrap();
        assert_eq!(
            mixed["EV_TOTAL_FLOP"].value,
            Some(4.5),
            "EV_TOTAL_FLOP must report +4.5 bb from start of flop"
        );
        assert!(
            (mixed["HANDS"].ev_from_street_computed_mask & (1 << 1)) != 0,
            "HANDS evaluated alongside EV_TOTAL_FLOP must record computed bit for street 1 (Flop)"
        );
        assert_eq!(
            solo_hands["HANDS"].ev_from_street_computed_mask & (1 << 1),
            0,
            "HANDS alone must not falsely advertise Flop street EV bit"
        );

        // C4c: Missing `SizeToPrevActionBp` on first flop bet (no prior bet on street) must NOT coerce to 0 into `[0, 20000)`.
        let spec_first_bet_prev: crate::custom_spec::PlainBuilderSpec = serde_json::from_value(
            serde_json::json!({
                "id": "C4C_FIRST_BET_PREV",
                "scope": "Flop",
                "action_kinds": ["bet"],
                "sizing_basis": "amount_to_prev_action",
                "min_size_bp": 0,
                "max_size_bp": 20000
            }),
        )
        .unwrap();
        let def = crate::custom_spec::build_plain_stat_from_spec(&spec_first_bet_prev).unwrap();
        reg.register_plain(def);
        let c4c_res =
            StatEngine::compute(db, &reg, &Subject::player(hero), &q, &["C4C_FIRST_BET_PREV"])
                .unwrap();
        assert_eq!(
            c4c_res["C4C_FIRST_BET_PREV"].actions, 0,
            "first flop bet has undefined SizeToPrevActionBp (NaN) and must NEVER match [0, 20000)"
        );
    });
}

#[test]
fn astra_r1_p1_2_ev_overlay_without_card_filter_and_p2_2_mean_skips_nan() {
    // P1#2: Hidden -> full reveal writes EvOverlayRec. Querying plain `HANDS` WITHOUT any hole-card
    // predicate (`only_with_hole_cards: false`) MUST apply EV overlays identically to `only_with_hole_cards: true`.
    let dir = temp_db_dir("p1_2_ev_overlay");
    let bb = UNIT_SCALE;
    let mk_turn_hand = |p2_cards: &str| {
        let mut ch = mk_hand(
            "p1_2_ev",
            1_765_001_100,
            Room::PokerStars,
            GameFormat::Cash,
            bb,
            vec![
                seat(1, "Hero", 20 * bb, "Ah Ad"),
                seat(2, "Villain", 20 * bb, p2_cards),
            ],
            vec![
                RawEvent::simple(1, Street::Preflop, ActionKind::PostSb, bb / 2),
                RawEvent::simple(2, Street::Preflop, ActionKind::PostBb, bb),
                RawEvent::simple(1, Street::Preflop, ActionKind::Call, bb / 2),
                RawEvent::simple(2, Street::Preflop, ActionKind::Check, 0),
                RawEvent::simple(2, Street::Flop, ActionKind::Check, 0),
                RawEvent::simple(1, Street::Flop, ActionKind::Check, 0),
                RawEvent::simple(2, Street::Turn, ActionKind::Bet, 19 * bb),
                RawEvent::simple(1, Street::Turn, ActionKind::Call, 19 * bb),
                RawEvent::simple(1, Street::Showdown, ActionKind::Collect, 40 * bb),
            ],
            "As 7d 2c Ks 9h",
            0,
        );
        let _ = pd_equity::compute_allin_ev_in_place(&mut ch);
        ch
    };
    {
        let mut db = Database::open_or_create(&dir).unwrap();
        db.ingest_hands("hidden.txt", vec![mk_turn_hand("")], vec![]).unwrap();
        db.ingest_hands("full.txt", vec![mk_turn_hand("Kh Kd")], vec![]).unwrap();

        let hero_pid = db.resolve_player_id(Room::PokerStars, "Hero").unwrap().unwrap();
        let stored_ev_bb = db
            .get_hand_by_uid(1)
            .unwrap()
            .unwrap()
            .players
            .iter()
            .find(|p| p.player_id == hero_pid)
            .unwrap()
            .ev_net_units as f64
            / bb as f64;
        assert!((stored_ev_bb - 19.0909).abs() < 0.001, "stored_ev_bb={stored_ev_bb}");

        let reg = canonical_pack();
        let q_no_hc = QueryFilter::default();
        let mut q_hc = QueryFilter::default();
        q_hc.only_with_hole_cards = true;

        let res_no_hc = StatEngine::compute(&db, &reg, &Subject::player(hero_pid), &q_no_hc, &["HANDS"]).unwrap();
        let res_hc = StatEngine::compute(&db, &reg, &Subject::player(hero_pid), &q_hc, &["HANDS"]).unwrap();
        assert!(
            (res_no_hc["HANDS"].ev_net_bb_total - stored_ev_bb).abs() < 0.001,
            "P1#2 HANDS without card filter must apply EV overlay: got {} vs stored {}",
            res_no_hc["HANDS"].ev_net_bb_total,
            stored_ev_bb
        );
        assert!(
            (res_no_hc["HANDS"].ev_net_bb_total - res_hc["HANDS"].ev_net_bb_total).abs() < 1e-6,
            "P1#2 EV must match regardless of only_with_hole_cards"
        );
    }
    let _ = std::fs::remove_dir_all(&dir);

    // P2#2: `StatValueMode::Mean` on `SizeToPrevActionBp` skips missing (`NaN`) first-bet decision
    // instead of incrementing opps and turning mean into NaN/None!
    let mut bet_raise_hand = mk_hand(
        "p2_2_nan",
        1_765_001_200,
        Room::PokerStars,
        GameFormat::Cash,
        bb,
        vec![
            seat(1, "Hero", 50 * bb, "As Ks"),
            seat(2, "Villain", 50 * bb, "Qh Qd"),
        ],
        vec![
            RawEvent::simple(1, Street::Preflop, ActionKind::PostSb, bb / 2),
            RawEvent::simple(2, Street::Preflop, ActionKind::PostBb, bb),
            raise_ev(1, Street::Preflop, 2 * bb),
            RawEvent::simple(2, Street::Preflop, ActionKind::Call, bb),
            RawEvent::simple(2, Street::Flop, ActionKind::Check, 0),
            RawEvent::simple(1, Street::Flop, ActionKind::Bet, 2 * bb), // SizeToPrevActionBp == NaN
            raise_ev(2, Street::Flop, 4 * bb),
            raise_ev(1, Street::Flop, 10 * bb), // SizeToPrevActionBp is finite (10 / 4 = 2.5x = 25000 bp)
            RawEvent::simple(2, Street::Flop, ActionKind::Fold, 0),
            RawEvent::simple(1, Street::Flop, ActionKind::UncalledReturn, 6 * bb),
            RawEvent::simple(1, Street::Flop, ActionKind::Collect, 12 * bb),
        ],
        "Js 7d 2c",
        0,
    );
    bet_raise_hand.players.sort_by_key(|p| p.rec.seat_no);

    with_hands(vec![bet_raise_hand], |db, hero| {
        let mut reg = canonical_pack();
        reg.register_plain(PlainStatDef::mean(
            "MEAN_PREV_SIZE",
            StatScope::Flop,
            Pred::True,
            NumericField::SizeToPrevActionBp,
            1.0,
            "",
        ));
        let res = StatEngine::compute(db, &reg, &Subject::player(hero), &QueryFilter::default(), &["MEAN_PREV_SIZE"])
            .unwrap();
        let st = &res["MEAN_PREV_SIZE"];
        assert_eq!(st.opps, 1, "P2#2 NaN sample must be skipped before incrementing opps: {st:?}");
        assert!(
            st.value.is_some_and(|v| v.is_finite() && v > 0.0),
            "P2#2 mean over mix of NaN and valid decision must stay finite: {st:?}"
        );
    });
}

#[test]
fn astra_r2_p1_2_allin_ev_overlay_hand_flag_filter_and_mean_overflow() {
    // R1 P1 #2: Hidden -> full reveal sets HAS_ALLIN_EQUITY only in `ev_overlay.log` (raw HandRec.flags == 0).
    // Filtering by `hand_flags_all: hand_flags::HAS_ALLIN_EQUITY` with `only_with_hole_cards: false`
    // must match across all 4 engines (drilldown, distributions, VM, pot_report + MTT stubs).
    let bb = UNIT_SCALE;
    for (tag, fmt) in [("cash", GameFormat::Cash), ("mtt", GameFormat::Mtt)] {
        let dir = temp_db_dir(&format!("r2_p1_2_{tag}"));
        let mk = |p2_cards: &str| {
            let mut ch = mk_hand(
                &format!("r2_p1_2_{tag}"),
                1_765_001_300,
                Room::PokerStars,
                fmt,
                bb,
                vec![
                    seat(1, "Hero", 20 * bb, "Ah Ad"),
                    seat(2, "Villain", 20 * bb, p2_cards),
                ],
                vec![
                    RawEvent::simple(1, Street::Preflop, ActionKind::PostSb, bb / 2),
                    RawEvent::simple(2, Street::Preflop, ActionKind::PostBb, bb),
                    RawEvent::simple(1, Street::Preflop, ActionKind::Call, bb / 2),
                    RawEvent::simple(2, Street::Preflop, ActionKind::Check, 0),
                    RawEvent::simple(2, Street::Flop, ActionKind::Check, 0),
                    RawEvent::simple(1, Street::Flop, ActionKind::Check, 0),
                    RawEvent::simple(2, Street::Turn, ActionKind::Bet, 19 * bb),
                    RawEvent::simple(1, Street::Turn, ActionKind::Call, 19 * bb),
                    RawEvent::simple(1, Street::Showdown, ActionKind::Collect, 40 * bb),
                ],
                "As 7d 2c Ks 9h",
                0,
            );
            if fmt.is_tournament() {
                ch.tournament_id = Some(format!("t-{tag}"));
            }
            let _ = pd_equity::compute_allin_ev_in_place(&mut ch);
            ch
        };
        {
            let mut db = Database::open_or_create(&dir).unwrap();
            db.ingest_hands("hidden.txt", vec![mk("")], vec![]).unwrap();
            db.ingest_hands("full.txt", vec![mk("Kh Kd")], vec![]).unwrap();
            let hero = db.resolve_player_id(Room::PokerStars, "Hero").unwrap().unwrap();
            let mut q = QueryFilter::default();
            q.only_with_hole_cards = false;
            q.hand_flags_all = pd_model::hand_flags::HAS_ALLIN_EQUITY;

            assert_eq!(
                hand_counts(&db, hero, &q),
                [1, 1, 1, 1],
                "HAS_ALLIN_EQUITY filter after EV overlay must match in all 4 engines ({tag})"
            );
            let reg = canonical_pack();
            let res = StatEngine::compute(&db, &reg, &Subject::player(hero), &q, &["HANDS"]).unwrap();
            assert!(
                (res["HANDS"].ev_net_bb_total - 19.0909).abs() < 0.002,
                "{tag} EV total mismatch: {}",
                res["HANDS"].ev_net_bb_total
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    // R1 P2 #2: StatValueMode::Mean overflow (`value_sum = 1e308, scale = 100.0`) must yield None, not +Inf.
    let mut def = PlainStatDef::mean(
        "OVF_MEAN",
        StatScope::Hand,
        Pred::True,
        NumericField::SizeToPrevActionBp,
        100.0,
        "",
    );
    def.is_missing_stub = false;
    let acc = StatAccumulator {
        actions: 1,
        opps: 1,
        value_sum: 1e308,
        ..Default::default()
    };
    let out = acc.into_result(&def);
    assert_eq!(
        out.value, None,
        "R1 P2 #2 Mean overflow (`1e308 * 100.0`) must clamp to None rather than Some(+Inf)"
    );
}
