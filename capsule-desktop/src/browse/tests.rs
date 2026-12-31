//! The lists of a library, also of one with 300,000 photos, what a filter leaves of them, and the way
//! through them.

use std::collections::HashSet;
use std::fs;

use capsule_app::pass::StepFlag;
use capsule_core::culling::GroupCullState;
use capsule_library::lifecycle::Workspace;
use jiff::ToSpan;
use jiff::civil::date;
use tempfile::TempDir;

use super::*;
use crate::library::{self, Step as Ask};

const PASSPHRASE: &str = "correct horse";

/// `count` photos, newest first, `a_day` of them each day, the last ten without a date. Every 50th is
/// a video.
fn photos(count: usize, a_day: usize) -> Vec<Photo> {
    let newest = date(2026, 12, 28);
    (0..count)
        .map(|at| Photo {
            id: Uuid::from_u128(at as u128 + 1),
            day: (at + 10 < count)
                .then(|| newest.saturating_sub(i32::try_from(at / a_day).unwrap().days())),
            is_video: at % 50 == 0,
            grade: Grade::default(),
            stack: None,
        })
        .collect()
}

/// A library of `count` photos in albums of 1,000, a tenth of them in no other list.
fn shelves(count: usize, a_day: usize) -> Shelves {
    let photos = photos(count, a_day);
    let ids: Vec<Uuid> = photos.iter().map(|photo| photo.id).collect();
    let pass: Vec<Uuid> = ids
        .iter()
        .copied()
        .enumerate()
        .filter(|(at, _)| at % 10 != 9)
        .map(|(_, id)| id)
        .collect();
    let albums = ids.chunks(1000).enumerate().map(|(at, ids)| {
        let id = Uuid::from_u128(u128::MAX - at as u128);
        (id, format!("Album {at}"), ids.to_vec())
    });
    let albums: Vec<_> = albums.collect();
    Shelves::new(photos, &pass, albums)
}

#[test]
fn a_library_of_300_000_photos_is_gone_through_without_a_scan() {
    let shelves = shelves(300_000, 70);
    assert_eq!((shelves.len(), shelves.albums().len()), (270_000, 300));
    let in_months: usize = shelves.months().iter().map(|month| month.photos).sum();
    assert_eq!(in_months, 270_000);

    let mut browser = Browser::new(shelves.clone());
    assert_eq!((browser.len(), browser.at()), (270_000, 0));
    // A scan of the list for each step would be 73,000,000,000 looks, which no test run waits for.
    while browser.step(Step::Next) {
        assert!(browser.current().is_some() && browser.ahead().len() <= AHEAD + 1);
    }
    assert_eq!(browser.at(), 269_999);

    // Each list has the photos it counts, and every photo is in one month.
    let mut seen = 0;
    for month in shelves.months() {
        browser.choose(Choice::Month(month.first), Filter::default());
        assert_eq!(browser.len(), month.photos);
        let last = browser.photo(browser.len() - 1).unwrap();
        assert_eq!(last.day.map(Date::first_of_month), month.first);
        seen += browser.len();
    }
    assert_eq!(seen, shelves.len());
    let album = Choice::Album(shelves.albums()[299].id);
    browser.choose(album.clone(), Filter::default());
    assert_eq!((browser.len(), shelves.count(&album)), (1000, 1000));
    assert_eq!(browser.photo(999).unwrap().id, Uuid::from_u128(300_000));
}

#[test]
fn months_come_newest_first_and_photos_without_a_date_last() {
    let shelves = shelves(700, 7);
    let months: Vec<Option<Date>> = shelves.months().iter().map(|month| month.first).collect();
    let expected = [
        Some(date(2026, 12, 1)),
        Some(date(2026, 11, 1)),
        Some(date(2026, 10, 1)),
        Some(date(2026, 9, 1)),
        None,
    ];
    assert_eq!(months, expected);
    let mut browser = Browser::new(shelves);
    browser.choose(Choice::Month(None), Filter::default());
    assert_eq!(browser.len(), 9);
    assert!((0..9).all(|at| browser.photo(at).unwrap().day.is_none()));
}

