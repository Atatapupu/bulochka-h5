//! Open Tournament Summary JSON: the WPN client saves it as `.ots`, PokerTracker 4 exports it as
//! `T#<id> - <buy-in> - <date> - Summary.txt`.

use pd_model::{compute_tournament_hash, Currency, GameFormat, Room};
use pd_parsers::archive::split_hands_and_summaries_stream;
use pd_parsers::tournament_meta::ParsedTournamentSummary;
use std::io::Read;

/// The shape WPN writes: one line, no name, type, flags or buy-in, and a zero prize for everyone.
fn wpn(id: &str, players: usize) -> String {
    let rows: Vec<String> = (1..=players)
        .map(|n| {
            format!(
                r#"{{"player_name":"Player{n}","finish_position":{n},"prize":0,"ticket_value":0}}"#
            )
        })
        .collect();
    format!(
        r#"{{"spec_version":"1.0.0","network_name":"WinningPokerNetwork","site_name":"Example","internal_version":"1.0.0","tournament_number":"T#{id}","start_date_utc":"2026-03-22T22:00:00Z","end_date_utc":"2026-03-23T02:00:00Z","currency":"USD","prize_pool":30000,"player_count":{players},"tournament_finishes_and_winnings":[{}]}}"#,
        rows.join(",")
    )
}

fn read(input: impl Read) -> (Vec<String>, Vec<ParsedTournamentSummary>) {
    let (mut hands, mut summaries) = (Vec::new(), Vec::new());
    let count =
        split_hands_and_summaries_stream(input, |h| hands.push(h), |s| summaries.push(s)).unwrap();
    assert_eq!(count, hands.len());
    (hands, summaries)
}

fn only_summary(input: &str) -> ParsedTournamentSummary {
    let (hands, mut summaries) = read(input.as_bytes());
    assert_eq!((hands.len(), summaries.len()), (0, 1));
    summaries.remove(0)
}

#[test]
fn wpn_summary_links_to_the_hands_of_its_tournament() {
    let s = only_summary(&wpn("34478243", 3));
    assert_eq!(s.room, Room::Wpn);
    assert_eq!(s.tournament_id, "34478243");
    assert_eq!(s.tournament_hash, compute_tournament_hash(Room::Wpn, "34478243"));
    assert_eq!(s.players_count, Some(3));
    assert_eq!(s.total_prize_pool_cents, Some(3_000_000));
    assert_eq!(s.started_at_ts, Some(1_774_216_800));
    assert_eq!(s.buyin_currency, Currency::Usd as u8);
    // The file proves none of these.
    assert_eq!((s.buyin_cents, s.rake_cents), (None, None));
    assert_eq!(s.format, None);
    assert_eq!((s.hero_name.as_str(), s.hero_place, s.hero_prize_cents), ("", None, None));
}

#[test]
fn wpn_buyin_comes_from_the_file_name_of_the_same_tournament() {
    let buyin = |name: &str| {
        let s = only_summary(&wpn("34478243", 3)).with_buyin_from_file_name(name);
        (s.buyin_cents, s.rake_cents, s.buyin_currency)
    };
    let usd = Currency::Usd as u8;
    for (name, total, fee) in [
        ("T#34478243 - $60+$6 - 20262203 - Summary.txt", 6600, 600),
        ("T#34478243 - $25+$2.50 - 20262203 - Summary.txt", 2750, 250),
        ("T#34478243 - $2500+$150 - 20262203 - Summary.txt", 265_000, 15_000),
        (r"E:\db\Winning Poker Network\T#34478243 - $60+$6 - 20262203 - Summary.txt", 6600, 600),
        ("pt4.zip::T#1 - $5+$1/T#34478243 - $60+$6 - 20262203 - Summary.txt", 6600, 600),
        ("export/pt4.zip::T#34478243 - $60+$6 - 20262203 - Summary.txt", 6600, 600),
        ("TS20260322 T34478243 E1 NL Hold’em $60.00 + $6.00.ots", 6600, 600),
        ("TS20260322 T34478243 E1 NL Hold’em $2,500.00 + $150.00_1.ots", 265_000, 15_000),
    ] {
        assert_eq!(buyin(name), (Some(total), Some(fee), usd), "{name}");
    }
    for name in [
        "T#34478243 - $0+$0 - 20262203 - Summary.txt",
        "T#34478243 - Summary.txt",
        "T#34478243 - $60 - 20262203 - Summary.txt",
        "T#34504779 - $60+$6 - 20262203 - Summary.txt",
        "T#34504779 - $60+$6/T#34478243.txt",
        "TS34478243 T1 E34478243 NL Hold’em $60.00 + $6.00.ots",
        // The summary itself says that this tournament is in dollars.
        "T#34478243 - €60+€6 - 20262203 - Summary.txt",
        "summary.txt",
    ] {
        assert_eq!(buyin(name), (None, None, usd), "{name}");
    }
}

