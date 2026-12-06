use pd_model::Currency;
use pd_parsers::group_b::common::detect_currency;

fn ruble_hand(sym: &str) -> String {
    format!(
        "Pokerdom Hand #44332299: Hold'em No Limit ({sym}50/{sym}100) - 2026/06/01 10:00:00 UTC
Table 'Moscow' 6-max Seat #1 is the button
Seat 1: Ivan ({sym}10000 in chips)
Seat 2: Petr ({sym}10000 in chips)
Ivan: posts small blind {sym}50
Petr: posts big blind {sym}100
*** HOLE CARDS ***
Ivan: folds
Uncalled bet ({sym}50) returned to Petr
Petr collected {sym}100 from pot
*** SUMMARY ***
Total pot {sym}100 | Rake {sym}0
"
    )
}

fn ipoker_xml(cur: &str) -> String {
    format!(
        r#"<session sessioncode="1"><general><nickname>Hero</nickname><gametype>Holdem NL 0.50/1</gametype><currency>{cur}</currency><tablename>T1</tablename><tablesize>2</tablesize></general>
<game gamecode="901"><general><startdate>2026-05-01 12:00:00</startdate><smallblind>0.5</smallblind><bigblind>1</bigblind><rake>0</rake><players>
<player seat="1" name="Hero" chips="20" dealer="1" win="23" bet="13"/>
<player seat="2" name="A" chips="10" dealer="0" win="0" bet="10"/></players></general>
<round no="0"><action no="1" player="Hero" type="1" sum="0.5"/><action no="2" player="A" type="2" sum="1"/></round>
<round no="1"><cards type="Pocket" player="Hero">SA HA</cards><cards type="Pocket" player="A">CK DK</cards><action no="3" player="Hero" type="23" sum="3"/><action no="4" player="A" type="3" sum="2"/></round>
<round no="2"><cards type="Flop">C2 D7 H9</cards><action no="5" player="Hero" type="5" sum="10"/><action no="6" player="A" type="7" sum="7"/></round>
<round no="3"><cards type="Turn">CJ</cards></round><round no="4"><cards type="River">S4</cards></round>
</game></session>"#
    )
}

// PWC-4: a cash hand in rubles maps cleanly to Currency::Rub (never USD).
#[test]
fn ruble_sign_cash_hand_is_not_labelled_usd() {
    let raw = pd_parsers::parse_hand_auto(&ruble_hand("₽")).expect("ruble hand parses");
    assert_eq!(raw.bb_units, 100 * pd_model::UNIT_SCALE);
    assert_eq!(raw.currency, Currency::Rub);
}

// PWC-4: control, a dollar hand of the same shape stays USD.
#[test]
fn dollar_cash_hand_stays_usd() {
    let raw = pd_parsers::parse_hand_auto(&ruble_hand("$")).expect("dollar hand parses");
    assert_eq!(raw.currency, Currency::Usd);
}

// PIW-3: an iPoker session in an unlisted ISO currency must not become USD.
#[test]
fn ipoker_sek_session_is_not_labelled_usd() {
    let raw = pd_parsers::parse_hand_auto(&ipoker_xml("SEK")).expect("ipoker hand parses");
    assert_eq!(raw.currency, Currency::Other);
}

// PIW-3: control, a listed currency keeps its label.
#[test]
fn ipoker_eur_session_stays_eur() {
    let raw = pd_parsers::parse_hand_auto(&ipoker_xml("EUR")).expect("ipoker hand parses");
    assert_eq!(raw.currency, Currency::Eur);
}

// PWC-4 / PIW-3: RUB maps to Currency::Rub; other unlisted markers map to Other; no marker keeps USD fallback.
#[test]
fn detect_currency_unknown_marker_is_other_and_no_marker_falls_back() {
    for s in [
        "₽50/₽100",
        "RUB 50/100",
        "Pokerdom Hand #123: Hold'em No Limit (50/100 RUB) - 2026/06/01 10:00:00 UTC",
    ] {
        assert_eq!(detect_currency(s, false), Currency::Rub, "{s}");
    }
    for s in [
        "SEK",
        "PLN 2",
        "CHF 5.00",
        "(1/2 NOK)",
    ] {
        assert_eq!(detect_currency(s, false), Currency::Other, "{s}");
    }
    for s in [
        "50/100",
        "Hold'em No Limit",
        "",
        "Pokerdom Hand #1: Hold'em No Limit (0.50/1.00) Table 'RON' - 2026/06/01 10:00:00 UTC",
        "Hold'em No Limit (0.50/1.00) Table 'Bob's RON' - 2026/06/01 10:00:00 UTC",
        "Hold'em No Limit (0.50/1.00) Table INR 6-max",
    ] {
        assert_eq!(detect_currency(s, false), Currency::Usd, "{s}");
    }
    assert_eq!(detect_currency("SEK", true), Currency::Chips);
    assert_eq!(detect_currency("$1/$2", false), Currency::Usd);
    assert_eq!(detect_currency("€1/€2", false), Currency::Eur);
}
