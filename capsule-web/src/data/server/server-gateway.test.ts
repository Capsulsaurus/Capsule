import { describe, expect, test } from 'bun:test';

import { AccountGateway, ServerGateway } from './server-gateway';
import type { ChainReader } from './sync/chain';
import { MemoryPersistence } from './sync/persistence';
import { SyncStore } from './sync/store';
import type { SyncTransport } from './sync/transport';
import { SyncTransportError } from './sync/transport';
import {
    BlobRole,
    ChangeKind,
    type SyncEntry,
    type SyncResponse,
} from './sync/wire';

const PROTOCOL = '2026-07-11';

function entry(overrides: Partial<SyncEntry> & { syncSeq: bigint }): SyncEntry {
    return {
        albumId: 'album-a',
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

/** A scripted transport: each call shifts the next page; empty page once drained. */
class ScriptedTransport implements SyncTransport {
    public calls = 0;
    constructor(private readonly pages: SyncResponse[]) {}
    sync(): Promise<SyncResponse> {
        this.calls += 1;
        const page = this.pages.shift();
        return Promise.resolve(
            page ?? {
                entries: [],
                nextCursor: '',
                hasMore: false,
                syncEpoch: 1n,
            },
        );
    }
}

/**
 * A chain spelled out: a record names every one before it, as `a>b>c`, so `a>b` follows `a`. The
 * real rule is `capsule-core`'s and is tested in `capsule-wasm`.
 */
const spelledChain: ChainReader = {
    head: async (entry) => entry.manifestCbor,
    follows: async (entry, held) =>
        entry.manifestCbor === held.hash
            ? held.deleted === (entry.kind === ChangeKind.Deleted)
            : (entry.manifestCbor ?? '').startsWith(`${held.hash}>`),
};

/** A transport that always fails, simulating offline / no backend. */
class FailingTransport implements SyncTransport {
    sync(): Promise<SyncResponse> {
        return Promise.reject(
            new SyncTransportError(
                503,
                'error.sync.unavailable',
                'unavailable',
            ),
        );
    }
}

function makeGateway(
    transport: SyncTransport,
    persistence = new MemoryPersistence(),
) {
    return {
        gateway: new ServerGateway({
            transport,
            store: new SyncStore(),
            persistence,
            chain: spelledChain,
        }),
        persistence,
    };
}

describe('ServerGateway — key-free shells', () => {
    test('maps synced assets to display shells', async () => {
        const { gateway } = makeGateway(
            new ScriptedTransport([
                {
                    entries: [
                        entry({
                            syncSeq: 1n,
                            assetId: 'photo',
                            originalHeld: false,
                            blobs: {
                                original: {
                                    ciphertextHash: 'h',
                                    role: BlobRole.Original,
                                    size: 10n,
                                },
                                derivatives: [],
                            },
                        }),
                    ],
                    nextCursor: 'cursor-1',
                    hasMore: false,
                    syncEpoch: 1n,
                },
            ]),
        );

        const assets = await gateway.listAssets();
        expect(assets).toHaveLength(1);
        const asset = assets[0];
        expect(asset.id).toBe('photo');
        // Key-free: no renderable URL, no LQIP, placeholder dimensions.
        expect(asset.url).toBe('');
        expect(asset.width).toBe(1);
        expect(asset.height).toBe(1);
        // The media kind is *not* a key-free fact any more, and that is the REST feed being
        // stricter than the gRPC one: a MIME type is plaintext metadata about an encrypted
        // blob, so the field the old guess read is gone and everything is the neutral shell.
        expect(asset.type).toBe('image');
        expect(asset.pending).toBe(true);
        expect(asset.date.getTime()).toBe(Date.parse('2026-07-11T00:00:00Z'));
    });

    test('exposes album membership counts and resolves a single album', async () => {
        const { gateway } = makeGateway(
            new ScriptedTransport([
                {
                    entries: [
                        entry({ syncSeq: 1n, albumId: 'a', assetId: 'a1' }),
                        entry({ syncSeq: 2n, albumId: 'a', assetId: 'a2' }),
                        entry({ syncSeq: 3n, albumId: 'b', assetId: 'b1' }),
                    ],
                    nextCursor: 'cursor-3',
                    hasMore: false,
                    syncEpoch: 1n,
                },
            ]),
        );

        const albums = await gateway.listAlbums();
        expect(albums.map((x) => x.id).sort()).toEqual(['a', 'b']);
        const a = await gateway.getAlbum('a');
        expect(a?.assetCount).toBe(2);
        expect(a?.title).toBe(''); // display name is encrypted — absent key-free
        expect(await gateway.getAlbum('missing')).toBeNull();
        expect((await gateway.getAlbumAssets('a')).map((x) => x.id)).toEqual([
            'a2',
            'a1',
        ]);
    });
});

describe('ServerGateway — persistence', () => {
    test('a fresh gateway resumes from the persisted snapshot', async () => {
        const shared = new MemoryPersistence();
        const first = makeGateway(
            new ScriptedTransport([
                {
                    entries: [entry({ syncSeq: 1n, assetId: 'x' })],
                    nextCursor: 'cursor-1',
                    hasMore: false,
                    syncEpoch: 1n,
                },
            ]),
            shared,
        );
        expect(await first.gateway.listAssets()).toHaveLength(1);

        // A second gateway over the same persistence, but a transport that returns nothing
        // new, must still see the asset from the restored snapshot.
        const second = makeGateway(new ScriptedTransport([]), shared);
        expect(await second.gateway.listAssets()).toHaveLength(1);
    });
});

describe('ServerGateway — resilience', () => {
    test('a transport failure serves the hydrated store without throwing', async () => {
        const { gateway } = makeGateway(new FailingTransport());
        // No backend reachable: queries resolve to empty rather than rejecting.
        expect(await gateway.listAssets()).toEqual([]);
        expect(await gateway.listAlbums()).toEqual([]);
    });

    test('bring-up runs once and is shared across concurrent reads', async () => {
        const transport = new ScriptedTransport([
            {
                entries: [entry({ syncSeq: 1n })],
                nextCursor: 'cursor-1',
                hasMore: false,
                syncEpoch: 1n,
            },
        ]);
        const { gateway } = makeGateway(transport);
        await Promise.all([
            gateway.listAssets(),
            gateway.listAlbums(),
            gateway.getAlbum('album-a'),
        ]);
        // A single short page (< PAGE_SIZE) ends the catch-up in one call; bring-up is
        // shared across the concurrent reads rather than re-run per query.
        expect(transport.calls).toBe(1);
    });
});

describe('ServerGateway — a library moved to another sync epoch', () => {
    /** Answers each cursor with what the script holds for it, in turn. */
    class CursorTransport implements SyncTransport {
        public asked: string[] = [];
        constructor(
            private readonly answers: Record<
                string,
                (SyncResponse | SyncTransportError)[]
            >,
        ) {}
        sync(request: { cursor?: string }): Promise<SyncResponse> {
            const cursor = request.cursor ?? '';
            this.asked.push(cursor);
            const answer = this.answers[cursor]?.shift();
            return answer === undefined || answer instanceof SyncTransportError
                ? Promise.reject(answer)
                : Promise.resolve(answer);
        }
    }

    const page = (
        syncEpoch: bigint,
        nextCursor: string,
        entries: SyncEntry[],
        hasMore = false,
    ): SyncResponse => ({ entries, nextCursor, hasMore, syncEpoch });
    const stale = new SyncTransportError(409, 'error.sync.cursor_stale', '');
    const record = (
        assetId: string,
        syncSeq: bigint,
        manifestCbor: string,
        kind = ChangeKind.Updated,
    ) => entry({ assetId, syncSeq, manifestCbor, kind });

    /** `gone` was deleted here, `edited` edited twice, `lost` is one the rebuild lost. */
    const held = page(1n, 'c1', [
        record('gone', 1n, 'g1>g2', ChangeKind.Deleted),
        record('edited', 2n, 'e1>e2'),
        record('lost', 3n, 'l1'),
    ]);
    const ids = async (gateway: ServerGateway) =>
        (await gateway.listAssets()).map((asset) => asset.id).sort();

    test('the feed is read again and only what follows the held heads applies', async () => {
        for (const moved of [
            stale,
            page(2n, 'c9', [record('new', 4n, 'n1')]),
        ]) {
            const persistence = new MemoryPersistence();
            const transport = new CursorTransport({
                '': [held, page(2n, 'r1', [record('gone', 1n, 'g1')], true)],
                c1: [moved],
                r1: [
                    page(2n, 'r2', [
                        record('edited', 2n, 'e1'),
                        record('new', 3n, 'n1'),
                    ]),
                ],
                r2: [page(2n, 'r3', [record('edited', 5n, 'e1>e2>e3')])],
            });
            const { gateway } = makeGateway(transport, persistence);
            expect(await ids(gateway)).toEqual(['edited', 'lost']);

            await gateway.refresh();
            expect(transport.asked).toEqual(['', 'c1', '', 'r1']);
            // The delete stands, and so does the asset the rebuild lost.
            expect(await ids(gateway)).toEqual(['edited', 'lost', 'new']);
            const snapshot = await persistence.load();
            expect(snapshot?.heads.edited.hash).toBe('e1>e2');
            expect(snapshot?.heads.gone).toEqual({
                hash: 'g1>g2',
                deleted: true,
            });
            expect(snapshot?.resyncing).toBe(false);

            await gateway.refresh();
            expect((await persistence.load())?.heads.edited.hash).toBe(
                'e1>e2>e3',
            );
        }
    });

    test('an epoch that does not rise resets nothing', async () => {
        const persistence = new MemoryPersistence();
        const { gateway } = makeGateway(
            new CursorTransport({
                '': [held, page(1n, 'r1', [record('gone', 1n, 'g1')])],
                c1: [stale],
            }),
            persistence,
        );
        await gateway.refresh();
        expect(await ids(gateway)).toEqual(['edited', 'lost']);
        expect((await persistence.load())?.cursor).toBe('c1');
    });
});

describe('AccountGateway — two accounts in one browser', () => {
    test('each reads its own library, and the one that comes back is held to its marks', async () => {
        const page = (syncEpoch: bigint, assetId: string): SyncResponse => ({
            entries: [entry({ syncSeq: 5n, assetId })],
            nextCursor: `after-${assetId}`,
            hasMore: false,
            syncEpoch,
        });
        const feeds: Record<string, SyncResponse[]> = {
            // The second pull of `ada` serves an epoch below the one it was in.
            ada: [page(7n, 'adas'), page(6n, 'rolled-back')],
            bea: [page(1n, 'beas')],
        };
        const rows = new Map<string, MemoryPersistence>();
        let signedIn: string | null = 'ada';
        // A page load: the memory is gone, and the browser's database is not.
        const load = () =>
            new AccountGateway(
                () => signedIn,
                (account) => {
                    const row = rows.get(account) ?? new MemoryPersistence();
                    rows.set(account, row);
                    return makeGateway(
                        new ScriptedTransport(feeds[account]),
                        row,
                    ).gateway;
                },
            );
        const ids = async (gateway: AccountGateway) =>
            (await gateway.listAssets()).map((asset) => asset.id);

        let gateway = load();
        expect(await ids(gateway)).toEqual(['adas']);
        signedIn = null;
        expect(await ids(gateway)).toEqual([]);
        expect(await gateway.getAlbum('album-a')).toBeNull();

        // A lower epoch than the other account's is no rewind of this one's.
        signedIn = 'bea';
        expect(await ids(gateway)).toEqual(['beas']);
        gateway = load();
        expect(await ids(gateway)).toEqual(['beas']);

        signedIn = 'ada';
        expect(await ids(gateway)).toEqual(['adas']);
        expect((await rows.get('ada')?.load())?.epoch).toBe('7');
        expect((await rows.get('bea')?.load())?.epoch).toBe('1');
    });
});
