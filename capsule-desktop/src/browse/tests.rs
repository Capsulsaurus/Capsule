//! The lists of a library, also of one with 300,000 photos, and the way through them.

use std::fs;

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
        })
        .collect()
}

/// A library of `count` photos, a tenth of them hidden from the timeline, in albums of 1,000.
fn shelves(count: usize, a_day: usize) -> Arc<Shelves> {
    let photos = photos(count, a_day);
    let ids: Vec<Uuid> = photos.iter().map(|photo| photo.id).collect();
    let timeline: Vec<Uuid> = ids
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
    Arc::new(Shelves::new(photos, &timeline, albums))
}

#[test]
fn a_library_of_300_000_photos_is_gone_through_without_a_scan() {
    let shelves = shelves(300_000, 70);
    assert_eq!((shelves.len(), shelves.albums().len()), (270_000, 300));
    let in_months: usize = shelves.months().iter().map(|month| month.photos).sum();
    assert_eq!(in_months, 270_000);

    let mut browser = Browser::new(Arc::clone(&shelves));
    assert_eq!((browser.len(), browser.at()), (270_000, 0));
    // A scan of the list for each step would be 73,000,000,000 looks, which no test run waits for.
    while browser.step(Step::Next) {
        assert!(browser.current().is_some() && browser.ahead().len() <= AHEAD + 1);
    }
    assert_eq!(browser.at(), 269_999);

    // Each list has the photos it counts, and every photo of the timeline is in one month.
    let mut seen = 0;
    for month in shelves.months() {
        browser.choose(&Choice::Month(month.first));
        assert_eq!(browser.len(), month.photos);
        let last = browser.photo(browser.len() - 1).unwrap();
        assert_eq!(last.day.map(Date::first_of_month), month.first);
        seen += browser.len();
    }
    assert_eq!(seen, shelves.len());
    let album = &shelves.albums()[299];
    browser.choose(&Choice::Album(album.id));
    assert_eq!((browser.len(), album.len()), (1000, 1000));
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
    browser.choose(&Choice::Month(None));
    assert_eq!(browser.len(), 9);
    assert!((0..9).all(|at| browser.photo(at).unwrap().day.is_none()));
}

#[test]
fn the_current_photo_stays_when_the_new_list_has_it() {
    let mut browser = Browser::new(shelves(700, 7));
    assert!(browser.go_to(20));
    let current = browser.current().copied().unwrap();
    browser.choose(&Choice::Month(current.day.map(Date::first_of_month)));
    assert_eq!(browser.current(), Some(&current));

    // In the order of the library, once each, and without one that it does not have.
    let of = |at: usize| browser.photo(at).unwrap().id;
    let (first, third) = (of(0), of(2));
    let found = vec![third, Uuid::nil(), first, third];
    browser.choose(&Choice::Found(found));
    let shown = [browser.photo(0).unwrap().id, browser.photo(1).unwrap().id];
    assert_eq!((browser.len(), shown), (2, [first, third]));
    assert_eq!(browser.at(), 0, "the current one is not among them");

    browser.choose(&Choice::Album(Uuid::nil()));
    assert!(browser.is_empty() && browser.current().is_none());
    assert!(!browser.step(Step::Next) && !browser.go_to(0));
    assert!(browser.ahead().is_empty());
}

#[test]
fn what_is_made_ready_is_where_the_user_is_heading() {
    let mut browser = Browser::new(shelves(100, 7));
    browser.choose(&Choice::Album(Uuid::from_u128(u128::MAX)));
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
            answer.send((ids, album, Shelves::read(ws), found)).unwrap();
        })
        .unwrap();
    let ([clip, still], album, shelves, found) = read.recv().unwrap();
    assert_eq!((shelves.len(), shelves.albums()[0].id), (2, album));
    assert_eq!(shelves.albums()[0].len(), 2);
    let ids = vec![still];
    assert_eq!(found, Found { ids, more: false });
    let browser = Browser::new(Arc::new(shelves));
    for at in 0..2 {
        let photo = browser.photo(at).unwrap();
        assert_eq!(photo.is_video, photo.id == clip);
        assert!(photo.day.is_some());
    }
}
