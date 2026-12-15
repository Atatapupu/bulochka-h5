//! Wave v5.0.103 regression tests for `pd-antifraud` (`S05`, `S06`, `S07`, `S09`).

use pd_antifraud::{
    antifraud_registry, build_spin_analytics_report_cancellable,
    evaluate_dynamic_cohort_cancellable, run_profile_cancellable, AntiFraudProfile, CohortRule,
    LayerOp, LayerRule, ProfileLayers, RunProfileOptions, ValueSpec,
};
use pd_model::{
    canonicalize_and_verify, ActionKind, BoardSet, CanonicalHand, Currency, GameFormat, GameType,
    HoleCards, RawEvent, RawParsedHand, RawSeat, Room, Street, UNIT_SCALE,
};
use pd_stats::QueryFilter;
use pd_stats::Subject;
use pd_storage::{Database, TournamentSummaryRecord};
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

static TEST_SEQ: AtomicU64 = AtomicU64::new(1);

struct TempDir(PathBuf);
impl TempDir {
    fn new(tag: &str) -> Self {
        let n = TEST_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "pd_af_v5103_{tag}_{}_{n}.pddb",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        Self(dir)
    }
}
impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn make_spin_3max_hand(
    room: Room,
    hand_id: &str,
    tid: Option<&str>,
    ts: i64,
    p1: (&str, i64),
    p2: (&str, i64),
    p3: (&str, i64),
    buyin_cents: i32,
) -> CanonicalHand {
    let bb = 20 * UNIT_SCALE;
    let raw = RawParsedHand {
        room,
        room_hand_id: hand_id.to_string(),
        tournament_id: tid.map(str::to_string),
        table_name: "SpinT".to_string(),
        game_type: GameType::Nlh,
        format: GameFormat::BlastSpin,
        currency: Currency::Chips,
        table_max: 3,
        button_seat: 1,
        timestamp_utc: ts,
        sb_units: 10 * UNIT_SCALE,
        bb_units: bb,
        ante_units: 0,
        straddle_units: 0,
        buyin_cents,
        bounty_pool_cents: 0,
        buyin_currency: Currency::Usd,
        buyin_known: buyin_cents > 0,
        tournament_level: 1,
        rake_units: 0,
        splash_fee_units: 0,
        splash_dropped_units: 0,
        jackpot_units: 0,
        cashout_fee_units: 0,
        total_pot_reported: Some(30 * UNIT_SCALE),
        is_rit: false,
        is_two_boards: false,
        is_bomb_pot: false,
        fixed_short_bb: false,
        seats: vec![
            RawSeat {
                seat_no: 1,
                player_name: p1.0.to_string(),
                starting_stack: p1.1,
                bounty: 0,
                hole_cards: HoleCards::parse_tokens("As Ks"),
                is_hero: true,
                is_sitting_out: false,
                showed_hand: false,
                mucked_hand: false,
            },
            RawSeat {
                seat_no: 2,
                player_name: p2.0.to_string(),
                starting_stack: p2.1,
                bounty: 0,
                hole_cards: HoleCards::EMPTY,
                is_hero: false,
                is_sitting_out: false,
                showed_hand: false,
                mucked_hand: false,
            },
            RawSeat {
                seat_no: 3,
                player_name: p3.0.to_string(),
                starting_stack: p3.1,
                bounty: 0,
                hole_cards: HoleCards::EMPTY,
                is_hero: false,
                is_sitting_out: false,
                showed_hand: false,
                mucked_hand: false,
            },
        ],
        events: vec![
            RawEvent::simple(2, Street::Preflop, ActionKind::PostSb, 10 * UNIT_SCALE),
            RawEvent::simple(3, Street::Preflop, ActionKind::PostBb, bb),
            RawEvent::simple(1, Street::Preflop, ActionKind::Fold, 0),
            RawEvent::simple(2, Street::Preflop, ActionKind::Fold, 0),
            RawEvent::simple(3, Street::Preflop, ActionKind::UncalledReturn, 10 * UNIT_SCALE),
            RawEvent::simple(3, Street::Preflop, ActionKind::Collect, bb),
        ],
        boards: BoardSet::EMPTY,
        raw_text: format!("Hand #{hand_id}"),
    };
    canonicalize_and_verify(raw, 1, 1).unwrap()
}

