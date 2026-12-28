/// SQLite catalog schema version, stamped into the database's `PRAGMA user_version`.
///
/// This DDL is the shape of a **fresh** catalog only. An existing catalog is brought here by
/// the forward-only stepwise migrator in [`crate::db::migrate`], which also carries the
/// authoritative version-by-version history (reconstructed from git; the list below is a
/// summary and the migrator's table is the SSoT where they disagree).
///
/// v2: `assets.hash_blake3` renamed to `hash_sha256` — the project moved from
///     BLAKE3 to SHA-256 (hardware-accelerated on Apple and modern CPUs).
///     Added the client-side `albums` table for user-defined album metadata.
///     (The rename actually shipped *inside* v1 and `albums` arrived from a branch that had
///     independently stamped 2 — see [`crate::db::migrate`]; both steps are conditional
///     because of it.)
/// v3: added the `embeddings` provenance companion table — the per-task (since v8,
///     per-`(task, model)`) `sqlite-vec` `vec0` tables are created at runtime from the model registry
///     (their vector dimension is registry-declared), so they are not in this DDL.
/// v4: added `assets.is_hidden` — the index projection of the sidecar `hidden`
///     LWW register. Hidden assets are excluded from every default view and are reachable
///     only through the gated Hidden view (SSoT: design/organization § Hidden Assets).
///     Distinct from `is_stack_hidden`, which suppresses non-primary stack members.
/// v5: added `assets.caption`, `assets.latitude` and `assets.longitude` — the index
///     projections of the sidecar `caption` LWW register and its effective location
///     (`gps_user` over the as-imported `gps`). All three are nullable: `NULL` is "none".
/// v6: added `idx_assets_album_recency` — the covering index the album order reads: the latest
///     effective capture among each album's visible, untrashed assets (SSoT:
///     design/organization § Album Order and Recency). No column is added; recency is derived.
/// v7: added the `upload_guards` table — an original's source guard (its identity and every
///     STREAM chunk's authentication tag), recorded by the upload bundle's hashing pass and kept
///     until the bundle's every blob is custody-confirmed or the asset is purged (SSoT:
///     design/cryptography/encryption § Encryption Workflow).
/// v8: dropped the per-task `vec0` tables and their `embeddings` rows — the vector index is now
///     one table per `(task, model_id)`, since the heads of one engine lineage share a model id.
///     Derived state only: the index is rebuilt by re-running inference over the originals.
/// v9: added the `asset_locations` table — the location index: one row per live, not-hidden asset
///     with an effective location, in WGS-84 with its leaf cell (SSoT: design/places § The
///     Location Index). Derived state: filled when the workspace next opens, and by a rebuild.
/// v10: added the `place_names` table — the place-name cache: one row per cell, or per asset where a
///     leaf cell straddles a boundary (SSoT: design/places § The Cache). Derived state: filled by
///     the naming pass, from the location index and the offline geocoder.
/// v11: added the `search_*` tables — the search index and the recent searches (SSoT: design/search
///     § The Index). Derived state but for the recent searches: filled when the workspace next opens.
/// v12: an asset may have one embedding per model generation, and the `embedding_generations` table
///     names the generation that answers queries (SSoT: design/ai § Generation Cutover). Derived
///     state.
/// v13: added `assets.attached_to`, the index projection of the sidecar `attached_to` LWW register,
///     and left attached files out of `idx_assets_album_recency` (SSoT: design/organization §
///     Attached Files), and `assets.file_name`, the name an asset was imported under.
///
/// **Bumping this constant requires appending a step to `db::migrate::STEPS`** —
/// `steps_form_a_contiguous_chain` fails otherwise. Never edit a step that has shipped.
pub(crate) const SCHEMA_VERSION: u32 = 13;

pub(crate) const DDL: &str = r"
PRAGMA journal_mode = WAL;