#[test]
fn the_current_photo_stays_when_the_new_list_has_it() {
    let mut browser = Browser::new(shelves(700, 7));
    assert!(browser.go_to(20));
    let current = browser.current().copied().unwrap();
    let month = Choice::Month(current.day.map(Date::first_of_month));
    browser.choose(month, Filter::default());
    assert_eq!(browser.current(), Some(&current));

    // In the order of the library, once each, and without one that it does not have.
    let of = |at: usize| browser.photo(at).unwrap().id;
    let (first, third) = (of(0), of(2));
    let found = vec![third, Uuid::nil(), first, third];
    browser.choose(Choice::Found(found), Filter::default());
    let shown = [browser.photo(0).unwrap().id, browser.photo(1).unwrap().id];
    assert_eq!((browser.len(), shown), (2, [first, third]));
    assert_eq!(browser.at(), 0, "the current one is not among them");

    browser.choose(Choice::Album(Uuid::nil()), Filter::default());
    assert!(browser.is_empty() && browser.current().is_none());
    assert!(!browser.step(Step::Next) && !browser.go_to(0));
    assert!(browser.ahead().is_empty());
}

#[test]
fn what_is_made_ready_is_where_the_user_is_heading() {
    let mut browser = Browser::new(shelves(100, 7));
    let album = Choice::Album(Uuid::from_u128(u128::MAX));
    browser.choose(album, Filter::default());
    let ahead = |browser: &Browser| -> Vec<u128> {
        browser.ahead().iter().map(|id| id.as_u128() - 1).collect()
    };
    assert_eq!(ahead(&browser), [1, 2, 3]);
    assert!(!browser.can(Step::Previous) && !browser.step(Step::Previous));
    browser.go_to(50);
    browser.step(Step::Next);
    assert_eq!((browser.at(), ahead(&browser)), (51, vec![52, 53, 54, 50]));
    browser.step(Step::Previous);
    assert_eq!((browser.at(), ahead(&browser)), (50, vec![49, 48, 47, 51]));
    browser.go_to(99);
    assert!(!browser.can(Step::Next) && !browser.step(Step::Next));
    assert_eq!((browser.at(), ahead(&browser)), (99, vec![98]));
}

#[test]
fn past_the_cells_of_the_screen_are_as_many_the_nearest_first() {
    let mut browser = Browser::new(shelves(100, 7));
    let album = Choice::Album(Uuid::from_u128(u128::MAX));
    browser.choose(album, Filter::default());
    let past = |shown, is_down| -> Vec<u128> {
        let photos = browser.past(shown, is_down).into_iter();
        photos.map(|id| id.as_u128() - 1).collect()
    };
    assert_eq!(past(10..=12, true), [13, 14, 15]);
    assert_eq!(past(10..=12, false), [9, 8, 7]);
    assert_eq!(past(97..=98, true), [99]);
    assert_eq!(past(1..=4, false), [0]);
}

#[test]
fn a_library_is_read_with_its_dates_albums_and_videos() {
    let scratch = TempDir::new().unwrap();
    let path = scratch.path().join("Photos");
    let opened = library::enter(&path, Ask::Create, PASSPHRASE).unwrap();
    let (answer, read) = std::sync::mpsc::channel();
    let clip = scratch.path().join("clip.mp4");
    fs::write(&clip, b"\0\0\0\x18ftypmp42").unwrap();
    let still = scratch.path().join("still.jpg");
    fs::write(&still, b"\xFF\xD8\xFF still").unwrap();
    opened
        .session
        .run(move |ws: &mut Workspace| {
            let album = ws.default_album_id();
            let ids = [&clip, &still].map(|file| ws.import_asset(album, file).unwrap());
            ws.set_caption(&ids[1], "Lisbon harbour").unwrap();
            let found = search(ws, "lisbon").unwrap();
            let undated = Shelves::read(ws);
            ws.set_capture_timestamp(&ids[0], "2020-05-06T07:08:09Z".parse().unwrap())
                .unwrap();
            let read = (undated, Shelves::read(ws));
            answer.send((ids, album, read, found)).unwrap();
        })
        .unwrap();
    let ([clip, still], album, (undated, shelves), found) = read.recv().unwrap();
    // Their files have a date, and that is not when they were taken.
    let months: Vec<_> = undated.months().iter().map(|month| month.first).collect();
    assert_eq!(months, [None]);
    assert_eq!((shelves.len(), shelves.albums()[0].id), (2, album));
    assert_eq!(shelves.count(&Choice::Album(album)), 2);
    let ids = vec![still];
    assert_eq!(found, Found { ids, more: false });
    let browser = Browser::new(shelves);
    for at in 0..2 {
        let photo = browser.photo(at).unwrap();
        assert_eq!(photo.is_video, photo.id == clip);
        let given = (photo.id == clip).then(|| date(2020, 5, 6));
        assert_eq!((photo.day, at), (given, usize::from(photo.id != clip)));
    }
}

