/**
 * The client-side sync store — the browser's key-free analogue of `library.sqlite`.
 *
 * It consumes the sync feed and answers the gateway's read queries entirely client-side
 * (api-surfaces: "Library queries … none — client-side"). It is KEY-FREE: the feed's
 * signed manifest is opaque CBOR and its metadata blob is ciphertext, and the browser
 * holds no album keys, so the store retains only what the feed's envelope legitimately
 * exposes — ids, per-album `sync_seq`, the album protocol pin, blob content addresses by
 * role, and the derived `original_held` state. Capture dates, dimensions, titles, LQIP
 * and locations live in the encrypted metadata and are NOT available here; the gateway maps these records to key-free display shells.
 *
 * Validation mirrors the native client rules (sync design doc, Cursor Authenticity and Anti-Rewind):
 *   - Anti-rewind: a page whose `sync_seq` regresses against the per-album high-water mark
 *     is surfaced, not applied.
 *   - Epochs: a server that rebuilt its index says so with a higher sync epoch. The cursor and
 *     the marks then go, once, and only for an epoch above the one held. Nothing held is
 *     dropped: until the feed was read again to its end, an entry applies only where it follows
 *     the chain head held for its asset (`chain.ts`), a deleted one's included.
 * An entry's `protocol_version` refuses nothing: nobody signed it, so a server could stop the
 * whole feed by raising it on one entry.
 * A page is validated in full before any mutation, so a rejected page leaves the store
 * untouched. The opaque cursor and the high-water marks persist together in one snapshot,
 * so they can never diverge across a crash (an unpersisted apply simply refetches the same
 * page from the old cursor and re-applies cleanly).
 */

import type { HeldHead } from './chain';
import { ChangeKind, type SyncResponse } from './wire';

/** A page's `sync_seq` regressed against the locally-seen high-water mark. */
export class SyncRewindError extends Error {
    constructor(
        public readonly albumId: string,
        public readonly seen: bigint,
        public readonly got: bigint,
    ) {
        super(
            `sync_seq rewind for album ${albumId}: high-water ${seen}, got ${got}`,
        );
        this.name = 'SyncRewindError';
    }
}

/** The server named a sync epoch that is not above the one held, so it rebuilt nothing. */
export class SyncEpochError extends Error {
    constructor(
        public readonly held: bigint,
        public readonly served: bigint,
    ) {
        super(`sync epoch ${served} does not follow epoch ${held}`);
        this.name = 'SyncEpochError';
    }
}

/** A blob content address by role, as the feed exposes it (never blob bytes). */
export interface StoredBlobRef {
    hash: string;
    role: string;
    size: bigint;
}

/** The key-free facts the store keeps per asset. */
export interface AssetRecord {
    assetId: string;
    albumId: string;
    /** Per-album sequence at which this asset last changed (recency proxy). */
    syncSeq: bigint;
    /** The album protocol pin (`YYYY-MM-DD`) — the only envelope-visible date. */
    protocolVersion: string;
    /** Whether the original blob is finalized server-side (false ⇒ awaiting-original). */
    originalHeld: boolean;
    original?: StoredBlobRef;
    derivatives: StoredBlobRef[];
}

/** A key-free album summary derived from live asset membership. */
export interface AlbumSummary {
    albumId: string;
    /** Count of live (non-tombstoned) assets — a real, key-free fact. */
    assetCount: number;
    /** Highest `sync_seq` among the album's assets (recency proxy for ordering). */
    latestSeq: bigint;
    /** The album protocol pin from its most recent entry. */
    protocolVersion: string;
}

interface PersistedBlobRef {
    hash: string;
    role: string;
    size: string;
}

interface PersistedAsset {
    assetId: string;
    albumId: string;
    syncSeq: string;
    protocolVersion: string;
    originalHeld: boolean;
    original?: PersistedBlobRef;
    derivatives: PersistedBlobRef[];
}

/** The full serializable state — cursor and high-water persist atomically together. */
export interface SyncSnapshot {
    version: 2;
    /**
     * The opaque server cursor; empty string before the first sync.
     *
     * It used to be base64 of the gRPC feed's cursor *bytes*. The REST feed's cursor is already
     * a URL-safe string, so there is nothing left to encode — and one fewer encoding is one
     * fewer place a resumption token can be mangled in transit through storage.
     */
    cursor: string;
    /** Per-album high-water marks (`albumId` → decimal `sync_seq`). */
    highWater: Record<string, string>;
    /** The sync epoch the cursor and the marks belong to (decimal); absent before the first page. */
    epoch?: string;
    /** Whether the feed is being read again after its epoch moved. */
    resyncing: boolean;
    /** The chain head held per asset, deleted ones included. */
    heads: Record<string, HeldHead>;
    assets: PersistedAsset[];
}

