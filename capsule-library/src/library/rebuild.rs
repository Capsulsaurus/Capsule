//! Recovery-first rebuild of the SQLite index from the artifacts on disk.
//!
//! One sidecar shape is read here: the signed [`SidecarV1`] every write path emits
//! (`write_signed_artifacts`, behind [`import_asset`](crate::lifecycle::Workspace::import_asset)
//! and every later metadata write). It carries the CRDT registers (`hidden`, `cull`,
//! `stack_membership`, rating, tags), and it is the write path's own output, so a rebuild
//! reconstructs exactly what the write path indexed.
//!
//! The retired unsigned pre-signed-path shape is **not** read: no reader of it remains. A
//! rebuild holds no key material and cannot sign a sidecar, a manifest, or seal a blob, so a
//! file that does not decode as the signed shape — that record included — is
//! [probed](capsule_core::sidecar::shape), warned about, and skipped, rather than indexed as an
//! asset the workspace cannot verify, export, or upload.
//!
//! What the signed shape restores:
//!
//! | state | source |
//! |---|---|
//! | `hidden` (gated Hidden view) | the `hidden` LWW register |
//! | `rating` | the `rating` LWW register |
//! | user tags (`asset_tags`) | the `tags_user` OR-set, replaced atomically with the row |
//! | `caption`, `latitude`/`longitude` | the `caption` register; the effective GPS fix |
//! | the location index (`asset_locations`) | the effective GPS fix in WGS-84, emptied first |
//! | capture time | the effective capture timestamp (the user's correction, else as imported) |
//! | `attached_to` | the `attached_to` LWW register |
//! | `file_name` | `original_filename` |
//! | trash (`is_deleted`/`deleted_at`) | the provenance chain's lifecycle actions |
//! | `album_id` | the provenance chain head manifest |
//! | stacks | the `stack_membership` LWW register |
//! | `cull` | *not an index projection* — see below |
//!
//! Not restored: `cached_representations` (local cache state, re-scannable from disk and left
//! untouched by a rebuild) and the media-derived columns (`chromahash`, `dominant_color`,
//! `duration_ms`), which the write path leaves NULL too.
//!
//! The same per-asset path serves the open-time reconcile:
//! [`reindex_sidecars`] indexes just the bundles `Workspace::open` found on disk with no
//! `assets` row (an import interrupted between its durable bundle and its index commit).
//!
//! An **importer-formed** stack used to be the one thing the sidecar did not carry: an
//! older `import_asset_with` recorded it as `assets.stack_id` / `is_stack_hidden` and wrote no
//! `stack_membership` register, so it lived only in the index and a lost index lost it.
//! The importer now writes the register, so an importer-formed stack is reconstructed from
//! disk like any other. The preservation branch in [`signed_asset_row`] is therefore no longer
//! load-bearing for anything this build writes — it stays as the **compatibility path** for
//! libraries imported by that older importer, whose sidecars carry no register and whose
//! placement is still index-only.
//!
//! `cull` needs nothing here: it has no column in `assets` and no query projects it. The
//! culling views ([`Workspace::assets_by_cull`](crate::lifecycle::Workspace::assets_by_cull))
//! read the register straight off the signed sidecars that `Workspace::open` restores, so a
//! lost index costs it nothing. It is listed above so the absence is a recorded finding rather
//! than an oversight.
//!
//! Nothing here verifies a signature: a rebuild holds no key material (a [`Library`] has no
//! account), and these are the device's own local plaintext files — the same rule
//! `Workspace::open`'s add-id sweep follows. Verification is `verify_asset`'s job, on open.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

use capsule_core::cbor;
use capsule_core::crypto::provenance::{ProvenanceRecord, sealing_manifest, trashed_by};
use capsule_core::domain::StackType;
use capsule_core::sidecar::shape;
use capsule_core::sidecar::sidecar_v1::{SIDECAR_SCHEMA_V1, SidecarV1, StackMembership, StackRole};
use uuid::Uuid;
use walkdir::WalkDir;

use crate::bounded::read_whole;
use crate::db::rows::{AssetRow, AssetStackRow, CaptureColumns, StackMemberRow};
use crate::db::{DatabaseDriver, LocationRow};
use crate::library::error::LibraryError;
use crate::library::library::Library;
use crate::library::media_name::{Record, asset_of_record};
use crate::progress::{Amount, Phase, Progress};
use crate::stacks::{Member, stands_for};

