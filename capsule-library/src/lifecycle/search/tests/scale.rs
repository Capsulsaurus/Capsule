//! The budgets of design/search and design/places on a synthetic library, printed as Markdown
//! rows. It asserts nothing about speed: a machine under load is no judge. Run it alone:
//!
//! ```sh
//! CAPSULE_SCALE_ASSETS=1000000 CAPSULE_SCALE_LABELS=20000 cargo test --release -p capsule-library -p capsule-cli --lib \
//!     -- --ignored --nocapture --test-threads 1 measures_the_search_and_place_budgets
//! ```

use std::time::{Duration, Instant};

use capsule_core::metadata::crdt::{AddId, Stamp};

use super::*;
use crate::db::location::LocationRow;

/// How often each query runs, over different words.
const SAMPLES: u64 = 200;
const SYLLABLES: [&str; 24] = [
    "ba", "cor", "del", "fin", "gar", "hol", "is", "jun", "kel", "lor", "mar", "nel", "or", "pal",
    "quin", "ros", "sel", "tor", "ul", "ven", "wes", "xan", "yor", "zel",
];

/// SplitMix64: a fixed sequence, so every run builds the same library.
struct Mix(u64);

impl Mix {
    fn below(&mut self, n: u64) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        (z ^ (z >> 31)) % n
    }

    /// Mostly small: each value is about as often taken as its rank is low.
    fn skewed(&mut self, n: u64) -> u64 {
        let unit = self.below(1 << 53) as f64 / (1u64 << 53) as f64;
        ((n as f64).powf(unit) as u64 - 1).min(n - 1)
    }
}

/// The `n`th word: distinct, and pronounceable enough to share prefixes as real names do.
fn word(n: u64) -> String {
    let mut n = n + 24 * 24;
    let mut word = String::new();
    while n > 0 {
        word.push_str(SYLLABLES[(n % 24) as usize]);
        n /= 24;
    }
    word
}

fn milliseconds(time: Duration) -> f64 {
    time.as_secs_f64() * 1000.0
}

fn report(what: &str, mut times: Vec<Duration>) {
    times.sort_unstable();
    let at = |q: usize| milliseconds(times[(times.len() - 1) * q / 100]);
    println!(
        "| {what} | {:.2} | {:.2} | {:.2} | {} |",
        at(50),
        at(95),
        at(100),
        times.len()
    );
}

fn time<T>(run: impl FnOnce() -> T) -> (Duration, T) {
    let started = Instant::now();
    let done = run();
    (started.elapsed(), done)
}

/// Bytes the catalog's tables and indexes named like `pattern` take.
fn bytes(root: &TempDir, pattern: &str) -> u64 {
    Connection::open(root.path().join("index/library.sqlite"))
        .unwrap()
        .query_row(
            "SELECT COALESCE(SUM(pgsize), 0) FROM dbstat WHERE name LIKE ?1",
            [pattern],
            |r| r.get::<_, i64>(0),
        )
        .unwrap() as u64
}

fn mib(bytes: u64) -> f64 {
    bytes as f64 / f64::from(1 << 20)
}

fn resident() -> f64 {
    let status = std::fs::read_to_string("/proc/self/status").unwrap_or_default();
    let line = status.lines().find_map(|l| l.strip_prefix("VmRSS:"));
    let kib = line.and_then(|l| l.split_whitespace().next()?.parse::<f64>().ok());
    kib.unwrap_or(0.0) / 1024.0
}

