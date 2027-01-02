//! The choice of a language, and a sentence for every refusal in each.

use std::collections::BTreeSet;
use std::path::Path;

use capsule_library::import::{
    ExportFound, FoundExport, ImportOutcome, JoinKind, NotJoined, SourceGone,
};
use capsule_library::library::LibraryGone;
use capsule_library::progress::{Amount, Snapshot};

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
        Refusal::KeysMissing {
            file: ".library/albums.cbor",
        },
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
            (6, &[".library/albums.cbor"]),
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

#[test]
fn a_photo_is_told_by_its_kind_its_day_and_its_place_in_every_language() {
    let photo = |is_video| Photo {
        id: uuid::Uuid::nil(),
        day: None,
        is_video,
        grade: capsule_app::pass::Grade::default(),
        stack: None,
    };
    for locale in supported_locales() {
        let strings = Strings::for_languages([locale]);
        let dated = strings.cell(&photo(false), Some("28.12.2026"), 2, 4500);
        let undated = strings.cell(&photo(true), None, 2, 4500);
        for (said, kind) in [(&dated, "app.media.photo"), (&undated, "app.media.video")] {
            for fact in [&strings.get(kind), "3", "4500"] {
                assert!(said.contains(fact), "{locale}: {said}");
            }
            assert!(!said.contains('{'), "{locale}: {said}");
        }
        assert!(dated.contains("28.12.2026"), "{locale}: {dated}");
        let no_date = strings.get("app.viewer.grid.undated");
        assert!(undated.contains(&no_date) && !dated.contains(&no_date));
        let position = strings.position(2, 4500);
        assert!(position.contains('3') && position.contains("4500"));
    }
}

#[test]
fn every_reason_for_no_picture_has_a_sentence_of_its_own_in_every_language() {
    let reasons = [
        Unreadable::Video,
        Unreadable::Format("CR3".to_owned()),
        Unreadable::NotHere,
        Unreadable::Other("a torn header".to_owned()),
        Unreadable::NoDecoder(NoDecoder::WithoutHevc("/a/libavcodec.so".into())),
        Unreadable::NoDecoder(NoDecoder::Unfit(6)),
        Unreadable::NoDecoder(NoDecoder::NoFfmpeg),
        Unreadable::NoDecoder(NoDecoder::GivenUp),
    ];
    for locale in supported_locales() {
        let strings = Strings::for_languages([locale]);
        let said: Vec<String> = reasons.iter().map(|r| strings.unreadable(r)).collect();
        assert!(
            said[4].contains("/a/libavcodec.so"),
            "{locale}: {}",
            said[4]
        );
        assert!(said[5].contains('6'), "{locale}: {}", said[5]);
        assert_eq!(said.iter().collect::<BTreeSet<_>>().len(), reasons.len());
        assert!(said[1].contains("CR3"), "{locale}: {}", said[1]);
        assert!(said[3].contains("a torn header"), "{locale}: {}", said[3]);
        assert!(!said.concat().contains('{'), "{locale}: {said:?}");
    }
}

#[test]
fn every_reason_not_to_open_a_video_has_a_sentence_of_its_own_in_every_language() {
    let reasons = [
        play::Refusal::NotHere,
        play::Refusal::FromGuest,
        play::Refusal::NoPlayer,
        play::Refusal::Other("a full disk".to_owned()),
    ];
    for locale in supported_locales() {
        let strings = Strings::for_languages([locale]);
        let said: Vec<String> = reasons.iter().map(|r| strings.unopened(r)).collect();
        assert_eq!(said.iter().collect::<BTreeSet<_>>().len(), reasons.len());
        assert!(said[3].contains("a full disk"), "{locale}: {}", said[3]);
        assert!(!said.concat().contains('{'), "{locale}: {said:?}");
    }
}

/// Sizes as a test reads them.
fn bytes(size: u64) -> String {
    format!("<{size}>")
}

