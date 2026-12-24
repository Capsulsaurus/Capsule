// Cross-language share-link Known-Answer Test.
//
// The Rust issuer (`capsule_core::sharing`) publishes a fixture via `cargo xtask share-kat`; this
// test fetches and opens it the way the viewer does, through the `capsule-wasm` browser surface:
//   • byte-exact plaintext recovery (link-only AND passphrase-wrapped, an asset and an album),
//   • wrong-passphrase refusal (scenario #42 — the Argon2id backstop, client-side),
//   • wrong-fragment refusal (the URL secret is load-bearing),
//   • refusal of a record or wrapped secret the link's own key did not sign (#1364),
//   • tampered-ciphertext refusal (the STREAM AEAD tag).
//
// The fixture + wasm are build-time generated (`mise run share-kat` / `build-wasm`), so this test
// is a pure function of the Rust source — no committed binaries.

import { afterEach, beforeAll, describe, expect, test } from 'bun:test';
import { readFileSync } from 'node:fs';

import {
    decryptShareBlob,
    loadShare,
    type ShareMetadata,
    type ShareScope,
    shareOpenCode,
} from './share-open';
import { loadWasm, restoreFetch, serve, testApi } from './test-server';

/** One link as the server serves it (#614): the `GET /s/{id}` body, every blob octet stream the
 *  link names, and the wrapped-secret octets when there are any. */
interface ServedLink {
    metadata: { metadata_hash: string; passphrase_protected: boolean };
    blobs: Record<string, string>;
    wrappedSecretB64: string | null;
}

interface Fixture {
    served: {
        linkOnly: ServedLink;
        passphrase: ServedLink;
        album: ServedLink;
        /** A record sealed under the link's secret and signed by another key. */
        forged: ServedLink;
    };
    opaqueIdHex: string;
    fragmentHex: string;
    wrongFragmentHex: string;
    fileId: string;
    contentType: string;
    passphrase: string;
    wrongPassphrase: string;
    /** A well-formed wrapped secret of the same link that its record does not name. */
    foreignWrappedSecretB64: string;
    plaintextB64: string;
}

const fixture: Fixture = JSON.parse(
    readFileSync(
        new URL('../generated/share-kat.json', import.meta.url),
        'utf8',
    ),
);

const bytes = (b64: string): Uint8Array<ArrayBuffer> =>
    new Uint8Array(Buffer.from(b64, 'base64'));

/** Capture the stable machine code of a thrown wasm error. */
function codeOf(fn: () => unknown): string {
    try {
        fn();
    } catch (error) {
        return shareOpenCode(error);
    }
    throw new Error('expected the call to throw, but it did not');
}

beforeAll(loadWasm);
afterEach(restoreFetch);

