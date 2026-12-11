use pd_equity::classify::enrich_hand;
use pd_model::{
    canonicalize_and_verify, hand_flags, BattleRoyaleStage, GameFormat, Room,
};
use pd_parsers::parse_hand_auto;
use pd_server::dto::{build_query_filter, FilterSpec};
use pd_stats::{
    compute_pot_report_with_index_cancellable, query_pot_report_hands, PlainStatDef,
    PotBucketDrill, PotHandsSort, PotReportSpec, Pred, QueryFilter, StatEngine, StatRegistry,
    StatScope, Subject,
};
use pd_storage::Database;
use std::fs;
use std::path::PathBuf;

struct TmpDir(PathBuf);
impl Drop for TmpDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn temp_db_root(tag: &str) -> TmpDir {
    let p = std::env::temp_dir().join(format!(
        "regress_br_v5095_{}_{}",
        tag,
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&p);
    fs::create_dir_all(&p).unwrap();
    TmpDir(p)
}

const BR_RUSH_5MAX: &str = "\
Poker Hand #BR1333744656: Tournament #329628055, Mystery Battle Royale $25 Hold'em No Limit - Level1(10/20(4)) - 2026/11/24 12:08:07
Table '13' 5-max Seat #1 is the button
Seat 1: Hero (839 in chips)
Seat 2: 703f0e1a (1,205 in chips)
Seat 3: 91fd6227 (1,112 in chips)
Seat 4: 4fd3ac3a (938 in chips)
Seat 5: 2879e1c6 (934 in chips)
91fd6227: posts the ante 4
Hero: posts the ante 4
4fd3ac3a: posts the ante 4
703f0e1a: posts the ante 4
2879e1c6: posts the ante 4
703f0e1a: posts small blind 10
91fd6227: posts big blind 20
*** HOLE CARDS ***
Dealt to Hero [5s Qh]
Dealt to 703f0e1a
Dealt to 91fd6227
Dealt to 4fd3ac3a
Dealt to 2879e1c6
4fd3ac3a: folds
2879e1c6: raises 20 to 40
Hero: folds
703f0e1a: calls 30
91fd6227: raises 174 to 214
2879e1c6: folds
703f0e1a: calls 174
*** FLOP *** [7d Tc 2h]
703f0e1a: checks
91fd6227: bets 162
703f0e1a: calls 162
*** TURN *** [7d Tc 2h] [Jd]
703f0e1a: checks
91fd6227: bets 732 and is all-in
703f0e1a: calls 732
91fd6227: shows [Kc Jh] (a pair of Jacks)
703f0e1a: shows [Qs Kh] (King high)
*** RIVER *** [7d Tc 2h Jd] [5c]
*** SHOWDOWN ***
91fd6227 collected 2,276 from pot
*** SUMMARY ***
Total pot 2,276 | Rake 0 | Jackpot 0 | Bingo 0 | Fortune 0 | Tax 0
Board [7d Tc 2h Jd 5c]
Seat 1: Hero (button) folded before Flop
Seat 2: 703f0e1a (small blind) showed [Qs Kh] and lost with King high
Seat 3: 91fd6227 (big blind) showed [Kc Jh] and won (2,276) with a pair of Jacks
Seat 4: 4fd3ac3a folded before Flop
Seat 5: 2879e1c6 folded before Flop";

const BR_LEGACY_RUSH_5MAX: &str = "\
Poker Hand #BR1333744999: Tournament #329628055, Mystery Battle Royale $25 Hold'em No Limit - Level1(10/20(4)) - 2026/11/24 12:09:07
Table '14' 5-max Seat #1 is the button
Seat 1: Hero (839 in chips)
Seat 2: 703f0e1a (1,205 in chips)
Seat 3: 91fd6227 (1,112 in chips)
Seat 4: 4fd3ac3a (938 in chips)
Seat 5: 2879e1c6 (934 in chips)
91fd6227: posts the ante 4
Hero: posts the ante 4
4fd3ac3a: posts the ante 4
703f0e1a: posts the ante 4
2879e1c6: posts the ante 4
703f0e1a: posts small blind 10
91fd6227: posts big blind 20
*** HOLE CARDS ***
Dealt to Hero [5s Qh]
Dealt to 703f0e1a
Dealt to 91fd6227
Dealt to 4fd3ac3a
Dealt to 2879e1c6
4fd3ac3a: folds
2879e1c6: folds
Hero: folds
703f0e1a: folds
Uncalled bet (10) returned to 91fd6227
91fd6227 collected 40 from pot
*** SUMMARY ***
Total pot 40 | Rake 0 | Jackpot 0 | Bingo 0 | Fortune 0 | Tax 0
Seat 1: Hero (button) folded before Flop
Seat 2: 703f0e1a (small blind) folded before Flop
Seat 3: 91fd6227 (big blind) collected (40)
Seat 4: 4fd3ac3a folded before Flop
Seat 5: 2879e1c6 folded before Flop";

const BR_FLIPOUT_2MAX: &str = "\
Poker Hand #BR1340386032: Tournament #330977156, Mystery Battle Royale $25 Hold'em No Limit - Level6(60/120(24)) - 2026/11/30 08:28:36
Table '1' 2-max Seat #1 is the button
Seat 1: a3e3181d (1,556 in chips)
Seat 2: Hero (192 in chips)
Hero: posts the ante 24
a3e3181d: posts the ante 24
a3e3181d: posts small blind 60
Hero: posts big blind 120
*** HOLE CARDS ***
Dealt to a3e3181d
Dealt to Hero [Ts Ah]
a3e3181d: raises 1,412 to 1,532 and is all-in
Hero: calls 48 and is all-in
Uncalled bet (1,364) returned to a3e3181d
a3e3181d: shows [Qd 5c]
Hero: shows [Ts Ah]
*** FLOP *** [5s 3c 2d]
*** TURN *** [5s 3c 2d] [9s]
*** RIVER *** [5s 3c 2d 9s] [6h]
*** SHOWDOWN ***
a3e3181d collected 384 from pot
*** SUMMARY ***
Total pot 384 | Rake 0 | Jackpot 0 | Bingo 0 | Fortune 0 | Tax 0
Board [5s 3c 2d 9s 6h]
Seat 1: a3e3181d (small blind) showed [Qd 5c] and won (384) with a pair of Fives
Seat 2: Hero (big blind) showed [Ts Ah] and lost with Ace high";

const BR_MYSTERY_FT_3P: &str = "\
Poker Hand #BR573039215: Tournament #180383373, Mystery Battle Royale $25 Hold'em No Limit - Level9(150/300) - 2024/12/20 17:37:42
Table '1' 9-max Seat #4 is the button
Seat 1: 930857d7 (6,800 in chips)
Seat 3: d47fbb9a (7,784 in chips)
Seat 4: Hero (3,416 in chips)
Hero: posts the ante 60
930857d7: posts the ante 60
d47fbb9a: posts the ante 60
930857d7: posts small blind 150
d47fbb9a: posts big blind 300
*** HOLE CARDS ***
Dealt to 930857d7
Dealt to d47fbb9a
Dealt to Hero [5d 5h]
Hero: raises 2,906 to 3,206
930857d7: folds
d47fbb9a: raises 4,518 to 7,724 and is all-in
Hero: calls 150 and is all-in
Uncalled bet (4,368) returned to d47fbb9a
d47fbb9a: shows [3d Kc]
Hero: shows [5d 5h]
*** FLOP *** [Kd 2h 6s]
*** TURN *** [Kd 2h 6s] [5c]
*** RIVER *** [Kd 2h 6s 5c] [2d]
*** SHOWDOWN ***
Hero collected 7,042 from pot
*** SUMMARY ***
Total pot 7,042 | Rake 0 | Jackpot 0 | Bingo 0 | Fortune 0 | Tax 0
Board [Kd 2h 6s 5c 2d]
Seat 1: 930857d7 (small blind) folded before Flop
Seat 3: d47fbb9a (big blind) showed [3d Kc] and lost with Pair of Kings and Pair of Twos
Seat 4: Hero (button) showed [5d 5h] and won (7,042) with Fives Full over Twos";

const BR_MYSTERY_FT_9P: &str = "\
Poker Hand #BR1340486715: Tournament #331010562, Mystery Battle Royale $25 Hold'em No Limit - Level4(40/80(16)) - 2026/11/30 12:09:56
Table '1' 9-max Seat #2 is the button
Seat 1: 21155d27 (3,941 in chips)
Seat 2: 5a23ee95 (3,782 in chips)
Seat 3: 2d229615 (942 in chips)
Seat 4: 2a81c390 (2,858 in chips)
Seat 5: f1158c59 (2,362 in chips)
Seat 6: eaafbb6c (21 in chips)
Seat 7: Hero (2,054 in chips)
Seat 8: 7250e2e (1,048 in chips)
Seat 9: 56fc8468 (992 in chips)
Hero: posts the ante 16
2a81c390: posts the ante 16
56fc8468: posts the ante 16
eaafbb6c: posts the ante 16
f1158c59: posts the ante 16
7250e2e: posts the ante 16
2d229615: posts the ante 16
5a23ee95: posts the ante 16
21155d27: posts the ante 16
2d229615: posts small blind 40
2a81c390: posts big blind 80
*** HOLE CARDS ***
Dealt to 21155d27
Dealt to 5a23ee95
Dealt to 2d229615
Dealt to 2a81c390
Dealt to f1158c59
Dealt to eaafbb6c
Dealt to Hero [7c 8h]
Dealt to 7250e2e
Dealt to 56fc8468
f1158c59: folds
eaafbb6c: calls 5 and is all-in
Hero: calls 80
7250e2e: folds
56fc8468: folds
21155d27: raises 3,845 to 3,925 and is all-in
5a23ee95: calls 3,766 and is all-in
2d229615: folds
2a81c390: folds
Hero: folds
Uncalled bet (159) returned to 21155d27
21155d27: shows [7s 7h]
5a23ee95: shows [Kd Ad]
eaafbb6c: shows [Qc 9c]
*** FLOP *** [2c Kc 2s]
*** TURN *** [2c Kc 2s] [9d]
*** RIVER *** [2c Kc 2s 9d] [8d]
*** SHOWDOWN ***
5a23ee95 collected 174 from pot
5a23ee95 collected 7,707 from pot
*** SUMMARY ***
Total pot 7,881 | Rake 0 | Jackpot 0 | Bingo 0 | Fortune 0 | Tax 0
Board [2c Kc 2s 9d 8d]
Seat 1: 21155d27 showed [7s 7h] and lost with two pair, Sevens and Twos
Seat 2: 5a23ee95 (button) showed [Kd Ad] and won (7,881) with two pair, Kings and Twos
Seat 3: 2d229615 (small blind) folded before Flop
Seat 4: 2a81c390 (big blind) folded before Flop
Seat 5: f1158c59 folded before Flop
Seat 6: eaafbb6c showed [Qc 9c] and lost with two pair, Nines and Twos
Seat 7: Hero folded before Flop
Seat 8: 7250e2e folded before Flop
Seat 9: 56fc8468 folded before Flop";

const PS_MTT_CONTROL: &str = "\
PokerStars Hand #25400123456: Tournament #380012345, $10+$1 USD Hold'em No Limit - Level I (10/20) - 2026/11/30 12:30:00 ET
Table '380012345 1' 9-max Seat #1 is the button
Seat 1: Hero (1500 in chips)
Seat 2: Villain1 (1500 in chips)
Hero: posts small blind 10
Villain1: posts big blind 20
*** HOLE CARDS ***
Dealt to Hero [Ah Kh]
Hero: folds
Uncalled bet (10) returned to Villain1
Villain1 collected 20 from pot
*** SUMMARY ***
Total pot 20 | Rake 0
Seat 1: Hero (button) (small blind) folded before Flop
Seat 2: Villain1 (big blind) collected (20)";

fn parse_canon(text: &str, uid: u64) -> pd_model::CanonicalHand {
    let raw = parse_hand_auto(text).expect("parse sample hand");
    let mut ch = canonicalize_and_verify(raw, uid, 1).expect("canonicalize hand");
    enrich_hand(&mut ch);
    ch
}

#[test]
fn battle_royale_stages_bounty_accuracy_filters_and_pot_report() {
    let tmp = temp_db_root("stages");
    let db_path = tmp.0.join("br_test.pddb");

    let ch_rush = parse_canon(BR_RUSH_5MAX, 1001);
    let mut ch_legacy_rush = parse_canon(BR_LEGACY_RUSH_5MAX, 1002);
    // Simulate a legacy .pddb record written before v5.0.95 where HAS_PKO was stamped on Rush.
    ch_legacy_rush.hand_rec.flags |= hand_flags::HAS_PKO;
    let ch_flipout = parse_canon(BR_FLIPOUT_2MAX, 1003);
    let ch_ft_3p = parse_canon(BR_MYSTERY_FT_3P, 1004);
    let ch_ft_9p = parse_canon(BR_MYSTERY_FT_9P, 1005);

    assert_eq!(ch_rush.hand_rec.format, GameFormat::BattleRoyale as u8);
    assert_eq!(ch_rush.hand_rec.battle_royale_stage(), Some(BattleRoyaleStage::Rush));
    assert!(!ch_rush.hand_rec.has_bounty());
    assert_eq!(ch_rush.hand_rec.flags & hand_flags::HAS_PKO, 0);

    // Legacy HAS_PKO bit on 5-max Rush must STILL report has_bounty() == false.
    assert_eq!(
        ch_legacy_rush.hand_rec.battle_royale_stage(),
        Some(BattleRoyaleStage::Rush)
    );
    assert!(!ch_legacy_rush.hand_rec.has_bounty());

    assert_eq!(
        ch_flipout.hand_rec.battle_royale_stage(),
        Some(BattleRoyaleStage::Flipout)
    );
    assert!(!ch_flipout.hand_rec.has_bounty());
    assert_eq!(ch_flipout.hand_rec.flags & hand_flags::HAS_PKO, 0);

    assert_eq!(
        ch_ft_3p.hand_rec.battle_royale_stage(),
        Some(BattleRoyaleStage::MysteryFt)
    );
    assert!(ch_ft_3p.hand_rec.has_bounty());
    assert_ne!(ch_ft_3p.hand_rec.flags & hand_flags::HAS_PKO, 0);

    assert_eq!(
        ch_ft_9p.hand_rec.battle_royale_stage(),
        Some(BattleRoyaleStage::MysteryFt)
    );
    assert!(ch_ft_9p.hand_rec.has_bounty());

    let mut db = Database::open_or_create(&db_path).unwrap();
    db.ingest_hands(
        "br_batch",
        vec![ch_rush, ch_legacy_rush, ch_flipout, ch_ft_3p, ch_ft_9p],
        vec![],
    )
    .unwrap();
    let ro = Database::open_read_only(&db_path).unwrap();
    let hero_id = ro.resolve_player_id(Room::GGPoker, "Hero").unwrap().unwrap();
    let subj = Subject::player(hero_id);

    // Verify Pred::IsPko strictly excludes Rush (even legacy HAS_PKO) and Flipout.
    let mut reg = StatRegistry::new();
    reg.register_plain(PlainStatDef::freq(
        "IS_PKO_TEST",
        StatScope::Hand,
        Pred::True,
        Pred::IsPko,
        "Bounty stage test stat",
    ));
    let all_res = StatEngine::compute(&ro, &reg, &subj, &QueryFilter::default(), &["IS_PKO_TEST"])
        .unwrap();
    assert_eq!(all_res["IS_PKO_TEST"].opps, 5);
    assert_eq!(all_res["IS_PKO_TEST"].actions, 2);

    // Filter via pd_server::dto::FilterSpec (covers API deserialization path).
    let q_rush = build_query_filter(Some(&FilterSpec {
        battle_royale_stages: vec!["rush".to_string()],
        ..Default::default()
    }))
    .unwrap();
    let rush_stat = StatEngine::compute(&ro, &reg, &subj, &q_rush, &["IS_PKO_TEST"]).unwrap();
    assert_eq!(rush_stat["IS_PKO_TEST"].opps, 2);
    assert_eq!(rush_stat["IS_PKO_TEST"].actions, 0);

    let q_flip = build_query_filter(Some(&FilterSpec {
        battle_royale_stages: vec!["flipout".to_string()],
        ..Default::default()
    }))
    .unwrap();
    let flip_stat = StatEngine::compute(&ro, &reg, &subj, &q_flip, &["IS_PKO_TEST"]).unwrap();
    assert_eq!(flip_stat["IS_PKO_TEST"].opps, 1);
    assert_eq!(flip_stat["IS_PKO_TEST"].actions, 0);

    let q_ft = build_query_filter(Some(&FilterSpec {
        battle_royale_stages: vec!["mystery_ft".to_string()],
        ..Default::default()
    }))
    .unwrap();
    let ft_stat = StatEngine::compute(&ro, &reg, &subj, &q_ft, &["IS_PKO_TEST"]).unwrap();
    assert_eq!(ft_stat["IS_PKO_TEST"].opps, 2);
    assert_eq!(ft_stat["IS_PKO_TEST"].actions, 2);

    // Combined stage + players_dealt + table_max filters.
    let q_ft_3p = build_query_filter(Some(&FilterSpec {
        battle_royale_stages: vec!["mystery_ft".to_string()],
        min_table_max: Some(9),
        max_table_max: Some(9),
        min_players: Some(3),
        max_players: Some(3),
        ..Default::default()
    }))
    .unwrap();
    let ft3_stat = StatEngine::compute(&ro, &reg, &subj, &q_ft_3p, &["IS_PKO_TEST"]).unwrap();
    assert_eq!(ft3_stat["IS_PKO_TEST"].opps, 1);
    assert_eq!(ft3_stat["IS_PKO_TEST"].actions, 1);

    // Pot report with by_br_stage + CachedPotHandIndex drilldown parity vs uncached drilldown.
    let spec = PotReportSpec::default();
    let (rep, cache_opt) = compute_pot_report_with_index_cancellable(
        &ro,
        &subj,
        "Hero",
        &spec,
        None,
        &|| false,
    )
    .unwrap();
    let cache = cache_opt.expect("small DB builds CachedPotHandIndex");
    assert_eq!(rep.summary.hands, 5);

    let br_counts: Vec<(&str, u64)> = rep
        .by_br_stage
        .iter()
        .map(|r| (r.key.as_str(), r.hands))
        .collect();
    assert_eq!(
        br_counts,
        vec![
            ("rush", 2),
            ("mystery_ft", 2),
            ("flipout", 1),
            ("mystery_ft_9", 1),
            ("mystery_ft_3", 1),
        ]
    );

    for (key, expected_hands) in br_counts {
        let drill = PotBucketDrill::BattleRoyaleStage {
            key: key.to_string(),
        };
        let cached_page = pd_stats::query_cached_pot_hands(
            &ro,
            &cache,
            Some(&drill),
            PotHandsSort::DateDesc,
            0,
            50,
        )
        .unwrap();
        let uncached_page = query_pot_report_hands(
            &ro,
            &subj,
            &spec,
            Some(&drill),
            PotHandsSort::DateDesc,
            0,
            50,
        )
        .unwrap();
        assert_eq!(cached_page.total_count, expected_hands, "cached key={key}");
        assert_eq!(
            uncached_page.total_count, expected_hands,
            "uncached key={key}"
        );
        let cached_uids: Vec<u64> = cached_page.items.iter().map(|h| h.hand_uid).collect();
        let uncached_uids: Vec<u64> = uncached_page.items.iter().map(|h| h.hand_uid).collect();
        assert_eq!(cached_uids, uncached_uids, "UID parity for key={key}");
    }
}

#[test]
fn non_br_hands_omit_br_stage_and_table() {
    let tmp = temp_db_root("non_br");
    let db_path = tmp.0.join("non_br.pddb");

    let ch = parse_canon(PS_MTT_CONTROL, 2001);
    assert_eq!(ch.hand_rec.battle_royale_stage(), None);
    assert!(!ch.hand_rec.has_bounty());

    let mut db = Database::open_or_create(&db_path).unwrap();
    db.ingest_hands("ps_mtt", vec![ch], vec![]).unwrap();
    let ro = Database::open_read_only(&db_path).unwrap();
    let hero_id = ro.resolve_player_id(Room::PokerStars, "Hero").unwrap().unwrap();
    let subj = Subject::player(hero_id);

    let (rep, _) = compute_pot_report_with_index_cancellable(
        &ro,
        &subj,
        "Hero",
        &PotReportSpec::default(),
        None,
        &|| false,
    )
    .unwrap();
    assert_eq!(rep.summary.hands, 1);
    assert!(
        rep.by_br_stage.is_empty(),
        "Non-BR database must have empty by_br_stage"
    );
}

#[tokio::test]
async fn pot_strength_drills_use_the_requested_street_even_with_a_partial_index() {
    use axum::{Json, extract::State};
    use pd_server::handlers_research::{
        compute_pots_report, query_pots_report_hand_uids, query_pots_report_hands,
    };
    use pd_server::{AppState, ServerConfig};
    use serde_json::{from_value, json};

    let tmp = temp_db_root("strength_drill");
    let state = AppState::new_with_config_path(ServerConfig::default(), tmp.0.join("config.sqlite"))
        .unwrap();
    let (_, db) = state.open_or_create_db(&tmp.0.join("ft.pddb"), true, true).unwrap();
    let hero = {
        let mut db = db.write().unwrap();
        db.ingest_hands("ft", vec![parse_canon(BR_MYSTERY_FT_3P, 1)], vec![]).unwrap();
        db.resolve_player_id(Room::GGPoker, "Hero").unwrap().unwrap()
    };
    // Hero holds 55 on K-2-6-5-2. His full house only exists on the river.
    let subject = json!({"kind": "player", "player_id": hero});
    let drill = json!({"kind": "hand_strength", "slot": 18, "street": "last"});
    let query = json!({"subject": subject, "drill": drill});
    let cold = query_pots_report_hands(State(state.clone()), Json(from_value(query.clone()).unwrap()))
        .await.unwrap().0;
    assert_eq!(cold.total_count, 1);
    let uid = cold.items[0].hand_uid;

    for (enabled, street) in [(false, "last"), (true, "flop"), (true, "last")] {
        let report = json!({
            "subject": subject,
            "sections": {"by_hand_strength": enabled},
            "hand_strength_street": street,
            "initial_hands_limit": 5,
            "initial_hands_drill": drill,
        });
        let result = compute_pots_report(State(state.clone()), Json(from_value(report.clone()).unwrap()))
            .await.unwrap().0;
        let initial = result.initial_hands.unwrap();
        assert_eq!(initial.total_count, 1, "initial drill, enabled={enabled}, street={street}");
        assert_eq!(initial.items[0].hand_uid, uid);

        let mut same_report = report;
        same_report["drill"] = drill.clone();
        for req in [same_report, query.clone()] {
            let page = query_pots_report_hands(State(state.clone()), Json(from_value(req.clone()).unwrap()))
                .await.unwrap().0;
            let ids = query_pots_report_hand_uids(State(state.clone()), Json(from_value(req).unwrap()))
                .await.unwrap().0;
            assert_eq!(page.total_count, 1);
            assert_eq!(page.items[0].hand_uid, uid);
            assert_eq!(ids.hand_uids, [uid]);
        }
    }
}

async fn pool_graph(
    tag: &str,
    uploads: Vec<Vec<pd_model::CanonicalHand>>,
    filter: FilterSpec,
) -> pd_server::handlers_players::PlayerGraphResponse {
    use axum::{extract::State, Json};
    use pd_server::handlers_players::{player_graph, PlayerGraphRequest};
    use pd_server::{AppState, ServerConfig};

    let tmp = temp_db_root(tag);
    let state = AppState::new_with_config_path(ServerConfig::default(), tmp.0.join("config.sqlite"))
        .unwrap();
    let (_, db) = state.open_or_create_db(&tmp.0.join("graph.pddb"), true, true).unwrap();
    for hands in uploads {
        db.write().unwrap().ingest_hands("graph", hands, vec![]).unwrap();
    }
    let request = PlayerGraphRequest {
        filter: Some(filter),
        max_points: Some(50),
        ..Default::default()
    };
    player_graph(State(state), Json(request)).await.unwrap().0
}

fn timed_ps_hand(id: u64, ts: i64) -> pd_model::CanonicalHand {
    let raw = PS_MTT_CONTROL.replace("25400123456", &format!("{}", 25400123456 + id));
    let mut hand = parse_canon(&raw, id);
    hand.hand_rec.timestamp_utc = ts;
    hand
}

#[tokio::test]
async fn pool_graph_does_not_thin_a_small_battle_royale_stage() {
    let mut hands: Vec<_> = (1..=200).map(|i| timed_ps_hand(i, i as i64)).collect();
    for i in 201..=205 {
        let raw = BR_RUSH_5MAX.replace("1333744656", &format!("{}", 1333744656 + i));
        hands.push(parse_canon(&raw, i));
    }
    let filter = FilterSpec {
        battle_royale_stages: vec!["rush".into()],
        ..Default::default()
    };
    let graph = pool_graph("rush_only", vec![hands], filter).await;
    assert_eq!((graph.total_hands, graph.seat_hands), (5, 25));
    assert_eq!(graph.points.len(), 6, "origin plus all five matching hands");
}

#[tokio::test]
async fn pool_graph_orders_more_than_sixteen_overlapping_uploads() {
    let uploads = (0..17)
        .map(|i| vec![timed_ps_hand(i * 2 + 1, 100), timed_ps_hand(i * 2 + 2, 200)])
        .collect();
    let graph = pool_graph("overlap", uploads, FilterSpec::default()).await;
    assert_eq!((graph.total_hands, graph.points.len()), (34, 35));
    assert!(graph.points.windows(2).all(|w| w[0].timestamp_utc <= w[1].timestamp_utc));
}

#[tokio::test]
async fn pool_graph_breaks_tied_upload_boundaries_by_uid() {
    // Upload A at t=200 wins 0.5 BB in the big blind. Upload B starts earlier,
    // then loses 1.6 BB in the flipout at the same t=200 but with a higher UID.
    let mut flip = parse_canon(BR_FLIPOUT_2MAX, 3);
    flip.hand_rec.timestamp_utc = 200;
    let uploads = vec![vec![timed_ps_hand(1, 200)], vec![timed_ps_hand(2, 100), flip]];
    let filter = FilterSpec { positions: vec!["BB".into()], ..Default::default() };
    let graph = pool_graph("same_time", uploads, filter).await;
    assert_eq!(graph.total_hands, 3);
    assert_eq!(graph.points[2].net_bb, 1.0);
    assert!((graph.net_bb + 0.6).abs() < 1e-9);
}
