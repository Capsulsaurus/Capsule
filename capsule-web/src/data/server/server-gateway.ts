/**
 * The real `CapsuleGateway`: the web client's key-free read path.
 *
 * It consumes the `capsule.sync.v1` feed over gRPC-web, validates-then-applies each page
 * into the client-side `SyncStore` (the browser's `library.sqlite` analogue), persists the
 * snapshot, and answers the gateway's read queries from that store. There is no server-side
 * query surface and the server decrypts nothing (api-surfaces design doc): the feed carries opaque manifests,
 * ciphertext metadata and blob content addresses, and the browser holds no album keys.
 *
 * Consequently the queries return KEY-FREE SHELLS. What is real and honest here: asset and
 * album ids, per-album membership and counts, the derived awaiting-original state, blob
 * content addresses, and change recency (`sync_seq`). What lives in encrypted metadata and
 * is therefore ABSENT: display titles, cover art, capture dates, pixel dimensions, LQIP
 * placeholders, locations, durations, and any renderable imagery (blobs are ciphertext with
 * no in-browser decrypt path yet — gateway.ts defers that wasm boundary). Those display
 * fields are filled with safe placeholders and documented here; they light up
 * once a wasm decode/verify boundary lands beneath this gateway. Retiring the
 * legacy server-side query surface required query PARITY on this real path — which the key-free
 * shells provide for the aggregate UI — not decrypted content; that surface is now removed.
 */

import type { Album, Asset } from '@/domain';
import { getAccessToken, getAccountId } from '@/lib/auth';
import type { CapsuleGateway } from '../gateway';
import { type ChainReader, WasmChainReader } from './sync/chain';
import { IndexedDbPersistence, type SyncPersistence } from './sync/persistence';
import { type AlbumSummary, type AssetRecord, SyncStore } from './sync/store';
import {
    RestSyncTransport,
    type SyncTransport,
    SyncTransportError,
} from './sync/transport';
import type { SyncEntry, SyncResponse } from './sync/wire';

/**
 * The API origin. The transport appends `/v1/sync`.
 *
 * It used to be the server *root* rather than a versioned prefix, because gRPC addresses a
 * method by its fully-qualified path and native tonic clients discard any path on the endpoint
 * URI — so a prefixed mount was unreachable from them, and versioning rode the proto package
 * (`capsule.sync.v1`) instead of the URL. With the feed on REST the version is back in
 * the path, where a person reading a request log can see it.
 */
const API_BASE = import.meta.env.PUBLIC_API_URL ?? 'http://localhost:3000';
/** What the server answers a cursor from before the library's sync epoch moved. */
const CURSOR_STALE = 'error.sync.cursor_stale';
/** Page size requested from the feed (the server clamps to its own max). */
const PAGE_SIZE = 256;
/** Bound the initial catch-up so a hostile/huge feed cannot spin forever in one pass. */
const MAX_PAGES_PER_SYNC = 1000;

/** Everything the gateway composes; injectable so it is testable without a live server. */
export interface ServerGatewayDeps {
    transport: SyncTransport;
    store: SyncStore;
    persistence: SyncPersistence;
    chain: ChainReader;
}

export class ServerGateway implements CapsuleGateway {
    private readonly transport: SyncTransport;
    private readonly store: SyncStore;
    private readonly persistence: SyncPersistence;
    private readonly chain: ChainReader;
    /** Cached hydrate + first-sync pass, so concurrent reads share one bring-up. */
    private ready: Promise<void> | null = null;

    constructor(deps: ServerGatewayDeps) {
        this.transport = deps.transport;
        this.store = deps.store;
        this.persistence = deps.persistence;
        this.chain = deps.chain;
    }

    async listAssets(): Promise<Asset[]> {
        await this.ensureReady();
        return this.store.listAssets().map(toAsset);
    }

    async listAlbums(): Promise<Album[]> {
        await this.ensureReady();
        return this.store.albums().map(toAlbum);
    }

    async getAlbum(id: string): Promise<Album | null> {
        await this.ensureReady();
        const summary = this.store.getAlbum(id);
        return summary ? toAlbum(summary) : null;
    }