/// The clock of an import is newer than any photo, so by their time these would come first.
#[test]
fn photos_without_a_date_are_at_the_end_of_every_list() {
    let photo = |number: u128, day| Photo {
        id: Uuid::from_u128(number),
        day,
        is_video: false,
        grade: Grade::default(),
        stack: None,
    };
    let day = |day| Some(date(2026, 3, day));
    let photos = vec![
        photo(1, None),
        photo(2, day(9)),
        photo(3, None),
        photo(4, day(2)),
    ];
    let ids: Vec<Uuid> = photos.iter().map(|photo| photo.id).collect();
    let album = (Uuid::nil(), "Trip".to_owned(), ids.clone());
    let mut browser = Browser::new(Shelves::new(photos, &ids, [album]));
    assert_eq!(numbers(&browser), [2, 4, 1, 3]);
    for choice in [Choice::Album(Uuid::nil()), Choice::Found(ids)] {
        browser.choose(choice, Filter::default());
        assert_eq!(numbers(&browser), [2, 4, 1, 3]);
    }
    let some: HashSet<Uuid> = [1, 4, 9].map(Uuid::from_u128).into();
    assert_eq!(browser.places_of(&some), [1, 2]);
}

// ── Stacks and filters ───────────────────────────────────────────────────────

/// Seven files of two months, newest first. 3, 4 and 5 are a stack with 4 for its cover, which is of
/// the older month. 2 is a video, 1 is picked with four stars, and 5 and 7 are rejected.
fn mixed() -> Shelves {
    let photo = |number: u128, month, flag, stars| Photo {
        id: Uuid::from_u128(number),
        day: Some(date(2026, month, 9)),
        is_video: number == 2,
        grade: Grade { flag, stars },
        stack: (3..=5).contains(&number).then_some(StackPlace {
            stack_id: Uuid::from_u128(77),
            role: if number == 4 {
                StackRole::Primary
            } else {
                StackRole::Member
            },
            member_index: None,
        }),
    };
    let photos = vec![
        photo(1, 5, CullFlag::Pick, 4),
        photo(2, 5, CullFlag::Neutral, 0),
        photo(3, 5, CullFlag::Neutral, 0),
        photo(4, 4, CullFlag::Neutral, 2),
        photo(5, 4, CullFlag::Reject, 0),
        photo(6, 4, CullFlag::Neutral, 0),
        photo(7, 4, CullFlag::Reject, 0),
    ];
    let ids: Vec<Uuid> = photos.iter().map(|photo| photo.id).collect();
    let album = (Uuid::nil(), "Trip".to_owned(), ids[..2].to_vec());
    Shelves::new(photos, &ids, [album])
}

/// The number of the photo at each place, a stack's being that of its cover.
fn numbers(browser: &Browser) -> Vec<u128> {
    let ids = (0..browser.len()).filter_map(|at| browser.photo(at));
    ids.map(|photo| photo.id.as_u128()).collect()
}

fn flagged(flag: CullFlag) -> Filter {
    Filter {
        flag: Some(flag),
        ..Filter::default()
    }
}

