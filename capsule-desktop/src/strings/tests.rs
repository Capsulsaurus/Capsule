//! The choice of a language, and a sentence for every refusal in each.

use std::collections::BTreeSet;

use super::*;

fn locale_for(languages: &[&str]) -> String {
    Strings::for_languages(languages).0.locale().to_owned()
}

#[test]
fn the_first_language_that_the_catalogs_have_is_used() {
    for (languages, locale) in [
        (&["fr_CA.UTF-8", "fr_CA", "fr", "C"][..], "fr"),
        (&["pt_BR.UTF-8", "C"], "pt-BR"),
        (&["zh_TW.UTF-8", "zh_TW", "zh", "C"], "zh-Hant"),
        (&["zh_HK", "zh"], "zh-Hant"),
        (&["zh_CN.UTF-8"], "zh-Hans"),
        (&["sr_RS@latin", "sr", "de", "C"], "de"),
        (&["C.UTF-8", "C"], "en"),
        (&[], "en"),
    ] {
        assert_eq!(locale_for(languages), locale, "{languages:?}");
    }
}

#[test]
fn arabic_alone_is_written_from_right_to_left() {
    let from_right: Vec<&str> = supported_locales()
        .iter()
        .copied()
        .filter(|locale| Strings::for_languages([locale]).is_right_to_left())
        .collect();
    assert_eq!(from_right, ["ar"]);
}

#[test]
fn every_refusal_has_a_sentence_of_its_own_in_every_language() {
    let refusals = [
        Refusal::WrongPassphrase,
        Refusal::InUse {
            pid: 4711,
            host: "workstation".to_owned(),
        },
        Refusal::NetworkFilesystem {
            kind: "cifs".to_owned(),
        },
        Refusal::NotEmpty,
        Refusal::NoLibrary,
        Refusal::Newer,
        Refusal::KeysMissing,
        Refusal::Other("disk full".to_owned()),
        Refusal::InUseHere,
    ];
    for locale in supported_locales() {
        let strings = Strings::for_languages([locale]);
        let said: Vec<String> = refusals.iter().map(|r| strings.refusal(r)).collect();
        assert_eq!(said.iter().collect::<BTreeSet<_>>().len(), refusals.len());
        for (at, facts) in [
            (1, &["4711", "workstation"][..]),
            (2, &["cifs"]),
            (6, &[".library/account.cbor"]),
            (7, &["disk full"]),
        ] {
            for fact in facts {
                assert!(said[at].contains(fact), "{locale}: {}", said[at]);
            }
        }
        assert!(!said.concat().contains('{'), "{locale}: {said:?}");
    }
}
