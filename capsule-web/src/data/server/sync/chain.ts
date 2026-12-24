/**
 * Where a feed entry stands in its asset's chain, as the store asks it.
 *
 * A server that rebuilt its index renumbers everything, so for one pass over the feed the
 * high-water marks order nothing. The chain does: each record names the one before it. The rule is
 * `capsule-core`'s, the one the native clients judge by, and runs in the wasm module.
 */

import { ResyncedEntry, servedHead } from '@/generated/wasm/capsule_wasm';
import { initWasm, openApi } from '@/lib/wasm';
import { syncError } from './transport';
import { ChangeKind, type SyncEntry } from './wire';

/** The chain head held for one asset, and whether it deleted the asset here. */
export interface HeldHead {
    /** The record's SHA-256, lowercase hex. */
    hash: string;
    deleted: boolean;
}

export interface ChainReader {
    /** The head an entry serves, or `undefined` for one that carries no record of its asset. */
    head(entry: SyncEntry): Promise<string | undefined>;
    /** Whether an entry of a resync is, or descends from, the head held for its asset. */
    follows(entry: SyncEntry, held: HeldHead): Promise<boolean>;
}

/** The chain rule over the wasm module, reading earlier records from the server. */
export class WasmChainReader implements ChainReader {
    constructor(
        private readonly baseUrl: string,
        private readonly accessToken: () => string | null,
    ) {}

    async head(entry: SyncEntry): Promise<string | undefined> {
        await initWasm();
        return servedHead(entry.assetId, entry.manifestCbor ?? '');
    }

    async follows(entry: SyncEntry, held: HeldHead): Promise<boolean> {
        const api = await openApi(
            this.baseUrl,
            this.accessToken() ?? undefined,
        );
        const judged = new ResyncedEntry(
            entry.assetId,
            entry.manifestCbor,
            entry.kind === ChangeKind.Deleted,
            entry.purged,
        );
        judged.against(held.hash, held.deleted);
        try {
            return await api.follows(judged);
        } catch (error) {
            throw syncError(error);
        }
    }
}
