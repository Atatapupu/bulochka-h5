use axum::extract::State;
use axum::Json;
use pd_model::{canonicalize_and_verify, GameFormat, Room};
use pd_parsers::parse_hand_auto;
use pd_server::dto::{FilterSpec, SubjectSpec};
use pd_server::handlers_players::{player_graph, PlayerGraphRequest, PlayerGraphResponse};
use pd_storage::Database;
use pd_server::state::{AppState, ServerConfig};
use std::path::PathBuf;

struct TempDir(PathBuf);
impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

const BASE_TS: i64 = 1_768_471_200;

fn stamp(ts: i64) -> String {
    let days = ts.div_euclid(86_400);
    let secs = ts.rem_euclid(86_400);
    // civil-from-days (Howard Hinnant)
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    format!(
        "{y:04}/{m:02}/{d:02} {:02}:{:02}:{:02}",
        secs / 3600,
        (secs / 60) % 60,
        secs % 60
    )
}

// Tournament hand: Ann nets +30 chips on a win and 0 when she folds.
fn tourney_hand(tid: u32, k: u32, ts: i64, win: bool) -> String {
    let t = stamp(ts);
    let mut s = format!(
        "Winamax Poker - Tournament \"Sunday T{tid}\" buyIn: 0.90\u{20ac} + 0.10\u{20ac} level: 1 - HandId: #{tid}-{k}-{ts} - Holdem no limit (10/20) - {t} UTC\n\
Table: 'Sunday T{tid}({tid})#005' 6-max (real money) Seat #1 is the button\n\
Seat 1: Ann (5000)\nSeat 2: Bob (5000)\nSeat 3: Cat (5000)\n\
*** ANTE/BLINDS ***\nBob posts small blind 10\nCat posts big blind 20\nDealt to Ann [Ah Ad]\n*** PRE-FLOP ***\n"
    );
    if win {
        s += "Ann raises 20 to 40\nBob folds\nCat folds\nAnn collected 70 from pot\n*** SUMMARY ***\nTotal pot 70 | No rake\nSeat 1: Ann (button) won 70\n";
    } else {
        s += "Ann folds\nBob folds\nCat collected 30 from pot\n*** SUMMARY ***\nTotal pot 30 | No rake\nSeat 3: Cat (big blind) won 30\n";
    }
    s
}

// Cash hand in EUR: Ann wins the blinds, 0.10 EUR rake (Ann nets +0.40 EUR).
fn cash_hand(k: u32, ts: i64) -> String {
    let t = stamp(ts);
    format!(
        "Winamax Poker - CashGame - HandId: #9{k}-1-{ts} - Holdem no limit (0.50\u{20ac}/1\u{20ac}) - {t} UTC\n\
Table: 'Nice 05' 6-max (real money) Seat #1 is the button\n\
Seat 1: Bob (100\u{20ac})\nSeat 2: Cat (100\u{20ac})\nSeat 3: Ann (100\u{20ac})\n\
*** ANTE/BLINDS ***\nCat posts small blind 0.50\u{20ac}\nAnn posts big blind 1\u{20ac}\nDealt to Ann [Ah Ad]\n*** PRE-FLOP ***\n\
Bob folds\nCat folds\nAnn collected 1.40\u{20ac} from pot\n*** SUMMARY ***\nTotal pot 1.50\u{20ac} | Rake 0.10\u{20ac}\nSeat 3: Ann (big blind) won 1.40\u{20ac}\n"
    )
}

fn texts(tid: u32, base: i64) -> Vec<String> {
    (0..10u32).map(|k| tourney_hand(tid, k + 1, base + (k as i64) * 60, k % 2 == 0)).collect()
}

fn ingest(db: &mut Database, uid0: u64, raw: &[String]) {
    let hands: Vec<_> = raw
        .iter()
        .enumerate()
        .map(|(i, r)| {
            let mut ch =
                canonicalize_and_verify(parse_hand_auto(r).unwrap(), uid0 + i as u64, 1).unwrap();
            pd_equity::classify::enrich_hand(&mut ch);
            ch
        })
        .collect();
    db.ingest_hands("sample.txt", hands, vec![]).unwrap();
}

