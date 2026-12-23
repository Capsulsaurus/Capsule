import { describe, expect, test } from 'bun:test';

import type { SyncPageResponse } from '@/generated/wasm/capsule_wasm';
import { BlobRole, ChangeKind, readPage } from './wire';

/** A page as the generated client hands it on. */
function page(overrides: Partial<SyncPageResponse> = {}): SyncPageResponse {
    return {
        entries: [
            {
                asset_id: '018f3f1e-4b7a-7c9d-8e2f-1a2b3c4d5e61',
                album_id: '018f3f1e-4b7a-7c9d-8e2f-1a2b3c4d5e00',
                protocol_version: '2026-01-01',
                sync_seq: 7,
                change: 'created',
                manifest_cbor: 'AQIDBA==',
                metadata_blob: 'a'.repeat(64),
                blobs: [
                    { role: 'original', hash: 'b'.repeat(64), size: 4096 },
                    { role: 'derivative', hash: 'c'.repeat(64), size: 512 },
                    { role: 'derivative', hash: 'd'.repeat(64), size: 256 },
                    { role: 'provenance', hash: 'e'.repeat(64), size: 128 },
                ],
                original_held: true,
                changed_at: '2026-09-01T00:00:00Z',
            },
        ],
        next_cursor: 'opaque-cursor',
        has_more: false,
        ...overrides,
    };
}

describe('readPage', () => {
    test('reads a page in the shape the served document declares', () => {
        const decoded = readPage(page());

        expect(decoded.nextCursor).toBe('opaque-cursor');
        expect(decoded.hasMore).toBe(false);
        expect(decoded.entries).toHaveLength(1);

        const entry = decoded.entries[0];
        expect(entry.assetId).toBe('018f3f1e-4b7a-7c9d-8e2f-1a2b3c4d5e61');
        expect(entry.syncSeq).toBe(7n);
        expect(entry.kind).toBe(ChangeKind.Created);
        expect(entry.originalHeld).toBe(true);
        expect(entry.changedAt).toBe('2026-09-01T00:00:00Z');
    });

    test('carries the signed manifest and the metadata address opaquely', () => {
        // The browser holds no album keys. These must arrive as they were sent and be
        // touched by nothing on the way through.
        const decoded = readPage(page());
        expect(decoded.entries[0].manifestCbor).toBe('AQIDBA==');
        expect(decoded.entries[0].metadataBlob).toBe('a'.repeat(64));
    });

    test('groups blobs into the original and its derivatives', () => {
        const { blobs } = readPage(page()).entries[0];

        expect(blobs.original?.role).toBe(BlobRole.Original);
        expect(blobs.original?.size).toBe(4096n);
        expect(blobs.derivatives).toHaveLength(2);
        expect(blobs.derivatives.map((ref) => ref.size)).toEqual([512n, 256n]);
    });

    test('a tombstone carries no manifest and no metadata', () => {
        const body = page({
            entries: [
                {
                    ...page().entries[0],
                    change: 'deleted',
                    manifest_cbor: null,
                    metadata_blob: null,
                    blobs: [],
                    original_held: false,
                },
            ],
        });
        const entry = readPage(body).entries[0];

        expect(entry.kind).toBe(ChangeKind.Deleted);
        expect(entry.manifestCbor).toBeUndefined();
        expect(entry.metadataBlob).toBeUndefined();
        expect(entry.blobs.original).toBeUndefined();
    });

    test('an empty page still carries a cursor', () => {
        // The server re-mints the position the client arrived with, so a client never has to
        // decide whether to keep its old cursor.
        const decoded = readPage(
            page({ entries: [], next_cursor: 'same-place' }),
        );
        expect(decoded.entries).toHaveLength(0);
        expect(decoded.nextCursor).toBe('same-place');
    });
});