function toStoredRef(ref: {
    ciphertextHash: string;
    role: string;
    size: bigint;
}): StoredBlobRef {
    return {
        hash: ref.ciphertextHash,
        role: ref.role,
        size: ref.size,
    };
}

/**
 * The in-memory, key-free sync store. Pure logic (no DOM, no persistence) so it is
 * unit-testable directly; `ServerGateway` composes it with a transport and a persistence
 * adapter.
 */
export class SyncStore {
    private assets = new Map<string, AssetRecord>();
    private highWater = new Map<string, bigint>();
    private heads = new Map<string, HeldHead>();
    private epoch: bigint | null = null;
    private resyncing = false;
    private cursorToken = '';

    /** Whether entries are to be judged against the heads held, because the epoch moved. */
    get isResyncing(): boolean {
        return this.resyncing;
    }

    /** The chain head held for an asset, deleted or not. */
    heldHead(assetId: string): HeldHead | undefined {
        return this.heads.get(assetId);
    }

    /** Whether `epoch` is one this store has to resync for. */
    isBehind(epoch: bigint): boolean {
        return this.epoch !== null && epoch > this.epoch;
    }

    /**
     * Start over in the epoch the server moved the library to: the cursor and the marks go, and
     * everything held stays. Throws {@link SyncEpochError}, changing nothing, unless `epoch` is
     * above the one held: the server's word alone must not reset the marks.
     */
    beginResync(epoch: bigint): void {
        if (this.epoch === null || epoch <= this.epoch) {
            throw new SyncEpochError(this.epoch ?? 0n, epoch);
        }
        this.epoch = epoch;
        this.highWater = new Map();
        this.cursorToken = '';
        this.resyncing = true;
    }

    /** The opaque resumption cursor for the next feed request. */
    get cursor(): string {
        return this.cursorToken;
    }

    /**
     * Validate and apply a feed page, then advance the cursor. Throws `SyncRewindError` or
     * `SyncEpochError` WITHOUT mutating the store or cursor when the page is invalid. A
     * structurally impossible entry never gets here — see below.
     *
     * `heads` names the chain head each entry serves, where it serves one. `kept` names the
     * assets whose entry does not follow the head held: what is held stands, and the page moves
     * on.
     */
    applyPage(
        page: SyncResponse,
        heads: ReadonlyMap<string, string>,
        kept: ReadonlySet<string> = new Set(),
    ): void {
        const { entries, nextCursor } = page;
        if (this.epoch !== null && page.syncEpoch !== this.epoch) {
            throw new SyncEpochError(this.epoch, page.syncEpoch);
        }
        // Pass 1 — validate the whole page against a scratch copy of the high-water marks.
        //
        // There is no `ChangeKind.Unspecified` check here any more, and the guarantee it gave
        // has not gone: it existed because a proto3 enum defaults to 0 when the field is absent,
        // so an unset kind arrived here looking like a value. On the REST feed the kind is a
        // closed string enum and an unknown one is a `SyncDecodeError` at the transport
        // boundary, which is strictly earlier — the page never reaches the store at all.
        const advanced = new Map(this.highWater);
        for (const entry of entries) {
            const seen = advanced.get(entry.albumId) ?? 0n;
            if (entry.syncSeq <= seen) {
                throw new SyncRewindError(entry.albumId, seen, entry.syncSeq);
            }
            advanced.set(entry.albumId, entry.syncSeq);
        }

        // Pass 2 — apply atomically; the page is known valid.
        for (const entry of entries) {
            if (kept.has(entry.assetId)) {
                continue;
            }
            const deleted = entry.kind === ChangeKind.Deleted;
            // A purge carries no record: the head it ends stays the one held.
            const hash =
                heads.get(entry.assetId) ?? this.heads.get(entry.assetId)?.hash;
            if (hash !== undefined) {
                this.heads.set(entry.assetId, { hash, deleted });
            }
            if (deleted) {
                this.assets.delete(entry.assetId);
                continue;
            }
            this.assets.set(entry.assetId, {
                assetId: entry.assetId,
                albumId: entry.albumId,
                syncSeq: entry.syncSeq,
                protocolVersion: entry.protocolVersion,
                originalHeld: entry.originalHeld,
                original: entry.blobs?.original
                    ? toStoredRef(entry.blobs.original)
                    : undefined,
                derivatives: (entry.blobs?.derivatives ?? []).map(toStoredRef),
            });
        }
        this.highWater = advanced;
        this.cursorToken = nextCursor;
        this.epoch = page.syncEpoch;
        this.resyncing &&= page.hasMore;
    }