/// Imports tournament 7001, tournament 7002 and ten cash hands as three separate files; the
/// sidecar `tournament_hashes.bin` of every segment listed in `legacy` (1-based) is deleted right
/// after its import, as in a database written before the sidecar existed.
/// Returns (Ann's graph, all-players graph).
async fn graphs(tag: &str, legacy: &[usize]) -> (PlayerGraphResponse, PlayerGraphResponse) {
    let dir = std::env::temp_dir().join(format!(
        "pd_server_regress_graph_chips_legacy_{tag}_{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let _tmp = TempDir(dir.clone());
    let dbp = dir.join("test.pddb");
    let files: [Vec<String>; 3] = [
        texts(7001, BASE_TS),
        texts(7002, BASE_TS + 10_000),
        (0..10u32).map(|k| cash_hand(k, BASE_TS + 100_000 + (k as i64) * 60)).collect(),
    ];
    for (i, raw) in files.iter().enumerate() {
        {
            let mut db = Database::open_or_create(&dbp).unwrap();
            ingest(&mut db, 1 + 100 * i as u64, raw);
        }
        if legacy.contains(&(i + 1)) {
            let side = dbp.join("segments").join(format!("seg_{:06}", i + 1)).join("tournament_hashes.bin");
            assert!(side.is_file(), "segment {} has no sidecar", i + 1);
            std::fs::remove_file(side).unwrap();
        }
    }
    let cfg = ServerConfig {
        host: "127.0.0.1".into(),
        port: 0,
        initial_db: None,
        ui_dist_dir: None,
        ..Default::default()
    };
    let state = AppState::new_with_config_path(cfg, dir.join("config.sqlite")).unwrap();
    let (_p, db_arc) = state.open_or_create_db(&dbp, false, true).unwrap();
    let ann = {
        let db = db_arc.read().unwrap();
        assert_eq!(db.segments().len(), 3);
        for (i, seg) in db.segments().iter().enumerate() {
            assert_eq!(seg.has_tournament_hashes(), i < 2 && !legacy.contains(&(i + 1)));
            // The stored game format is reliable even where the hash sidecar is missing.
            let want_tourney = i < 2;
            assert!(seg.hands().iter().all(|h| GameFormat::from_u8(h.format).is_tournament() == want_tourney));
        }
        db.resolve_player_id(Room::Winamax, "Ann").unwrap().unwrap()
    };
    let one = player_graph(
        State(state.clone()),
        Json(PlayerGraphRequest { subject: SubjectSpec::Player { player_id: ann }, filter: None, max_points: None }),
    )
    .await
    .unwrap()
    .0;
    let all = player_graph(
        State(state.clone()),
        Json(PlayerGraphRequest {
            subject: SubjectSpec::All,
            // Only Ann's hands carry hole cards, so the all-players sums are Ann's sums.
            filter: Some(FilterSpec { only_with_hole_cards: true, ..Default::default() }),
            max_points: None,
        }),
    )
    .await
    .unwrap()
    .0;
    (one, all)
}

fn close(a: f64, b: f64) -> bool {
    (a - b).abs() < 1e-6
}

// SVD-103 (legacy segment): a tournament segment without hashes still counts in the chips fields.
#[tokio::test(flavor = "multi_thread")]
async fn legacy_tournament_segment_is_counted_in_chips_fields() {
    let (one, all) = graphs("mixed", &[1]).await;
    assert_eq!(one.total_hands, 30);
    // tournaments_count stays hash-based: only 7002 has a hash.
    assert_eq!(one.tournaments_count, 1);
    // 2 tournaments x 5 wins x 30 chips; the 4.00 EUR cash profit must not leak in.
    assert!(close(one.net_chips, 300.0), "net_chips {}", one.net_chips);
    assert!(close(one.ev_chips, 300.0), "ev_chips {}", one.ev_chips);
    assert!(close(one.chips_per_100.unwrap(), 1500.0), "{:?}", one.chips_per_100);
    assert!(close(one.points.last().unwrap().net_chips, 300.0));
}

// SVD-103 (legacy segment, all-players path): same numbers as the single-player path.
#[tokio::test(flavor = "multi_thread")]
async fn legacy_tournament_segment_is_counted_in_all_players_chips_fields() {
    let (_one, all) = graphs("mixed_all", &[1]).await;
    assert_eq!(all.total_hands, 30);
    assert!(close(all.net_chips, 300.0), "all net_chips {}", all.net_chips);
    assert!(close(all.chips_per_100.unwrap(), 1500.0), "{:?}", all.chips_per_100);
    assert!(close(all.points.last().unwrap().net_chips, 300.0));
}

// SVD-103 (legacy segment, control): every segment hashed gives the tournament-only numbers.
#[tokio::test(flavor = "multi_thread")]
async fn hashed_segments_chips_fields_are_tournament_only() {
    let (one, all) = graphs("hashed", &[]).await;
    assert_eq!(one.tournaments_count, 2);
    assert!(close(one.net_chips, 300.0), "net_chips {}", one.net_chips);
    assert!(close(one.net_chips_per_game.unwrap(), 150.0));
    assert!(close(all.net_chips, 300.0), "all net_chips {}", all.net_chips);
}

// SVD-103 (legacy segment, control): no segment has hashes, so the chips fields keep the cash sums.
#[tokio::test(flavor = "multi_thread")]
async fn all_legacy_segments_keep_cash_sum_fallback() {
    let (one, all) = graphs("legacy", &[1, 2]).await;
    assert_eq!(one.tournaments_count, 0);
    assert!(close(one.net_cash, 304.0), "net_cash {}", one.net_cash);
    assert!(close(one.net_chips, one.net_cash), "net_chips {}", one.net_chips);
    assert!(close(one.chips_per_100.unwrap(), 304.0 / 30.0 * 100.0));
    assert!(close(all.net_chips, all.net_cash), "all net_chips {}", all.net_chips);
}