#[test]
fn why_an_import_ended_is_told_with_its_facts_in_every_language() {
    let gone = SourceGone("/mnt/nas".into(), None);
    let library = LibraryGone("/mnt/usb".into());
    let space = NotEnoughSpace {
        needed: 4711,
        available: 42,
        no_more_files: false,
    };
    let refused = NotEnoughSpace {
        no_more_files: true,
        ..space
    };
    for locale in supported_locales() {
        let strings = Strings::for_languages([locale]);
        for (stop, facts) in [
            (ImportStop::SourceGone(gone.clone()), &["/mnt/nas"][..]),
            (ImportStop::LibraryGone(library.clone()), &["/mnt/usb"]),
            (ImportStop::NoSpace(space), &["<4711>", "<42>"]),
            (ImportStop::NoSpace(refused), &["<42>", "Btrfs"]),
        ] {
            let failure = match &stop {
                ImportStop::NoSpace(space) => ImportFailure::NoSpace(*space),
                ImportStop::LibraryGone(gone) => ImportFailure::LibraryGone(gone.clone()),
                _ => ImportFailure::SourceGone(gone.clone()),
            };
            let summary = ImportExecutionSummary {
                stopped: Some(stop),
                not_reached: 7,
                ..ImportExecutionSummary::default()
            };
            let said = strings.import_done(&summary, bytes);
            assert_eq!(
                said[0],
                strings.import_failure(&failure, Path::new("/lib"), bytes)
            );
            assert!(facts.iter().all(|fact| said[0].contains(fact)), "{said:?}");
            let is_refused = summary.stopped == Some(ImportStop::NoSpace(refused));
            assert!(!is_refused || !said[0].contains("<4711>"), "{said:?}");
            assert!(said[1].contains('0') && said[2].contains('7'), "{said:?}");
            assert_eq!(said.len(), 3, "{said:?}");
            assert!(!said.concat().contains('{'), "{locale}: {said:?}");
        }
        let other = ImportFailure::Other("disk on fire".to_owned());
        assert!(
            strings
                .import_failure(&other, Path::new("/lib"), bytes)
                .contains("disk on fire")
        );
        let found = ExportFound {
            exports: vec![FoundExport {
                path: "/mnt/Takeout".into(),
                records: 1,
                is_archive: false,
            }],
            loose: vec!["/mnt/x.jpg.json".into()],
        };
        let said = strings.import_failure(&ImportFailure::Export(found), Path::new("/lib"), bytes);
        let facts = [
            "/mnt/x.jpg.json",
            "import '/mnt/Takeout' --provider takeout --library '/lib'",
        ];
        assert!(
            facts.iter().all(|fact| said.contains(fact)),
            "{locale}: {said}"
        );
        assert!(!said.contains('{'), "{locale}: {said}");
    }
}

/// A damaged place on a disk can take the disk away each time it is read. Only the name of the file
/// there lets somebody leave it out.
#[test]
fn the_file_at_which_a_source_went_away_is_named_in_every_language() {
    let gone = SourceGone("/mnt/nas".into(), Some("/mnt/nas/2019/a.jpg".into()));
    for locale in supported_locales() {
        let strings = Strings::for_languages([locale]);
        let summary = ImportExecutionSummary {
            stopped: Some(ImportStop::SourceGone(gone.clone())),
            ..ImportExecutionSummary::default()
        };
        let said = strings.import_done(&summary, bytes);
        assert_eq!(said.len(), 3, "{said:?}");
        assert!(said[1].contains("/mnt/nas/2019/a.jpg"), "{said:?}");
        assert!(!said.concat().contains('{'), "{locale}: {said:?}");
        let failure = strings.import_failure(
            &ImportFailure::SourceGone(gone.clone()),
            Path::new("/lib"),
            bytes,
        );
        assert_eq!(failure, said[..2].join("\n"));
    }
}

#[test]
fn an_import_that_could_read_nothing_says_so_before_its_counts() {
    for locale in supported_locales() {
        let strings = Strings::for_languages([locale]);
        let hint = strings.get("app.import_folders.nothing_read");
        let mut summary = ImportExecutionSummary {
            nothing_read: true,
            ..ImportExecutionSummary::default()
        };
        let said = strings.import_done(&summary, bytes);
        assert_eq!((said.len(), &said[0]), (2, &hint), "{locale}");
        // Why it stopped says more.
        summary.stopped = Some(ImportStop::SourceGone(SourceGone("/mnt/nas".into(), None)));
        assert!(!strings.import_done(&summary, bytes).contains(&hint));
    }
}