/// A signed sidecar together with what its provenance chain, the sibling file, says of it.
struct SignedOnDisk {
    sidecar: SidecarV1,
    facts: ChainFacts,
}

/// The per-asset state that lives in the provenance chain rather than in the signed sidecar:
/// the owning album, and whether the asset is currently in the trash.
///
/// An asset whose chain cannot be read has none: whether it was trashed is unknown, and a guess
/// would put a deleted photo back in the timeline. It is reported and not indexed, as
/// `Workspace::open` does not restore it either.
#[derive(Debug, Default)]
struct ChainFacts {
    album_id: Option<String>,
    is_deleted: bool,
    deleted_at: Option<i64>,
}

/// Rebuild the SQLite index from the sidecars on disk.
///
/// Every `{uuid}.sidecar.cbor` under `media/` is decoded as the signed [`SidecarV1`] shape and upserted
/// as an `assets` row together with its user tags (one transaction per asset); stacks are then
/// reconstructed from the `stack_membership` registers.
///
/// A sidecar whose provenance chain is missing or unreadable is skipped too, and any row it has
/// is left as it was: whether the asset was trashed is unknown.
///
/// A sidecar that does not decode as the signed shape — a torn or foreign file, or a retired
/// unsigned pre-signed-path record — is warned about and skipped: a rebuild holds no keys and
/// cannot admit it, and one unreadable file must not cost the whole library its index.
///
/// Returns how many sidecars were skipped, and folders that could not be read.
pub fn rebuild_index(library: &Library) -> Result<usize, LibraryError> {
    rebuild_index_watched(library, &Progress::default())
}

/// [`rebuild_index`], which tells `progress` how far it is.
///
/// # Errors
///
/// As [`rebuild_index`].
#[tracing::instrument(skip_all, fields(root = %library.root.display()))]
pub fn rebuild_index_watched(
    library: &Library,
    progress: &Progress,
) -> Result<usize, LibraryError> {
    let media_dir = library.root.join("media");
    if !media_dir.exists() {
        tracing::info!("rebuild_index: no media directory; nothing to rebuild");
        return Ok(0);
    }

    let mut signed: Vec<SignedOnDisk> = Vec::new();
    let mut skipped = 0usize;

    progress.begin(Phase::Records, None);
    for entry in WalkDir::new(&media_dir) {
        let entry = match entry {
            Ok(entry) => entry,
            Err(error) => {
                tracing::warn!(%error, "rebuild_index: a folder cannot be read; its photos are not indexed");
                skipped += 1;
                continue;
            }
        };
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        if asset_of_record(path, Record::Sidecar).is_none() {
            continue;
        }

        progress.at(path);
        match decode_signed(path, &media_dir) {
            Some(found) => signed.push(found),
            None => skipped += 1,
        }
        progress.done(1, 0);
    }

    // A row whose sidecar is gone would otherwise keep answering location queries.
    library.db.clear_locations()?;

    let hidden_stacks = hidden_stacks(&signed);
    let mut hidden = 0usize;
    let mut trashed = 0usize;

    progress.begin(Phase::Indexing, Some(Amount::of_files(signed.len())));
    for found in &signed {
        let row = index_signed(library, found, &hidden_stacks)?;
        progress.done(1, 0);
        hidden += usize::from(row.is_hidden);
        trashed += usize::from(row.is_deleted);
    }

    let signed_stacks = rebuild_signed_stacks(library, &signed, true)?;

    tracing::info!(
        signed = signed.len(),
        skipped,
        hidden,
        trashed,
        signed_stacks,
        "rebuild_index: index rebuilt from on-disk sidecars"
    );
    Ok(skipped)
}

