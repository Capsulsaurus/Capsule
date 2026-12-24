// Client-side share-link open surface.
//
// Thin wrapper over the `capsule-wasm` module (built by `mise run build-wasm`). All the
// share-link crypto — the check that the link's own key signed its record, the Argon2id passphrase
// unwrap, link-secret decapsulation, and STREAM blob decryption — runs here in the browser: the URL
// fragment and any passphrase never reach the server (SSoT: the Share Links design doc). The wasm
// side is the Rust issuer's own code, proven by the cross-language KAT in `share-open.test.ts`.

import {
    type CapsuleApi,
    openShareMetadata,
    type SharedMetadataResponse,
    type ShareMetadataView,
    type ShareScope,
} from '@/generated/wasm/capsule_wasm';
import { apiFailure } from './wasm';

export type { ShareScope };

/** One covered asset, as the sealed share metadata record describes it. */
export interface ShareAsset {
    assetId: string;
    /** The ciphertext's content address: the `{hash}` of `/s/{opaque-id}/blob/{hash}`. */
    contentHash: string;
    contentType: string;
    size: number;
}

/** The opened share metadata record: what the viewer lists and decrypts. */
export interface ShareMetadata {
    /** The issuer's RFC 3339 expiry, for display only. */
    expiresAt: string | null;
    assets: ShareAsset[];
}

/**
 * Where loading a share link lands, before any passphrase is asked for.
 *
 * - `unavailable`: the link is not served, or this URL's fragment does not open it. One state on
 *   purpose: a wrong fragment must look like a missing link.
 * - `unusable`: this URL or its record is not one this viewer reads, because the URL was cut off
 *   or an earlier version made the link. Trying again cannot help; only a new link can.
 * - `passphrase`: the record opened; `unlock` opens the link with the passphrase, or throws
 *   `wrong_secret` and can be called again.
 * - `open`: the record opened, and `scope` with it.
 */
export type ShareLoad =
    | { kind: 'unavailable' }
    | { kind: 'unusable' }
    | {
          kind: 'passphrase';
          meta: ShareMetadata;
          unlock: (passphrase: string) => ShareScope;
      }
    | { kind: 'open'; meta: ShareMetadata; scope: ShareScope };

/** Copy what the record lists into plain objects, so nothing of it the caller holds needs
 *  freeing. */
function readMetadata(view: ShareMetadataView): ShareMetadata {
    const assets = view.assets().map((asset) => {
        const record: ShareAsset = {
            assetId: asset.assetId,
            contentHash: asset.contentHash,
            contentType: asset.contentType,
            size: asset.size,
        };
        asset.free();
        return record;
    });
    return { expiresAt: view.expiresAt() ?? null, assets };
}

/**
 * Load a share link the way the server serves it: the metadata record (`GET /s/{opaque_id}`),
 * then the sealed record at its `metadata_hash` (`/s/{opaque_id}/blob/{hash}`), opened here with
 * the fragment, then — for a passphrase link only — the wrapped secret as octets
 * (`/s/{opaque_id}/wrapped-secret`). A link-only link's keys are inside the record.
 *
 * Throws a stable code (`tampered` for a record the link's issuer did not publish), and lets a
 * network failure propagate; every refusal the server makes is `unavailable`.
 */
export async function loadShare(
    api: CapsuleApi,
    opaqueId: string,
    fragment: string,
): Promise<ShareLoad> {
    let served: SharedMetadataResponse;
    let blob: Uint8Array;
    try {
        served = await api.shareMetadata(opaqueId);
        blob = await api.shareRecord(opaqueId, served.metadata_hash);
    } catch (error) {
        return refused(error);
    }

    let view: ShareMetadataView;
    try {
        view = openShareMetadata(blob, opaqueId, fragment);
    } catch (error) {
        const code = shareOpenCode(error);
        if (code === 'wrong_secret') return { kind: 'unavailable' };
        if (code === 'malformed') return { kind: 'unusable' };
        throw error;
    }
    const meta = readMetadata(view);

    // The signed record says whether there is a passphrase; what the server says about it is not
    // read, so it cannot talk a viewer into another answer.
    if (!view.needsPassphrase()) {
        return { kind: 'open', meta, scope: view.unlock() };
    }
    try {
        const wrapped = await api.shareWrappedSecret(opaqueId);
        return {
            kind: 'passphrase',
            meta,
            unlock: (passphrase) => view.unlock(wrapped, passphrase),
        };
    } catch (error) {
        return refused(error);
    }
}

/** What a call the server refused says about the link. Anything but a refusal is thrown on. */
function refused(error: unknown): ShareLoad {
    const failure = apiFailure(error);
    if (failure === null || failure.status < 400) throw error;
    return { kind: 'unavailable' };
}

/**
 * Decrypt one covered asset's ciphertext blob to plaintext, entirely in the browser.
 *
 * `ciphertext` is the bytes of `/s/{opaque-id}/blob/{contentHash}`, held to that address first: an
 * AEAD tag alone does not say which file it is. Throws a stable machine code (`scope_unavailable`,
 * `tampered`, `unsupported`, `malformed`) mapped by {@link shareOpenCode}.
 */
export function decryptShareBlob(
    scope: ShareScope,
    assetId: string,
    ciphertext: Uint8Array,
): Uint8Array<ArrayBuffer> {
    // wasm-bindgen copies the plaintext out of wasm memory (`.slice()`) into a fresh, unshared
    // `ArrayBuffer`, but declares it as a bare `Uint8Array`; narrowing it here is what lets the
    // viewer hand it to `Blob` without a copy.
    return scope.decryptBlob(assetId, ciphertext) as Uint8Array<ArrayBuffer>;
}

/**
 * Stable machine error codes the wasm surface throws (as `Error.message`). Kept in sync with
 * `capsule-wasm/src/lib.rs::err`; the viewer maps each to an i18n catalog key.
 */
export type ShareOpenCode =
    | 'malformed'
    | 'passphrase_required'
    | 'wrong_secret'
    | 'scope_unavailable'
    | 'tampered'
    | 'unsupported';

/** Extract the stable code from a thrown wasm error (its `Error.message`). */
export function shareOpenCode(error: unknown): ShareOpenCode | 'unknown' {
    const message = error instanceof Error ? error.message : String(error);
    switch (message) {
        case 'malformed':
        case 'passphrase_required':
        case 'wrong_secret':
        case 'scope_unavailable':
        case 'tampered':
        case 'unsupported':
            return message;
        default:
            return 'unknown';
    }
}
