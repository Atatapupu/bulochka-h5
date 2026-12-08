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
