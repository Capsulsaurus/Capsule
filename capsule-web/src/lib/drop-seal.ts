// Client-side guest-drop sealing surface.
//
// Thin wrapper over the `capsule-wasm` module (built by `mise run build-wasm`). All the drop
// crypto — fresh per-asset key `K`, STREAM encryption, and KEM-encapsulation of `K` to the link's
// Drop Key — runs here in the browser: the URL `#{drop_pubkey}` fragment, the file's name and any
// passphrase never reach the server (SSoT: the Web Upload design doc). The wasm side is byte-identical to the Rust
// core, proven by the cross-language KAT in `drop-seal.test.ts`.
//
// This surface is deliberately **contribute-only**: it can seal a drop, but there is no way to
// open/decrypt one — only the album owner's native client, holding the Drop Key private half, can
// adopt.

import {
    type DropPassphraseProof,
    dropPassphraseVerifier,
    proveDropPassphrase,
    proveDropPassphraseDerand,
    sealDrop,
    sealDropDerand,
    type WasmPassphraseProof,
    type WasmSealedDrop,
} from '@/generated/wasm/capsule_wasm';
import type { DropPassphraseParams } from './drop-fragment';

export {
    dropPassphraseVerifier,
    proveDropPassphraseDerand,
    sealDrop,
    sealDropDerand,
};

/**
 * A sealed drop, projected into exactly the wire shapes the drop endpoints expect. `size` is the
 * drop session's declared ciphertext length; `descriptor` is the unsigned `DropDescriptor` (hex
 * ciphertext hash, base64 nonce prefix and `kem_ct`); `ciphertext` is the STREAM ciphertext the
 * uploader streams in chunks.
 */
export interface SealedDropWire {
    size: number;
    descriptor: {
        content_type: string;
        plaintext_size: number;
        chunk_size: number;
        nonce_prefix: string;
        ciphertext_hash: string;
        kem_ct: string;
    };
    ciphertext: Uint8Array;
}

/**
 * Stable machine error codes the wasm seal surface throws (as `Error.message`). Kept in sync with
 * `capsule-wasm/src/lib.rs::err`; the uploader/route map each to an i18n catalog key.
 */
export type DropSealCode = 'malformed' | 'seal_failed';

/** Extract the stable code from a thrown wasm seal error (its `Error.message`). */
export function dropSealCode(error: unknown): DropSealCode | 'unknown' {
    const message = error instanceof Error ? error.message : String(error);
    switch (message) {
        case 'malformed':
        case 'seal_failed':
            return message;
        default:
            return 'unknown';
    }
}

/** Project a live `WasmSealedDrop` into the plain wire object, freeing the wasm handle. */
function toWire(sealed: WasmSealedDrop): SealedDropWire {
    const wire: SealedDropWire = {
        size: sealed.ciphertextLen(),
        descriptor: {
            content_type: sealed.contentType(),
            plaintext_size: sealed.plaintextSize(),
            chunk_size: sealed.chunkSize(),
            nonce_prefix: sealed.noncePrefixB64(),
            ciphertext_hash: sealed.ciphertextHashHex(),
            kem_ct: sealed.kemCtB64(),
        },
        // Copy the ciphertext out before freeing the wasm-owned handle.
        ciphertext: sealed.ciphertext(),
    };
    sealed.free();
    return wire;
}

/**
 * Seal one asset for a guest drop: STREAM-encrypt under a fresh `K` and encapsulate `K` and the
 * file's name to the link's Drop Key public half, for the link `opaqueId` alone. Throws (as
 * `Error.message`) `seal_failed` on a malformed Drop Key.
 */
export function sealAsset(
    plaintext: Uint8Array,
    dropPubkey: Uint8Array,
    opaqueId: string,
    contentType: string,
    filename: string | null,
): SealedDropWire {
    return toWire(
        sealDrop(plaintext, dropPubkey, opaqueId, contentType, filename),
    );
}

/** Project a live proof into the request's shape, freeing the wasm handle. */
export function toWireProof(proof: WasmPassphraseProof): DropPassphraseProof {
    const wire = {
        sent_at: proof.sentAt,
        nonce: proof.nonceB64,
        mac: proof.macB64,
    };
    proof.free();
    return wire;
}

/**
 * How far this browser's clock may sit from the server's before a refused proof is worth making
 * again. The server allows five minutes; a smaller difference did not cause the refusal.
 */
const CLOCK_SLACK_SECONDS = 4 * 60;

/**
 * Makes the proofs a passphrase-gated link asks for, one per file. The passphrase and the value
 * derived from it stay in here; the derivation is slow on purpose, so it runs once.
 */
export class PassphraseProver {
    readonly #verifier: string;
    readonly #opaqueId: string;
    readonly #now: () => number;
    /** Seconds to add to this browser's clock to get the server's. */
    #offset = 0;

    constructor(
        opaqueId: string,
        passphrase: string,
        params: DropPassphraseParams,
        now: () => number = Date.now,
    ) {
        this.#opaqueId = opaqueId;
        this.#now = now;
        this.#verifier = dropPassphraseVerifier(
            passphrase,
            params.saltHex,
            params.memKib,
            params.tCost,
            params.pCost,
        );
    }

    /** A fresh proof. The server admits each one once. */
    prove(): DropPassphraseProof {
        const sentAt = Math.floor(this.#now() / 1000) + this.#offset;
        return toWireProof(
            proveDropPassphrase(this.#verifier, this.#opaqueId, sentAt),
        );
    }

    /**
     * Learn the server's clock from the `server_time` of a refusal. Returns whether the proof was
     * far enough off for that to be why it was refused, so whether another is worth sending.
     */
    resync(serverTime: number): boolean {
        const offset = serverTime - Math.floor(this.#now() / 1000);
        const moved = Math.abs(offset - this.#offset) > CLOCK_SLACK_SECONDS;
        if (moved) this.#offset = offset;
        return moved;
    }
}
