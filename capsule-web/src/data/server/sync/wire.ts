/**
 * Wire types for `GET /v1/sync` — the Kynos REST sync feed.
 *
 * This module used to be a hand-rolled Protobuf + gRPC-web codec: 410 lines of varint and
 * length-delimited framing, written because browsers cannot speak native gRPC and pulling a
 * `protobuf-es`/`connect-web` toolchain into the bun build to read a handful of fields was not
 * worth it. The feed is REST/JSON now and the whole codec is gone: the generated client reads the
 * page, and what is left is its shape in this module's terms.
 *
 * What is kept is the **shape** these types present to `store.ts`, so the store's per-album
 * anti-rewind is unchanged by the transport swap. That was the point of the seam.
 *
 * INVARIANT — the signed `AssetManifest` (`manifestCbor`) and the encrypted metadata blob travel
 * as OPAQUE values and are never decoded here: the browser holds no album keys (`gateway.ts`).
 * `chain.ts` alone looks into a record, for the link to the one before it.
 */

import type {
    SyncEntry as ContractEntry,
    SyncPageResponse,
} from '@/generated/wasm/capsule_wasm';

/** What changed for an asset, as `WireChangeKind` spells it on the wire. */
export enum ChangeKind {
    Created = 'created',
    Updated = 'updated',
    Deleted = 'deleted',
}

/** A blob's role in its asset bundle, as `WireBlobRole` spells it on the wire. */
export enum BlobRole {
    Original = 'original',
    Derivative = 'derivative',
    Metadata = 'metadata',
    Provenance = 'provenance',
    Backup = 'backup',
}

/** A content-addressed blob reference (never blob bytes). */
export interface BlobRef {
    /** Ciphertext content address, lowercase hex. */
    ciphertextHash: string;
    /** The blob's role in the bundle. */
    role: BlobRole;
    /** Ciphertext size in bytes, so a client can budget a fetch before issuing one. */
    size: bigint;
}

/** Per-role content addresses of an asset's blobs. */
export interface BlobManifest {
    original?: BlobRef;
    derivatives: BlobRef[];
}

/** One change in the feed. */
export interface SyncEntry {
    /** The asset that changed. */
    assetId: string;
    /** The album it belongs to; the store keeps its anti-rewind high-water mark per album. */
    albumId: string;
    /** The album's pinned protocol date (`YYYY-MM-DD`). */
    protocolVersion: string;
    /** The entry's position. Strictly increasing within a page. */
    syncSeq: bigint;
    /** What this is, relative to the client that asked. */
    kind: ChangeKind;
    /**
     * The signed manifest — base64 of the provenance blob's exact bytes. Opaque here.
     *
     * On a tombstone, the signed delete record, and absent once a purge has dropped it. Absent
     * too when the index names a provenance blob the store cannot produce (the server logs
     * loudly in that case).
     */
    manifestCbor?: string;
    /** The encrypted metadata blob's content address. Opaque here. */
    metadataBlob?: string;
    /** The asset's blobs, by role. */
    blobs: BlobManifest;
    /** Whether the original has landed. */
    originalHeld: boolean;
    /** Whether the server says it purged the asset; only ever on a deletion. */
    purged: boolean;
    /** When the change happened, RFC 3339. */
    changedAt: string;
}

/** A page of the feed. */
export interface SyncResponse {
    entries: SyncEntry[];
    /**
     * The cursor that resumes after the last entry.
     *
     * Always present, including on an empty page, where the server re-mints the position the
     * client arrived with — so a client never has to decide whether to keep its old cursor.
     */
    nextCursor: string;
    /** Whether the server holds changes beyond this page. */
    hasMore: boolean;
    /** The sync epoch of the library the page is read from. */
    syncEpoch: bigint;
}

/** A request for one page. */
export interface SyncRequest {
    /** The opaque cursor a previous page returned; absent means "from the beginning". */
    cursor?: string;
    /** How many entries to ask for. The server clamps it into the range it serves. */
    pageSize?: number;
}

/** A page body that is not the shape the contract promises. */
export class SyncDecodeError extends Error {
    constructor(message: string) {
        super(message);
        this.name = 'SyncDecodeError';
    }
}

/** Every change kind, by its wire spelling: the contract's enum is closed. */
const CHANGE_KINDS: Record<ContractEntry['change'], ChangeKind> = {
    created: ChangeKind.Created,
    updated: ChangeKind.Updated,
    deleted: ChangeKind.Deleted,
};

/**
 * Group an entry's blob list by role.
 *
 * The REST feed serves one flat list; the store wants the original separately from the
 * derivatives, because "is the original held" is the state it renders. Metadata, provenance and
 * backup blobs are addressed elsewhere in the entry or are not the browser's business, so they
 * are dropped here rather than carried into a shape that has nowhere to put them.
 */
function groupBlobs(blobs: ContractEntry['blobs']): BlobManifest {
    const manifest: BlobManifest = { derivatives: [] };
    for (const blob of blobs) {
        const at = { ciphertextHash: blob.hash, size: BigInt(blob.size) };
        if (blob.role === 'original') {
            manifest.original = { ...at, role: BlobRole.Original };
        } else if (blob.role === 'derivative') {
            manifest.derivatives.push({ ...at, role: BlobRole.Derivative });
        }
    }
    return manifest;
}

/**
 * A page as the store takes it.
 *
 * The generated client has already refused a page that lacks a required member or names a change
 * or a role the contract does not, so an entry that reaches here is whole: the store's
 * anti-rewind check compares sequence numbers, and `undefined` compares false against everything.
 */
export function readPage(page: SyncPageResponse): SyncResponse {
    return {
        entries: page.entries.map((entry) => ({
            assetId: entry.asset_id,
            albumId: entry.album_id,
            protocolVersion: entry.protocol_version,
            syncSeq: BigInt(entry.sync_seq),
            kind: CHANGE_KINDS[entry.change],
            manifestCbor: entry.manifest_cbor ?? undefined,
            metadataBlob: entry.metadata_blob ?? undefined,
            blobs: groupBlobs(entry.blobs),
            originalHeld: entry.original_held,
            purged: entry.purged ?? false,
            changedAt: entry.changed_at,
        })),
        nextCursor: page.next_cursor,
        hasMore: page.has_more,
        syncEpoch: BigInt(page.sync_epoch ?? 0),
    };
}