CREATE TABLE IF NOT EXISTS assets (
    uuid              TEXT    PRIMARY KEY,
    asset_type        TEXT    NOT NULL,
    capture_timestamp INTEGER NOT NULL DEFAULT 0,
    capture_utc       INTEGER,
    capture_tz_source TEXT,
    import_timestamp  INTEGER NOT NULL,
    hash_sha256       TEXT    NOT NULL,
    width             INTEGER,
    height            INTEGER,
    duration_ms       INTEGER,
    stack_id          TEXT,
    is_stack_hidden   INTEGER NOT NULL DEFAULT 0,
    chromahash        TEXT,
    dominant_color    TEXT,
    album_id          TEXT,
    rating            INTEGER NOT NULL DEFAULT 0,
    is_deleted        INTEGER NOT NULL DEFAULT 0,
    deleted_at        INTEGER,
    -- Projection of the sidecar `hidden` LWW register: excluded from default views,
    -- served only by the gated Hidden view. Not `is_stack_hidden` (stack suppression).
    is_hidden         INTEGER NOT NULL DEFAULT 0,
    -- Projection of the sidecar `caption` LWW register; NULL is no caption (an empty
    -- caption is never stored).
    caption           TEXT,
    -- Projection of the sidecar's effective location (`gps_user` over `gps`), verbatim in
    -- the sidecar's datum; both NULL when the asset has no location.
    latitude          REAL,
    longitude         REAL,
    -- Projection of the sidecar `attached_to` LWW register: the photo this file is a sidecar of.
    attached_to       TEXT,
    -- Projection of the sidecar's `original_filename`. NULL is unknown.
    file_name         TEXT
);

CREATE TABLE IF NOT EXISTS asset_stacks (
    id                TEXT    PRIMARY KEY,
    stack_type        TEXT    NOT NULL,
    primary_asset_id  TEXT    NOT NULL,
    cover_asset_id    TEXT,
    is_collapsed      INTEGER NOT NULL DEFAULT 1,
    is_auto_generated INTEGER NOT NULL DEFAULT 1,
    created_at        INTEGER NOT NULL,
    modified_at       INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS stack_members (
    id                TEXT    PRIMARY KEY,
    stack_id          TEXT    NOT NULL,
    asset_id          TEXT    NOT NULL,
    sequence_order    INTEGER NOT NULL,
    member_role       TEXT    NOT NULL,
    created_at        INTEGER NOT NULL,
    UNIQUE (stack_id, asset_id)
);

CREATE TABLE IF NOT EXISTS asset_tags (
    uuid  TEXT NOT NULL,
    tag   TEXT NOT NULL,
    PRIMARY KEY (uuid, tag)
);

CREATE TABLE IF NOT EXISTS albums (
    id              TEXT    PRIMARY KEY,
    name            TEXT    NOT NULL,
    created_at      INTEGER NOT NULL,
    modified_at     INTEGER NOT NULL,
    cover_asset_id  TEXT
);

CREATE INDEX IF NOT EXISTS idx_assets_hash       ON assets(hash_sha256);
CREATE INDEX IF NOT EXISTS idx_assets_utc        ON assets(capture_utc, capture_timestamp);
CREATE INDEX IF NOT EXISTS idx_assets_deleted    ON assets(is_deleted);
CREATE INDEX IF NOT EXISTS idx_assets_album      ON assets(album_id);
CREATE INDEX IF NOT EXISTS idx_assets_stack      ON assets(stack_id);
CREATE INDEX IF NOT EXISTS idx_assets_type       ON assets(asset_type);
CREATE INDEX IF NOT EXISTS idx_assets_hidden     ON assets(is_hidden);
CREATE INDEX IF NOT EXISTS idx_assets_timeline   ON assets(is_deleted, is_stack_hidden, is_hidden, capture_utc, capture_timestamp);
CREATE INDEX IF NOT EXISTS idx_assets_album_recency
    ON assets(album_id, is_deleted, is_hidden, attached_to, capture_utc, capture_timestamp);
CREATE INDEX IF NOT EXISTS idx_assets_attached   ON assets(attached_to);
CREATE INDEX IF NOT EXISTS idx_stacks_type       ON asset_stacks(stack_type);
CREATE INDEX IF NOT EXISTS idx_stacks_primary    ON asset_stacks(primary_asset_id);
CREATE INDEX IF NOT EXISTS idx_stack_members_stack  ON stack_members(stack_id);
CREATE INDEX IF NOT EXISTS idx_stack_members_asset  ON stack_members(asset_id);
CREATE INDEX IF NOT EXISTS idx_tags_tag          ON asset_tags(tag);
CREATE INDEX IF NOT EXISTS idx_albums_created    ON albums(created_at);

-- Reclaimable cached representations of an asset (the cache/ tier — thumbnails, previews,
-- transcodes — plus fetched-but-unpinned originals). Eviction is LRU by last_accessed_at,
-- tier original → preview → thumbnail at equal recency; pinned and device-owned originals are
-- exempt. Authoritative local state (re-scannable from disk), untouched by index rebuild.
-- SSoT: design/filesystem/client § Space Recovery.
CREATE TABLE IF NOT EXISTS cached_representations (
    uuid              TEXT    NOT NULL,
    tier              TEXT    NOT NULL,
    format            TEXT,
    bytes             INTEGER NOT NULL,
    path              TEXT    NOT NULL,
    last_accessed_at  INTEGER NOT NULL,
    pinned            INTEGER NOT NULL DEFAULT 0,
    is_owned_original INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (uuid, tier)
);

CREATE INDEX IF NOT EXISTS idx_cache_evict
    ON cached_representations(pinned, is_owned_original, last_accessed_at);

-- Provenance companion to the per-task `sqlite-vec` vec0 tables (created at runtime from the
-- model registry, since their vector dimension is registry-declared). One row per
-- (asset, task, platform): the embedding-provenance tuple (model_id, model_version), the
-- platform partition discriminator, and the vec0 rowid the actual vector lives at. Lets the
-- index find/replace/delete an asset's embedding and surface which entries are stale (their
-- model_version trails the canonical row) without scanning the vector store. Derived state:
-- rebuilt by re-running inference over the originals, never restored from backup.
-- SSoT: design/ai § Embedding Provenance.
CREATE TABLE IF NOT EXISTS embeddings (
    asset_id      TEXT    NOT NULL,
    task          TEXT    NOT NULL,
    platform      TEXT    NOT NULL,
    model_id      TEXT    NOT NULL,
    model_version TEXT    NOT NULL,
    vec_rowid     INTEGER NOT NULL,
    created_at    INTEGER NOT NULL,
    PRIMARY KEY (asset_id, task, platform, model_id, model_version)
);