/// Index the signed sidecars at `sidecars` — and only them — exactly as [`rebuild_index`]
/// indexes each one: the `assets` row and its tags in one transaction, then any stack their
/// `stack_membership` registers form. Returns the ids it indexed.
///
/// This is the open-time reconcile's write path: `Workspace::open` hands it the bundles it
/// restored from disk that have no `assets` row, so a crash between an import's durable bundle
/// and its index commit costs nothing once the library is opened again. A sidecar that does not
/// decode is warned about and skipped, as in a full rebuild.
#[tracing::instrument(skip_all, fields(root = %library.root.display(), sidecars = sidecars.len()))]
pub(crate) fn reindex_sidecars(
    library: &Library,
    sidecars: &[PathBuf],
) -> Result<Vec<Uuid>, LibraryError> {
    let media_dir = library.root.join("media");
    let signed: Vec<SignedOnDisk> = sidecars
        .iter()
        .filter_map(|path| decode_signed(path, &media_dir))
        .collect();
    let hidden_stacks = hidden_stacks(&signed);
    for found in &signed {
        let row = index_signed(library, found, &hidden_stacks)?;
        tracing::debug!(
            asset_id = %row.uuid,
            album_id = ?row.album_id,
            is_deleted = row.is_deleted,
            "reconcile: unindexed bundle indexed from its sidecar"
        );
    }
    let stacks = rebuild_signed_stacks(library, &signed, false)?;
    tracing::debug!(
        indexed = signed.len(),
        skipped = sidecars.len() - signed.len(),
        stacks,
        "reconcile: sidecars re-indexed"
    );
    Ok(signed.iter().map(|found| found.sidecar.uuid).collect())
}

/// Read and decode one `{uuid}.sidecar.cbor` as the signed shape, warning (and returning `None`) when
/// it is unreadable or any other shape.
fn decode_signed(path: &Path, media_dir: &Path) -> Option<SignedOnDisk> {
    let bytes = match read_whole(path) {
        Ok(b) => b,
        Err(e) => {
            tracing::warn!(
                sidecar = %path.display(),
                error = %e,
                "rebuild_index: unreadable sidecar file; skipping"
            );
            return None;
        }
    };
    // The signed shape is the only one read: it is what every write path emits, and it is
    // the only shape that carries the `hidden` register the default projections gate on.
    match SidecarV1::from_canonical_slice(&bytes, SIDECAR_SCHEMA_V1) {
        Ok(sidecar) => {
            let dir = path.parent().unwrap_or(media_dir).to_path_buf();
            tracing::debug!(
                sidecar = %path.display(),
                asset_id = %sidecar.uuid,
                shape = "sidecar-v1-signed",
                "rebuild_index: decoded sidecar"
            );
            let facts = chain_facts(&dir, &sidecar)?;
            Some(SignedOnDisk { sidecar, facts })
        }
        Err(signed_err) => {
            tracing::warn!(
                sidecar = %path.display(),
                shape = ?shape::probe(&bytes),
                error = %signed_err,
                "rebuild_index: sidecar does not decode as the signed shape; skipping"
            );
            None
        }
    }
}

/// The stack that the register of `sidecar` puts it in.
fn signed_stack(sidecar: &SidecarV1) -> Option<Uuid> {
    Some(sidecar.stack_membership.get()?.as_ref()?.stack_id)
}

/// The stacks of which a file that is not in the trash is marked hidden. Such a stack is hidden whole.
fn hidden_stacks(signed: &[SignedOnDisk]) -> HashSet<Uuid> {
    let marked = signed
        .iter()
        .filter(|found| !found.facts.is_deleted && found.sidecar.hidden.get() == Some(&true));
    marked
        .filter_map(|found| signed_stack(&found.sidecar))
        .collect()
}

/// Upsert `found`'s `assets` row and replace its user tags and location, atomically, returning the row.
fn index_signed(
    library: &Library,
    found: &SignedOnDisk,
    hidden_stacks: &HashSet<Uuid>,
) -> Result<AssetRow, LibraryError> {
    let facts = &found.facts;
    // The row already in the index, if any. A rebuild normally runs against a lost index
    // and finds nothing here; when it is run against a live one (`capsule rebuild`), this
    // is what keeps it from erasing the index-only stack placement described below.
    let prior = library
        .db
        .find_by_uuid(&found.sidecar.uuid.to_string())
        .ok()
        .flatten();
    let mut row = signed_asset_row(&found.sidecar, facts, prior.as_ref());
    let stack = signed_stack(&found.sidecar);
    row.is_hidden |= stack.is_some_and(|stack| hidden_stacks.contains(&stack));
    let location = LocationRow::project(&found.sidecar, facts.is_deleted || row.is_hidden);
    let tags: Vec<String> = found.sidecar.tags_user.value().into_iter().collect();
    tracing::trace!(
        asset_id = %row.uuid,
        album_id = ?row.album_id,
        is_hidden = row.is_hidden,
        is_deleted = row.is_deleted,
        stack_id = ?row.stack_id,
        tags = tags.len(),
        "rebuild_index: upserting row and tags rebuilt from a signed sidecar"
    );
    let db = &library.db;
    db.with_transaction(|| {
        db.upsert_asset(&row)?;
        db.set_file_name(&row.uuid, found.sidecar.original_filename.as_deref())?;
        db.replace_asset_tags(&row.uuid, &tags)?;
        db.replace_location(&found.sidecar.uuid, location.as_ref())
    })?;
    Ok(row)
}

