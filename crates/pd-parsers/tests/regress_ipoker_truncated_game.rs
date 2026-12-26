//! An iPoker `<game>` without `</game>` is quarantined on its own: it neither disappears nor takes
//! the next complete hand with it, wherever the file was cut.

use pd_model::{canonicalize_and_verify, QuarantineReason};
use pd_parsers::{archive::split_hands_str, group_b::ipoker::parse_xml_session, parse_hand_auto};

const GENERAL: &str = "<general>
  <gametype>Holdem NL</gametype>
  <tablename>Example Tournament, 900000002</tablename>
  <tournamentcurrency>EUR</tournamentcurrency>
  <currency>EUR</currency>
  <nickname>NickA</nickname>
  <tablesize>6</tablesize>
  <tournamentcode>900000002</tournamentcode>
  <tournamentname>Example Tournament</tournamentname>
  <buyin>€9 + €1</buyin>
 </general>";

fn game(code: u64) -> String {
    format!(
        "<game gamecode=\"{code}\">
  <general>
   <startdate>2026-01-05 12:0{}:00</startdate>
   <smallblind>50</smallblind>
   <bigblind>100</bigblind>
   <ante>0</ante>
   <players>
    <player addon=\"0\" bet=\"0\" chips=\"10,000\" dealer=\"1\" name=\"PlayerB\" rebuy=\"0\" reg_code=\"\" seat=\"1\" win=\"0\"/>
    <player addon=\"0\" bet=\"100\" chips=\"10,000\" dealer=\"0\" name=\"PlayerC\" rebuy=\"0\" reg_code=\"\" seat=\"2\" win=\"0\"/>
    <player addon=\"0\" bet=\"200\" chips=\"10,000\" dealer=\"0\" name=\"NickA\" rebuy=\"0\" reg_code=\"1234567890\" seat=\"3\" win=\"200\"/>
   </players>
  </general>
  <round no=\"0\">
   <action no=\"1\" player=\"PlayerC\" sum=\"50\" type=\"1\"/>
   <action no=\"2\" player=\"NickA\" sum=\"100\" type=\"2\"/>
  </round>
  <round no=\"1\">
   <cards player=\"PlayerC\" type=\"Pocket\">X X</cards>
   <cards player=\"PlayerB\" type=\"Pocket\">X X</cards>
   <cards player=\"NickA\" type=\"Pocket\">HQ SQ</cards>
   <action no=\"3\" player=\"PlayerB\" sum=\"0\" type=\"0\"/>
   <action no=\"4\" player=\"PlayerC\" sum=\"50\" type=\"3\"/>
   <action no=\"5\" player=\"NickA\" sum=\"0\" type=\"4\"/>
  </round>
  <round no=\"2\">
   <cards type=\"Flop\">S7 C4 DJ</cards>
   <action no=\"6\" player=\"PlayerC\" sum=\"0\" type=\"4\"/>
   <action no=\"7\" player=\"NickA\" sum=\"100\" type=\"5\"/>
   <action no=\"8\" player=\"PlayerC\" sum=\"0\" type=\"0\"/>
  </round>
 </game>",
        code % 10
    )
}

/// The file ends right after the last occurrence of `mark` in the second game.
const CUTS: [&str; 14] = [
    // The rest of the file becomes an attribute value, a text node or a closing tag.
    "NickA\" sum=\"1",
    "<cards type=\"Fl",
    "name=\"Play",
    "<cards type=\"Flop\">S7 C",
    "DJ</c",
    "<cards player=\"PlayerB\" ",
    // The XML stays readable up to the next record.
    "<act",
    "<round",
    "<action ",
    "NickA\" sum=\"100\" typ",
    "sum=",
    "</round",
    "type=\"5\"/>",
    "</round>",
];

fn cut_after(game: &str, mark: &str) -> String {
    let at = game.rfind(mark).unwrap_or_else(|| panic!("no `{mark}` in the game"));
    game[..at + mark.len()].to_owned()
}

/// Gamecodes of the stored hands, `None` for a quarantined record.
fn outcome(document: &str) -> Vec<Option<String>> {
    split_hands_str(document)
        .iter()
        .map(|raw| {
            let hand = parse_hand_auto(raw).ok()?;
            assert_eq!(hand.tournament_id.as_deref(), Some("900000002"));
            canonicalize_and_verify(hand.clone(), 1, 1).unwrap();
            Some(hand.room_hand_id)
        })
        .collect()
}

fn stored(code: u64) -> Option<String> {
    Some(code.to_string())
}

#[test]
fn a_cut_game_is_quarantined_alone_in_every_cut_position() {
    let root = |game: String| format!("<root>{GENERAL}\n{game}");
    let whole = |code| root(game(code)) + "</root>";
    for mark in CUTS {
        let cut = cut_after(&game(9100000002), mark);
        // Separate `<root>` blocks as in the export, with and without a line break after the cut.
        for gap in ["\n\n", ""] {
            let document = [
                whole(9100000001),
                root(cut.clone()) + gap + &whole(9100000003),
                whole(9100000004),
            ]
            .join("\n\n");
            assert_eq!(
                outcome(&document),
                [stored(9100000001), None, stored(9100000003), stored(9100000004)],
                "cut after `{mark}`, gap {gap:?}"
            );
        }
        // The next game of the same session, then the end of that session.
        let document = format!(
            "<session sessioncode=\"1\">{GENERAL}\n{}\n{cut}\n{}\n{cut}\n</session>\n{}",
            game(9100000001),
            game(9100000003),
            whole(9100000004)
        );
        assert_eq!(
            outcome(&document),
            [stored(9100000001), None, stored(9100000003), None, stored(9100000004)],
            "cut after `{mark}` inside one session"
        );
    }
}

#[test]
fn a_file_without_cuts_is_unchanged() {
    let whole = |code| format!("<root>{GENERAL}\n{}</root>", game(code));
    let document = [9100000001, 9100000003, 9100000004].map(whole).join("\n\n");
    assert_eq!(
        outcome(&document),
        [stored(9100000001), stored(9100000003), stored(9100000004)]
    );
    // The same session on a single line.
    assert_eq!(
        outcome(&document.replace('\n', " ")),
        [stored(9100000001), stored(9100000003), stored(9100000004)]
    );
    // Tags whose names only begin like those of a new record.
    let lookalikes = document.replace("<ante>", "<sessioncode>1</sessioncode><gameid>2</gameid><ante>");
    assert_eq!(
        outcome(&lookalikes),
        [stored(9100000001), stored(9100000003), stored(9100000004)]
    );
}

#[test]
fn the_session_parser_names_the_cut_game_instead_of_dropping_it() {
    let cut = cut_after(&game(9100000002), "</round>");
    let document = format!(
        "<root>{GENERAL}\n{cut}\n<root>{GENERAL}\n{}</root>\n<root>{GENERAL}\n{cut}",
        game(9100000003)
    );
    let results = parse_xml_session(&document);
    assert_eq!(results.len(), 3, "{results:?}");
    assert_eq!(results[1].as_ref().unwrap().room_hand_id, "9100000003");
    for cut_game in [&results[0], &results[2]] {
        match cut_game {
            Err(QuarantineReason::ParseError(reason)) => {
                assert!(reason.contains("9100000002"), "{reason}");
            }
            other => panic!("the cut game must be reported, got {other:?}"),
        }
    }
}
