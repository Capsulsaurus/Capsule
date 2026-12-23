// Cross-language share-link Known-Answer Test.
//
// The Rust issuer crypto (`capsule_core::sharing`) seals a fixture via `cargo xtask share-kat`;
// this test reopens it through the `capsule-wasm` browser surface. Passing proves the two
// implementations are byte-identical across the language boundary:
//   • byte-exact plaintext recovery (link-only AND passphrase-wrapped),
//   • wrong-passphrase refusal (scenario #42 — the Argon2id backstop, client-side),
//   • wrong-fragment refusal (the URL secret is load-bearing),
//   • tampered-ciphertext refusal (the STREAM AEAD tag),
//   • passphrase-required detection without a passphrase.
//
// The fixture + wasm are build-time generated (`mise run share-kat` / `build-wasm`), so this test
// is a pure function of the Rust source — no committed binaries.

import { afterEach, beforeAll, describe, expect, test } from 'bun:test';
import { readFileSync } from 'node:fs';

import {
    decryptShareBlob,
    loadShare,
    openShare,
    type ShareLoad,
    shareIsPassphraseProtected,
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
    served: { linkOnly: ServedLink; passphrase: ServedLink };
    opaqueIdHex: string;
    fragmentHex: string;
    wrongFragmentHex: string;
    fileId: string;
    amkVersion: number;
    noncePrefixHex: string;
    contentType: string;
    passphrase: string;
    wrongPassphrase: string;
    linkOnlyWrappedB64: string;
    passphraseWrappedB64: string;
    plaintextB64: string;
    ciphertextB64: string;
    album: AlbumFixture;
}

/** One album asset as the fixture serves it. */
interface AlbumAsset {
    fileId: string;
    noncePrefixHex: string;
    ciphertextB64: string;
}

/** The album-scoped grant over a derived asset and an adopted (wrapped-key) drop (#598). */
interface AlbumFixture {
    served: ServedLink;
    linkOnlyWrappedB64: string;
    amkVersion: number;
    derived: AlbumAsset;
    wrapped: AlbumAsset & {
        wrappedFileKeyHex: string;
        foreignWrappedFileKeyHex: string;
    };
}

const fixture: Fixture = JSON.parse(
    readFileSync(
        new URL('../generated/share-kat.json', import.meta.url),
        'utf8',
    ),
);

const bytes = (b64: string): Uint8Array<ArrayBuffer> =>
    new Uint8Array(Buffer.from(b64, 'base64'));

/** The content address of a served blob, as the share's record names it. */
const addressOf = (blob: Uint8Array): string =>
    new Bun.CryptoHasher('sha256').update(blob).digest('hex');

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

