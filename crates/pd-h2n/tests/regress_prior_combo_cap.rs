use pd_h2n::{compile_h2n_filter, FilterEntity};

fn act(t: &str, hero: bool, pid: Option<i32>) -> String {
    let p = pid.map_or(String::new(), |i| format!(r#","player_id":{i}"#));
    format!(r#"{{"action_type":"{t}","is_players_action":{hero}{p},"params":[]}}"#)
}

/// PRE has `n` branches [Hero Raise, A Call]; FLOP binds the same player id (cross-street slot).
fn compile_with_branches(n: usize) -> Vec<String> {
    let branch = format!(
        r#"{{"actions":[{},{}]}}"#,
        act("Raise", true, None),
        act("Call", false, Some(1))
    );
    let pre = vec![branch; n].join(",");
    let json = format!(
        r#"{{"header":{{"id":1,"name":"t"}},"streets":[{{"street":"PRE","branches":[{pre}]}},{{"street":"FLOP","branches":[{{"actions":[{},{}]}}]}}]}}"#,
        act("Bet", false, Some(1)),
        act("Raise", true, None)
    );
    let ent: FilterEntity = serde_json::from_str(&json).unwrap();
    compile_h2n_filter(&ent).notes.warnings
}

// VMH-101: hitting the 64-combination cap must be reported with the cap and the dropped count.
#[test]
fn prior_combo_cap_hit_warns_with_cap_and_dropped_count() {
    let w = compile_with_branches(70);
    let hit: Vec<&String> = w.iter().filter(|s| s.contains("64")).collect();
    assert_eq!(hit.len(), 1, "expected one cap warning, got {w:?}");
    assert!(hit[0].contains("dropped=6"), "dropped count missing: {w:?}");
}

// VMH-101: under or exactly at the cap nothing is dropped, so no warning.
#[test]
fn prior_combo_at_cap_has_no_warning() {
    assert!(compile_with_branches(64).is_empty());
    assert!(compile_with_branches(3).is_empty());
}

/// Prior streets with `n` branches [Hero Raise, A Call] each (`n == 0` = a street whose only
/// branch has no actions); the last street is the target [A Bet, Hero Raise]. Returns warnings.
fn compile_streets(streets: &[(&str, usize)]) -> Vec<String> {
    let (target, prior) = streets.split_last().unwrap();
    let branch = format!(
        r#"{{"actions":[{},{}]}}"#,
        act("Raise", true, None),
        act("Call", false, Some(1))
    );
    let mut parts: Vec<String> = prior
        .iter()
        .map(|(name, n)| {
            let br = if *n == 0 { r#"{"actions":[]}"#.to_string() } else { vec![branch.clone(); *n].join(",") };
            format!(r#"{{"street":"{name}","branches":[{br}]}}"#)
        })
        .collect();
    parts.push(format!(
        r#"{{"street":"{}","branches":[{{"actions":[{},{}]}}]}}"#,
        target.0,
        act("Bet", false, Some(1)),
        act("Raise", true, None)
    ));
    let json = format!(r#"{{"header":{{"id":1,"name":"t"}},"streets":[{}]}}"#, parts.join(","));
    let ent: FilterEntity = serde_json::from_str(&json).unwrap();
    compile_h2n_filter(&ent).notes.warnings
}

fn assert_dropped(streets: &[(&str, usize)], dropped: usize) {
    let w = compile_streets(streets);
    assert_eq!(
        w,
        vec![format!("prior_combos_capped:max=64,dropped={dropped}")],
        "streets {streets:?}"
    );
}

// VMH-101: PRE 8, FLOP 10, TURN 2 -> 8*10*2 = 160 combinations, 64 kept, so 96 dropped.
#[test]
fn prior_combo_cap_counts_drops_of_three_prior_streets() {
    assert_dropped(&[("PRE", 8), ("FLOP", 10), ("TURN", 2), ("RIVER", 1)], 96);
}

// VMH-101: PRE 10, FLOP 10, TURN 3 -> 10*10*3 = 300 combinations, 64 kept, so 236 dropped
// (both FLOP and TURN hit the cap).
#[test]
fn prior_combo_cap_counts_drops_when_two_streets_hit_cap() {
    assert_dropped(&[("PRE", 10), ("FLOP", 10), ("TURN", 3), ("RIVER", 1)], 236);
}

// VMH-101: PRE 4, FLOP 4, TURN 5 -> 4*4*5 = 80 combinations, only the last street is capped,
// 64 kept, so 16 dropped.
#[test]
fn prior_combo_cap_counts_drops_when_only_last_street_capped() {
    assert_dropped(&[("PRE", 4), ("FLOP", 4), ("TURN", 5), ("RIVER", 1)], 16);
}

// VMH-101: PRE 70, FLOP has no usable step (skipped, factor 1), TURN 2 -> 70*2 = 140
// combinations, 64 kept, so 76 dropped.
#[test]
fn prior_combo_cap_counts_drops_with_street_without_usable_step() {
    assert_dropped(&[("PRE", 70), ("FLOP", 0), ("TURN", 2), ("RIVER", 1)], 76);
}
