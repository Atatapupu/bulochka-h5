// AFR-8: the cohort rule tokenizer must not panic on non-ASCII user text.
use pd_antifraud::{parse_cohort_rule_expr, AntiFraudError};

fn is_invalid_rule(expr: &str) -> bool {
    matches!(
        parse_cohort_rule_expr(expr),
        Err(AntiFraudError::InvalidCohortRule(_))
    )
}

#[test]
fn cohort_multibyte_comparison_sign_is_invalid_rule() {
    // AFR-8: '≥' is three bytes; it is not a supported operator.
    assert!(is_invalid_rule("VPIP ≥ 25"));
}

#[test]
fn cohort_multibyte_char_after_operator_is_invalid_rule() {
    // AFR-8: '>' followed directly by a two-byte char.
    assert!(is_invalid_rule("VPIP>Й"));
}

#[test]
fn cohort_quoted_cyrillic_name_parses_without_panic() {
    // AFR-8: a quoted name is free text; it must tokenize and parse like any quoted name.
    assert!(parse_cohort_rule_expr("VPIP >= 25 AND \"Ф\" > 1").is_ok());
    assert!(parse_cohort_rule_expr("'Й' < 3").is_ok());
}

#[test]
fn cohort_ascii_operators_still_parse() {
    assert!(parse_cohort_rule_expr("VPIP>=25 AND PFR<=30 OR hands==10").is_ok());
}