#[test]
fn a_dry_run_is_told_with_what_there_is_to_say_in_every_language() {
    let counts = capsule_library::import::PlanCounts::default();
    let mut report = DryRunReport::new(0, 0, &counts, Vec::new());
    (report.would_import, report.planned_bytes) = (12, 4800);
    for locale in supported_locales() {
        let strings = Strings::for_languages([locale]);
        let said = strings.dry_run(&report, bytes);
        assert_eq!(said.len(), 1);
        assert!(
            said[0].contains("12") && said[0].contains("<4800>"),
            "{said:?}"
        );
    }
    (report.duplicates, report.errors, report.excluded) = (1, 2, 3);
    (report.links_not_followed, report.sidecars_without_pair) = (4, 5);
    (report.dated_by_filesystem, report.undated) = (6, 7);
    report.derivatives_deferred = 8;
    (report.empty, report.beside_empty, report.other_empty) = (90, 9, 77);
    report.duplicates_in_trash = 66;
    report.originals_put_back = 55;
    (
        report.damaged,
        report.damaged_included,
        report.beside_damaged,
    ) = (80, 6, 2);
    report.cannot_tell = 33;
    report.not_checked_kinds = [("mkv".to_owned(), 12), ("png".to_owned(), 9)].into();
    report.lost_photos_imported = 44;
    for locale in supported_locales() {
        let strings = Strings::for_languages([locale]);
        let said = strings.dry_run(&report, bytes);
        // After what failed.
        for (count, sentence) in [1, 66, 55, 44, 2, 99, 77, 76, 6, 33, 21, 3, 4, 5, 6, 7, 8]
            .iter()
            .zip(&said[1..])
        {
            assert!(sentence.contains(&count.to_string()), "{locale}: {said:?}");
        }
        assert_eq!(said.iter().collect::<BTreeSet<_>>().len(), 18);
        assert!(!said.concat().contains('{'), "{locale}: {said:?}");
    }
}

/// A page that is silent about them would say that they are whole.
#[test]
fn files_that_were_not_checked_are_told_with_their_kinds_in_every_language() {
    let kinds = BTreeMap::from([("mkv".to_owned(), 12), ("png".to_owned(), 9)]);
    let report = DryRunReport {
        not_checked_kinds: kinds.clone(),
        ..DryRunReport::default()
    };
    let summary = ImportExecutionSummary {
        not_checked: kinds,
        ..ImportExecutionSummary::default()
    };
    for locale in supported_locales() {
        let strings = Strings::for_languages([locale]);
        let before = strings.dry_run(&report, bytes);
        let after = strings.import_done(&summary, bytes);
        for said in [&before, &after] {
            let told = said.last().unwrap();
            assert!(told.contains("21"), "{locale}: {told}");
            assert!(told.contains(".mkv: 12, .png: 9"), "{locale}: {told}");
            assert!(
                told.contains("capsule inspect --decode"),
                "{locale}: {told}"
            );
        }
        assert_eq!((before.len(), after.len()), (2, 2), "{locale}");
    }
}

#[test]
fn a_damaged_file_is_told_with_its_whole_copy_in_every_language() {
    let doubt = |whole| Doubt {
        path: "/new/a.mp4".to_owned(),
        why: "cut short".to_owned(),
        whole,
    };
    for locale in supported_locales() {
        let strings = Strings::for_languages([locale]);
        assert_eq!(strings.doubt(&doubt(None)), "cut short");
        let held = strings.doubt(&doubt(Some(Whole::InLibrary)));
        let beside = strings.doubt(&doubt(Some(Whole::At("/new/b.mp4".to_owned()))));
        for said in [&held, &beside] {
            assert!(said.starts_with("cut short\n"), "{locale}: {said}");
            assert!(!said.contains('{'), "{locale}: {said}");
        }
        assert!(beside.contains("/new/b.mp4"), "{locale}: {beside}");
        assert_ne!(held, beside);
    }
}