#[test]
fn s05_missing_win_stays_incomplete_and_s07_pool_mean_ignores_unknown_hands() {
    let dir = TempDir::new("s05_s07");
    let mut db = Database::open_or_create(&dir.0).unwrap();

    // Known tournament "T_MISS": buyin $10 (1000 cents), total prize pool $20 (2000), hero place 1, hero_prize_cents = None
    // Must count toward `incomplete_results_count=1`, NOT be coerced into Some(0) (-100% ROI)!
    let h_known = make_spin_3max_hand(
        Room::IPoker,
        "10001",
        Some("T_MISS"),
        1_765_000_000,
        ("HeroSpin", 500 * UNIT_SCALE),
        ("OppA", 500 * UNIT_SCALE),
        ("OppB", 500 * UNIT_SCALE),
        1000,
    );
    // Unknown-tournament Spin hand (tid = None) must NOT inflate `hands_per_game_mean` numerator over known tournaments.
    let h_unknown = make_spin_3max_hand(
        Room::IPoker,
        "10002",
        None,
        1_765_000_100,
        ("HeroSpin", 500 * UNIT_SCALE),
        ("OppA", 500 * UNIT_SCALE),
        ("OppB", 500 * UNIT_SCALE),
        0,
    );
    let known_hash = pd_model::compute_tournament_hash(Room::IPoker, "T_MISS");
    db.ingest_hands("s05_s07.txt", vec![h_known, h_unknown], vec![]).unwrap();

    db.upsert_tournament_summaries(&[TournamentSummaryRecord {
        room_id: Room::IPoker as u8,
        tournament_hash: known_hash,
        tournament_id: "T_MISS".into(),
        title: "iPoker Twister $10".into(),
        format_code: Some(GameFormat::BlastSpin as u8),
        buyin_cents: Some(1000),
        rake_cents: Some(70),
        buyin_currency: Currency::Usd as u8,
        players_count: Some(3),
        total_prize_pool_cents: Some(2000),
        multiplier_x100: Some(200),
        hero_name: "HeroSpin".into(),
        hero_place: Some(1),
        hero_prize_cents: None, // S05: missing <win>
        started_at_ts: Some(1_765_000_000),
        updated_at: 1_765_000_000,
    }])
    .unwrap();

    let hero_pid = db.resolve_player_id(Room::IPoker, "HeroSpin").unwrap().unwrap();
    let rep_hero = build_spin_analytics_report_cancellable(
        &db,
        &Subject::player(hero_pid),
        "HeroSpin".into(),
        &QueryFilter::new(),
        50,
        &|| false,
    )
    .unwrap();
    let fin = &rep_hero.financial;
    assert_eq!(fin.full_results_matched, 0, "missing <win> must NOT count as full result");
    assert_eq!(fin.incomplete_results_count, 1, "must surface missing-<win> summary explicitly");
    assert_eq!(fin.roi_pct, None, "ROI must be None when zero full results exist");

    // S07: Pool report has 1 known tournament (1 unique hand, 3 player records) + 1 unknown hand (3 player records).
    // `hands_per_game_mean` MUST be 1.0 (unique known-tournament hands / known tournaments), NOT 6.0!
    let rep_pool = build_spin_analytics_report_cancellable(
        &db,
        &Subject::AllPlayers,
        "Pool".into(),
        &QueryFilter::new(),
        50,
        &|| false,
    )
    .unwrap();
    assert_eq!(rep_pool.tournaments_count, 1);
    assert_eq!(rep_pool.unknown_tournament_hands, 3);
    assert!(
        rep_pool
            .hands_per_game_mean
            .is_some_and(|m| (m - 1.0).abs() < 1e-9),
        "pool hands_per_game_mean must match unique known hands / tournaments (1.0), got {:?}",
        rep_pool.hands_per_game_mean
    );
}

