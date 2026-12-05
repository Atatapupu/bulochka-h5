//! Regression: a failed re-send must not release hands charged by an earlier upload.

use pd_storage::{BulochkaUploadRecord, Database};

fn upload(id: &str, status: &str, parsed: u64, charged: u64, hero: u64) -> BulochkaUploadRecord {
    BulochkaUploadRecord {
        remote_upload_id: id.into(),
        name: "resend".into(),
        subject_label: "Hero".into(),
        hero_player_id: hero,
        hero_nick: "Hero".into(),
        status: status.into(),
        hands_sent: 3,
        hands_parsed: parsed,
        mistakes_count: 0,
        charged_hands: charged,
        error_text: String::new(),
        created_at: 100,
        updated_at: 101,
    }
}

// VYA-1: error cleanup of a zero-charge re-send keeps hands charged by the earlier upload.
#[test]
fn failed_resend_keeps_earlier_charged_hands_marked_sent() {
    let dir = std::env::temp_dir().join(format!("pd_regress_resend_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let hero = 7u64;
    {
        let db = Database::open_or_create(&dir.join("r.pddb")).unwrap();
        // Upload 1 succeeded and charged hands 2 and 3.
        db.upsert_bulochka_upload(&upload("up_1", "done", 2, 2, hero)).unwrap();
        db.record_bulochka_sent_hands_entries(
            "up_1",
            &[(2, hero, "h2".into()), (3, hero, "h3".into())],
        )
        .unwrap();
        // Upload 2 re-sends hands 1, 2, 3 and then fails with nothing parsed or charged.
        db.upsert_bulochka_upload(&upload("up_2", "queued", 0, 0, hero)).unwrap();
        db.record_bulochka_sent_hands_entries(
            "up_2",
            &[(1, hero, "h1".into()), (2, hero, "h2".into()), (3, hero, "h3".into())],
        )
        .unwrap();
        db.upsert_bulochka_upload(&upload("up_2", "error", 0, 0, hero)).unwrap();
        db.delete_bulochka_sent_hands_for_upload("up_2").unwrap();

        let sent = db.get_bulochka_sent_hand_uids(hero).unwrap();
        assert!(sent.contains(&2) && sent.contains(&3), "charged hands unlocked: {sent:?}");
        assert!(!sent.contains(&1), "hand only in failed upload must be released: {sent:?}");
        let all = db.get_all_bulochka_sent_hand_uids().unwrap();
        assert!(all.contains(&2) && all.contains(&3));
    }
    let _ = std::fs::remove_dir_all(&dir);
}