/// Before an import and after it, how many files have a date that only stands in for one.
#[test]
fn an_import_says_whose_dates_only_stand_in_for_one_in_every_language() {
    use CaptureSource::{Embedded, Filesystem, ImportClock};
    use capsule_library::lifecycle::DerivativeStatus;
    let of = |capture_source| {
        let imported = ImportOutcome::Imported {
            asset_id: uuid::Uuid::nil(),
            derivatives: DerivativeStatus::Decoded,
            deferred_formats: 0,
            preview_to_make: false,
            pictures_not_written: None,
            not_decoded: None,
            left_out: Vec::new(),
            capture_source,
            attributes: Vec::new(),
        };
        (std::path::PathBuf::new(), imported)
    };
    let sources = [Embedded, Filesystem, Filesystem, ImportClock, ImportClock];
    let summary = ImportExecutionSummary {
        outcomes: sources
            .map(|from| of(Some(from)))
            .into_iter()
            .chain([of(Some(ImportClock)), of(None)])
            .collect(),
        ..ImportExecutionSummary::default()
    };
    let counts = capsule_library::import::PlanCounts::default();
    let mut report = DryRunReport::new(0, 0, &counts, Vec::new());
    (report.dated_by_filesystem, report.undated) = (2, 3);
    for locale in supported_locales() {
        let strings = Strings::for_languages([locale]);
        let after = strings.import_done(&summary, bytes);
        let before = strings.dry_run(&report, bytes);
        for said in [&after, &before] {
            assert_eq!(said.len(), 3, "{locale}: {said:?}");
            assert!(
                said[1].contains('2') && said[2].contains('3'),
                "{locale}: {said:?}"
            );
            assert!(!said.concat().contains('{'), "{locale}: {said:?}");
        }
        assert_eq!(after[1], before[1], "{locale}");
        assert_ne!(
            after[2], before[2],
            "{locale}: it would get a time, or it got one"
        );
    }
}

#[test]
fn the_time_left_is_told_roughly_and_never_as_too_short() {
    let strings = Strings::for_languages(["en"]);
    for (seconds, said) in [
        (0, "About 1 minute left"),
        (61, "About 2 minutes left"),
        (90 * 60, "About 90 minutes left"),
        (90 * 60 + 1, "About 2 hours left"),
        (48 * 3600, "About 48 hours left"),
        (48 * 3600 + 1, "About 3 days left"),
    ] {
        assert_eq!(strings.time_left(Duration::from_secs(seconds)), said);
    }
    for locale in supported_locales() {
        let strings = Strings::for_languages([locale]);
        assert!(strings.files_done(3, 9).contains('3'));
        for seconds in [420, 7 * 3600, 7 * 86_400] {
            let said = strings.time_left(Duration::from_secs(seconds));
            assert!(
                said.contains('7') && !said.contains('{'),
                "{locale}: {said}"
            );
        }
    }
}

#[test]
fn how_far_a_check_is_begins_with_what_it_does() {
    let strings = Strings::for_languages(["en"]);
    let far = |phase, done, total, rate, left| Far {
        now: Snapshot {
            phase,
            turn: 0,
            done,
            total,
            current: None,
        },
        rate,
        left,
    };
    let amount = |files, bytes| Amount { files, bytes };
    let size = |bytes: u64| format!("{bytes} B");
    for (far, said) in [
        (
            far(Phase::Listing, amount(0, 0), None, None, None),
            "Looking through the folders…",
        ),
        (
            far(Phase::Listing, amount(1, 0), None, None, None),
            "Looking through the folders… · 1 file",
        ),
        (
            far(
                Phase::Checking,
                amount(3, 50),
                Some(amount(9, 200)),
                Some(10),
                Some(Duration::from_secs(15)),
            ),
            "Checking the files… · 3 of 9 files · 50 B of 200 B · 10 B per second · About 1 minute left",
        ),
        (
            far(Phase::Dating, amount(2, 0), Some(amount(9, 0)), None, None),
            "Reading the dates… · 2 of 9 files",
        ),
    ] {
        assert_eq!(strings.far(&far, size), said);
    }
}

/// A file that is in the library but not with its photo is counted, in every language.
#[test]
fn a_file_that_is_not_with_its_photo_is_told_of_in_every_language() {
    let apart = NotJoined {
        path: "/src/a.dop".into(),
        asset_id: uuid::Uuid::nil(),
        kind: JoinKind::Photo,
        reason: "no".to_owned(),
    };
    let summary = ImportExecutionSummary {
        not_joined: vec![apart; 23],
        ..ImportExecutionSummary::default()
    };
    for locale in supported_locales() {
        let said = Strings::for_languages([locale]).import_done(&summary, bytes);
        assert_eq!(said.len(), 2, "{locale}: {said:?}");
        assert!(said[1].contains("23"), "{locale}: {said:?}");
    }
}
