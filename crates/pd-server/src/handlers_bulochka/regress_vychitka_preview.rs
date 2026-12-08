use super::*;

struct Dir(PathBuf);
impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn ps_hand(hand_id: u64, tourney_id: u64, title: &str) -> String {
    format!(
        "\
PokerStars Hand #{hand_id}: Tournament #{tourney_id}, {title} Hold'em No Limit - Level I (200/400) - 2026/11/10 15:00:00 UTC
Table '{tourney_id} 1' 6-max Seat #1 is the button
Seat 1: Hero (20000 in chips)
Seat 2: VillainSeat (20000 in chips)
Hero: posts small blind 200
VillainSeat: posts big blind 400
*** HOLE CARDS ***
Dealt to Hero [Ah Kd]
Hero: raises 500 to 900
VillainSeat: folds
Uncalled bet (500) returned to Hero
Hero collected 800 from pot
*** SUMMARY ***
Total pot 800 | Rake 0
Seat 1: Hero (button) (small blind) collected (800)
Seat 2: VillainSeat (big blind) folded before Flop"
    )
}

// VYA-101: the preview and the max_hands quota must count exactly the hands the exporter writes.
#[test]
fn vychitka_preview_excludes_hands_the_exporter_drops() {
    let dir = std::env::temp_dir().join(format!(
        "pd_regress_vychitka_preview_{}_{}",
        std::process::id(),
        now_unix_secs()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let _guard = Dir(dir.clone());
    let cfg = crate::state::ServerConfig {
        host: "127.0.0.1".into(),
        port: 0,
        initial_db: None,
        ui_dist_dir: None,
        ..Default::default()
    };
    let state =
        crate::state::AppState::new_with_config_path(cfg, dir.join("config.sqlite")).unwrap();
    let (_p, db_arc) = state
        .open_or_create_db(&dir.join("vychitka_preview.pddb"), true, true)
        .unwrap();

    // The tournament titled "Cash Game" is imported first so that it is the first candidate.
    let texts = vec![
        ps_hand(7000000001, 910001, "$20 Cash Game Qualifier"),
        ps_hand(7000000002, 910002, "$9.72+$2.16 USD"),
    ];
    let (canonical, quarantined) = crate::importer::process_hand_chunk(texts, true, 1);
    {
        let mut db = db_arc.write().unwrap();
        db.ingest_hands("regress_vychitka", canonical, quarantined).unwrap();
    }
    let db = db_arc.read().unwrap();
    let hero_pid = db.resolve_player_id(Room::PokerStars, "Hero").unwrap().unwrap();

    // Precondition: both hands pass the header check; only one passes the exporter's check.
    let mut exportable = 0u64;
    let mut header_only = 0u64;
    db.for_each_player_hand(hero_pid, |item| {
        let stored = db.get_hand_by_uid(item.hand.hand_uid).unwrap().unwrap();
        if is_supported_mtt_nlh_format(&stored.hand) {
            header_only += 1;
        }
        if format_hand_as_ps_tournament_utc(&db, &stored, hero_pid).is_some() {
            exportable += 1;
        }
    });
    assert_eq!((header_only, exportable), (2, 1), "test inputs must hit the mismatch");

    let req = VychitkaSelectionRequest {
        subject: SubjectSpec::Player { player_id: hero_pid },
        filter: None,
        hand_uids: Vec::new(),
        include_already_sent: false,
        max_hands: Some(1),
        upload_name: None,
        coach_player_name: None,
    };
    let (preview, chosen) = scan_vychitka_candidates(&state, &db, &req, true, &|| false).unwrap();
    assert_eq!(preview.eligible_mtt_nlh, exportable);
    assert_eq!(preview.new_to_send, exportable);
    assert_eq!(preview.will_send, exportable);
    // The quota slot must go to the hand that the exporter can write.
    assert_eq!(chosen.len(), 1);
    let stored = db.get_hand_by_uid(chosen[0].0).unwrap().unwrap();
    assert!(format_hand_as_ps_tournament_utc(&db, &stored, hero_pid).is_some());
}