#[test]
fn a_stack_is_one_place_and_in_the_month_of_its_cover() {
    let shelves = mixed();
    assert_eq!(shelves.len(), 5);
    let counts: Vec<usize> = shelves.months().iter().map(|month| month.photos).collect();
    assert_eq!(counts, [2, 3]);
    let mut browser = Browser::new(shelves);
    assert_eq!(numbers(&browser), [1, 2, 4, 6, 7]);
    browser.choose(Choice::Month(Some(date(2026, 4, 1))), Filter::default());
    assert_eq!(numbers(&browser), [4, 6, 7]);
    let Some(StepFlag::Stack { members, .. }) = browser.pass().flag_at(0) else {
        panic!("the stack is first");
    };
    assert_eq!(members, 3, "the one of May too");
}

#[test]
fn a_search_that_finds_one_photo_of_a_stack_lists_the_stack() {
    let mut browser = Browser::new(mixed());
    let found = Choice::Found(vec![Uuid::from_u128(5)]);
    browser.choose(found, Filter::default());
    assert_eq!(numbers(&browser), [4]);
}

#[test]
fn a_filter_leaves_what_it_names_and_a_stack_whole() {
    let mut browser = Browser::new(mixed());
    let mut under = |choice: &Choice, filter: Filter| {
        browser.choose(choice.clone(), filter);
        numbers(&browser)
    };
    let all = Choice::Everything;
    assert_eq!(under(&all, flagged(CullFlag::Pick)), [1]);
    assert_eq!(under(&all, flagged(CullFlag::Neutral)), [2, 4, 6]);
    let stars = |stars| Filter {
        stars,
        ..Filter::default()
    };
    assert_eq!(under(&all, stars(1)), [1, 4]);
    assert_eq!(under(&all, stars(3)), [1]);
    let of = |kind| Filter {
        kind: Some(kind),
        ..Filter::default()
    };
    assert_eq!(under(&all, of(Kind::Photo)), [1, 4, 6, 7]);
    assert_eq!(under(&all, of(Kind::Video)), [2]);
    // With an album, and all at once.
    let trip = Choice::Album(Uuid::nil());
    assert_eq!(under(&trip, of(Kind::Photo)), [1]);
    let strict = Filter {
        flag: Some(CullFlag::Pick),
        stars: 4,
        kind: Some(Kind::Photo),
    };
    assert_eq!(under(&trip, strict), [1]);
    assert!(under(&trip, stars(5)).is_empty());
}

#[test]
fn the_rejects_are_listed_one_by_one_and_leave_every_list_when_swept() {
    let mut browser = Browser::new(mixed());
    browser.choose(Choice::Everything, Filter::REJECTS);
    assert_eq!(numbers(&browser), [5, 7]);
    // Taking one back is about that one, and the list keeps it until it is chosen again.
    let verdict = browser.give(&[0], CullFlag::Neutral.into()).unwrap();
    assert_eq!((verdict.targets.len(), verdict.stacks.len()), (1, 0));
    assert_eq!(numbers(&browser), [5, 7]);
    let swept = browser.pass().sweep_candidates();
    assert_eq!(swept, [Uuid::from_u128(7)]);
    browser.remove(&swept);
    assert_eq!(numbers(&browser), [5]);
    browser.choose(Choice::Everything, Filter::REJECTS);
    assert!(browser.is_empty());
    browser.choose(Choice::Everything, Filter::default());
    assert_eq!(numbers(&browser), [1, 2, 4, 6]);
    assert_eq!(browser.shelves().len(), 4);
    let state = GroupCullState::Mixed;
    let whole = StepFlag::Stack { state, members: 3 };
    assert_eq!(browser.pass().flag_at(2), Some(whole), "5 is back in it");
}

/// The list of every photo has one entry of a photo that is in two albums.
#[test]
fn an_undo_finds_the_entry_of_a_second_album_in_that_album() {
    let photos = photos(3, 1);
    let ids: Vec<Uuid> = photos.iter().map(|photo| photo.id).collect();
    let [first, second] = [8, 9].map(Uuid::from_u128);
    let albums = [(first, ids[..2].to_vec()), (second, ids[2..].to_vec())];
    let albums = albums.map(|(id, ids)| (id, "Trip".to_owned(), ids));
    let mut browser = Browser::new(Shelves::new(photos, &ids[..2], albums));

    browser.choose(Choice::Album(second), Filter::default());
    let _ = browser.give(&[0], CullFlag::Pick.into());
    browser.choose(Choice::Album(first), Filter::default());
    let undo = browser.undo().unwrap();
    assert_eq!(undo.at, ids[2]);
    assert_eq!(browser.choice(), &Choice::Album(second));
    assert_eq!(browser.current().unwrap().id, ids[2]);
    let shown = browser.pass().grade_of(ids[2]).unwrap();
    assert_eq!(shown.flag, CullFlag::Neutral);
}

