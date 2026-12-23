// The feed through the generated client: what one page request carries, and how each kind of
// failure reaches the gateway.

import { afterEach, beforeAll, describe, expect, test } from 'bun:test';

import { loadWasm, ORIGIN, restoreFetch, serve } from '@/lib/test-server';
import { RestSyncTransport, SyncTransportError } from './transport';
import { SyncDecodeError } from './wire';

beforeAll(loadWasm);
afterEach(restoreFetch);

const transport = (token: string | null = 'access') =>
    new RestSyncTransport({ baseUrl: ORIGIN, accessToken: () => token });

function entry(overrides: Record<string, unknown> = {}) {
    return {
        asset_id: '018f3f1e-4b7a-7c9d-8e2f-1a2b3c4d5e61',
        album_id: '018f3f1e-4b7a-7c9d-8e2f-1a2b3c4d5e00',
        protocol_version: '2026-01-01',
        sync_seq: 7,
        change: 'created',
        blobs: [{ role: 'original', hash: 'b'.repeat(64), size: 4096 }],
        original_held: true,
        changed_at: '2026-09-01T00:00:00Z',
        ...overrides,
    };
}

const page = (entries: unknown[]) =>
    Response.json({ entries, next_cursor: 'opaque', has_more: false });

describe('the sync transport', () => {
    test('asks for one page, in the session, after the cursor as it was given', async () => {
        const sent = serve(() => page([entry()]));
        const read = await transport().sync({
            cursor: 'a+b/c=',
            pageSize: 256,
        });
        expect(read.entries[0].syncSeq).toBe(7n);
        const url = new URL(sent[0].url, ORIGIN);
        expect(url.pathname).toBe('/v1/sync');
        expect(url.searchParams.get('cursor')).toBe('a+b/c=');
        expect(url.searchParams.get('page_size')).toBe('256');
        expect(sent[0].headers.get('Authorization')).toBe('Bearer access');

        // "I have seen nothing" is an absent cursor.
        await transport().sync({});
        expect(sent[1].url).toBe('/v1/sync');
    });

    test('a page that is not the one the contract describes is refused', async () => {
        // The store compares sequence numbers, and `undefined` compares false against
        // everything; a kind or a role outside the closed enums is a server not understood.
        for (const wrong of [
            entry({ sync_seq: undefined }),
            entry({ change: 'archived' }),
            entry({ blobs: [{ role: 'sidecar', hash: 'f', size: 1 }] }),
        ]) {
            serve(() => page([wrong]));
            await expect(transport().sync({})).rejects.toBeInstanceOf(
                SyncDecodeError,
            );
        }
    });

    test('a refusal carries its status and its code, a proxy\u2019s its status alone', async () => {
        serve(() =>
            Response.json(
                { code: 'error.sync.unavailable', detail: 'later' },
                { status: 503 },
            ),
        );
        const refused = await transport()
            .sync({})
            .catch((error) => error);
        expect(refused).toBeInstanceOf(SyncTransportError);
        expect(refused).toMatchObject({
            httpStatus: 503,
            errorCode: 'error.sync.unavailable',
            message: 'later',
        });

        serve(() => new Response('<html>', { status: 502 }));
        await expect(transport().sync({})).rejects.toMatchObject({
            httpStatus: 502,
            errorCode: undefined,
        });
    });

    test('a server that does not answer is a transport failure', async () => {
        serve(() => {
            throw new TypeError('Failed to fetch');
        });
        await expect(transport().sync({})).rejects.toMatchObject({
            name: 'SyncTransportError',
            httpStatus: 0,
        });
    });
});
