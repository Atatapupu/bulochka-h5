//! Reduce must honour `required: false` (guide: a rule without sample does not block the player).

use pd_antifraud::layers::{evaluate_layers, LayerOp, LayerRule, ProfileLayers};
use std::collections::BTreeMap;

fn vals(a: Option<f64>, b: Option<f64>) -> BTreeMap<String, Option<f64>> {
    let mut m = BTreeMap::new();
    m.insert("a".to_string(), a);
    m.insert("b".to_string(), b);
    m
}

fn rule(key: &str, required: Option<bool>) -> LayerRule {
    let mut r = LayerRule::atom(Some(key), key, LayerOp::Ge, 10.0);
    r.required = required;
    r
}

fn reduce_only(rules: Vec<LayerRule>) -> ProfileLayers {
    ProfileLayers { reduce: rules, prove: vec![], veto: vec![] }
}

// AFR-5 / DOC-2
#[test]
fn reduce_skips_optional_rule_with_missing_value() {
    let l = reduce_only(vec![rule("a", None), rule("b", Some(false))]);
    let v = evaluate_layers(&vals(Some(20.0), None), &l);
    assert!(v.reduce, "why={}", v.why);
    assert!(v.passed_all_layers, "why={}", v.why);
    assert_eq!(v.why, "pass-reduce|pass-prove|pass-veto");
}

// AFR-5 / DOC-2
#[test]
fn reduce_still_fails_when_required_value_missing() {
    for req in [None, Some(true)] {
        let l = reduce_only(vec![rule("a", None), rule("b", req)]);
        let v = evaluate_layers(&vals(Some(20.0), None), &l);
        assert!(!v.reduce, "required={req:?} why={}", v.why);
    }
}

// AFR-5 / DOC-2
#[test]
fn reduce_optional_rule_with_value_is_still_checked() {
    let l = reduce_only(vec![rule("a", None), rule("b", Some(false))]);
    let v = evaluate_layers(&vals(Some(20.0), Some(5.0)), &l);
    assert!(!v.reduce, "why={}", v.why);
}

// AFR-5 / DOC-2
#[test]
fn reduce_optional_missing_in_group_does_not_hide_failing_sibling() {
    let group = LayerRule::all_of(Some("g"), vec![rule("b", Some(false)), rule("a", None)]);
    let l = reduce_only(vec![group.clone()]);
    assert!(!evaluate_layers(&vals(Some(5.0), None), &l).reduce);
    assert!(evaluate_layers(&vals(Some(20.0), None), &l).reduce);
}