#[test]
fn s06_zero_hash_legacy_chains_partitioned_by_room_and_player_with_exact_uids() {
    let dir = TempDir::new("s06_partition");
    let mut db = Database::open_or_create(&dir.0).unwrap();

    // Two zero-tournament-hash Spin hands matching identical stack/timing progression in DIFFERENT rooms
    // (PokerStars vs GGPoker) belonging to an alias of ("HeroPS", "HeroGG"):
    // Hands 101 & 102 have stack continuity (500 -> 490 -> 490) and 10s timestamp delta,
    // so WITHOUT (room_id, player_id) partitioning S06 would falsely chain them into 1 game!
    let h_ps = make_spin_3max_hand(
        Room::PokerStars,
        "101",
        None,
        1_765_100_000,
        ("HeroPS", 500 * UNIT_SCALE),
        ("Opp1", 500 * UNIT_SCALE),
        ("Opp2", 500 * UNIT_SCALE),
        500,
    );
    let h_gg = make_spin_3max_hand(
        Room::GGPoker,
        "102",
        None,
        1_765_100_010,
        ("HeroGG", 500 * UNIT_SCALE),
        ("Opp1", 500 * UNIT_SCALE),
        ("Opp2", 500 * UNIT_SCALE),
        500,
    );
    db.ingest_hands("s06.txt", vec![h_ps, h_gg], vec![]).unwrap();

    let pid_ps = db.resolve_player_id(Room::PokerStars, "HeroPS").unwrap().unwrap();
    let pid_gg = db.resolve_player_id(Room::GGPoker, "HeroGG").unwrap().unwrap();

    let rep = build_spin_analytics_report_cancellable(
        &db,
        &Subject::Cohort {
            name: Some("DualRoom".into()),
            player_ids: vec![pid_ps, pid_gg],
        },
        "DualRoom".into(),
        &QueryFilter::new(),
        50,
        &|| false,
    )
    .unwrap();

    assert_eq!(
        rep.games.len(),
        2,
        "legacy chains in different rooms must stay separated: {:?}",
        rep.games
    );
    assert_ne!(rep.games[0].room, rep.games[1].room);
    assert_eq!(rep.games[0].sample_hand_uids.len(), 1);
    assert_eq!(rep.games[1].sample_hand_uids.len(), 1);
    assert_ne!(rep.games[0].sample_hand_uids[0], rep.games[1].sample_hand_uids[0]);
}

