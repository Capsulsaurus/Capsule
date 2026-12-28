//! The choice of a language, and a sentence for every refusal in each.

use std::collections::BTreeSet;

use super::*;

fn account() -> Account {
    Account::typed("photos.example.com", "me@example.com").unwrap()
}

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

#[test]
fn every_reason_not_to_link_has_a_sentence_of_its_own_in_every_language() {
    let refusals = [
        link::Refusal::BadServer,
        link::Refusal::Unreachable,
        link::Refusal::AddressTaken,
        link::Refusal::WrongPassword,
        link::Refusal::Expired,
        link::Refusal::SecondFactor,
        link::Refusal::AccountInUse,
        link::Refusal::OtherAccount,
        link::Refusal::Server("error.auth.rate_limited".to_owned()),
        link::Refusal::Server("error.of.a.newer.server".to_owned()),
        link::Refusal::Other("disk full".to_owned()),
    ];
    for locale in supported_locales() {
        let strings = Strings::for_languages([locale]);
        let said: Vec<String> = refusals.iter().map(|r| strings.link_refusal(r)).collect();
        assert_eq!(said.iter().collect::<BTreeSet<_>>().len(), refusals.len());
        assert_eq!(said[8], strings.get("error.auth.rate_limited"));
        assert!(said[9].contains("error.of.a.newer.server"), "{}", said[9]);
        assert!(said[10].contains("disk full"), "{}", said[10]);
        assert!(!said.concat().contains('{'), "{locale}: {said:?}");
    }
}

#[test]
fn the_state_of_a_link_names_the_account_and_the_time_left() {
    let unfinished = |left| Status::Unfinished {
        account: account(),
        left,
    };
    for locale in supported_locales() {
        let strings = Strings::for_languages([locale]);
        let named = [
            Status::Linked(Some(account())),
            unfinished(None),
            unfinished(Some(Left::Days(6))),
            unfinished(Some(Left::Hours(30))),
            unfinished(Some(Left::Nothing)),
        ];
        let said: Vec<_> = named.iter().map(|s| strings.link_status(s)).collect();
        for sentences in &said {
            assert!(sentences[0].contains("me@example.com"), "{sentences:?}");
            assert!(sentences[0].contains("photos.example.com"), "{sentences:?}");
        }
        let counts: Vec<usize> = said.iter().map(Vec::len).collect();
        assert_eq!(counts, [1, 1, 2, 2, 2]);
        assert!(said[2][1].contains('6') && said[3][1].contains("30"));
        for unnamed in [Status::Linked(None), Status::Unlinked(Some(account()))] {
            let sentences = strings.link_status(&unnamed).concat();
            assert!(!sentences.contains('@') && !sentences.contains('{'));
        }
    }
}
