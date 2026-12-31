//! The fixed set of TUI screens the CLI reference shows as screenshots.
//!
//! [`capture`] drives the real keymap, reducer, ports contract and view through [`Driver`],
//! pressing the keys a person would, over [`ScriptedPorts`]: a port that answers every effect
//! with fixed data and never touches a session file, a library on disk, a clock or the network.
//! The same build therefore always draws the same frames, so a screenshot changes only when the
//! TUI does.
//!
//! What it hands back is the drawn [`Buffer`] per screen; [`to_json`] turns those into the
//! document `gen_tui_screens` prints and `cargo xtask screenshot-tui` renders to SVG. Rendering
//! stays out of this crate: the CLI only says what its cells are.
//!
//! Screens it does not capture, and why: the account screen's sign-in flows and the restore and
//! push screens need a server's answers to show anything past an empty form, and the
//! time-and-place screen is reached the same way as the label editor, which stands for both.

use std::path::PathBuf;

use capsule_core::domain::GpsDatum;
use capsule_core::sidecar::{GpsSource, RegionShape, StackRole};
use capsule_sdk::events::TransferEvent;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::buffer::Buffer;
use serde_json::{Value, json};
use uuid::Uuid;

use super::driver::Driver;
use super::form::Secret;
use super::import::ImportRequest;
use super::label_editor::{EditRequest, Edited};
use super::library::{
    AlbumEntry, AssetEntry, Catalogue, HistoryEntry, NO_IMAGE_PROTOCOL, OpenRequest, Outline,
    Place, PreviewImage, PreviewRequest, RegionEntry, StackEntry,
};
use super::ports::Ports;
use super::share::{CreateLinkRequest, IssuedLink};
use super::state::{Action, SessionSummary};
use super::sync::SyncRequest;
use super::transfer::Stamped;
use crate::import_report::{FileImportOutcome, FileImportStatus, ImportReport};
use crate::remote::SyncSummary;
use crate::syncapply::LibrarySync;

/// The screenshot terminal's width, in cells.
pub const WIDTH: u16 = 100;
/// The screenshot terminal's height, in cells.
pub const HEIGHT: u16 = 30;

/// One captured screen.
#[derive(Debug, Clone)]
pub struct Shot {
    /// A stable file-name stem: lower case, hyphenated.
    pub name: &'static str,
    /// One sentence saying what the screen shows, for a figure caption.
    pub caption: &'static str,
    /// What the image shows, for a reader who cannot see it.
    pub alt: &'static str,
    /// The frame as drawn.
    pub buffer: Buffer,
}

/// Drive the TUI to each screen and keep its frame, in reading order.
pub async fn capture() -> Vec<Shot> {
    vec![
        home().await,
        help().await,
        library().await,
        labels().await,
        import().await,
        sync().await,
        transfers().await,
        share().await,
    ]
}

/// `shots` as the document `gen_tui_screens` prints: per screen its name, caption, alt text,
/// size and every cell, row-major, with the cell's symbol, its foreground and background as
/// ratatui spells them (`Reset`, `Cyan`, `#RRGGBB`, an index) and its modifiers' names.
#[must_use]
pub fn to_json(shots: &[Shot]) -> Value {
    let screens: Vec<Value> = shots
        .iter()
        .map(|shot| {
            let cells: Vec<Value> = shot
                .buffer
                .content
                .iter()
                .map(|cell| {
                    let modifiers: Vec<&str> =
                        cell.modifier.iter_names().map(|(name, _)| name).collect();
                    json!({
                        "symbol": cell.symbol(),
                        "fg": cell.fg.to_string(),
                        "bg": cell.bg.to_string(),
                        "modifiers": modifiers,
                    })
                })
                .collect();
            json!({
                "name": shot.name,
                "caption": shot.caption,
                "alt": shot.alt,
                "width": shot.buffer.area.width,
                "height": shot.buffer.area.height,
                "cells": cells,
            })
        })
        .collect();
    json!({ "screens": screens })
}

// ── The screens ───────────────────────────────────────────────────────────

const LIBRARY_PATH: &str = "/home/ada/Pictures/Capsule";
const PASSPHRASE: &str = "correct horse battery staple";

async fn home() -> Shot {
    let d = started(false).await;
    shot(
        &d,
        "home",
        "The home screen, signed out: every other screen is one key away.",
        "The Capsule TUI home screen listing the screens it leads to, with the session signed out.",
    )
}

async fn help() -> Shot {
    let mut d = started(true).await;
    d.press(key(KeyCode::Char('?')));
    shot(
        &d,
        "help",
        "The key bindings, drawn from the same table the keys are read with.",
        "The TUI help screen listing every key binding and the screen it applies to.",
    )
}