#[test]
#[ignore = "a measurement: minutes of work and gigabytes of memory"]
fn measures_the_search_and_place_budgets() {
    let size =
        |name: &str, default: u64| std::env::var(name).map_or(default, |n| n.parse().unwrap());
    let assets = size("CAPSULE_SCALE_ASSETS", 10_000);
    let vocabulary = size("CAPSULE_SCALE_LABELS", 20_000);
    let lib = TempDir::new().unwrap();
    let (mut ws, album, ids) = workspace(&lib, 1);
    let mut base = ws.assets[&ids[0]].clone();
    // What search never reads is left out, so that a large library fits in memory.
    base.metadata_blob = crate::lifecycle::SealedMetadata::default();
    base.chain = capsule_core::crypto::provenance::ProvenanceChain::new();
    ws.assets.clear();
    ws.reconcile_search();

    let mut mix = Mix(1465);
    let device = Uuid::from_u128(7);
    let before = resident();
    let mut places = Vec::new();
    for n in 0..assets {
        let mut asset = base.clone();
        asset.asset_id = Uuid::from_u64_pair(0x0190_0000_0000_7000 + (n << 16), (2 << 62) | n);
        asset.album_id = album;
        for counter in 0..3 {
            let tag = word(mix.skewed(vocabulary));
            asset.sidecar.tags_user.add(tag, AddId { device, counter });
        }
        let ts = jiff::Timestamp::from_second(1_100_000_000 + (n * 600) as i64).unwrap();
        let stamp = |depth| Stamp {
            depth,
            by: device,
            ts: ts.to_string(),
        };
        asset
            .sidecar
            .capture_timestamp_user
            .set(ts.to_string(), stamp(9));
        if n % 10 == 0 {
            let caption: Vec<_> = (0..5).map(|_| word(mix.below(vocabulary * 5))).collect();
            asset.sidecar.caption.set(caption.join(" "), stamp(9));
        }
        // A photo library is a few hundred neighbourhoods, some far more photographed.
        let mut town = Mix(mix.skewed(500));
        let lat = town.below(110) as f64 - 50.0 + mix.below(100_000) as f64 / 1e6;
        let lon = town.below(340) as f64 - 170.0 + mix.below(100_000) as f64 / 1e6;
        places.push((asset.asset_id, lat, lon));
        ws.assets.insert(asset.asset_id, asset);
    }
    println!(
        "\n{assets} assets, {vocabulary} labels; {:.0} MiB resident for their sidecars",
        resident() - before
    );

    let ids: Vec<Uuid> = places.iter().map(|(id, ..)| *id).collect();
    let (filled, ()) = time(|| ws.reindex_search(|_| true).unwrap());
    println!("index filled in {:.1} s", filled.as_secs_f64());
    let (again, ()) = time(|| ws.reindex_search(|_| true).unwrap());
    println!("index found in step in {:.1} s", again.as_secs_f64());
    let (map, _) = time(|| ws.suggest("x", &[], SearchScope::Library, 10).unwrap());
    let map_bytes = std::fs::metadata(map_path(&ws.root)).map_or(0, |m| m.len());
    println!(
        "suggestion map built in {:.0} ms, {:.2} MiB",
        milliseconds(map),
        mib(map_bytes)
    );
    println!("search tables {:.1} MiB", mib(bytes(&lib, "%search_%")));

    println!("\n| Measure | p50 ms | p95 ms | max ms | samples |\n| --- | --- | --- | --- | --- |");
    let labels: Vec<String> = (0..SAMPLES).map(|_| word(mix.below(vocabulary))).collect();
    let start = |n: usize| move |w: &String| w.chars().take(n).collect::<String>();
    // The second letter dropped.
    let typo = |w: &String| {
        w.chars()
            .enumerate()
            .filter(|(i, _)| *i != 1)
            .map(|(_, c)| c)
            .collect()
    };
    let suggest = |what: &str, texts: Vec<String>| {
        let mut partial = 0;
        let times = texts
            .iter()
            .map(|text| {
                let (took, found) = time(|| ws.suggest(text, &[], SearchScope::Library, 10));
                partial += usize::from(!found.unwrap().complete);
                took
            })
            .collect();
        report(&format!("suggest, {what} ({partial} incomplete)"), times);
    };
    suggest("1 character", labels.iter().map(start(1)).collect());
    suggest("3 characters", labels.iter().map(start(3)).collect());
    suggest("5 characters", labels.iter().map(start(5)).collect());
    suggest(
        "a whole word with a letter missing",
        labels.iter().map(typo).collect(),
    );

    let search = |what: &str, texts: Vec<String>| {
        let mut hits = 0;
        let languages = english();
        let run = |text: &String| {
            let places = Places {
                finder: &(),
                languages: &languages,
            };
            ws.search(text, SearchScope::Library, places).unwrap()
        };
        let times = texts
            .iter()
            .map(|text| {
                let (took, found) = time(|| run(text));
                hits += found.hits.len();
                took
            })
            .collect();
        report(
            &format!("search, {what} (mean {} hits)", hits / texts.len()),
            times,
        );
    };
    let quoted = |w: &String| format!("\"{w}\"");
    search("a label", labels.iter().map(quoted).collect());
    search("a misspelled label", labels.iter().map(typo).collect());
    search(
        "two labels",
        labels.windows(2).map(|w| w.join(" ")).collect(),
    );
    let common = (0..SAMPLES / 10).map(|n| word(n % 5)).collect();
    search("one of the five commonest labels", common);
    let months = (0..SAMPLES).map(|n| format!("on:{}-{:02}", 2005 + n % 10, 1 + n % 12));
    search("a month", months.collect());
    search(
        "two characters",
        labels.iter().map(start(2)).take(40).collect(),
    );

    let row = |lat, lon| LocationRow {
        location: Wgs84Location::normalize(lat, lon, GpsDatum::Wgs84).unwrap(),
        capture_utc: 0,
    };
    let db = &ws.library.db;
    let (placed, ()) = time(|| {
        db.with_transaction(|| {
            places
                .iter()
                .try_for_each(|(id, lat, lon)| db.replace_location(id, Some(&row(*lat, *lon))))
        })
        .unwrap();
    });
    let edits = (0..SAMPLES)
        .map(|_| {
            let (id, lat, lon) = places[mix.below(assets) as usize];
            time(|| {
                db.replace_location(&id, Some(&row(lat + 0.01, lon)))
                    .unwrap();
            })
            .0
        })
        .collect();
    report("one location edit, in its own transaction", edits);
    println!("\nlocations written in {:.1} s", placed.as_secs_f64());
    println!(
        "location index {:.1} MiB",
        mib(bytes(&lib, "%asset_locations%"))
    );

    let geocoder = OfflineGeocoder::bundled().unwrap();
    let (named, progress) = time(|| {
        ws.name_places(&geocoder, &english(), |_| ControlFlow::Continue(()))
            .unwrap()
    });
    println!(
        "{} cells named in {:.1} s",
        progress.resolved,
        named.as_secs_f64()
    );
    println!("place names {:.1} MiB", mib(bytes(&lib, "%place_name%")));
    println!("resident at the end {:.0} MiB", resident());
    assert_eq!(db.searchable_assets().unwrap().len(), ids.len());
}
