use pd_storage::MetaStore;

fn names(v: Vec<pd_storage::PlayerInfo>) -> Vec<String> {
    v.into_iter().map(|p| p.name).collect()
}

fn run(q: &str, room: Option<u8>) -> Vec<String> {
    let dir = std::env::temp_dir().join(format!(
        "pd_regress_player_like_{}_{}",
        std::process::id(),
        room.map_or(0, |r| r as u32 + 1)
            + q.bytes().map(|b| b as u32).sum::<u32>() * 1000
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let mut meta = MetaStore::open_or_create(&dir.join("meta.db"), false).unwrap();
    let missing: Vec<(u8, String)> = ["alice", "bob", "a_b", "50%x", "back\\slash"]
        .iter()
        .map(|n| (1u8, n.to_string()))
        .collect();
    meta.ensure_players_batch(&missing).unwrap();
    let out = names(meta.list_players(room, Some(q), 50, 0).unwrap());
    drop(meta);
    let _ = std::fs::remove_dir_all(&dir);
    out
}

// STM-3 / FFI-6: '_' in the player search is a literal underscore.
#[test]
fn list_players_underscore_is_literal() {
    assert_eq!(run("_", None), vec!["a_b"]);
    assert_eq!(run("_", Some(1)), vec!["a_b"]);
}

// STM-3 / FFI-6: '%' in the player search is a literal percent sign.
#[test]
fn list_players_percent_is_literal() {
    assert_eq!(run("%", None), vec!["50%x"]);
    assert_eq!(run("%", Some(1)), vec!["50%x"]);
}

// STM-3: backslash is literal and plain substring search still works.
#[test]
fn list_players_backslash_literal_and_plain_substring() {
    assert_eq!(run("\\", None), vec!["back\\slash"]);
    assert_eq!(run("ali", Some(1)), vec!["alice"]);
}