// ── the signed shape ────────────────────────────────────────────────────────

/// Read `{uuid}.provenance.cbor` and replay its lifecycle actions.
///
/// The chain — not the sidecar and not the old index — is the source of truth for the trash
/// state (a `delete` moves an asset to trash, a later `trash-restore` brings it back) and for
/// the owning album (the head manifest names it). Signatures are not checked here; see the
/// module docs.
fn chain_facts(dir: &Path, sidecar: &SidecarV1) -> Option<ChainFacts> {
    let asset_id = &sidecar.uuid;
    let path = Record::Chain.path_in(dir, asset_id);
    let bytes = match fs::read(&path) {
        Ok(b) => b,
        Err(e) => {
            tracing::warn!(
                asset_id = %asset_id,
                provenance = %path.display(),
                error = %e,
                "rebuild_index: no readable provenance chain; this sidecar is not indexed"
            );
            return None;
        }
    };
    let records: Vec<ProvenanceRecord> = match cbor::from_slice(&bytes) {
        Ok(r) => r,
        Err(e) => {
            tracing::warn!(
                asset_id = %asset_id,
                provenance = %path.display(),
                error = %e,
                "rebuild_index: undecodable provenance chain; this sidecar is not indexed"
            );
            return None;
        }
    };

    // A chain with no record says as little as a missing one.
    let head = records.last()?;
    if !sealing_manifest(&records).is_some_and(|sealing| sidecar.is_sealed_by(sealing)) {
        tracing::warn!(
            asset_id = %asset_id,
            "rebuild_index: the chain seals another version of this sidecar; it is not indexed"
        );
        return None;
    }
    let delete = trashed_by(&records);
    let facts = ChainFacts {
        album_id: Some(head.manifest.core.album_id.to_string()),
        is_deleted: delete.is_some(),
        deleted_at: delete.and_then(|delete| rfc3339_to_secs(&delete.manifest.core.timestamp)),
    };
    tracing::debug!(
        asset_id = %asset_id,
        records = records.len(),
        album_id = ?facts.album_id,
        is_deleted = facts.is_deleted,
        "rebuild_index: replayed provenance chain"
    );
    Some(facts)
}