async fn library() -> Shot {
    let d = browsing().await;
    shot(
        &d,
        "library",
        "The library browser on its timeline, with the selected asset's metadata and provenance history.",
        "The library browser: a timeline of photos on the left, the selected photo's metadata and signed history on the right.",
    )
}

async fn labels() -> Shot {
    let mut d = browsing().await;
    d.press(key(KeyCode::Char('e')));
    d.settle().await;
    shot(
        &d,
        "labels",
        "The label editor: the asset's labels and labelled regions, drawn over its preview in half blocks.",
        "The label editor listing an asset's labels and regions beside a half-block preview with the regions outlined.",
    )
}

async fn import() -> Shot {
    let mut d = started(true).await;
    d.press(key(KeyCode::Char('i')));
    for source in ["/media/sd-card/DCIM", "/home/ada/Downloads/phone-export"] {
        d.press(key(KeyCode::Char('a')));
        d.type_keys(source);
        d.press(key(KeyCode::Enter));
    }
    d.press(key(KeyCode::Char('e')));
    d.type_keys(LIBRARY_PATH);
    d.press(key(KeyCode::Tab));
    d.type_keys(PASSPHRASE);
    d.press(key(KeyCode::Enter));
    d.settle().await;
    shot(
        &d,
        "import",
        "An import run over two sources: what was imported, what the library already held, and what failed.",
        "The import screen after a run over two sources, with its counts and the one file that failed.",
    )
}

async fn sync() -> Shot {
    let mut d = started(true).await;
    d.press(key(KeyCode::Char('s')));
    d.press(key(KeyCode::Char('s')));
    d.type_keys(LIBRARY_PATH);
    d.press(key(KeyCode::Tab));
    d.type_keys(PASSPHRASE);
    d.press(key(KeyCode::Enter));
    d.settle().await;
    shot(
        &d,
        "sync",
        "A sync that brought another device's photos into the library.",
        "The sync screen after a run, saying how many changes it read across how many albums and how many photos came into the library.",
    )
}

async fn transfers() -> Shot {
    let mut d = started(true).await;
    d.press(key(KeyCode::Char('t')));
    for stamped in transfer_stream() {
        d.dispatch(Action::Transfer(stamped));
    }
    shot(
        &d,
        "transfers",
        "Uploads and a fetch in real time: each blob's chunks, a refused chunk resent, and custody receipts.",
        "The transfer screen showing per-blob chunk grids, throughput, a checksum-refused chunk and a verified upload.",
    )
}

async fn share() -> Shot {
    let mut d = started(true).await;
    d.press(key(KeyCode::Char('l')));
    d.press(key(KeyCode::Char('c')));
    d.type_keys(LIBRARY_PATH);
    d.press(key(KeyCode::Tab));
    d.type_keys(PASSPHRASE);
    d.press(key(KeyCode::Tab));
    d.type_keys(&ALBUM_TRIPS.to_string());
    d.press(key(KeyCode::Tab));
    d.press(key(KeyCode::Tab));
    d.type_keys("2027-01-31T23:59:59Z");
    d.press(key(KeyCode::Tab));
    d.type_keys("lisbon");
    d.press(key(KeyCode::Enter));
    d.settle().await;
    shot(
        &d,
        "share",
        "A passphrase-protected share link issued over an album, with the id that revokes it.",
        "The share-links screen showing a newly issued link's URL, expiry and revocation id.",
    )
}

/// A driver over [`ScriptedPorts`] with the session loaded.
async fn started(signed_in: bool) -> Driver<ScriptedPorts> {
    let mut d = Driver::new(ScriptedPorts { signed_in }, WIDTH, HEIGHT);
    d.settle().await;
    d
}

/// A driver on the library browser with the synthetic library open.
async fn browsing() -> Driver<ScriptedPorts> {
    let mut d = started(true).await;
    d.press(key(KeyCode::Char('b')));
    d.press(key(KeyCode::Char('o')));
    d.type_keys(LIBRARY_PATH);
    d.press(key(KeyCode::Tab));
    d.type_keys(PASSPHRASE);
    d.press(key(KeyCode::Enter));
    d.settle().await;
    d
}

fn shot(
    d: &Driver<ScriptedPorts>,
    name: &'static str,
    caption: &'static str,
    alt: &'static str,
) -> Shot {
    tracing::debug!(target: "capsule_cli::tui", name, "screen captured");
    Shot {
        name,
        caption,
        alt,
        buffer: d.buffer().clone(),
    }
}

const fn key(code: KeyCode) -> KeyEvent {
    KeyEvent::new(code, KeyModifiers::NONE)
}

