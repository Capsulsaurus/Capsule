import { describe, expect, test } from 'bun:test';

import { SyncEpochError, SyncRewindError, SyncStore } from './store';
import { BlobRole, ChangeKind, type SyncEntry } from './wire';

const PROTOCOL = '2026-07-11';
const ALBUM = 'album-a';

function entry(overrides: Partial<SyncEntry> & { syncSeq: bigint }): SyncEntry {
    return {
        albumId: ALBUM,
        protocolVersion: PROTOCOL,
        kind: ChangeKind.Created,
        assetId: `asset-${overrides.syncSeq}`,
        manifestCbor: 'AQID',
        metadataBlob: 'a'.repeat(64),
        blobs: { derivatives: [] },
        originalHeld: true,
        purged: false,
        changedAt: '2026-09-01T00:00:00Z',
        ...overrides,
    };
}

/** Apply a page of epoch 1 that names no chain head. */
function apply(store: SyncStore, entries: SyncEntry[], nextCursor: string) {
    store.applyPage(
        { entries, nextCursor, hasMore: false, syncEpoch: 1n },
        new Map(),
    );
}

function cursor(n: number): string {
    return `cursor-${n}`;
}

describe('applyPage — happy path', () => {
    test('applies created entries and advances the cursor', () => {
        const store = new SyncStore();
        apply(
            store,
            [entry({ syncSeq: 1n }), entry({ syncSeq: 2n })],
            cursor(2),
        );
        expect(store.listAssets()).toHaveLength(2);
        expect(store.cursor).toBe(cursor(2));
    });

    test('orders listAssets newest change first (sync_seq desc)', () => {
        const store = new SyncStore();
        // The feed is monotonic per album, so a real page arrives in ascending sync_seq;
        // listAssets then presents it newest-first.
        apply(
            store,
            [
                entry({ syncSeq: 1n, assetId: 'old' }),
                entry({ syncSeq: 3n, assetId: 'mid' }),
                entry({ syncSeq: 5n, assetId: 'new' }),
            ],
            cursor(5),
        );
        expect(store.listAssets().map((a) => a.assetId)).toEqual([
            'new',
            'mid',
            'old',
        ]);
    });

    test('a metadata update replaces the record (e.g. awaiting-original flips)', () => {
        const store = new SyncStore();
        apply(
            store,
            [entry({ syncSeq: 1n, assetId: 'x', originalHeld: false })],
            cursor(1),
        );
        expect(store.listAssets()[0].originalHeld).toBe(false);
        apply(
            store,
            [
                entry({
                    syncSeq: 2n,
                    assetId: 'x',
                    kind: ChangeKind.Updated,
                    originalHeld: true,
                }),
            ],
            cursor(2),
        );
        expect(store.listAssets()).toHaveLength(1);
        expect(store.listAssets()[0].originalHeld).toBe(true);
    });

    test('a tombstone removes the asset', () => {
        const store = new SyncStore();
        apply(store, [entry({ syncSeq: 1n, assetId: 'x' })], cursor(1));
        apply(
            store,
            [entry({ syncSeq: 2n, assetId: 'x', kind: ChangeKind.Deleted })],
            cursor(2),
        );
        expect(store.listAssets()).toHaveLength(0);
    });
});

describe('anti-rewind (download-sync client rule)', () => {
    test('a page regressing below the album high-water is surfaced, not applied', () => {
        const store = new SyncStore();
        apply(store, [entry({ syncSeq: 5n })], cursor(5));
        expect(() => apply(store, [entry({ syncSeq: 3n })], cursor(3))).toThrow(
            SyncRewindError,
        );
        // Store + cursor untouched by the rejected page.
        expect(store.listAssets()).toHaveLength(1);
        expect(store.cursor).toBe(cursor(5));
    });

    test('equal sync_seq is a rewind (must strictly increase)', () => {
        const store = new SyncStore();
        apply(store, [entry({ syncSeq: 5n })], cursor(5));
        expect(() => apply(store, [entry({ syncSeq: 5n })], cursor(5))).toThrow(
            SyncRewindError,
        );
    });

    test('high-water is per-album — another album is unaffected', () => {
        const store = new SyncStore();
        apply(store, [entry({ syncSeq: 9n, albumId: 'a' })], cursor(9));
        // Album b starting at 1 is fine even though a is at 9.
        apply(
            store,
            [entry({ syncSeq: 1n, albumId: 'b', assetId: 'b1' })],
            cursor(10),
        );
        expect(store.listAssets()).toHaveLength(2);
    });

    test('an in-page regression rejects the whole page (no partial application)', () => {
        const store = new SyncStore();
        expect(() =>
            apply(
                store,
                [
                    entry({ syncSeq: 2n, assetId: 'ok' }),
                    entry({ syncSeq: 1n, assetId: 'bad' }),
                ],
                cursor(2),
            ),
        ).toThrow(SyncRewindError);
        expect(store.listAssets()).toHaveLength(0);
        expect([...store.cursor]).toEqual([]);
    });
});