// #614: the viewer's fetch sequence against a link in the server's own wire shapes — the
// `SharedMetadataResponse` JSON, the sealed record and ciphertext as octets, the wrapped secret
// as octets — published by the same `publish_share` a client runs before `POST /v1/shares`.
describe('loading a served share link', () => {
    const opaqueId = fixture.opaqueIdHex;

    /** A stand-in for the server: answers exactly the three `/s/…` routes, `404` otherwise —
     *  the server's one refusal — and records what was asked for. */
    function serveLink(link: ServedLink): { url: string }[] {
        const octets = (b64: string) =>
            new Response(bytes(b64), {
                headers: { 'Content-Type': 'application/octet-stream' },
            });
        return serve(({ url }) => {
            const prefix = `/s/${opaqueId}`;
            if (url === prefix) return Response.json(link.metadata);
            if (url === `${prefix}/wrapped-secret`) {
                return link.wrappedSecretB64 === null
                    ? new Response(null, { status: 404 })
                    : octets(link.wrappedSecretB64);
            }
            const hash = url.startsWith(`${prefix}/blob/`)
                ? url.slice(`${prefix}/blob/`.length)
                : undefined;
            const blob = hash === undefined ? undefined : link.blobs[hash];
            return blob === undefined
                ? new Response(null, { status: 404 })
                : octets(blob);
        });
    }

    /** Load the link with `fragment` through the generated client. */
    const load = async (fragment: string = fixture.fragmentHex) =>
        loadShare(await testApi(), opaqueId, fragment);

    /** Decrypt every listed asset through the viewer's helper. */
    const decryptAll = (
        scope: ShareScope,
        meta: ShareMetadata,
        link: ServedLink,
    ): Uint8Array[] =>
        meta.assets.map((asset) =>
            decryptShareBlob(
                scope,
                asset.assetId,
                bytes(link.blobs[asset.contentHash] ?? ''),
            ),
        );

    /** The stable code `load` rejects with. */
    async function loadCode(fragment?: string): Promise<string> {
        try {
            await load(fragment);
        } catch (error) {
            return shareOpenCode(error);
        }
        throw new Error('expected the load to throw, but it did not');
    }

    test('a link-only link opens from the record alone and never asks for a wrapped secret', async () => {
        const link = fixture.served.linkOnly;
        const requested = serveLink(link);
        const loaded = await load();
        expect(loaded.kind).toBe('open');
        if (loaded.kind !== 'open') return;
        expect(requested.map(({ url }) => url)).toEqual([
            `/s/${opaqueId}`,
            `/s/${opaqueId}/blob/${link.metadata.metadata_hash}`,
        ]);
        expect(loaded.meta.expiresAt).toBe('2030-01-01T00:00:00Z');
        expect(loaded.meta.assets).toHaveLength(1);
        const [asset] = loaded.meta.assets;
        expect(asset?.assetId).toBe(fixture.fileId);
        expect(asset?.contentType).toBe('image/png');
        expect(asset?.size).toBe(bytes(fixture.plaintextB64).length);

        expect(loaded.scope.scopeKind()).toBe('asset');
        const [plaintext] = decryptAll(loaded.scope, loaded.meta, link);
        expect(plaintext).toEqual(bytes(fixture.plaintextB64));
        // The decrypted bytes wrap into a content-typed Blob — what the viewer turns into a
        // thumbnail object URL — and lead with the PNG signature the fixture seals.
        expect(Array.from(plaintext?.slice(0, 8) ?? [])).toEqual([
            0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a,
        ]);
    });

    test('a passphrase link fetches its wrapped secret as octets and opens only with the passphrase', async () => {
        const link = fixture.served.passphrase;
        const requested = serveLink(link);
        const loaded = await load();
        expect(loaded.kind).toBe('passphrase');
        if (loaded.kind !== 'passphrase') return;
        expect(requested.map(({ url }) => url)).toEqual([
            `/s/${opaqueId}`,
            `/s/${opaqueId}/blob/${link.metadata.metadata_hash}`,
            `/s/${opaqueId}/wrapped-secret`,
        ]);
        expect(codeOf(() => loaded.unlock(fixture.wrongPassphrase))).toBe(
            'wrong_secret',
        );

        // A wrong passphrase is not the end of it: the same loaded link opens with the right one.
        const scope = loaded.unlock(fixture.passphrase);
        const [plaintext] = decryptAll(scope, loaded.meta, link);
        expect(plaintext).toEqual(bytes(fixture.plaintextB64));
    });

    test('an album link opens every asset it lists', async () => {
        const link = fixture.served.album;
        serveLink(link);
        const loaded = await load();
        expect(loaded.kind).toBe('open');
        if (loaded.kind !== 'open') return;
        expect(loaded.scope.scopeKind()).toBe('album');
        expect(loaded.meta.assets).toHaveLength(2);
        for (const plaintext of decryptAll(loaded.scope, loaded.meta, link)) {
            expect(plaintext).toEqual(bytes(fixture.plaintextB64));
        }
    });

    test('a file that is not the one listed, or not listed at all, is refused', async () => {
        const link = fixture.served.album;
        serveLink(link);
        const loaded = await load();
        if (loaded.kind !== 'open') throw new Error('the album link opens');
        const [first, second] = loaded.meta.assets;
        if (!first || !second) throw new Error('the album has two assets');
        const own = bytes(link.blobs[first.contentHash] ?? '');
        const altered = own.slice();
        altered[0] ^= 0x01;
        const { scope } = loaded;
        for (const ciphertext of [
            altered,
            bytes(link.blobs[second.contentHash] ?? ''),
        ]) {
            expect(
                codeOf(() =>
                    decryptShareBlob(scope, first.assetId, ciphertext),
                ),
            ).toBe('tampered');
        }
        expect(codeOf(() => decryptShareBlob(scope, fixture.fileId, own))).toBe(
            'scope_unavailable',
        );
    });

    test('a record another key signed is refused, though the secret opens it (#1364)', async () => {
        serveLink(fixture.served.forged);
        expect(await loadCode()).toBe('tampered');
    });

    test('another wrapped secret is refused before the passphrase is tried', async () => {
        serveLink({
            ...fixture.served.passphrase,
            wrappedSecretB64: fixture.foreignWrappedSecretB64,
        });
        const loaded = await load();
        if (loaded.kind !== 'passphrase') throw new Error('the record opens');
        for (const passphrase of [
            fixture.passphrase,
            fixture.wrongPassphrase,
        ]) {
            expect(codeOf(() => loaded.unlock(passphrase))).toBe('tampered');
        }
    });

    test('a cut-off link, or one made before records were signed, is unusable', async () => {
        serveLink(fixture.served.linkOnly);
        // The whole fragment of an earlier link, and one with its last character lost.
        for (const fragment of [
            fixture.fragmentHex.slice(0, 64),
            fixture.fragmentHex.slice(0, -1),
        ]) {
            expect(await load(fragment)).toEqual({ kind: 'unusable' });
        }
    });

    test('a wrong fragment is the same unavailable answer as a missing link', async () => {
        const link = fixture.served.linkOnly;
        serveLink(link);
        expect(await load(fixture.wrongFragmentHex)).toEqual({
            kind: 'unavailable',
        });
        const gone: ServedLink = { ...link, blobs: {} };
        serveLink(gone);
        expect(await load()).toEqual({ kind: 'unavailable' });
        serve(() => new Response(null, { status: 404 }));
        expect(await load()).toEqual({ kind: 'unavailable' });
    });

    test('a passphrase link whose wrapped secret is not served is unavailable', async () => {
        const link: ServedLink = {
            ...fixture.served.passphrase,
            wrappedSecretB64: null,
        };
        serveLink(link);
        expect(await load()).toEqual({ kind: 'unavailable' });
    });

    test('the record, not the server, says whether there is a passphrase', async () => {
        for (const [link, kind] of [
            [fixture.served.passphrase, 'passphrase'],
            [fixture.served.linkOnly, 'open'],
        ] as const) {
            const claimed = !link.metadata.passphrase_protected;
            serveLink({
                ...link,
                metadata: { ...link.metadata, passphrase_protected: claimed },
            });
            expect((await load()).kind).toBe(kind);
        }
    });

    test('an answer that names another server is a missing link, and sends nobody there', async () => {
        serve(() =>
            Response.json({ home_server: 'evil.example' }, { status: 421 }),
        );
        expect(await load()).toEqual({ kind: 'unavailable' });
    });

    test('a server that does not answer is a failure, not a missing link', async () => {
        serve(() => {
            throw new TypeError('Failed to fetch');
        });
        await expect(load()).rejects.toMatchObject({ status: 0 });
    });
});