// ── The scripted port ─────────────────────────────────────────────────────

/// A port answering every effect the screens above ask for with fixed data.
#[derive(Debug, Clone, Copy)]
pub struct ScriptedPorts {
    signed_in: bool,
}

impl Ports for ScriptedPorts {
    async fn session_summary(&self) -> Result<SessionSummary, String> {
        Ok(if self.signed_in {
            SessionSummary::SignedIn {
                access_token_fresh: true,
            }
        } else {
            SessionSummary::SignedOut
        })
    }

    async fn sync(&self, request: SyncRequest) -> Result<SyncSummary, String> {
        Ok(SyncSummary {
            applied: 128,
            albums: 3,
            pages: 2,
            dry_run: false,
            resynced: request.from_start,
            held: Vec::new(),
            unverified: Vec::new(),
            recovery: None,
            library: Some(Box::new(LibrarySync {
                applied: 124,
                originals: 118,
                ..LibrarySync::default()
            })),
        })
    }

    async fn create_link(&self, request: CreateLinkRequest) -> Result<IssuedLink, String> {
        Ok(IssuedLink {
            opaque_id: "7c1e0f5a9b3d4e2f8a6c0b1d2e3f4a5b".to_owned(),
            url: Secret::new(
                "https://photos.example.org/s/7c1e0f5a9b3d4e2f8a6c0b1d2e3f4a5b#k=Qm9va3MgYW5kIHBob3Rvcw",
            ),
            covered: 4,
            hidden_left_out: 0,
            passphrase_protected: request.link_passphrase.is_some(),
            expires_at: request.expires_at,
        })
    }

    async fn import(&self, _request: ImportRequest) -> Result<ImportReport, String> {
        Ok(import_report())
    }

    async fn open_library(&self, _request: OpenRequest) -> Result<Catalogue, String> {
        Ok(catalogue())
    }

    async fn preview(&self, _request: PreviewRequest) -> Result<PreviewImage, String> {
        Err(NO_IMAGE_PROTOCOL.to_owned())
    }

    async fn apply_edit(&self, request: EditRequest) -> Result<Edited, String> {
        Ok(Edited {
            library: request.library,
            summary: "edited".to_owned(),
            catalogue: catalogue(),
        })
    }

    async fn region_preview(&self, _request: PreviewRequest) -> Result<PreviewImage, String> {
        Ok(gradient(96, 64))
    }
}

/// A `width`×`height` evening sky over a sea: a fixed picture with enough shape to see the
/// regions against.
fn gradient(width: u32, height: u32) -> PreviewImage {
    let mut rgba = Vec::with_capacity((width * height * 4) as usize);
    for y in 0..height {
        for x in 0..width {
            let sea = y * 5 > height * 3;
            let down = y * 255 / height.max(1);
            let across = x * 255 / width.max(1);
            let rgb = if sea {
                [20 + across / 8, 60 + down / 6, 110 + down / 4]
            } else {
                [240 - down / 3, 150 + across / 6 - down / 4, 90 + down / 2]
            };
            rgba.extend(
                [rgb[0], rgb[1], rgb[2], 255]
                    .map(|c: u32| u8::try_from(c.min(255)).unwrap_or(u8::MAX)),
            );
        }
    }
    PreviewImage {
        width,
        height,
        rgba: rgba.into(),
    }
}

// ── The synthetic library ─────────────────────────────────────────────────

const ALBUM_IMPORTS: Uuid = Uuid::from_u128(0x0193_5b2e_4c00_7a10_8000_0000_0000_00a1);
const ALBUM_TRIPS: Uuid = Uuid::from_u128(0x0193_5b2e_4c00_7a10_8000_0000_0000_00a2);
const STACK: Uuid = Uuid::from_u128(0x0193_5b2e_4c00_7a10_8000_0000_0000_00c1);
const DEVICE: Uuid = Uuid::from_u128(0x0193_5b2e_4c00_7a10_8000_0000_0000_00d1);
const REGION_ADA: Uuid = Uuid::from_u128(0x0193_5b2e_4c00_7a10_8000_0000_0000_0e01);
const REGION_BOAT: Uuid = Uuid::from_u128(0x0193_5b2e_4c00_7a10_8000_0000_0000_0e02);

const fn asset_id(n: u128) -> Uuid {
    Uuid::from_u128(0x0193_5b2e_4c00_7a10_8000_0000_0000_0100 + n)
}

