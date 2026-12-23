// Cross-language guest-drop Known-Answer Test — the reverse of the share-link KAT.
//
// Here the BROWSER seals. `cargo xtask drop-kat` pins the byte-identical Rust `seal_drop_derand`
// output for fixed inputs; this test drives the
// `capsule-wasm` seal surface with those same inputs and asserts it reproduces the fixture exactly.
// Passing proves the two implementations are byte-identical across the language boundary:
//   • the browser's derandomized seal == Rust's `seal_drop_derand` (descriptor + ciphertext),
//   • the browser's passphrase proof == the committed vector the server's tests also admit,
//   • the production (random) seal is structurally well-formed and hash-bound,
//   • the shipped module cannot be told which nonce to use,
//   • the surface is contribute-only — no drop open/decrypt export exists.
//
// The very bytes proven here are what `capsule-core/tests/drop_adopt_kat.rs` adopts (same fixed
// inputs), closing E2E case 13's browser half at the level the repo runs locally (a live-browser
// run is still owed).
//
// The derandomized seal exists only in the `kat` build of the module (`mise run build-wasm-kat`).
//
// The fixture + wasm are build-time generated (`mise run drop-kat` / `build-wasm`), so this test is
// a pure function of the Rust source — no committed binaries.

import { beforeAll, describe, expect, test } from 'bun:test';
import { readFileSync } from 'node:fs';

import * as wasm from '@/generated/wasm/capsule_wasm';
import initKat, {
    proveDropPassphraseDerand,
    sealDropDerand,
} from '@/generated/wasm-kat/capsule_wasm';
import {
    dropPassphraseVerifier,
    PassphraseProver,
    sealDrop,
    toWireProof,
} from './drop-seal';
import { sha256Hex } from './drop-upload';
import { loadWasm } from './test-server';

interface Fixture {
    dropSeedHex: string;
    dropPubkeyB64: string;
    opaqueId: string;
    contentType: string;
    filename: string;
    plaintextB64: string;
    randomnessHex: string;
    descriptor: {
        contentType: string;
        plaintextSize: number;
        chunkSize: number;
        noncePrefixB64: string;
        ciphertextHashHex: string;
        kemCtB64: string;
    };
    ciphertextB64: string;
}

const fixture: Fixture = JSON.parse(
    readFileSync(
        new URL('../generated/drop-kat.json', import.meta.url),
        'utf8',
    ),
);

/** The one passphrase-proof vector, which the server's tests read too (Web Upload W4). */
const vector: {
    passphrase: string;
    mem_kib: number;
    t_cost: number;
    p_cost: number;
    salt_hex: string;
    verifier_hex: string;
    opaque_id: string;
    sent_at: number;
    nonce_hex: string;
    mac_hex: string;
} = JSON.parse(
    readFileSync(
        new URL(
            '../../../capsule-core/tests/vectors/drop-proof.json',
            import.meta.url,
        ),
        'utf8',
    ),
);

const bytes = (b64: string): Uint8Array<ArrayBuffer> =>
    new Uint8Array(Buffer.from(b64, 'base64'));

beforeAll(async () => {
    await loadWasm();
    await initKat({
        module_or_path: readFileSync(
            new URL(
                '../generated/wasm-kat/capsule_wasm_bg.wasm',
                import.meta.url,
            ),
        ),
    });
});