    async getAlbumAssets(albumId: string): Promise<Asset[]> {
        await this.ensureReady();
        return this.store.assetsForAlbum(albumId).map(toAsset);
    }

    /**
     * Force a fresh feed pull (e.g. a user-driven refresh). Safe to call repeatedly; the
     * store's anti-rewind guard rejects a hostile rewind rather than corrupting state.
     */
    async refresh(): Promise<void> {
        await this.ensureReady();
        await this.sync();
    }

    /** Hydrate from persistence once, then run a best-effort first sync pass. */
    private ensureReady(): Promise<void> {
        if (!this.ready) {
            this.ready = this.bringUp();
        }
        return this.ready;
    }

    private async bringUp(): Promise<void> {
        try {
            const snapshot = await this.persistence.load();
            if (snapshot) {
                this.store.restore(snapshot);
            }
        } catch (err) {
            console.warn('sync store: failed to load persisted snapshot', err);
        }
        // A first sync failure (offline / no backend) must not blank the UI — the queries
        // still serve whatever was hydrated (possibly empty). Surfacing is the UI's job.
        await this.sync();
    }

    /**
     * The page after the store's cursor. When the server moved the library to a higher sync
     * epoch, whether it refuses the cursor or answers in that epoch, the store starts over and
     * this is the feed's first page.
     */
    private async pull(): Promise<SyncResponse> {
        try {
            const page = await this.transport.sync({
                cursor: this.store.cursor,
                pageSize: PAGE_SIZE,
            });
            if (!this.store.isBehind(page.syncEpoch)) {
                return page;
            }
        } catch (error) {
            const stale =
                error instanceof SyncTransportError &&
                error.errorCode === CURSOR_STALE;
            if (!stale) {
                throw error;
            }
        }
        const first = await this.transport.sync({
            cursor: '',
            pageSize: PAGE_SIZE,
        });
        this.store.beginResync(first.syncEpoch);
        console.warn(
            `sync: the library moved to epoch ${first.syncEpoch}; reading the feed again`,
        );
        return first;
    }

    /**
     * The chain head each entry serves, and the assets whose entry must not replace what is held.
     * Only a resync has any of those: outside one the high-water marks order the feed.
     */
    private async judge(
        entries: SyncEntry[],
    ): Promise<{ heads: Map<string, string>; kept: Set<string> }> {
        const heads = new Map<string, string>();
        const kept = new Set<string>();
        for (const entry of entries) {
            const head = await this.chain.head(entry);
            if (head !== undefined) {
                heads.set(entry.assetId, head);
            }
            const held = this.store.heldHead(entry.assetId);
            if (
                this.store.isResyncing &&
                held &&
                !(await this.chain.follows(entry, held))
            ) {
                console.warn(
                    `sync: the served entry of ${entry.assetId} does not follow what is held; it is kept out`,
                );
                kept.add(entry.assetId);
            }
        }
        return { heads, kept };
    }

    /** Pull feed pages from the persisted cursor until caught up, applying + persisting. */
    private async sync(): Promise<void> {
        try {
            for (let page = 0; page < MAX_PAGES_PER_SYNC; page++) {
                const response = await this.pull();
                const { heads, kept } = await this.judge(response.entries);
                // Throws on rewind / structural — leaves the store intact.
                this.store.applyPage(response, heads, kept);
                await this.persistence.save(this.store.snapshot());
                if (!response.hasMore) {
                    break;
                }
            }
        } catch (err) {
            if (err instanceof SyncTransportError) {
                console.warn(
                    `sync feed unavailable (HTTP ${err.httpStatus}${err.errorCode ? ` / ${err.errorCode}` : ''}): ${err.message}`,
                );
                return;
            }
            // Validation failures (rewind / structural) are surfaced: they
            // indicate a malicious or buggy server, per the sync doc's client rules.
            console.error('sync feed rejected a page', err);
        }
    }
}

/**
 * The gateway of whichever account is signed in, one {@link ServerGateway} each.
 *
 * What a gateway holds is what its account's feed may not go back on, so no account reads or writes
 * another's, and signing out clears none of it: the account that comes back is held to the epoch and
 * the marks it left. With nobody signed in there is nothing to show and nothing is asked.
 */