describe('sync epochs', () => {
    test('only a higher epoch resets the marks, over a reload too', () => {
        const before = new SyncStore();
        apply(before, [entry({ syncSeq: 5n })], cursor(5));
        const store = new SyncStore();
        store.restore(before.snapshot());

        for (const epoch of [0n, 1n]) {
            expect(() => store.beginResync(epoch)).toThrow(SyncEpochError);
        }
        expect(() =>
            store.applyPage(
                {
                    entries: [entry({ syncSeq: 9n })],
                    nextCursor: cursor(9),
                    hasMore: false,
                    syncEpoch: 2n,
                },
                new Map(),
            ),
        ).toThrow(SyncEpochError);
        expect(() => apply(store, [entry({ syncSeq: 3n })], cursor(3))).toThrow(
            SyncRewindError,
        );
        expect(store.isBehind(2n)).toBe(true);

        store.beginResync(2n);
        expect(store.cursor).toBe('');
        expect(store.isResyncing).toBe(true);
        expect(store.listAssets()).toHaveLength(1);
    });
});

test('an unsigned protocol date stops nothing', () => {
    const store = new SyncStore();
    apply(
        store,
        [
            entry({ syncSeq: 1n, assetId: 'ok' }),
            entry({
                syncSeq: 2n,
                assetId: 'later',
                protocolVersion: '2999-01-01',
            }),
        ],
        cursor(2),
    );
    expect(store.listAssets()).toHaveLength(2);
});

// The `ChangeKind.Unspecified` case this file used to cover is gone with the proto enum that
// made it possible: a proto3 enum defaults to 0 when the field is absent, so an unset kind
// arrived at the store looking like a value. On the REST feed the kind is a closed string enum
// and an unknown one is refused by `decodeSyncResponse` at the transport boundary — see
// `wire.test.ts`, `an unknown change kind or blob role is refused`. The guarantee moved
// earlier; it did not go away.

describe('album summaries', () => {
    test('counts live members and drops an album once emptied', () => {
        const store = new SyncStore();
        apply(
            store,
            [
                entry({ syncSeq: 1n, albumId: 'a', assetId: 'a1' }),
                entry({ syncSeq: 2n, albumId: 'a', assetId: 'a2' }),
                entry({ syncSeq: 3n, albumId: 'b', assetId: 'b1' }),
            ],
            cursor(3),
        );
        expect(store.getAlbum('a')?.assetCount).toBe(2);
        expect(store.getAlbum('b')?.assetCount).toBe(1);
        expect(store.assetsForAlbum('a').map((x) => x.assetId)).toEqual([
            'a2',
            'a1',
        ]);

        apply(
            store,
            [
                entry({
                    syncSeq: 4n,
                    albumId: 'a',
                    assetId: 'a1',
                    kind: ChangeKind.Deleted,
                }),
                entry({
                    syncSeq: 5n,
                    albumId: 'a',
                    assetId: 'a2',
                    kind: ChangeKind.Deleted,
                }),
            ],
            cursor(5),
        );
        expect(store.getAlbum('a')).toBeNull();
        expect(store.albums().map((s) => s.albumId)).toEqual(['b']);
    });
});

describe('snapshot / restore', () => {
    test('round-trips state, cursor and high-water; rewind still detected after restore', () => {
        const store = new SyncStore();
        apply(
            store,
            [
                entry({
                    syncSeq: 7n,
                    albumId: 'a',
                    assetId: 'a1',
                    originalHeld: false,
                }),
                entry({
                    syncSeq: 2n,
                    albumId: 'b',
                    assetId: 'b1',
                    blobs: {
                        original: {
                            ciphertextHash: 'h',
                            role: BlobRole.Original,
                            size: 42n,
                        },
                        derivatives: [],
                    },
                }),
            ],
            cursor(9),
        );
        const snap = store.snapshot();

        const restored = new SyncStore();
        restored.restore(snap);
        expect(restored.listAssets()).toHaveLength(2);
        expect(restored.cursor).toBe(cursor(9));
        expect(restored.getAlbum('a')?.assetCount).toBe(1);
        expect(
            restored.listAssets().find((a) => a.assetId === 'b1')?.original
                ?.size,
        ).toBe(42n);
        // High-water survived: album a is at 7, so a regressing page is still refused.
        expect(() =>
            apply(restored, [entry({ syncSeq: 4n, albumId: 'a' })], cursor(4)),
        ).toThrow(SyncRewindError);
    });

    test('snapshot is JSON-serializable (bigints as decimal strings)', () => {
        const store = new SyncStore();
        apply(store, [entry({ syncSeq: 9000000000n })], cursor(1));
        const json = JSON.stringify(store.snapshot());
        expect(json).toContain('9000000000');
    });
});
