use axum::extract::State;
use axum::Json;
use pd_model::canonicalize_and_verify;
use pd_parsers::parse_hand_auto;
use pd_server::dto::SubjectSpec;
use pd_server::handlers_players::{player_graph, PlayerGraphRequest, PlayerGraphResponse};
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

// Tournament hand: Ann wins the blinds when `win`; the table nets zero chips.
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

// Cash hand in EUR: Ann wins the blinds, 0.10 EUR rake.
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

async fn graph(tag: &str, tourney_games: u32, cash_hands: u32) -> PlayerGraphResponse {
    let dir = std::env::temp_dir().join(format!(
        "pd_server_regress_graph_chips_all_{tag}_{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let _tmp = TempDir(dir.clone());
    let cfg = ServerConfig {
        host: "127.0.0.1".into(),
        port: 0,
        initial_db: None,
        ui_dist_dir: None,
        ..Default::default()
    };
    let state = AppState::new_with_config_path(cfg, dir.join("config.sqlite")).unwrap();
    let (_p, db_arc) = state
        .open_or_create_db(&dir.join("test.pddb"), true, true)
        .unwrap();

    let mut raw: Vec<String> = Vec::new();
    let mut n = 0i64;
    for g in 0..tourney_games {
        for k in 0..10u32 {
            n += 1;
            raw.push(tourney_hand(7001 + g, k + 1, BASE_TS + n * 60, k % 2 == 0));
        }
    }
    for k in 0..cash_hands {
        raw.push(cash_hand(k, BASE_TS + 100_000 + (k as i64) * 60));
    }
    let hands: Vec<_> = raw
        .iter()
        .enumerate()
        .map(|(i, r)| {
            let mut ch =
                canonicalize_and_verify(parse_hand_auto(r).unwrap(), (i + 1) as u64, 1).unwrap();
            pd_equity::classify::enrich_hand(&mut ch);
            ch
        })
        .collect();
    {
        let mut db = db_arc.write().unwrap();
        db.ingest_hands("sample.txt", hands, vec![]).unwrap();
    }
    let req = PlayerGraphRequest {
        subject: SubjectSpec::All,
        filter: None,
        max_points: None,
    };
    player_graph(State(state.clone()), Json(req)).await.unwrap().0
}

fn close(a: f64, b: f64) -> bool {
    (a - b).abs() < 1e-6
}

// SVD-103 (all-players path): cash currency must not be added to tournament chips.
#[tokio::test(flavor = "multi_thread")]
async fn all_players_mixed_chips_fields_are_tournament_only() {
    let g = graph("mixed", 2, 10).await;
    assert_eq!(g.tournaments_count, 2);
    // All seats of a tournament hand sum to zero chips; cash rake (-1.00 EUR) must not leak in.
    assert!(close(g.net_chips, 0.0), "net_chips {}", g.net_chips);
    assert!(close(g.ev_chips, 0.0), "ev_chips {}", g.ev_chips);
    assert!(close(g.chips_per_100.unwrap(), 0.0), "{:?}", g.chips_per_100);
    assert!(close(g.sd_chips + g.nsd_chips, g.net_chips), "sd+nsd {}", g.sd_chips + g.nsd_chips);
    let last = g.points.last().unwrap();
    assert!(close(last.net_chips, 0.0), "last point net_chips {}", last.net_chips);
}

// SVD-103 (all-players path): a tournament-only database keeps the cash sums in the chips fields.
#[tokio::test(flavor = "multi_thread")]
async fn all_players_tournament_only_chips_fields_unchanged() {
    let g = graph("tonly", 2, 0).await;
    assert!(close(g.net_chips, 0.0), "net_chips {}", g.net_chips);
    assert!(close(g.net_chips, g.net_cash));
    assert!(close(g.chips_per_100.unwrap(), 0.0));
}

// SVD-103 (all-players path): a cash-only database keeps today's chips fields (cash copies).
#[tokio::test(flavor = "multi_thread")]
async fn all_players_cash_only_chips_fields_unchanged() {
    let g = graph("conly", 0, 10).await;
    assert_eq!(g.tournaments_count, 0);
    assert!(g.net_cash < 0.0, "net_cash {}", g.net_cash);
    assert!(close(g.net_chips, g.net_cash));
    assert!(close(g.ev_chips, g.ev_cash));
    assert!(close(g.chips_per_100.unwrap(), g.net_cash / 10.0 * 100.0));
    let last = g.points.last().unwrap();
    assert!(close(last.net_chips, last.net_cash));
}
