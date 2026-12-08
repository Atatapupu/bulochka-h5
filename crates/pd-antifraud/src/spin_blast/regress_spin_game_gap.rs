use super::*;

const U: i64 = UNIT_SCALE as i64;

fn hand(ts: i64, hid: u64, th: u64, stack: i64, net: i64) -> HandChainSample {
    HandChainSample {
        timestamp_utc: ts,
        hand_uid: hid,
        room_hand_id_num: hid,
        tournament_hash: th,
        n_players: 3,
        starting_stack: stack * U,
        net_units: net * U,
        ev_net_units: net * U,
    }
}

// SPN-102: a hand missing mid-game (stack chain broken) must not split a same-hash game.
#[test]
fn same_tournament_hash_with_missing_hand_is_one_game() {
    let samples = vec![
        hand(1000, 1, 11, 500, -100),
        hand(1010, 2, 11, 400, -50),
        // hand 3 (stack 350 -> 450) is missing from the history
        hand(1030, 4, 11, 450, 30),
        hand(1040, 5, 11, 480, 20),
        hand(5000, 11, 22, 500, 100),
        hand(5010, 12, 22, 600, -50),
    ];
    let (chains, _) = reconstruct_spin_games(samples, 600);
    assert_eq!(chains.len(), 2);
    let a = chains.iter().find(|c| c.tournament_hash == 11).unwrap();
    assert_eq!(a.hands, 4);
    assert_eq!(a.net_chips, -100.0);
    let b = chains.iter().find(|c| c.tournament_hash == 22).unwrap();
    assert_eq!(b.hands, 2);
    assert_eq!(b.net_chips, 50.0);
}

// SPN-102: a game without gaps keeps its hands and sums.
#[test]
fn same_tournament_hash_without_gap_is_unchanged() {
    let samples = vec![
        hand(1000, 1, 11, 500, -100),
        hand(1010, 2, 11, 400, 50),
        hand(1020, 3, 11, 450, 25),
        hand(5000, 11, 22, 500, 100),
    ];
    let (chains, _) = reconstruct_spin_games(samples, 600);
    assert_eq!(chains.len(), 2);
    let a = chains.iter().find(|c| c.tournament_hash == 11).unwrap();
    assert_eq!((a.hands, a.net_chips), (3, -25.0));
}

// SPN-102: hands without a tournament hash still chain by stack only (rule unchanged).
#[test]
fn hands_without_hash_still_split_on_broken_stack_chain() {
    let samples = vec![
        hand(1000, 1, 0, 500, -100),
        hand(1010, 2, 0, 400, -50),
        hand(1030, 4, 0, 900, 30),
    ];
    let (chains, _) = reconstruct_spin_games(samples, 600);
    assert_eq!(chains.len(), 2);
}
