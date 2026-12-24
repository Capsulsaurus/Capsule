use super::*;

/// Every class has a sentence of its own, and each names what it counts.
#[test]
fn every_class_has_its_own_sentence() {
    let alert = |class, params: &[(&str, &str)]| -> Alert {
        let params: std::collections::BTreeMap<_, _> = params.iter().copied().collect();
        serde_json::from_value(serde_json::json!({
            "class": class, "severity": "advisory", "deadline": null, "params": params,
        }))
        .expect("an alert")
    };
    let mut told: Vec<String> = AlertClass::ALL
        .iter()
        .map(|class| sentence(&alert(class.as_str(), &[("count", "7")])))
        .collect();
    told.push(sentence(&alert(
        "recovery_check_due",
        &[("recovery", "rewrap")],
    )));
    told.push(sentence(&alert(
        "quota_grace_expiring",
        &[("grace", "expired")],
    )));
    assert_eq!(told.iter().filter(|text| text.contains('7')).count(), 3);
    for text in &told {
        assert!(text.contains("'capsule "), "no command settles it: {text}");
    }
    told.sort();
    told.dedup();
    assert_eq!(told.len(), AlertClass::ALL.len() + 2);
}