/// Project a signed sidecar (plus its chain facts) onto an `assets` row.
///
/// This mirrors `lifecycle::asset_row_from_state`, which is what the write path indexes: the
/// two must agree, or a rebuild would silently change what the views show. Media-derived
/// columns (`chromahash`, `dominant_color`, `duration_ms`) stay NULL for the same reason they
/// do there.
fn signed_asset_row(s: &SidecarV1, facts: &ChainFacts, prior: Option<&AssetRow>) -> AssetRow {
    // The timeline is dated by the user's correction when there is one, else the as-imported
    // instant — the same rule the write path applies.
    let capture = CaptureColumns::of(s);
    // Three cases, and the middle one is why this matches on `get()` rather than flattening
    // through `and_then(Option::as_ref)`: a *stamped* `None` and a *never-written* register are
    // different facts, and collapsing them resurrects placement the user deliberately removed.
    // Mirrors `lifecycle::import::asset_row_from_state`, which is the write path's answer to the
    // same question.
    let register = s.stack_membership.get();
    let (stack_id, is_stack_hidden) = match register {
        // Stamped with a membership: project it. Every non-primary member is suppressed from the
        // timeline, exactly as the write path arranges it.
        Some(membership) => membership.as_ref().map_or((None, false), |m| {
            // Stamped `None` — the asset left the stack. The register is authoritative and says
            // so, so the columns are cleared rather than reconstructed from a stale index row.
            (Some(m.stack_id.to_string()), m.role != StackRole::Primary)
        }),
        // No register on disk at all. Compatibility path only: every
        // importer-formed stack this build writes carries the register, so reaching here means a
        // **library imported by the older importer**, whose placement was written only to the
        // index and lives nowhere else. Whatever the row already carries is then the only copy in existence, and a rebuild
        // must not erase it.
        None => prior.map_or((None, false), |p| (p.stack_id.clone(), p.is_stack_hidden)),
    };
    if register.is_none() && stack_id.is_some() {
        tracing::debug!(
            asset_id = %s.uuid,
            stack_id = ?stack_id,
            "rebuild_index: no stack_membership register on disk (asset written before the register existed); keeping \
             the index-only stack placement the existing row carries"
        );
    }
    AssetRow {
        uuid: s.uuid.to_string(),
        asset_type: if s.content_type.starts_with("video/") {
            "video".to_string()
        } else {
            "photo".to_string()
        },
        capture_timestamp: capture.local,
        capture_utc: capture.utc,
        capture_tz_source: capture.tz_source,
        import_timestamp: rfc3339_to_secs(&s.import_timestamp).unwrap_or(0),
        hash_sha256: s.hash.to_hex(),
        width: s.dimensions.as_ref().map(|d| i64::from(d.width)),
        height: s.dimensions.as_ref().map(|d| i64::from(d.height)),
        duration_ms: None,
        stack_id,
        is_stack_hidden,
        chromahash: None,
        dominant_color: None,
        album_id: facts.album_id.clone(),
        rating: i64::from(s.rating.get().copied().unwrap_or(0)),
        is_deleted: facts.is_deleted,
        deleted_at: facts.deleted_at,
        // The register this rebuild exists for: a never-written
        // register means visible, the wire-absent default.
        is_hidden: s.hidden.get().copied().unwrap_or(false),
        // The caption register and the effective location (the user's edit over the
        // as-imported fix), projected as the write path projects them.
        caption: s.caption.get().filter(|c| !c.is_empty()).cloned(),
        latitude: s.effective_gps().map(|g| g.lat),
        longitude: s.effective_gps().map(|g| g.lon),
        attached_to: s.photo().map(|photo| photo.to_string()),
    }
}

/// Reconstruct `asset_stacks` / `stack_members` from the signed `stack_membership` registers.
/// Returns the number of stacks written.
///
/// `signed` are all assets when `is_whole`, and the rows that a stack had are removed first: they may
/// name an asset that no longer is in it. Otherwise the rows of the other members stay.
fn rebuild_signed_stacks(
    library: &Library,
    signed: &[SignedOnDisk],
    is_whole: bool,
) -> Result<usize, rusqlite::Error> {
    library
        .db
        .with_transaction(|| write_signed_stacks(library, signed, is_whole))
}

fn write_signed_stacks(
    library: &Library,
    signed: &[SignedOnDisk],
    is_whole: bool,
) -> Result<usize, rusqlite::Error> {
    let mut stacks: HashMap<Uuid, Vec<Member<'_>>> = HashMap::new();
    for found in signed {
        if let Some(Some(membership)) = found.sidecar.stack_membership.get() {
            let members = stacks.entry(membership.stack_id).or_default();
            members.push(Member {
                sidecar: &found.sidecar,
                in_trash: found.facts.is_deleted,
            });
        }
    }
    for (stack_id, members) in &stacks {
        write_stack(&library.db, stack_id, members, is_whole)?;
    }
    Ok(stacks.len())
}