describe('guest-drop cross-language KAT', () => {
    test('the browser derand seal reproduces the Rust seal byte-for-byte', () => {
        const sealed = sealDropDerand(
            bytes(fixture.plaintextB64),
            bytes(fixture.dropPubkeyB64),
            fixture.opaqueId,
            fixture.contentType,
            fixture.filename,
            fixture.randomnessHex,
        );
        try {
            expect(sealed.contentType()).toBe(fixture.descriptor.contentType);
            expect(sealed.plaintextSize()).toBe(
                fixture.descriptor.plaintextSize,
            );
            expect(sealed.chunkSize()).toBe(fixture.descriptor.chunkSize);
            expect(sealed.noncePrefixB64()).toBe(
                fixture.descriptor.noncePrefixB64,
            );
            expect(sealed.ciphertextHashHex()).toBe(
                fixture.descriptor.ciphertextHashHex,
            );
            // The encapsulated key and the STREAM ciphertext match the Rust core exactly.
            expect(sealed.kemCtB64()).toBe(fixture.descriptor.kemCtB64);
            expect(new Uint8Array(sealed.ciphertext())).toEqual(
                bytes(fixture.ciphertextB64),
            );
        } finally {
            sealed.free();
        }
    });

    test('the shipped module draws every random value itself', () => {
        expect(
            Object.keys(wasm).filter((name) => name.endsWith('Derand')),
        ).toEqual([]);
    });

    test('the production (random) seal is well-formed and hash-bound', async () => {
        const plaintext = bytes(fixture.plaintextB64);
        const sealed = sealDrop(
            plaintext,
            bytes(fixture.dropPubkeyB64),
            fixture.opaqueId,
            fixture.contentType,
            null,
        );
        try {
            // The ciphertext length depends only on the plaintext, so it matches the fixture;
            // its bytes differ (a fresh random K), proving the CSPRNG path is live.
            const ciphertext = new Uint8Array(sealed.ciphertext());
            expect(ciphertext.length).toBe(bytes(fixture.ciphertextB64).length);
            expect(ciphertext).not.toEqual(bytes(fixture.ciphertextB64));
            // The kem_ct length is fixed by the suite, though this file has no name and the
            // fixture's has one.
            expect(bytes(sealed.kemCtB64()).length).toBe(
                bytes(fixture.descriptor.kemCtB64).length,
            );
            // The descriptor commits to the exact ciphertext bytes.
            expect(sealed.ciphertextHashHex()).toBe(
                await sha256Hex(ciphertext),
            );
            expect(sealed.plaintextSize()).toBe(plaintext.length);
        } finally {
            sealed.free();
        }
    });

    test('the passphrase proof is the vector the server admits', () => {
        const derive = (passphrase: string) =>
            dropPassphraseVerifier(
                passphrase,
                vector.salt_hex,
                vector.mem_kib,
                vector.t_cost,
                vector.p_cost,
            );
        expect(derive(vector.passphrase)).toBe(vector.verifier_hex);
        expect(derive('not the passphrase')).not.toBe(vector.verifier_hex);

        const base64 = (hex: string) =>
            Buffer.from(hex, 'hex').toString('base64');
        expect(
            toWireProof(
                proveDropPassphraseDerand(
                    vector.verifier_hex,
                    vector.opaque_id,
                    vector.sent_at,
                    vector.nonce_hex,
                ),
            ),
        ).toEqual({
            sent_at: vector.sent_at,
            nonce: base64(vector.nonce_hex),
            mac: base64(vector.mac_hex),
        });
    });

    test('no two proofs of a batch are alike, and none carries the derived value', () => {
        const prover = new PassphraseProver(
            vector.opaque_id,
            vector.passphrase,
            {
                saltHex: vector.salt_hex,
                memKib: vector.mem_kib,
                tCost: vector.t_cost,
                pCost: vector.p_cost,
            },
            () => vector.sent_at * 1000,
        );
        const [first, second] = [prover.prove(), prover.prove()];
        expect(first.sent_at).toBe(vector.sent_at);
        expect(first.nonce).not.toBe(second.nonce);
        expect(first.mac).not.toBe(second.mac);
        const verifier = Buffer.from(vector.verifier_hex, 'hex');
        expect(JSON.stringify(first)).not.toContain(
            verifier.toString('base64'),
        );
    });

    test('the surface is contribute-only: no drop open/decrypt export exists', () => {
        const exported = Object.keys(wasm).map((k) => k.toLowerCase());
        for (const name of exported) {
            const isDropOpener =
                name.includes('drop') &&
                (name.includes('open') ||
                    name.includes('decrypt') ||
                    name.includes('decapsulat') ||
                    name.includes('adopt'));
            expect(isDropOpener).toBe(false);
        }
    });
});