/// One asset as the browser's snapshot holds it, with the detail rows `capsule show` prints.
fn asset(n: u128, captured: &str, album_id: Uuid, ext: &str, labels: &[&str]) -> AssetEntry {
    let id = asset_id(n);
    let labels: Vec<String> = labels.iter().map(|&l| l.to_owned()).collect();
    let tags = if labels.is_empty() {
        crate::info::NOT_SET.to_owned()
    } else {
        labels.join(", ")
    };
    AssetEntry {
        asset_id: id,
        album_id,
        captured: captured.parse().ok(),
        ext: ext.to_owned(),
        original: Some(PathBuf::from(format!("{LIBRARY_PATH}/media/{id}.{ext}"))),
        hidden: false,
        in_trash: false,
        stack: None,
        rows: vec![
            ("Caption:", crate::info::NOT_SET.to_owned()),
            ("Captured:", captured.to_owned()),
            ("Content type:", content_type(ext).to_owned()),
            ("Dimensions:", "4032×3024".to_owned()),
            ("Album:", album_id.to_string()),
            ("User tags:", tags),
            ("Imported:", "2024-09-02T19:04:11Z".to_owned()),
            ("Provenance:", "2 signed record(s)".to_owned()),
        ],
        history: vec![
            HistoryEntry {
                timestamp: "2024-09-02T19:04:11Z".to_owned(),
                action: "create",
                device: DEVICE,
                client_version: "capsule-cli/0.1.0".to_owned(),
                retention_until: None,
            },
            HistoryEntry {
                timestamp: "2024-09-03T08:15:42Z".to_owned(),
                action: "metadata-update",
                device: DEVICE,
                client_version: "capsule-cli/0.1.0".to_owned(),
                retention_until: None,
            },
        ],
        labels,
        regions: Vec::new(),
        capture_text: captured.to_owned(),
        capture_imported: None,
        location: None,
        location_imported: None,
        location_edited: false,
    }
}

fn content_type(ext: &str) -> &'static str {
    match ext {
        "heic" => "image/heic",
        "dng" => "image/x-adobe-dng",
        _ => "image/jpeg",
    }
}

/// Eight assets over two albums, newest first as the snapshot orders them: a RAW+JPEG stack,
/// one asset with labelled regions and a location.
fn catalogue() -> Catalogue {
    let mut harbour = asset(
        1,
        "2024-08-17T19:42:05Z",
        ALBUM_TRIPS,
        "jpg",
        &["lisbon", "harbour", "sunset"],
    );
    harbour.location = Some(Place {
        lat: 38.692_668,
        lon: -9.215_976,
        datum: GpsDatum::Wgs84,
        source: GpsSource::Exif,
    });
    harbour.regions = vec![
        RegionEntry {
            region_id: REGION_ADA,
            outline: Outline(RegionShape::Rect {
                x: 0.12,
                y: 0.30,
                w: 0.22,
                h: 0.45,
            }),
            labels: vec!["Ada".to_owned()],
        },
        RegionEntry {
            region_id: REGION_BOAT,
            outline: Outline(RegionShape::Circle {
                cx: 0.70,
                cy: 0.68,
                r: 0.14,
            }),
            labels: vec!["boat".to_owned()],
        },
    ];
    let mut raw = asset(2, "2024-08-17T19:40:51Z", ALBUM_TRIPS, "dng", &["lisbon"]);
    raw.stack = Some((STACK, StackRole::Primary));
    let mut jpeg = asset(3, "2024-08-17T19:40:51Z", ALBUM_TRIPS, "jpg", &["lisbon"]);
    jpeg.stack = Some((STACK, StackRole::Member));
    let assets = vec![
        harbour,
        raw,
        jpeg,
        asset(4, "2024-08-16T11:02:33Z", ALBUM_TRIPS, "heic", &["tram"]),
        asset(
            5,
            "2024-07-04T21:15:00Z",
            ALBUM_IMPORTS,
            "jpg",
            &["fireworks"],
        ),
        asset(
            6,
            "2024-05-12T09:30:18Z",
            ALBUM_IMPORTS,
            "heic",
            &["garden"],
        ),
        asset(7, "2024-03-30T16:48:02Z", ALBUM_IMPORTS, "jpg", &[]),
        asset(8, "2023-12-24T18:30:00Z", ALBUM_IMPORTS, "jpg", &["family"]),
    ];
    let albums = vec![
        AlbumEntry {
            album_id: ALBUM_TRIPS,
            name: "Lisbon 2024".to_owned(),
            labels: Ok(vec!["travel".to_owned()]),
        },
        AlbumEntry {
            album_id: ALBUM_IMPORTS,
            name: "Imports".to_owned(),
            labels: Ok(Vec::new()),
        },
    ];
    let stacks = vec![StackEntry {
        stack_id: STACK,
        members: vec![
            (asset_id(2), StackRole::Primary),
            (asset_id(3), StackRole::Member),
        ],
        labels: Ok(vec!["raw+jpeg".to_owned()]),
    }];
    Catalogue::new(assets, albums, stacks)
}