describe('share-link cross-language KAT', () => {
    test('passphrase protection is detected client-side from the opaque material', () => {
        expect(shareIsPassphraseProtected(fixture.linkOnlyWrappedB64)).toBe(
            false,
        );
        expect(shareIsPassphraseProtected(fixture.passphraseWrappedB64)).toBe(
            true,
        );
    });

    test('link-only: opens with the fragment and recovers the exact plaintext', () => {
        const scope = openShare(
            fixture.linkOnlyWrappedB64,
            fixture.opaqueIdHex,
            fixture.fragmentHex,
            null,
        );
        expect(scope.scopeKind()).toBe('asset');
        const plaintext = scope.decryptBlob(
            fixture.fileId,
            fixture.amkVersion,
            fixture.noncePrefixHex,
            addressOf(bytes(fixture.ciphertextB64)),
            bytes(fixture.ciphertextB64),
        );
        expect(new Uint8Array(plaintext)).toEqual(bytes(fixture.plaintextB64));
    });

    test('end-to-end asset render: the viewer helper decrypts a byte-exact image blob', () => {
        // Mirrors the guest viewer's render path: open the scope, then decrypt the served
        // ciphertext through the SAME `decryptShareBlob` helper the route uses, fed the serve
        // response's crypto params (asset id, AMK epoch, nonce prefix).
        const scope = openShare(
            fixture.linkOnlyWrappedB64,
            fixture.opaqueIdHex,
            fixture.fragmentHex,
            null,
        );
        const plaintext = decryptShareBlob(
            scope,
            {
                assetId: fixture.fileId,
                amkVersion: fixture.amkVersion,
                noncePrefixHex: fixture.noncePrefixHex,
                contentHash: addressOf(bytes(fixture.ciphertextB64)),
            },
            bytes(fixture.ciphertextB64),
        );
        // Byte-exact plaintext recovery, end to end (fixture ciphertext → decrypt → plaintext).
        expect(new Uint8Array(plaintext)).toEqual(bytes(fixture.plaintextB64));
        // The decrypted bytes wrap into a content-typed Blob — what the viewer turns into a
        // thumbnail object URL — and lead with the PNG signature the fixture seals.
        const blob = new Blob([plaintext], { type: fixture.contentType });
        expect(blob.type).toBe('image/png');
        expect(blob.size).toBe(bytes(fixture.plaintextB64).length);
        expect(Array.from(plaintext.slice(0, 8))).toEqual([
            0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a,
        ]);
        scope.free();
    });

    test('passphrase: unwraps client-side and recovers the exact plaintext', () => {
        const scope = openShare(
            fixture.passphraseWrappedB64,
            fixture.opaqueIdHex,
            fixture.fragmentHex,
            fixture.passphrase,
        );
        const plaintext = scope.decryptBlob(
            fixture.fileId,
            fixture.amkVersion,
            fixture.noncePrefixHex,
            addressOf(bytes(fixture.ciphertextB64)),
            bytes(fixture.ciphertextB64),
        );
        expect(new Uint8Array(plaintext)).toEqual(bytes(fixture.plaintextB64));
    });

    test('wrong passphrase is refused (scenario #42 — Argon2id backstop)', () => {
        expect(
            codeOf(() =>
                openShare(
                    fixture.passphraseWrappedB64,
                    fixture.opaqueIdHex,
                    fixture.fragmentHex,
                    fixture.wrongPassphrase,
                ),
            ),
        ).toBe('wrong_secret');
    });

    test('a missing passphrase on a protected link is refused, not silently served', () => {
        expect(
            codeOf(() =>
                openShare(
                    fixture.passphraseWrappedB64,
                    fixture.opaqueIdHex,
                    fixture.fragmentHex,
                    null,
                ),
            ),
        ).toBe('passphrase_required');
    });

    test('a wrong URL fragment secret does not open the scope', () => {
        expect(
            codeOf(() =>
                openShare(
                    fixture.linkOnlyWrappedB64,
                    fixture.opaqueIdHex,
                    fixture.wrongFragmentHex,
                    null,
                ),
            ),
        ).toBe('wrong_secret');
    });

    test('a tampered ciphertext blob is rejected by the AEAD tag', () => {
        const scope = openShare(
            fixture.linkOnlyWrappedB64,
            fixture.opaqueIdHex,
            fixture.fragmentHex,
            null,
        );
        const tampered = bytes(fixture.ciphertextB64);
        tampered[0] ^= 0x01;
        expect(
            codeOf(() =>
                scope.decryptBlob(
                    fixture.fileId,
                    fixture.amkVersion,
                    fixture.noncePrefixHex,
                    addressOf(tampered),
                    tampered,
                ),
            ),
        ).toBe('tampered');
    });

    // payloads L1: every tag of the served file verifies, and it is still not the file the
    // record names. Another member of the album can seal such a file.
    test('a blob that is not the one at its address is refused, though its tags verify', () => {
        const link = fixture.served.linkOnly;
        const scope = openShare(
            fixture.linkOnlyWrappedB64,
            fixture.opaqueIdHex,
            fixture.fragmentHex,
            null,
        );
        const ciphertext = bytes(fixture.ciphertextB64);
        const params = {
            assetId: fixture.fileId,
            amkVersion: fixture.amkVersion,
            noncePrefixHex: fixture.noncePrefixHex,
        };
        const open = (contentHash: string) =>
            decryptShareBlob(scope, { ...params, contentHash }, ciphertext);
        expect(open(addressOf(ciphertext)).length).toBeGreaterThan(0);
        expect(codeOf(() => open(link.metadata.metadata_hash))).toBe(
            'tampered',
        );
        scope.free();
    });
});

