use pd_h2n::{compile_h2n_filter, FilterEntity};
use pd_stats::{QueryFilter, StatEngine, StatRegistry, Subject};

fn tmpdir(n: &str) -> std::path::PathBuf {
    let p = std::env::temp_dir().join(format!("regress_vm_backfill_{}_{}", n, std::process::id()));
    let _ = std::fs::remove_dir_all(&p);
    p
}

/// returns Vec<(actions, opps)> for each filter json
fn run(tag: &str, hh: &str, filters: &[&str]) -> Vec<(u32, u32)> {
    let db_dir = tmpdir(tag).join("x.pddb");
    let hands: Vec<pd_model::CanonicalHand> = hh
        .replace("\r\n", "\n")
        .split("\n\n")
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .enumerate()
        .map(|(i, chunk)| {
            let raw = pd_parsers::parse_hand_auto(chunk).expect("parse");
            let mut ch = pd_model::canonicalize_and_verify(raw, (i as u64) + 1, 1).expect("canon");
            pd_equity::classify::enrich_hand(&mut ch);
            ch
        })
        .collect();
    let mut db = pd_storage::Database::open_or_create(&db_dir).unwrap();
    db.ingest_hands("bh", hands, vec![]).unwrap();
    let ro = pd_storage::Database::open_read_only(&db_dir).unwrap();
    let hero = ro.resolve_player_id(pd_model::Room::PokerStars, "Hero").unwrap().unwrap();
    let mut reg = StatRegistry::new();
    let mut ids = vec![];
    for (i, f) in filters.iter().enumerate() {
        let mut ent: FilterEntity = serde_json::from_str(f).unwrap_or_else(|e| panic!("json {i}: {e}"));
        ent.header.id = 5000 + i as i32;
        let c = compile_h2n_filter(&ent);
        println!("filter {i} warnings={:?} scope={:?}", c.notes.warnings, c.def.scope);
        ids.push(c.stat_id.clone());
        reg.register_plain(c.def);
    }
    let refs: Vec<&str> = ids.iter().map(String::as_str).collect();
    let res = StatEngine::compute(&ro, &reg, &Subject::player(hero), &QueryFilter::default(), &refs).unwrap();
    let out = ids.iter().map(|id| { let r = &res[id]; (r.actions as u32, r.opps as u32) }).collect();
    drop(ro);
    drop(db);
    let _ = std::fs::remove_dir_all(tmpdir(tag));
    out
}

const HAND_AI3: &str = "\
PokerStars Hand #9900002001:  Hold'em No Limit ($0.50/$1.00 USD) - 2026/12/05 13:00:01 ET
Table 'BH1' 6-max Seat #1 is the button
Seat 1: Hero ($100.00 in chips)
Seat 2: SB ($100.00 in chips)
Seat 3: BB ($100.00 in chips)
SB: posts small blind $0.50
BB: posts big blind $1.00
*** HOLE CARDS ***
Dealt to Hero [Ah Ad]
Hero: raises $99.00 to $100.00 and is all-in
SB: folds
BB: calls $99.00 and is all-in
*** FLOP *** [2c 7d 9s]
*** TURN *** [2c 7d 9s] [Jh]
*** RIVER *** [2c 7d 9s Jh] [3c]
*** SHOW DOWN ***
Hero: shows [Ah Ad] (a pair of Aces)
BB: shows [Kh Kd] (a pair of Kings)
Hero collected $200.50 from pot
*** SUMMARY ***
Total pot $200.50 | Rake $0.00
Board [2c 7d 9s Jh 3c]
Seat 1: Hero (button) collected ($200.50)
Seat 2: SB (small blind) folded before Flop
Seat 3: BB (big blind) showed [Kh Kd] and lost with a pair of Kings
";

fn f_pre_flop_details(lo: Option<f64>, hi: Option<f64>, street: &str, pot: bool) -> String {
    let rng = format!("{{\"left\":{},\"right\":{}}}", lo.map_or("null".into(), |v| v.to_string()), hi.map_or("null".into(), |v| v.to_string()));
    let det = if pot { format!("{{\"initial_pot\":{rng}}}") } else { format!("{{\"initial_players_count\":{rng}}}") };
    format!(r#"{{"header":{{"id":1,"name":"t"}},"streets":[
      {{"street":"PRE","branches":[{{"actions":[{{"action_type":"Raise","is_players_action":true}}]}}]}},
      {{"street":"{street}","details":{det},"branches":[{{"actions":[]}}]}}]}}"#)
}