CREATE INDEX IF NOT EXISTS idx_embeddings_asset ON embeddings(asset_id);
CREATE INDEX IF NOT EXISTS idx_embeddings_task  ON embeddings(task, platform, model_version);

-- The model whose vectors answer queries for a task and platform. A new release does not change it;
-- a completed regeneration does. SSoT: design/ai § Generation Cutover.
CREATE TABLE IF NOT EXISTS embedding_generations (
    task          TEXT NOT NULL,
    platform      TEXT NOT NULL,
    model_id      TEXT NOT NULL,
    model_version TEXT NOT NULL,
    PRIMARY KEY (task, platform)
) WITHOUT ROWID;

-- The source guard of an original whose upload bundle was built: what the bundle's hashing
-- pass recorded of the plaintext (its length, modification time, file id and status-change
-- time) and every STREAM chunk's 16-byte authentication tag, concatenated in chunk order, under
-- the nonce prefix they were sealed with. A re-derived chunk whose tag differs is never sent.
-- Kept until every blob of the bundle is custody-confirmed or the asset is purged; local
-- state, untouched by index rebuild. SSoT: design/cryptography/encryption § Encryption Workflow.
CREATE TABLE IF NOT EXISTS upload_guards (
    asset_id        TEXT    PRIMARY KEY,
    nonce_prefix    BLOB    NOT NULL,
    plaintext_size  INTEGER NOT NULL,
    source_len      INTEGER NOT NULL,
    modified_ns     INTEGER,
    file_dev        INTEGER,
    file_ino        INTEGER,
    ctime_secs      INTEGER,
    ctime_nanos     INTEGER,
    chunk_tags      BLOB    NOT NULL,
    recorded_at     INTEGER NOT NULL
);

-- The location index: one row per asset that is live, not hidden and has an effective location,
-- keyed by its 16-byte id. Unlike `assets.latitude`/`longitude`, which are verbatim in the
-- sidecar's datum, the coordinates are WGS-84; `approximate` marks one converted from GCJ-02.
-- `cell` is the leaf cell's Z-order integer. Derived state: rebuilt from the sidecars, never
-- synced or sent. SSoT: design/places § The Location Index.
CREATE TABLE IF NOT EXISTS asset_locations (
    uuid        BLOB    PRIMARY KEY,
    cell        INTEGER NOT NULL,
    latitude    REAL    NOT NULL,
    longitude   REAL    NOT NULL,
    approximate INTEGER NOT NULL,
    capture_utc INTEGER NOT NULL
) WITHOUT ROWID;