/// Write the rows of the stack `stack_id` from the signed registers of `members`. With `is_whole`
/// they are all it has, and the rows it had are removed first.
pub(crate) fn write_stack(
    db: &DatabaseDriver,
    stack_id: &Uuid,
    members: &[Member<'_>],
    is_whole: bool,
) -> Result<(), rusqlite::Error> {
    let Some(primary) = stands_for(members.iter().copied()).map(|id| id.to_string()) else {
        return Ok(());
    };
    let signed = members.iter().filter_map(|member| {
        let membership = member.sidecar.stack_membership.get()?.as_ref()?;
        Some((member.sidecar.uuid, membership))
    });
    let mut signed: Vec<(Uuid, &StackMembership)> = signed.collect();
    // Deterministic order regardless of directory-walk order: declared index first,
    // then asset id.
    signed.sort_by_key(|(uuid, m)| (m.member_index, *uuid));
    db.show_of_stack(&stack_id.to_string(), &primary)?;
    let stack_type = signed
        .first()
        .map_or("custom", |(_, m)| stack_type_str(m.stack_type));

    let now = now_secs();
    let stack_row = AssetStackRow {
        id: stack_id.to_string(),
        stack_type: stack_type.to_string(),
        primary_asset_id: primary.clone(),
        cover_asset_id: Some(primary.clone()),
        is_collapsed: true,
        // The register records the grouping, not how it came about, so a rebuilt stack
        // makes no claim to have been auto-detected.
        is_auto_generated: false,
        created_at: now,
        modified_at: now,
    };
    if is_whole {
        db.delete_stack(&stack_row.id)?;
        db.insert_stack(&stack_row)?;
    } else if let Err(e) = db.insert_stack(&stack_row) {
        // The members that are indexed already brought it.
        tracing::debug!(stack_id = %stack_id, error = %e, "rebuild_index: stack row already present");
    }

    for (i, (uuid, membership)) in signed.iter().enumerate() {
        db.insert_stack_member(&StackMemberRow {
            // By the asset and not by its number, which the row of another may have.
            id: format!("{stack_id}#{uuid}"),
            stack_id: stack_id.to_string(),
            asset_id: uuid.to_string(),
            sequence_order: membership.member_index.map_or(i as i64, i64::from),
            member_role: stack_role_str(membership.role).to_string(),
            created_at: now,
        })?;
    }
    tracing::debug!(
        stack_id = %stack_id,
        members = signed.len(),
        primary_asset_id = %primary,
        "index: stack written from the signed stack_membership registers"
    );
    Ok(())
}

// ── helpers ─────────────────────────────────────────────────────────────────

fn rfc3339_to_secs(s: &str) -> Option<i64> {
    s.parse::<jiff::Timestamp>()
        .ok()
        .map(|t: jiff::Timestamp| t.as_second())
}

/// The `stack_members.member_role` string for a signed membership's role.
fn stack_role_str(r: StackRole) -> &'static str {
    match r {
        StackRole::Primary => "primary",
        StackRole::Member => "member",
        StackRole::Proxy => "proxy",
    }
}

fn stack_type_str(st: StackType) -> &'static str {
    match st {
        StackType::RawJpeg => "raw_jpeg",
        StackType::Burst => "burst",
        StackType::LivePhoto => "live_photo",
        StackType::Portrait => "portrait",
        StackType::SmartSelection => "smart_selection",
        StackType::HdrBracket => "hdr_bracket",
        StackType::FocusStack => "focus_stack",
        StackType::PixelShift => "pixel_shift",
        StackType::Panorama => "panorama",
        StackType::Proxy => "proxy",
        StackType::Chaptered => "chaptered",
        StackType::DualAudio => "dual_audio",
        StackType::Custom => "custom",
    }
}

fn now_secs() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64
}

// The contract these tests hold `rebuild_index` to:
//
// signed shape (`SidecarV1` — what every current write path emits)
//   1. a hidden asset comes back hidden, and stays out of the default projections
//   2. a visible asset comes back visible (the control: hiding is not the default)
//   3. `stack_membership` comes back as `stack_id` + `is_stack_hidden` + stack rows
//   3b. an index-only (importer-formed) placement is preserved, never overwritten with NULL
//   4. the trash state and the owning album come back from the provenance chain
//   5. a missing chain degrades to "album unknown, not trashed" rather than failing
//   6. rebuilding twice changes nothing
//   7. the `{uuid}.provenance.cbor` / `{uuid}.receipts.cbor` / `{uuid}.attestations.cbor`
//      siblings are not sidecars, and a real attestation log survives the rebuild untouched
//   8. `cull` needs no rebuild support — it is not an index projection (audit finding)
//
// the retired unsigned shape
//   9. the two shapes are disjoint on the wire, so the probe cannot mis-route a file
//   10. an unsigned sidecar is reported and not indexed; the signed asset beside it is
#[cfg(test)]
mod tests;