// #598: an album-scoped grant covers an adopted web-upload drop, whose key a guest chose and
// no AMK derives. The viewer recovers it from the served `wrapped_file_key`.
describe('album-scope share over an adopted (wrapped-key) drop', () => {
    const album = fixture.album;
    const openAlbum = () =>
        openShare(
            album.linkOnlyWrappedB64,
            fixture.opaqueIdHex,
            fixture.fragmentHex,
            null,
        );

    test('a derived album asset still decrypts with no key mode given', () => {
        const scope = openAlbum();
        expect(scope.scopeKind()).toBe('album');
        const plaintext = decryptShareBlob(
            scope,
            {
                assetId: album.derived.fileId,
                amkVersion: album.amkVersion,
                noncePrefixHex: album.derived.noncePrefixHex,
                contentHash: addressOf(bytes(album.derived.ciphertextB64)),
            },
            bytes(album.derived.ciphertextB64),
        );
        expect(new Uint8Array(plaintext)).toEqual(bytes(fixture.plaintextB64));
        scope.free();
    });

    test('a wrapped asset decrypts byte-exact through the viewer helper', () => {
        const scope = openAlbum();
        const plaintext = decryptShareBlob(
            scope,
            {
                assetId: album.wrapped.fileId,
                amkVersion: album.amkVersion,
                noncePrefixHex: album.wrapped.noncePrefixHex,
                contentHash: addressOf(bytes(album.wrapped.ciphertextB64)),
                keyMode: 'wrapped',
                wrappedFileKeyHex: album.wrapped.wrappedFileKeyHex,
            },
            bytes(album.wrapped.ciphertextB64),
        );
        expect(new Uint8Array(plaintext)).toEqual(bytes(fixture.plaintextB64));
        scope.free();
    });

    test('the same asset read as derived fails its AEAD open, as before the fix', () => {
        const scope = openAlbum();
        expect(
            codeOf(() =>
                decryptShareBlob(
                    scope,
                    {
                        assetId: album.wrapped.fileId,
                        amkVersion: album.amkVersion,
                        noncePrefixHex: album.wrapped.noncePrefixHex,
                        contentHash: addressOf(
                            bytes(album.wrapped.ciphertextB64),
                        ),
                    },
                    bytes(album.wrapped.ciphertextB64),
                ),
            ),
        ).toBe('tampered');
        scope.free();
    });

    test('a wrapped key sealed under another AMK fails closed as tampered', () => {
        const scope = openAlbum();
        expect(
            codeOf(() =>
                scope.decryptBlob(
                    album.wrapped.fileId,
                    album.amkVersion,
                    album.wrapped.noncePrefixHex,
                    addressOf(bytes(album.wrapped.ciphertextB64)),
                    bytes(album.wrapped.ciphertextB64),
                    album.wrapped.foreignWrappedFileKeyHex,
                ),
            ),
        ).toBe('tampered');
        scope.free();
    });

    test('an epoch the grant holds no AMK for is scope_unavailable', () => {
        const scope = openAlbum();
        expect(
            codeOf(() =>
                scope.decryptBlob(
                    album.wrapped.fileId,
                    album.amkVersion + 1,
                    album.wrapped.noncePrefixHex,
                    addressOf(bytes(album.wrapped.ciphertextB64)),
                    bytes(album.wrapped.ciphertextB64),
                    album.wrapped.wrappedFileKeyHex,
                ),
            ),
        ).toBe('scope_unavailable');
        scope.free();
    });

    test('a wrapped key of the wrong length is malformed', () => {
        const scope = openAlbum();
        expect(
            codeOf(() =>
                scope.decryptBlob(
                    album.wrapped.fileId,
                    album.amkVersion,
                    album.wrapped.noncePrefixHex,
                    addressOf(bytes(album.wrapped.ciphertextB64)),
                    bytes(album.wrapped.ciphertextB64),
                    album.wrapped.wrappedFileKeyHex.slice(2),
                ),
            ),
        ).toBe('malformed');
        scope.free();
    });

    test('a key mode that disagrees with the wrapped key is malformed', () => {
        const scope = openAlbum();
        const base = {
            assetId: album.wrapped.fileId,
            amkVersion: album.amkVersion,
            noncePrefixHex: album.wrapped.noncePrefixHex,
            contentHash: addressOf(bytes(album.wrapped.ciphertextB64)),
        };
        const ciphertext = bytes(album.wrapped.ciphertextB64);
        expect(
            codeOf(() =>
                decryptShareBlob(
                    scope,
                    { ...base, keyMode: 'wrapped' },
                    ciphertext,
                ),
            ),
        ).toBe('malformed');
        expect(
            codeOf(() =>
                decryptShareBlob(
                    scope,
                    {
                        ...base,
                        keyMode: 'derived',
                        wrappedFileKeyHex: album.wrapped.wrappedFileKeyHex,
                    },
                    ciphertext,
                ),
            ),
        ).toBe('malformed');
        scope.free();
    });
});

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

    /** Open the loaded scope and decrypt every listed asset through the viewer's helper. */
    async function decryptAll(
        loaded: Extract<ShareLoad, { wrapped: string }>,
        link: ServedLink,
        passphrase: string | null,
    ): Promise<Uint8Array[]> {
        const scope = openShare(
            loaded.wrapped,
            opaqueId,
            fixture.fragmentHex,
            passphrase,
        );
        try {
            return loaded.meta.assets.map((asset) =>
                decryptShareBlob(
                    scope,
                    asset,
                    bytes(link.blobs[asset.contentHash] ?? ''),
                ),
            );
        } finally {
            scope.free();
        }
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
        expect(asset?.keyMode).toBe('derived');
        expect(asset?.wrappedFileKeyHex).toBeUndefined();

        const [plaintext] = await decryptAll(loaded, link, null);
        expect(plaintext).toEqual(bytes(fixture.plaintextB64));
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
        expect(shareIsPassphraseProtected(loaded.wrapped)).toBe(true);
        expect(
            codeOf(() =>
                openShare(loaded.wrapped, opaqueId, fixture.fragmentHex, null),
            ),
        ).toBe('passphrase_required');

        const [plaintext] = await decryptAll(loaded, link, fixture.passphrase);
        expect(plaintext).toEqual(bytes(fixture.plaintextB64));
    });

    test('an album link carries each asset key mode, and both modes decrypt', async () => {
        const link = fixture.album.served;
        serveLink(link);
        const loaded = await load();
        expect(loaded.kind).toBe('open');
        if (loaded.kind !== 'open') return;
        expect(loaded.meta.assets.map((a) => a.keyMode)).toEqual([
            'derived',
            'wrapped',
        ]);
        expect(loaded.meta.assets[1]?.wrappedFileKeyHex).toBe(
            fixture.album.wrapped.wrappedFileKeyHex,
        );
        for (const plaintext of await decryptAll(loaded, link, null)) {
            expect(plaintext).toEqual(bytes(fixture.plaintextB64));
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

    test('a link-only record served as passphrase-free but holding no scope is malformed', async () => {
        // The passphrase record carries no scope; claiming it needs none must not open it.
        const link: ServedLink = {
            ...fixture.served.passphrase,
            metadata: {
                ...fixture.served.passphrase.metadata,
                passphrase_protected: false,
            },
        };
        serveLink(link);
        let thrown: unknown;
        try {
            await load();
        } catch (error) {
            thrown = error;
        }
        expect(shareOpenCode(thrown)).toBe('malformed');
    });

    test('a peer that does not host the share points at its home server', async () => {
        serve(() =>
            Response.json({ home_server: 'home.example' }, { status: 421 }),
        );
        expect(await load()).toEqual({
            kind: 'redirect',
            homeServer: 'home.example',
        });
    });

    test('a server that does not answer is a failure, not a missing link', async () => {
        serve(() => {
            throw new TypeError('Failed to fetch');
        });
        await expect(load()).rejects.toMatchObject({ status: 0 });
    });
});