CREATE INDEX IF NOT EXISTS idx_asset_locations_cell ON asset_locations(cell, capture_utc);

-- The place-name cache. `level` 16 to 18 is a cell of the Places grid with its Z-order integer at
-- that level and an empty `asset`; 19 is one asset, with its leaf cell and 16-byte id. A cell that
-- `straddles` has no name of its own: a finer row decides. A NULL label is a place with no name.
-- `language` is the languages asked for, comma-separated. Derived state: never in a sidecar, synced,
-- backed up or sent. SSoT: design/places § The Cache.
CREATE TABLE IF NOT EXISTS place_names (
    level     INTEGER NOT NULL,
    cell      INTEGER NOT NULL,
    asset     BLOB    NOT NULL,
    language  TEXT    NOT NULL,
    straddles INTEGER NOT NULL,
    label     TEXT,
    country   TEXT,
    admin1    TEXT,
    city      TEXT,
    dataset   TEXT    NOT NULL,
    version   TEXT    NOT NULL,
    tier      TEXT    NOT NULL,
    PRIMARY KEY (level, cell, asset, language)
) WITHOUT ROWID;

-- The search index. `search_names` holds each name once, as written and as compared, with how many
-- assets in each view carry it; `search_carriers` says which. An id is never reused, because the
-- suggestion map covers the names up to one. `search_assets` holds each asset's folded caption.
-- `view` is 0 visible, 1 hidden, 2 trashed. SSoT: design/search § The Index.
CREATE TABLE IF NOT EXISTS search_assets (
    id       INTEGER PRIMARY KEY,
    asset    BLOB    NOT NULL UNIQUE,
    view     INTEGER NOT NULL,
    caption  TEXT    NOT NULL,
    captured INTEGER NOT NULL,
    stamp    INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_search_assets_captured ON search_assets(view, captured);
CREATE TABLE IF NOT EXISTS search_names (
    id      INTEGER PRIMARY KEY AUTOINCREMENT,
    kind    INTEGER NOT NULL,
    key     TEXT    NOT NULL,
    name    TEXT    NOT NULL,
    visible INTEGER NOT NULL DEFAULT 0,
    hidden  INTEGER NOT NULL DEFAULT 0,
    trashed INTEGER NOT NULL DEFAULT 0,
    UNIQUE (kind, name)
);
CREATE INDEX IF NOT EXISTS idx_search_names_key ON search_names(key);
CREATE TABLE IF NOT EXISTS search_carriers (
    name_id  INTEGER NOT NULL,
    asset_id INTEGER NOT NULL,
    PRIMARY KEY (name_id, asset_id)
) WITHOUT ROWID;
CREATE INDEX IF NOT EXISTS idx_search_carriers_asset ON search_carriers(asset_id);
CREATE TABLE IF NOT EXISTS search_recent (
    query TEXT    PRIMARY KEY,
    turn  INTEGER NOT NULL
) WITHOUT ROWID;
CREATE VIRTUAL TABLE IF NOT EXISTS search_names_fts USING fts5(
    key, content='search_names', content_rowid='id', tokenize='trigram'
);
CREATE TRIGGER IF NOT EXISTS search_names_added AFTER INSERT ON search_names BEGIN
    INSERT INTO search_names_fts(rowid, key) VALUES (new.id, new.key);
END;
CREATE TRIGGER IF NOT EXISTS search_names_removed AFTER DELETE ON search_names BEGIN
    INSERT INTO search_names_fts(search_names_fts, rowid, key) VALUES ('delete', old.id, old.key);
END;
CREATE VIRTUAL TABLE IF NOT EXISTS search_captions_fts USING fts5(
    caption, content='search_assets', content_rowid='id', tokenize='trigram'
);
CREATE TRIGGER IF NOT EXISTS search_assets_added AFTER INSERT ON search_assets BEGIN
    INSERT INTO search_captions_fts(rowid, caption) VALUES (new.id, new.caption);
END;
CREATE TRIGGER IF NOT EXISTS search_assets_removed AFTER DELETE ON search_assets BEGIN
    INSERT INTO search_captions_fts(search_captions_fts, rowid, caption)
    VALUES ('delete', old.id, old.caption);
END;
";