#[test]
fn s09_exact_first_and_unambiguous_ci_player_marks_never_collide() {
    let dir = TempDir::new("s09_marks");
    let mut db = Database::open_or_create(&dir.0).unwrap();

    // Two distinct players in PokerStars differing only in case: `Ace` (marked `review`) and `ace` (unmarked).
    let bb = UNIT_SCALE;
    let mk_cash = |id: &str, ts: i64, hero_name: &str| {
        let raw = RawParsedHand {
            room: Room::PokerStars,
            room_hand_id: id.to_string(),
            tournament_id: None,
            table_name: "MarksT".to_string(),
            game_type: GameType::Nlh,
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
            buyin_currency: Currency::Usd,
            buyin_known: false,
            tournament_level: 0,
            rake_units: 0,
            splash_fee_units: 0,
            splash_dropped_units: 0,
            jackpot_units: 0,
            cashout_fee_units: 0,
            total_pot_reported: Some(bb + bb / 2),
            is_rit: false,
            is_two_boards: false,
            is_bomb_pot: false,
            fixed_short_bb: false,
            seats: vec![
                RawSeat {
                    seat_no: 1,
                    player_name: hero_name.to_string(),
                    starting_stack: 100 * bb,
                    bounty: 0,
                    hole_cards: HoleCards::parse_tokens("As Ah"),
                    is_hero: true,
                    is_sitting_out: false,
                    showed_hand: false,
                    mucked_hand: false,
                },
                RawSeat {
                    seat_no: 2,
                    player_name: "Villain".to_string(),
                    starting_stack: 100 * bb,
                    bounty: 0,
                    hole_cards: HoleCards::EMPTY,
                    is_hero: false,
                    is_sitting_out: false,
                    showed_hand: false,
                    mucked_hand: false,
                },
            ],
            events: vec![
                RawEvent::simple(1, Street::Preflop, ActionKind::PostSb, bb / 2),
                RawEvent::simple(2, Street::Preflop, ActionKind::PostBb, bb),
                RawEvent::simple(1, Street::Preflop, ActionKind::Fold, 0),
                RawEvent::simple(2, Street::Preflop, ActionKind::UncalledReturn, bb / 2),
                RawEvent::simple(2, Street::Preflop, ActionKind::Collect, bb),
            ],
            boards: BoardSet::EMPTY,
            raw_text: format!("Hand #{id}"),
        };
        canonicalize_and_verify(raw, 1, 1).unwrap()
    };

    db.ingest_hands(
        "s09.txt",
        vec![
            mk_cash("901", 1_765_200_000, "Ace"),
            mk_cash("902", 1_765_200_010, "ace"),
        ],
        vec![],
    )
    .unwrap();

    // Mark ONLY `Ace` -> `ace` must NOT inherit `Ace`'s mark in either screening OR dynamic cohorts!
    db.upsert_player_mark(Room::PokerStars, "Ace", "review", "exact owner only")
        .unwrap();

    let reg = antifraud_registry();
    let profile = AntiFraudProfile {
        id: "s09-test".into(),
        label: "S09 Test".into(),
        description: None,
        database_tag: None,
        room: None,
        min_hands: 1,
        stat_keys: vec!["HANDS".into()],
        card_only: vec![],
        values: {
            let mut v = BTreeMap::new();
            v.insert("hands".into(), ValueSpec::stat_key("HANDS", "HANDS"));
            v
        },
        layers: Some(ProfileLayers {
            reduce: vec![LayerRule::atom(None, "hands", LayerOp::Ge, 1.0)],
            prove: vec![],
            veto: vec![],
        }),
        thresholds: None,
    };

    let rep = run_profile_cancellable(
        &db,
        &profile,
        Some(&reg),
        &RunProfileOptions::default(),
        &|| false,
    )
    .unwrap();
    let row_upper = rep.rows.iter().find(|r| r.player_name == "Ace").unwrap();
    let row_lower = rep.rows.iter().find(|r| r.player_name == "ace").unwrap();
    assert_eq!(row_upper.human_mark.as_deref(), Some("review"));
    assert_eq!(row_lower.human_mark, None, "`ace` must NOT receive `Ace`'s mark");

    let cohort = evaluate_dynamic_cohort_cancellable(
        &db,
        "MarkedOnly",
        &CohortRule::All {
            rules: vec![
                CohortRule::Hands {
                    op: LayerOp::Ge,
                    value: 1,
                },
                CohortRule::MarkIn {
                    marks: vec!["review".into()],
                },
            ],
        },
        &QueryFilter::new(),
        Some(&reg),
        &|| false,
    )
    .unwrap();
    let names: Vec<&str> = cohort.members.iter().map(|m| m.player_name.as_str()).collect();
    assert_eq!(names, vec!["Ace"], "cohort mark filter must match ONLY `Ace`, got {names:?}");
}

