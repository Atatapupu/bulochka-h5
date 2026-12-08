use pd_model::Currency;
use pd_parsers::tournament_meta::parse_tournament_buyin;

// FLT-104: an explicit unsupported ISO code after the amounts must not fall back to the bare `$` (USD).
#[test]
fn unsupported_iso_code_after_dollar_amounts_is_unknown() {
    for code in ["AUD", "MXN", "INR"] {
        let pb = parse_tournament_buyin(&format!("$10+$1 {code}"));
        assert!(!pb.known, "{code}: {pb:?}");
        assert_eq!(pb.currency, Currency::Chips, "{code}");
        assert_eq!(pb.buyin_cents, 0, "{code}");
    }
}

// FLT-104: same through a full PokerStars-style tournament header fragment.
#[test]
fn unsupported_iso_code_in_ps_tournament_fragment_is_unknown() {
    let pb = parse_tournament_buyin("Tournament #7701, $10+$1 AUD Hold'em No Limit");
    assert!(!pb.known, "{pb:?}");
    assert_ne!(pb.currency, Currency::Usd);
}

// FLT-104: controls, a bare `$` stays USD and a supported code keeps deciding.
#[test]
fn bare_dollar_and_supported_codes_keep_their_currency() {
    let usd = parse_tournament_buyin("$10+$1");
    assert!(usd.known);
    assert_eq!((usd.buyin_cents, usd.currency), (1100, Currency::Usd));
    let cad = parse_tournament_buyin("$10+$1 CAD");
    assert!(cad.known);
    assert_eq!((cad.buyin_cents, cad.currency), (1100, Currency::Cad));
}