#[test]
fn an_undo_finds_its_photo_in_the_list_of_all_when_this_one_has_it_not() {
    let mut browser = Browser::new(mixed());
    assert!(browser.go_to(3));
    let _ = browser.give(&[3], CullFlag::Pick.into());
    browser.choose(Choice::Album(Uuid::nil()), flagged(CullFlag::Pick));
    assert_eq!(numbers(&browser), [1]);
    let _ = browser.give(&[0], Give::Stars(1));
    // The newest is here, and the list stays.
    assert!(browser.undo().is_some());
    assert_eq!(browser.choice(), &Choice::Album(Uuid::nil()));
    assert!(browser.undo().is_some());
    assert_eq!(browser.choice(), &Choice::Everything);
    assert_eq!(browser.filter(), Filter::default());
    assert_eq!(browser.current().unwrap().id, Uuid::from_u128(6));
    assert_eq!(browser.undo(), None);
}

/// What an import adds is in its place, and the user stays where they are with what they decided.
#[test]
fn photos_that_were_imported_join_the_list_around_the_current_one() {
    let every = photos(6, 1);
    let shelves = |photos: &[Photo]| {
        let ids: Vec<Uuid> = photos.iter().map(|photo| photo.id).collect();
        Shelves::new(photos.to_vec(), &ids, [])
    };
    let mut browser = Browser::new(shelves(&every[2..5]));
    assert!(browser.go_to(1));
    let verdict = browser.give(&[0], Give::Flag(CullFlag::Pick));
    assert!(verdict.is_some());
    assert!(browser.go_to(1));
    browser.take_in(shelves(&every));
    assert_eq!((browser.len(), browser.at()), (6, 3));
    assert_eq!(browser.current().map(|photo| photo.id), Some(every[3].id));
    // Read before the flag was written, so the pass knows better.
    let flag = browser.pass().grade_of(every[2].id).map(|grade| grade.flag);
    assert_eq!(flag, Some(CullFlag::Pick));
    assert_eq!(browser.undo().map(|undo| undo.at), Some(every[2].id));
}

#[test]
fn what_is_sent_is_what_the_list_is_of() {
    let mut photos = photos(5, 1);
    let ids: Vec<Uuid> = photos.iter().map(|photo| photo.id).collect();
    // The second to the fourth are a burst, of which two are picks.
    let stack = Uuid::from_u128(1 << 100);
    for (at, photo) in photos[1..4].iter_mut().enumerate() {
        photo.stack = Some(StackPlace {
            stack_id: stack,
            role: if at == 0 {
                StackRole::Primary
            } else {
                StackRole::Member
            },
            member_index: None,
        });
    }
    for at in [1, 3, 4] {
        photos[at].grade.flag = CullFlag::Pick;
    }
    let mut browser = Browser::new(Shelves::new(photos, &ids, []));
    assert_eq!(browser.len(), 3, "the burst is closed");
    assert_eq!(browser.all_chosen(), ids);
    assert_eq!(browser.chosen(&[1]), ids[1..4]);
    assert!(browser.chosen(&[]).is_empty());

    let picks = Filter {
        flag: Some(CullFlag::Pick),
        ..Filter::default()
    };
    browser.choose(Choice::Everything, picks);
    assert_eq!(browser.all_chosen(), [ids[1], ids[3], ids[4]]);
    assert_eq!(browser.chosen(&[0]), [ids[1], ids[3]]);

    // Of the photos that were found, and not of their stack.
    browser.choose(Choice::Found(vec![ids[2]]), Filter::default());
    assert_eq!(browser.all_chosen(), [ids[2]]);
}