#[test]
fn astra_r2_p1_10_non_ascii_kelvin_sign_never_inherits_mark() {
    let dir = TempDir::new("r2_p1_10_kelvin");
    let mut db = Database::open_or_create(&dir.0).unwrap();
    let bb = UNIT_SCALE;
    let mk_cash = |id: &str, ts: i64, hero_name: &str| {
        let raw = RawParsedHand {
            room: Room::PokerStars,
            room_hand_id: id.to_string(),
            tournament_id: None,
            table_name: "MarksUnicode".to_string(),
            game_type: GameType::Nlh,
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
            buyin_currency: Currency::Usd,
            buyin_known: false,
            tournament_level: 0,
            rake_units: 0,
            splash_fee_units: 0,
            splash_dropped_units: 0,
            jackpot_units: 0,
            cashout_fee_units: 0,
            total_pot_reported: Some(bb + bb / 2),
            is_rit: false,
            is_two_boards: false,
            is_bomb_pot: false,
            fixed_short_bb: false,
            seats: vec![
                RawSeat {
                    seat_no: 1,
                    player_name: hero_name.to_string(),
                    starting_stack: 100 * bb,
                    bounty: 0,
                    hole_cards: HoleCards::parse_tokens("As Ah"),
                    is_hero: true,
                    is_sitting_out: false,
                    showed_hand: false,
                    mucked_hand: false,
                },
                RawSeat {
                    seat_no: 2,
                    player_name: "Villain".to_string(),
                    starting_stack: 100 * bb,
                    bounty: 0,
                    hole_cards: HoleCards::EMPTY,
                    is_hero: false,
                    is_sitting_out: false,
                    showed_hand: false,
                    mucked_hand: false,
                },
            ],
            events: vec![
                RawEvent::simple(1, Street::Preflop, ActionKind::PostSb, bb / 2),
                RawEvent::simple(2, Street::Preflop, ActionKind::PostBb, bb),
                RawEvent::simple(1, Street::Preflop, ActionKind::Fold, 0),
                RawEvent::simple(2, Street::Preflop, ActionKind::UncalledReturn, bb / 2),
                RawEvent::simple(2, Street::Preflop, ActionKind::Collect, bb),
            ],
            boards: BoardSet::EMPTY,
            raw_text: format!("Hand #{id}"),
        };
        canonicalize_and_verify(raw, 1, 1).unwrap()
    };

    // `\u{212A}` (Kelvin sign) folds to `'k'` under Unicode `.to_lowercase()`, which SQLite COLLATE NOCASE does NOT fold.
    let kelvin = "\u{212A}ing";
    db.ingest_hands(
        "r2_p1_10.txt",
        vec![
            mk_cash("911", 1_765_200_100, "King"),
            mk_cash("912", 1_765_200_110, kelvin),
        ],
        vec![],
    )
    .unwrap();
    db.upsert_player_mark(Room::PokerStars, "King", "review", "exact ASCII owner")
        .unwrap();

    let reg = antifraud_registry();
    let profile = AntiFraudProfile {
        id: "r2-p1-10-test".into(),
        label: "R2 P1 10".into(),
        description: None,
        database_tag: None,
        room: None,
        min_hands: 1,
        stat_keys: vec!["HANDS".into()],
        card_only: vec![],
        values: {
            let mut v = BTreeMap::new();
            v.insert("hands".into(), ValueSpec::stat_key("HANDS", "HANDS"));
            v
        },
        layers: Some(ProfileLayers {
            reduce: vec![LayerRule::atom(None, "hands", LayerOp::Ge, 1.0)],
            prove: vec![],
            veto: vec![],
        }),
        thresholds: None,
    };

    let rep = run_profile_cancellable(
        &db,
        &profile,
        Some(&reg),
        &RunProfileOptions::default(),
        &|| false,
    )
    .unwrap();
    let row_king = rep.rows.iter().find(|r| r.player_name == "King").unwrap();
    let row_kelvin = rep.rows.iter().find(|r| r.player_name == kelvin).unwrap();
    assert_eq!(row_king.human_mark.as_deref(), Some("review"));
    assert_eq!(
        row_kelvin.human_mark, None,
        "R1 P1 #10 `\u{212A}ing` must NOT receive `King`'s mark via Unicode case folding"
    );

    let cohort = evaluate_dynamic_cohort_cancellable(
        &db,
        "KelvinTest",
        &CohortRule::All {
            rules: vec![
                CohortRule::Hands {
                    op: LayerOp::Ge,
                    value: 1,
                },
                CohortRule::MarkIn {
                    marks: vec!["review".into()],
                },
            ],
        },
        &QueryFilter::new(),
        Some(&reg),
        &|| false,
    )
    .unwrap();
    let names: Vec<&str> = cohort.members.iter().map(|m| m.player_name.as_str()).collect();
    assert_eq!(names, vec!["King"], "cohort mark filter must match only ASCII `King`");
}