/// A summary of the current spec version: wrapped in `"ots"` and pretty-printed.
fn full(tournament: &str) -> String {
    format!(
        r#"{{
  "ots": {{
    "spec_version": "1.1.5",
    "network_name": "iPoker",
    "tournament_number": "900000002",
    "start_date_utc": "2026-03-22T22:00:00Z",
    {tournament}
    "tournament_finishes_and_winnings": [
      {{ "player_name": "NickA", "finish_position": 1, "prize": 45.5 }}
    ]
  }}
}}"#
    )
}

#[test]
fn amounts_inside_the_summary_win_over_the_file_name() {
    let s = only_summary(&full(
        r#""tournament_name": "Example", "currency": "EUR", "buyin_amount": 4.5, "fee_amount": 1.0,
           "bounty_fee_amount": 4.50, "prize_pool": 45.50,"#,
    ))
    .with_buyin_from_file_name("T#900000002 - $60+$6 - 20262203 - Summary.txt");
    assert_eq!(s.room, Room::IPoker);
    assert_eq!((s.buyin_cents, s.rake_cents), (Some(1000), Some(100)));
    assert_eq!(s.buyin_currency, Currency::Eur as u8);
    assert_eq!(s.total_prize_pool_cents, Some(4550));
    assert_eq!(s.title, "Example");
    assert_eq!(s.format, Some(GameFormat::Pko));

    let summary = |fields: &str| {
        let s = only_summary(&full(fields))
            .with_buyin_from_file_name("T#900000002 - $60+$6 - 20262203 - Summary.txt");
        (s.buyin_cents, s.rake_cents, s.total_prize_pool_cents)
    };
    // A fee alone is not a buy-in, so the name is still needed.
    let fee_only = r#""currency": "USD", "fee_amount": 1, "prize_pool": 45.5,"#;
    assert_eq!(summary(fee_only), (Some(6600), Some(600), Some(4550)));
    // Play money is not money, whatever the name says.
    let play_money = r#""currency": "XPM", "buyin_amount": 60, "fee_amount": 6, "prize_pool": 600,"#;
    assert_eq!(summary(play_money), (None, None, None));
}