export class AccountGateway implements CapsuleGateway {
    private readonly gateways = new Map<string, ServerGateway>();

    constructor(
        private readonly account: () => string | null,
        private readonly open: (account: string) => ServerGateway,
    ) {}

    async listAssets(): Promise<Asset[]> {
        return (await this.current()?.listAssets()) ?? [];
    }

    async listAlbums(): Promise<Album[]> {
        return (await this.current()?.listAlbums()) ?? [];
    }

    async getAlbum(id: string): Promise<Album | null> {
        return (await this.current()?.getAlbum(id)) ?? null;
    }

    async getAlbumAssets(albumId: string): Promise<Asset[]> {
        return (await this.current()?.getAlbumAssets(albumId)) ?? [];
    }

    private current(): ServerGateway | undefined {
        const account = this.account();
        if (account === null) {
            return undefined;
        }
        let gateway = this.gateways.get(account);
        if (!gateway) {
            gateway = this.open(account);
            this.gateways.set(account, gateway);
        }
        return gateway;
    }
}

/** Map a key-free asset record to the UI's display shape (placeholders where encrypted). */
function toAsset(record: AssetRecord): Asset {
    return {
        id: record.assetId,
        // Blobs are ciphertext with no in-browser decrypt path yet — no renderable URL.
        url: '',
        thumbnailUrl: '',
        // The only envelope-visible date is the album protocol pin (NOT capture time).
        date: protocolDate(record.protocolVersion),
        type: deriveType(record),
        // duration / location live in encrypted metadata — absent key-free.
        location: undefined,
        duration: undefined,
        // Pixel dimensions live in encrypted metadata; 1×1 keeps justified layout finite.
        width: 1,
        height: 1,
        pending: record.originalHeld ? undefined : true,
    };
}

/** Map a key-free album summary to the UI's display shape. */
function toAlbum(summary: AlbumSummary): Album {
    return {
        id: summary.albumId,
        // Display title lives in encrypted album metadata — absent key-free.
        title: '',
        // Cover art is a ciphertext blob — no renderable URL key-free.
        coverUrl: '',
        // The one honest, key-free album fact: live membership count.
        assetCount: summary.assetCount,
    };
}

/**
 * The media kind, which a key-free client cannot know.
 *
 * This used to guess from the gRPC feed's per-blob `format` string. The REST feed does not carry
 * one, and its absence is the point rather than an omission: a MIME type is plaintext media
 * metadata about an encrypted blob, and a key-free server holding it is exactly what the upload
 * envelope contract forbids. So the guess is gone with the field it read.
 *
 * Everything therefore renders as the neutral shell until a key-holding client decrypts the
 * metadata blob and says otherwise. A wrong badge on a video is a worse answer than no badge.
 */
function deriveType(_record: AssetRecord): Asset['type'] {
    return 'image';
}

/** Parse an album protocol pin (`YYYY-MM-DD`) to a UTC date; epoch on a malformed pin. */
function protocolDate(protocolVersion: string): Date {
    const date = new Date(`${protocolVersion}T00:00:00Z`);
    return Number.isNaN(date.getTime()) ? new Date(0) : date;
}

/**
 * Build the browser-backed gateway: REST transport → in-memory store → IndexedDB
 * persistence, one of each per account, with the bearer token pulled from the auth token store.
 * Called from `../index.ts`; all DOM/network access is lazy, so import + construction are
 * side-effect free.
 */
export function createBrowserServerGateway(): CapsuleGateway {
    return new AccountGateway(getAccountId, (account) => {
        // A pull still running when another account signs in must not go on with its token.
        const accessToken = () =>
            getAccountId() === account ? getAccessToken() : null;
        return new ServerGateway({
            transport: new RestSyncTransport({
                baseUrl: API_BASE,
                accessToken,
            }),
            store: new SyncStore(),
            persistence: new IndexedDbPersistence(account),
            chain: new WasmChainReader(API_BASE, accessToken),
        });
    });
}
