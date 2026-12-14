use pd_antifraud::{
    antifraud_registry, build_spin_blast_profile_cancellable,
    detect_chipdump_softplay_cancellable, detect_coseat_cancellable,
    extract_player_fingerprint_cancellable, run_profile_cancellable,
    validate_profile_against_registry, AntiFraudError, AntiFraudProfile, ChipdumpSoftplayConfig,
    CoseatConfig, LayerOp, LayerRule, ProfileLayers, RunProfileOptions, SpinBlastConfig, ValueSpec,
};
use pd_model::{
    canonicalize_and_verify, ActionKind, BoardSet, CanonicalHand, Card, Currency, GameFormat,
    GameType, HoleCards, RawEvent, RawParsedHand, RawSeat, Room, Street, UNIT_SCALE,
};
use pd_stats::query::{StackBasis, StackFilter};
use pd_stats::QueryFilter;
use pd_storage::Database;
use std::collections::BTreeMap;
use std::path::PathBuf;

struct TempDir(PathBuf);
impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn temp_dir(tag: &str) -> (TempDir, PathBuf) {
    let dir = std::env::temp_dir().join(format!("pd_af_v5100_{tag}_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    (TempDir(dir.clone()), dir)
}

fn make_raw_seat(seat_no: u8, name: &str, stack: i64, hole: &str) -> RawSeat {
    RawSeat {
        seat_no,
        player_name: name.to_string(),
        starting_stack: stack,
        bounty: 0,
        hole_cards: if hole.is_empty() {
            HoleCards::EMPTY
        } else {
            HoleCards::parse_tokens(hole)
        },
        is_hero: name == "Hero",
        is_sitting_out: false,
        showed_hand: !hole.is_empty(),
        mucked_hand: false,
    }
}

fn make_raised_hand(
    id: &str,
    ts: i64,
    format: GameFormat,
    stack_bb: i64,
    winner_name: &str,
    loser_name: &str,
) -> CanonicalHand {
    let bb = UNIT_SCALE;
    let stack = stack_bb * bb;
    let mut boards = BoardSet::EMPTY;
    let bcards: Vec<Card> = ["2c", "7d", "9h", "Th", "3s"]
        .into_iter()
        .map(|s| Card::parse(s).unwrap())
        .collect();
    boards.set_board(0, &bcards);
    let raw = RawParsedHand {
        room: Room::PokerStars,
        room_hand_id: id.to_string(),
        tournament_id: format.is_tournament().then(|| format!("T-{id}")),
        table_name: "T1".to_string(),
        game_type: GameType::Nlh,
        format,
        currency: if format.is_tournament() {
            Currency::Chips
        } else {
            Currency::Usd
        },
        table_max: 3,
        button_seat: 1,
        timestamp_utc: ts,
        sb_units: bb / 2,
        bb_units: bb,
        ante_units: 0,
        straddle_units: 0,
        buyin_cents: 1000,
        bounty_pool_cents: 0,
        buyin_currency: Currency::Usd,
        buyin_known: format.is_tournament(),
        tournament_level: 1,
        rake_units: 0,
        splash_fee_units: 0,
        splash_dropped_units: 0,
        jackpot_units: 0,
        cashout_fee_units: 0,
        total_pot_reported: Some(3 * bb),
        is_rit: false,
        is_two_boards: false,
        is_bomb_pot: false,
        fixed_short_bb: false,
        seats: vec![
            make_raw_seat(1, winner_name, stack, "As Ks"),
            make_raw_seat(2, loser_name, stack, "Qh Jd"),
        ],
        events: vec![
            RawEvent::simple(1, Street::Preflop, ActionKind::PostSb, bb / 2),
            RawEvent::simple(2, Street::Preflop, ActionKind::PostBb, bb),
            RawEvent {
                is_raise_to: true,
                ..RawEvent::simple(1, Street::Preflop, ActionKind::Raise, 2 * bb)
            },
            RawEvent::simple(2, Street::Preflop, ActionKind::Call, bb),
            RawEvent::simple(1, Street::Flop, ActionKind::Check, 0),
            RawEvent::simple(2, Street::Flop, ActionKind::Check, 0),
            RawEvent::simple(1, Street::Turn, ActionKind::Check, 0),
            RawEvent::simple(2, Street::Turn, ActionKind::Check, 0),
            RawEvent::simple(1, Street::River, ActionKind::Check, 0),
            RawEvent::simple(2, Street::River, ActionKind::Check, 0),
            RawEvent::simple(1, Street::Showdown, ActionKind::Collect, 4 * bb),
        ],
        boards,
        raw_text: format!("Hand #{id}"),
    };
    canonicalize_and_verify(raw, 1, 1).unwrap()
}

#[test]
fn p0_08_similarity_and_spin_respect_decision_stack_filter() {
    let (_guard, dir) = temp_dir("p0_08");
    let mut db = Database::open_or_create(&dir).unwrap();
    let shallow = make_raised_hand("shallow", 1_767_225_600, GameFormat::BlastSpin, 8, "Alpha", "Bravo");
    let deep = make_raised_hand("deep", 1_767_225_660, GameFormat::BlastSpin, 25, "Alpha", "Bravo");
    db.ingest_hands("spin.txt", vec![shallow, deep], vec![]).unwrap();

    let alpha = db.resolve_player_id(Room::PokerStars, "Alpha").unwrap().unwrap();
    let mut q = QueryFilter::new();
    q.stack_filters.push(StackFilter::between(StackBasis::EffStackAtDecision, None, Some(10.0)));

    let fp = extract_player_fingerprint_cancellable(&db, alpha, &q, &|| false).unwrap();
    assert_eq!(fp.hands, 1, "fingerprint must exclude 25bb hand rejected by EffStackAtDecision<=10bb");

    let spin_cfg = SpinBlastConfig {
        query: q,
        only_blast_spin_format: false,
        ..Default::default()
    };
    let spin_rep = build_spin_blast_profile_cancellable(&db, alpha, &spin_cfg, &|| false).unwrap();
    assert_eq!(spin_rep.total_hands, 1, "spin report must exclude 25bb hand rejected by EffStackAtDecision<=10bb");
}

#[test]
fn p0_09_filtered_screening_reports_filtered_hands_and_no_unfiltered_evidence_leak() {
    let (_guard, dir) = temp_dir("p0_09");
    let mut db = Database::open_or_create(&dir).unwrap();
    let cash1 = make_raised_hand("cash1", 1_767_225_600, GameFormat::Cash, 100, "Alpha", "Bravo");
    let cash2 = make_raised_hand("cash2", 1_767_225_660, GameFormat::Cash, 100, "Alpha", "Bravo");
    let pko1 = make_raised_hand("pko1", 1_767_225_720, GameFormat::Pko, 20, "Bravo", "Alpha");
    db.ingest_hands("mixed.txt", vec![cash1, cash2, pko1], vec![]).unwrap();

    let alpha = db.resolve_player_id(Room::PokerStars, "Alpha").unwrap().unwrap();
    let mut values = BTreeMap::new();
    values.insert("rfi".to_string(), ValueSpec::stat_key("RFI", "RFI"));
    let mut rfi_rule = LayerRule::atom(Some("rfi_ge_0"), "rfi", LayerOp::Ge, 0.0);
    rfi_rule.required = Some(false);
    let profile = AntiFraudProfile {
        id: "test_p0_09".into(),
        label: "Test P0-09".into(),
        description: None,
        database_tag: None,
        room: None,
        min_hands: 1,
        stat_keys: vec!["RFI".into()],
        card_only: vec![],
        values,
        layers: Some(ProfileLayers {
            reduce: vec![rfi_rule],
            prove: vec![],
            veto: vec![],
        }),
        thresholds: None,
    };

    let reg = antifraud_registry();
    let opts = RunProfileOptions {
        min_hands: Some(1),
        room_filter: None,
        player_ids: Some(vec![alpha]),
        query: QueryFilter::new().with_game_format(GameFormat::Pko),
        max_evidence_hands: 10,
        save_to_db: false,
    };
    let report = run_profile_cancellable(&db, &profile, Some(&reg), &opts, &|| false).unwrap();
    assert_eq!(report.rows.len(), 1);
    let row = &report.rows[0];
    assert_eq!(row.hands, 1, "filtered hands under PKO must be 1");
    assert_eq!(row.total_db_hands, Some(3), "total DB hands must remain 3");
    assert!(row.evidence_hand_uids.is_empty(), "must never leak unfiltered Cash hand UIDs into PKO screening");
    assert!(row.evidence_note.as_deref().is_some_and(|s| s.contains("No matching Action hands")));
}

#[test]
fn p0_10_invalid_profile_unknown_stat_and_duplicate_share_indices_rejected() {
    let reg = antifraud_registry();

    let mut bad_stat_vals = BTreeMap::new();
    bad_stat_vals.insert("x".into(), ValueSpec::stat_key("missing_000", "X"));
    let bad_stat_prof = AntiFraudProfile {
        id: "bad_stat".into(),
        label: "BadStat".into(),
        description: None,
        database_tag: None,
        room: None,
        min_hands: 10,
        stat_keys: vec!["missing_000".into()],
        card_only: vec![],
        values: bad_stat_vals,
        layers: Some(ProfileLayers {
            reduce: vec![LayerRule::atom(Some("x"), "x", LayerOp::Ge, 1.0)],
            prove: vec![],
            veto: vec![],
        }),
        thresholds: None,
    };
    assert!(matches!(
        validate_profile_against_registry(&bad_stat_prof, &reg),
        Err(AntiFraudError::InvalidProfile(_))
    ));

    let mut dup_idx_vals = BTreeMap::new();
    dup_idx_vals.insert(
        "s".into(),
        ValueSpec::share(vec!["VPIP".into(), "PFR".into()], vec![0, 0], "S"),
    );
    let dup_idx_prof = AntiFraudProfile {
        id: "dup_idx".into(),
        label: "DupIdx".into(),
        description: None,
        database_tag: None,
        room: None,
        min_hands: 10,
        stat_keys: vec!["VPIP".into(), "PFR".into()],
        card_only: vec![],
        values: dup_idx_vals,
        layers: Some(ProfileLayers {
            reduce: vec![LayerRule::atom(Some("s"), "s", LayerOp::Ge, 1.0)],
            prove: vec![],
            veto: vec![],
        }),
        thresholds: None,
    };
    assert!(matches!(
        validate_profile_against_registry(&dup_idx_prof, &reg),
        Err(AntiFraudError::InvalidProfile(_))
    ));
}

#[test]
fn p1_08_zero_variance_h2h_transfer_flagged_without_fake_zscore() {
    let (_guard, dir) = temp_dir("p1_08");
    let mut db = Database::open_or_create(&dir).unwrap();
    let mut hands = Vec::new();
    for i in 0..6i64 {
        hands.push(make_raised_hand(
            &format!("cd_{i}"),
            1_767_225_600 + i * 60,
            GameFormat::Cash,
            100,
            "Alpha",
            "Bravo",
        ));
    }
    db.ingest_hands("chipdump.txt", hands, vec![]).unwrap();

    let cfg = ChipdumpSoftplayConfig {
        min_shared_hands: 5,
        min_h2h_pots: 5,
        min_chipdump_z: 2.5,
        max_softplay_aggr_ratio: 0.65,
        max_evidence_hands: 10,
        focus_player_ids: None,
        target_player_id: None,
        query: QueryFilter::new(),
        include_all_h2h_pairs: false,
    };
    let rep = detect_chipdump_softplay_cancellable(&db, &cfg, &|| false).unwrap();
    assert_eq!(rep.chipdump_candidates.len(), 1);
    let c = &rep.chipdump_candidates[0];
    assert!(c.constant_transfer, "zero-variance transfer must be flagged as constant_transfer");
    assert_eq!(c.z_score, None, "zero-variance transfer must not fabricate +-10 z-score");
    assert_eq!(c.p_value_two_sided, None, "zero-variance transfer must not fabricate p-value");
}

#[test]
fn wave2_single_h2h_pot_threshold_and_corrupt_hand_players_idx_fail_closed() {
    let (_guard, dir) = temp_dir("w2_single_corrupt");
    let mut db = Database::open_or_create(&dir).unwrap();
    db.ingest_hands(
        "single.txt",
        vec![make_raised_hand(
            "single_0",
            1_767_225_600,
            GameFormat::Cash,
            100,
            "Alpha",
            "Bravo",
        )],
        vec![],
    )
    .unwrap();

    // 1-pot H2H pair: selective behavioral detector must NOT flag constant_transfer (< 2 pots)
    let selective = detect_chipdump_softplay_cancellable(
        &db,
        &ChipdumpSoftplayConfig {
            min_shared_hands: 1,
            min_h2h_pots: 1,
            min_chipdump_z: 2.5,
            include_all_h2h_pairs: false,
            ..Default::default()
        },
        &|| false,
    )
    .unwrap();
    assert!(
        selective.chipdump_candidates.is_empty(),
        "single H2H pot must not flag constant_transfer: {:?}",
        selective.chipdump_candidates
    );

    // Similarity mode (`include_all_h2h_pairs: true`) reports honest 1-pot H2H stats without constant_transfer or z_score
    let all_h2h = detect_chipdump_softplay_cancellable(
        &db,
        &ChipdumpSoftplayConfig {
            min_shared_hands: 1,
            min_h2h_pots: 1,
            min_chipdump_z: 0.0,
            include_all_h2h_pairs: true,
            ..Default::default()
        },
        &|| false,
    )
    .unwrap();
    assert_eq!(all_h2h.chipdump_candidates.len(), 1);
    let c1 = &all_h2h.chipdump_candidates[0];
    assert_eq!(c1.h2h_pots, 1);
    assert!(!c1.constant_transfer);
    assert_eq!(c1.z_score, None);
    drop(db);

    // Corrupt hand_players.idx in the on-disk segment -> behavioral detectors MUST fail closed with Err!
    let mut idx_corrupted = 0usize;
    for entry in std::fs::read_dir(dir.join("segments")).unwrap().flatten() {
        let p = entry.path();
        if p.is_dir() && p.join("hand_players.idx").is_file() {
            std::fs::write(p.join("hand_players.idx"), b"BADIDX").unwrap();
            idx_corrupted += 1;
        }
    }
    assert_eq!(idx_corrupted, 1);
    let db_bad = Database::open_read_only(&dir).unwrap();
    let coseat_res = detect_coseat_cancellable(
        &db_bad,
        &CoseatConfig {
            min_shared_hands: 1,
            ..Default::default()
        },
        &|| false,
    );
    assert!(coseat_res.is_err(), "corrupt hand_players.idx must fail closed in detect_coseat");
    let cd_res = detect_chipdump_softplay_cancellable(
        &db_bad,
        &ChipdumpSoftplayConfig {
            min_shared_hands: 1,
            min_h2h_pots: 1,
            include_all_h2h_pairs: true,
            ..Default::default()
        },
        &|| false,
    );
    assert!(cd_res.is_err(), "corrupt hand_players.idx must fail closed in detect_chipdump_softplay");
}
