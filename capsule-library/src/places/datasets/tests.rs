use sha2::{Digest as _, Sha256};
use tempfile::TempDir;

use super::*;
use crate::places::{PlaceResolver as _, Tier};

/// The bundled pack stands in for every file: a real one, which the geocoder opens.
const FILE: &[u8] = placewise_world_admin::PACK;

fn selection(regions: &[&str], languages: &[&str]) -> Selection {
    Selection {
        regions: regions.iter().map(ToString::to_string).collect(),
        languages: Languages::new(languages).unwrap(),
    }
}

fn store() -> (TempDir, DatasetStore) {
    let dir = TempDir::new().unwrap();
    let store = DatasetStore::new(dir.path());
    (dir, store)
}

fn names(datasets: &[Dataset]) -> Vec<&str> {
    datasets.iter().map(|d| d.name.as_str()).collect()
}

/// What a user is offered, over the release this build pins (N7, N9).
#[test]
fn the_pinned_release_offers_only_what_a_name_is_made_from() {
    let catalogue = Catalogue::pinned();
    assert!(
        catalogue
            .mirrors()
            .iter()
            .all(|m| m.starts_with("https://"))
    );
    for (name, entry) in &catalogue.index.packs {
        assert!(!name.ends_with("-sa"), "{name}");
        assert_eq!(entry.sha256.len(), 64, "{name}");
        let kind = catalogue.document["packs"][name]["kind"].as_str().unwrap();
        assert!(kind == "names" || KINDS.contains(&kind), "{name}: {kind}");
    }
    for (id, source) in &catalogue.index.sources {
        let licence = &source.licence;
        assert!(
            !licence.contains("-SA") && !licence.contains("ODbL"),
            "{id}"
        );
        assert!(!source.credit.is_empty(), "{id}");
    }
}

#[test]
fn a_selection_is_the_world_and_the_countries_and_languages_picked() {
    let (_dir, store) = store();
    let plan = |regions: &[&str], languages: &[&str]| {
        Catalogue::pinned()
            .plan(&selection(regions, languages), &store)
            .unwrap()
    };
    let world = plan(&[], &["en"]);
    assert_eq!(
        names(&world.missing),
        ["world", "world-towns", "world-water"]
    );
    let canada = plan(&["ca"], &["en"]);
    assert!(names(&canada.missing).contains(&"can"), "{canada:?}");
    assert!(canada.download_bytes() > world.download_bytes());
    let chinese = plan(&[], &["zh-Hans"]);
    assert!(
        names(&chinese.missing).contains(&"world-names-zh-hans"),
        "{chinese:?}"
    );
    let bad = Catalogue::pinned().plan(&selection(&["Canada"], &["en"]), &store);
    assert_eq!(bad, Err(PlaceError::Region("Canada".into())));
}

#[test]
fn an_index_that_names_another_file_is_refused() {
    let index = |file: &str, mirrors: Value| {
        serde_json::json!({
            "schema": 3, "version": "2027.01", "mirrors": mirrors, "sources": {},
            "packs": {"world": {"url": file, "sha256": "00", "size_bytes": 1, "kind": "base"}},
        })
        .to_string()
    };
    let mirrors = || serde_json::json!(["https://example.org/"]);
    assert!(Catalogue::parse(&index("world-2027.01.pw", mirrors())).is_ok());
    for file in [
        "../world-2027.01.pw",
        "world-2026.12.pw",
        "https://example.com/x.pw",
    ] {
        assert!(Catalogue::parse(&index(file, mirrors())).is_err(), "{file}");
    }
    assert!(Catalogue::parse(&index("world-2027.01.pw", serde_json::json!([]))).is_err());
}

/// A damaged or short file is fetched again, not used as if it were whole.
#[test]
fn only_a_whole_file_is_held() {
    let (_dir, store) = store();
    let dataset = Dataset {
        name: "world".into(),
        file: "world-2027.01.pw".into(),
        sha256: hex::encode(Sha256::digest(FILE)),
        size_bytes: FILE.len() as u64,
    };
    assert!(!store.holds(&dataset).unwrap());
    let mut bytes = FILE.to_vec();
    fs::write(store.path(&dataset), &bytes).unwrap();
    assert!(store.holds(&dataset).unwrap());
    bytes[FILE.len() / 2] ^= 1;
    fs::write(store.path(&dataset), &bytes).unwrap();
    assert!(!store.holds(&dataset).unwrap());
    fs::write(store.path(&dataset), &FILE[1..]).unwrap();
    assert!(!store.holds(&dataset).unwrap());
}

/// An app update pins a new release; the old files serve until the new world one is here.
#[test]
fn the_newest_release_with_a_world_dataset_is_in_use() {
    let (dir, store) = store();
    let put = |file: &str| fs::write(dir.path().join(file), FILE).unwrap();
    let in_use = || -> Vec<String> {
        let files = store.in_use().unwrap();
        let name = |p: &PathBuf| p.file_name().unwrap().to_str().unwrap().to_owned();
        files.iter().map(name).collect()
    };
    assert!(in_use().is_empty());
    assert_eq!(store.geocoder().unwrap().dataset().tier, Tier::Bundled);

    put("world-2026.12.pw");
    put("can-2026.12.pw");
    put("can-2027.1.pw");
    put("world-2027.1.pw.partial");
    assert_eq!(in_use(), ["can-2026.12.pw", "world-2026.12.pw"]);
    store.remove_superseded().unwrap();
    assert!(!dir.path().join("can-2027.1.pw").exists());

    put("world-2027.2.pw");
    put("world-2027.10.pw");
    assert_eq!(in_use(), ["world-2027.10.pw"]);
    store.remove_superseded().unwrap();
    assert!(!dir.path().join("world-2026.12.pw").exists());
    assert!(dir.path().join("world-2027.1.pw.partial").exists());
}

/// N9: the credits are those of the datasets here, and the bundled one is always here.
#[test]
fn credits_are_of_what_is_installed() {
    let (dir, store) = store();
    let credits = store.credits(Catalogue::pinned()).unwrap();
    assert!(!credits.is_empty());
    for credit in &credits {
        assert_eq!(credit.datasets, ["world-admin"], "{}", credit.title);
        assert!(!credit.licence.is_empty(), "{}", credit.title);
    }
    fs::write(dir.path().join("world-2026.12.pw"), FILE).unwrap();
    let more = store.credits(Catalogue::pinned()).unwrap();
    assert_eq!(more.len(), credits.len());
    assert!(more.iter().all(|c| c.datasets.len() == 2));
}