const HAND_FLOPAI: &str = "\
PokerStars Hand #9900002003:  Hold'em No Limit ($0.50/$1.00 USD) - 2026/12/05 13:02:01 ET
Table 'BH3' 6-max Seat #1 is the button
Seat 1: Hero ($100.00 in chips)
Seat 2: SB ($100.00 in chips)
Seat 3: BB ($100.00 in chips)
SB: posts small blind $0.50
BB: posts big blind $1.00
*** HOLE CARDS ***
Dealt to Hero [Ah Ad]
Hero: raises $2.00 to $3.00
SB: folds
BB: calls $2.00
*** FLOP *** [2c 7d 9s]
BB: checks
Hero: bets $97.00 and is all-in
BB: calls $97.00 and is all-in
*** TURN *** [2c 7d 9s] [Jh]
*** RIVER *** [2c 7d 9s Jh] [3c]
*** SHOW DOWN ***
BB: shows [Kh Kd] (a pair of Kings)
Hero: shows [Ah Ad] (a pair of Aces)
Hero collected $200.50 from pot
*** SUMMARY ***
Total pot $200.50 | Rake $0.00
Board [2c 7d 9s Jh 3c]
Seat 1: Hero (button) showed [Ah Ad] and won ($200.50) with a pair of Aces
Seat 2: SB (small blind) folded before Flop
Seat 3: BB (big blind) showed [Kh Kd] and lost with a pair of Kings
";

fn f_flop_bet_then(street: &str, lo: Option<f64>, hi: Option<f64>, pot: bool) -> String {
    let rng = format!("{{\"left\":{},\"right\":{}}}", lo.map_or("null".into(), |v| v.to_string()), hi.map_or("null".into(), |v| v.to_string()));
    let det = if pot { format!("{{\"initial_pot\":{rng}}}") } else { format!("{{\"initial_players_count\":{rng}}}") };
    format!(r#"{{"header":{{"id":1,"name":"t"}},"streets":[
      {{"street":"FLOP","branches":[{{"actions":[{{"action_type":"Bet","is_players_action":true}}]}}]}},
      {{"street":"{street}","details":{det},"branches":[{{"actions":[]}}]}}]}}"#)
}


// VMH-1: a preflop all-in runout with showdown events keeps players and pot of the later streets.
#[test]
fn allin_runout_keeps_later_street_players_and_pot() {
    let fs: Vec<String> = vec![
        f_pre_flop_details(Some(2.0), Some(2.0), "FLOP", false),
        f_pre_flop_details(Some(3.0), Some(3.0), "FLOP", false),
        f_pre_flop_details(Some(2.0), Some(2.0), "RIVER", false),
        f_pre_flop_details(Some(200.0), Some(201.0), "FLOP", true),
        f_pre_flop_details(Some(201.0), None, "FLOP", true),
        f_pre_flop_details(Some(200.0), Some(201.0), "RIVER", true),
        f_pre_flop_details(None, Some(150.0), "TURN", true),
    ];
    let refs: Vec<&str> = fs.iter().map(String::as_str).collect();
    let r = run("allin", HAND_AI3, &refs);
    // Hero and BB are live (2 players); the pot is 100 + 100 + 0.5 = 200.5 on every later street.
    assert_eq!(r, vec![(1, 1), (0, 1), (1, 1), (1, 1), (0, 1), (1, 1), (0, 1)]);
}

// VMH-1: a flop all-in followed by showdown events keeps turn and river players and pot.
#[test]
fn flop_allin_keeps_turn_and_river_players_and_pot() {
    let fs: Vec<String> = vec![
        f_flop_bet_then("TURN", Some(2.0), Some(2.0), false),
        f_flop_bet_then("RIVER", Some(2.0), Some(2.0), false),
        f_flop_bet_then("TURN", Some(200.0), Some(201.0), true),
        f_flop_bet_then("RIVER", Some(200.0), Some(201.0), true),
    ];
    let refs: Vec<&str> = fs.iter().map(String::as_str).collect();
    let r = run("flopai", HAND_FLOPAI, &refs);
    assert_eq!(r, vec![(1, 1), (1, 1), (1, 1), (1, 1)]);
}