#[test]
fn type_flags_and_name_give_the_format() {
    for (fields, format) in [
        ("", None),
        (r#""type": "MTT", "flags": [],"#, Some(GameFormat::Mtt)),
        (r#""type": "MTT", "flags": ["Deep", "Re-Entry"],"#, Some(GameFormat::Mtt)),
        (r#""type": "MTT", "flags": ["Progressive-Bounty"],"#, Some(GameFormat::Pko)),
        (r#""type": "MTT", "flags": ["Bounty"],"#, Some(GameFormat::Pko)),
        (r#""type": "MTT", "flags": ["Satellite", "Bounty"],"#, Some(GameFormat::Satellite)),
        (r#""type": "STT", "flags": ["SNG", "Lottery"],"#, Some(GameFormat::BlastSpin)),
        (r#""type": "STT", "flags": ["SNG", "Fifty50"],"#, Some(GameFormat::Sng)),
        (r#""type": "MTT", "flags": ["Flipout"],"#, Some(GameFormat::Flipout)),
        (r#""tournament_name": "Mystery Bounty Sunday","#, Some(GameFormat::MysteryBounty)),
    ] {
        assert_eq!(only_summary(&full(fields)).format, format, "{fields}");
    }
}

/// Returns a few bytes per read, as a slow or compressed source can.
struct Trickle<'a>(&'a [u8]);

impl Read for Trickle<'_> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let n = self.0.len().min(buf.len()).min(3);
        buf[..n].copy_from_slice(&self.0[..n]);
        self.0 = &self.0[n..];
        Ok(n)
    }
}

#[test]
fn long_lines_and_several_summaries_per_file_are_read() {
    let ids = |input: &str| -> Vec<String> {
        let (hands, summaries) = read(input.as_bytes());
        assert!(hands.is_empty());
        let (hands, trickled) = read(Trickle(input.as_bytes()));
        assert!(hands.is_empty());
        let ids: Vec<_> = summaries.into_iter().map(|s| s.tournament_id).collect();
        assert_eq!(ids, trickled.into_iter().map(|s| s.tournament_id).collect::<Vec<_>>());
        ids
    };
    // One line with 3,000 players is longer than the 128 KiB line limit of hand histories.
    let long = wpn("1", 3000);
    assert!(long.len() > 128 * 1024 && !long.contains('\n'));
    assert_eq!(ids(&long), ["1"]);
    assert_eq!(ids(&[long, wpn("2", 2), full("")].join("\n\n")), ["1", "2", "900000002"]);
    let windows = format!("\u{feff}\r\n{}\r\n\r\n{}\r\n", wpn("3", 2), wpn("4", 2));
    assert_eq!(ids(&windows), ["3", "4"]);
    // A player may be called like the root key of Open Hand History JSON.
    assert_eq!(ids(&wpn("5", 2).replace("Player1", "ohh")), ["5"]);
}

#[test]
fn hands_after_a_summary_and_other_json_keep_their_old_path() {
    const HAND: &str = "\
Winning Poker Network Hand #2743443319:  Tournament #34478243, Hold'em No Limit - Level XI (1000/2000 - Ante 250) - 2026/12/03 22:10:00 UTC
Table '34478243 1' 8-max Seat #1 is the button
Seat 1: Hero (50000 in chips)
Seat 2: Villain (50000 in chips)
Hero: posts small blind 1000
Villain: posts big blind 2000
*** HOLE CARDS ***
Dealt to Hero [As Kd]
Hero: folds
Uncalled bet (1000) returned to Villain
Villain collected 2000 from pot
*** SUMMARY ***
Total pot 2000 | Rake 0";
    let summary = wpn("34478243", 3);
    let cut = &summary[..summary.len() / 2];
    for (input, hands, summaries) in [
        (format!("{summary}\n\n{HAND}\n"), vec![HAND], 1),
        (format!("{cut}\n\n{HAND}\n"), vec![HAND], 0),
        (format!("{HAND}\n\n{summary}\n"), vec![HAND], 0),
        // Open Hand History JSON and an unknown network: nothing to import, as before.
        (summary.replacen('{', r#"{"ohh":{"#, 1) + "}", vec![], 0),
        (summary.replace("WinningPokerNetwork", "Unheard Of"), vec![], 0),
        (r#"{"some":"json"}"#.to_owned(), vec![], 0),
    ] {
        let (got_hands, got_summaries) = read(input.as_bytes());
        let first_lines = |hands: &[&str]| -> Vec<String> {
            hands.iter().map(|h| h.lines().next().unwrap().to_owned()).collect()
        };
        let got: Vec<&str> = got_hands.iter().map(String::as_str).collect();
        assert_eq!(first_lines(&got), first_lines(&hands), "{:.60}", input);
        assert_eq!(got_summaries.len(), summaries, "{:.60}", input);
    }
}

#[test]
fn filename_buyin_supports_three_part_pko_and_rejects_zero() {
    let base = read(wpn("34478243", 2).as_bytes()).1.pop().unwrap();
    let pko = base
        .clone()
        .with_buyin_from_file_name("T#34478243 - $25+$25+$5 - 20262203 - Summary.txt");
    assert_eq!(pko.buyin_cents, Some(5500));
    assert_eq!(pko.rake_cents, Some(500));
    assert_eq!(pko.buyin_currency, pd_model::Currency::Usd as u8);

    let zero3 = base.with_buyin_from_file_name("T#34478243 - $0+$0+$0 - 20262203 - Summary.txt");
    assert_eq!(zero3.buyin_cents, None);
}
