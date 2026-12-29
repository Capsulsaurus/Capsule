//! The table of keys: each verb has one, and no two share one.

use std::collections::BTreeSet;

use super::*;

#[test]
fn every_verb_has_one_key_of_its_own() {
    for verb in Verb::ALL {
        let of = KEYS.iter().filter(|(_, bound)| *bound == verb);
        assert_eq!(of.count(), 1, "{verb:?}");
    }
    let keys: BTreeSet<&str> = KEYS.iter().map(|(key, _)| *key).collect();
    assert_eq!(keys.len(), KEYS.len());
}

#[test]
fn the_arrows_follow_the_direction_of_the_language_and_the_letters_do_not() {
    let there: Vec<&str> = KEYS.iter().map(|(key, _)| towards(key, true)).collect();
    assert_eq!(there[..3], ["Left", "Right", "p"]);
    assert!(KEYS.iter().all(|(key, _)| towards(key, false) == *key));
}

#[test]
fn only_a_step_is_done_again_while_its_key_is_held() {
    let held: Vec<Verb> = Verb::ALL
        .into_iter()
        .filter(|verb| repeats(*verb))
        .collect();
    assert_eq!(held, [Verb::Next, Verb::Previous]);
}