fn import_report() -> ImportReport {
    let outcome = |path: &str, status: FileImportStatus, error: Option<&str>| FileImportOutcome {
        path: path.to_owned(),
        status,
        asset_id: None,
        derivatives: None,
        preview_to_make: false,
        pictures_not_written: None,
        not_decoded: None,
        deferred_formats: 0,
        not_taken: Vec::new(),
        attributes_not_taken: Vec::new(),
        left_because: None,
        capture_source: None,
        error: error.map(str::to_owned),
    };
    let mut outcomes = Vec::new();
    for n in 1..=46 {
        outcomes.push(outcome(
            &format!("/media/sd-card/DCIM/100CANON/IMG_{:04}.JPG", 4400 + n),
            FileImportStatus::Imported,
            None,
        ));
    }
    for n in 1..=3 {
        outcomes.push(outcome(
            &format!("/home/ada/Downloads/phone-export/PXL_2024081{n}.jpg"),
            FileImportStatus::Duplicate,
            None,
        ));
    }
    outcomes.push(outcome(
        "/media/sd-card/DCIM/100CANON/IMG_4447.CR3",
        FileImportStatus::Failed,
        Some("unexpected end of file"),
    ));
    ImportReport {
        candidates: 50,
        files: 50,
        planned: 47,
        planned_bytes: 412_316_860,
        imported: 46,
        duplicates: 3,
        errors: 1,
        outcomes,
        ..ImportReport::default()
    }
}

/// A recorded-style stream: an upload with a checksum-refused chunk resent, an upload
/// verified by a custody receipt, a merge, and a fetch in progress.
fn transfer_stream() -> Vec<Stamped> {
    const CHUNK: u64 = 4 * 1024 * 1024;
    let a = "9f86d081884c7d65";
    let b = "2c26b46b68ffc68f";
    let c = "fcde2b2edba56bf4";
    let f = "e3b0c44298fc1c14";
    let created = |blob: &str, session: &str, size: u64| TransferEvent::SessionCreated {
        blob: blob.into(),
        session_id: session.into(),
        size,
        resume_offset: 0,
    };
    let sent = |blob: &str, session: &str, offset: u64, len: u64| TransferEvent::ChunkSent {
        blob: blob.into(),
        session_id: session.into(),
        offset,
        len,
    };
    let acked = |blob: &str, session: &str, offset: u64, len: u64| TransferEvent::ChunkAcked {
        blob: blob.into(),
        session_id: session.into(),
        offset,
        len,
        acked_offset: offset + len,
    };
    let mut events = vec![
        created(b, "sess-b", 2 * CHUNK),
        sent(b, "sess-b", 0, CHUNK),
        acked(b, "sess-b", 0, CHUNK),
        sent(b, "sess-b", CHUNK, CHUNK),
        acked(b, "sess-b", CHUNK, CHUNK),
        TransferEvent::Finalize {
            blob: b.into(),
            session_id: "sess-b".into(),
            size: 2 * CHUNK,
        },
        TransferEvent::Receipt {
            asset_id: asset_id(4).to_string(),
            blob: b.into(),
            receipt_seq: 12,
        },
        TransferEvent::Merged {
            blob: c.into(),
            asset_ref: asset_id(5).to_string(),
        },
        created(a, "sess-a", 24 * CHUNK),
    ];
    for i in 0..9 {
        events.push(sent(a, "sess-a", i * CHUNK, CHUNK));
        if i == 4 {
            events.push(TransferEvent::ChecksumRejected {
                blob: a.into(),
                session_id: "sess-a".into(),
                offset: i * CHUNK,
                len: CHUNK,
            });
            events.push(sent(a, "sess-a", i * CHUNK, CHUNK));
        }
        events.push(acked(a, "sess-a", i * CHUNK, CHUNK));
    }
    events.push(sent(a, "sess-a", 9 * CHUNK, CHUNK));
    events.push(TransferEvent::RangeRequested {
        blob: f.into(),
        offset: 0,
        max_len: Some(8 * CHUNK),
    });
    events.push(TransferEvent::RangeReceived {
        blob: f.into(),
        offset: 0,
        len: 3 * CHUNK,
    });
    events
        .into_iter()
        .zip(0_u64..)
        .map(|(event, i)| Stamped {
            at_ms: i * 90,
            event,
        })
        .collect()
}

#[cfg(test)]
mod tests;