    /** All live assets, newest change first (by `sync_seq` desc, id as a stable tiebreak). */
    listAssets(): AssetRecord[] {
        return [...this.assets.values()].sort((a, b) => {
            if (a.syncSeq === b.syncSeq) {
                return a.assetId < b.assetId ? 1 : -1;
            }
            return a.syncSeq > b.syncSeq ? -1 : 1;
        });
    }

    /** Live assets belonging to `albumId`, newest change first. */
    assetsForAlbum(albumId: string): AssetRecord[] {
        return this.listAssets().filter((a) => a.albumId === albumId);
    }

    /** Key-free album summaries, most-recently-active first. */
    albums(): AlbumSummary[] {
        const byAlbum = new Map<string, AlbumSummary>();
        for (const asset of this.assets.values()) {
            const existing = byAlbum.get(asset.albumId);
            if (existing) {
                existing.assetCount += 1;
                if (asset.syncSeq > existing.latestSeq) {
                    existing.latestSeq = asset.syncSeq;
                    existing.protocolVersion = asset.protocolVersion;
                }
            } else {
                byAlbum.set(asset.albumId, {
                    albumId: asset.albumId,
                    assetCount: 1,
                    latestSeq: asset.syncSeq,
                    protocolVersion: asset.protocolVersion,
                });
            }
        }
        return [...byAlbum.values()].sort((a, b) =>
            a.latestSeq > b.latestSeq ? -1 : a.latestSeq < b.latestSeq ? 1 : 0,
        );
    }

    /** A single album summary, or null when the album has no live assets. */
    getAlbum(albumId: string): AlbumSummary | null {
        return this.albums().find((a) => a.albumId === albumId) ?? null;
    }

    /** Serialize the full state for persistence (cursor + high-water + records). */
    snapshot(): SyncSnapshot {
        const highWater: Record<string, string> = {};
        for (const [albumId, seq] of this.highWater) {
            highWater[albumId] = seq.toString();
        }
        return {
            version: 2,
            cursor: this.cursorToken,
            highWater,
            epoch: this.epoch?.toString(),
            resyncing: this.resyncing,
            heads: Object.fromEntries(this.heads),
            assets: [...this.assets.values()].map((a) => ({
                assetId: a.assetId,
                albumId: a.albumId,
                syncSeq: a.syncSeq.toString(),
                protocolVersion: a.protocolVersion,
                originalHeld: a.originalHeld,
                original: a.original ? persistRef(a.original) : undefined,
                derivatives: a.derivatives.map(persistRef),
            })),
        };
    }

    /** Rehydrate from a snapshot, replacing all state. */
    restore(snapshot: SyncSnapshot): void {
        this.assets = new Map(
            snapshot.assets.map((a) => [
                a.assetId,
                {
                    assetId: a.assetId,
                    albumId: a.albumId,
                    syncSeq: BigInt(a.syncSeq),
                    protocolVersion: a.protocolVersion,
                    originalHeld: a.originalHeld,
                    original: a.original ? restoreRef(a.original) : undefined,
                    derivatives: a.derivatives.map(restoreRef),
                },
            ]),
        );
        this.highWater = new Map(
            Object.entries(snapshot.highWater).map(([k, v]) => [k, BigInt(v)]),
        );
        this.heads = new Map(Object.entries(snapshot.heads));
        this.epoch =
            snapshot.epoch === undefined ? null : BigInt(snapshot.epoch);
        this.resyncing = snapshot.resyncing;
        this.cursorToken = snapshot.cursor;
    }
}

function persistRef(ref: StoredBlobRef): PersistedBlobRef {
    return {
        hash: ref.hash,
        role: ref.role,
        size: ref.size.toString(),
    };
}

function restoreRef(ref: PersistedBlobRef): StoredBlobRef {
    return {
        hash: ref.hash,
        role: ref.role,
        size: BigInt(ref.size),
    };
}
