use tempfile::TempDir;

use super::*;

fn keys(of: &[&str]) -> Vec<String> {
    let mut keys: Vec<String> = of.iter().map(|k| (*k).to_owned()).collect();
    keys.sort();
    keys
}

fn nearest(map: &NameMap, text: &str, newer: &[String]) -> Vec<(String, u8)> {
    map.nearest(text, newer, |_| Ok(true)).unwrap().0
}

fn found(of: &[(&str, u8)]) -> Vec<(String, u8)> {
    of.iter().map(|(k, d)| ((*k).to_owned(), *d)).collect()
}

#[test]
fn a_prefix_is_found_within_its_budget_of_edits() {
    let dir = TempDir::new().unwrap();
    let all = keys(&["beach", "beech", "beach house", "sunrise", "sunset", "zoo"]);
    let map = NameMap::write(&dir.path().join("map"), &all, 6).unwrap();
    for (text, expected) in [
        ("zoo", &[("zoo", 0)][..]),
        // Three characters allow no edit.
        ("zpo", &[]),
        ("beac", &[("beach", 0), ("beach house", 0), ("beech", 1)]),
        // A transposition is one edit.
        ("baech", &[("beach", 1), ("beach house", 1), ("beech", 1)]),
        ("sunrsei", &[]),
        ("sunrsies", &[("sunrise", 2)]),
    ] {
        assert_eq!(nearest(&map, text, &[]), found(expected), "{text}");
        // The same names, not in the map yet.
        assert_eq!(
            nearest(&NameMap::default(), text, &all),
            found(expected),
            "{text}"
        );
    }
    let long = "a".repeat(LONGEST + 1);
    let one_off = keys(&[&format!("{}b", "a".repeat(LONGEST))]);
    assert!(nearest(&NameMap::default(), &long, &one_off).is_empty());
}

/// The best candidate is not lost behind thousands of worse ones that sort before it.
#[test]
fn an_exact_name_that_sorts_late_still_comes_first() {
    let mut all: Vec<String> = (0..2000).map(|i| format!("coas{i:04}")).collect();
    all.push("coast".into());
    all.sort();
    let map = NameMap::write(&TempDir::new().unwrap().path().join("map"), &all, 1).unwrap();
    let found = nearest(&map, "coast", &[]);
    assert_eq!(found[0], ("coast".to_owned(), 0));
}

#[test]
fn a_name_nobody_carries_is_left_out_and_a_long_walk_says_so() {
    let all: Vec<String> = (0..=VISITED).map(|i| format!("n{i:06}")).collect();
    let map = NameMap::default();
    let (found, complete) = map.nearest("n", &all, |key| Ok(key == "n000007")).unwrap();
    assert_eq!(found, [("n000007".to_owned(), 0)]);
    assert!(!complete);
}

#[test]
fn a_damaged_map_is_never_used() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("map");
    NameMap::write(&path, &keys(&["beach", "sunset"]), 2).unwrap();
    let good = std::fs::read(&path).unwrap();
    assert_eq!(NameMap::read(&path).through, 2);
    for at in 0..good.len() {
        let mut bad = good.clone();
        bad[at] ^= 1;
        assert!(NameMap::decode(&bad).is_none(), "byte {at}");
        assert!(NameMap::decode(&good[..at]).is_none(), "cut at {at}");
    }
    std::fs::write(&path, &good[..good.len() - 1]).unwrap();
    assert_eq!(NameMap::read(&path).through, 0);
}
