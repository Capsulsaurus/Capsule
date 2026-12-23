// The browser client sends the protocol handshake (issue #404, decision 24).
//
// Every gated route refuses a request without `X-Capsule-Protocol`, and `api.ts` is hand-written
// — the browser holds no Rust — so this is the one place the header can silently go missing
// again. Driven against a recording mock of the global `fetch`: each of the five request
// builders is called once and the header it sent is compared with `PROTOCOL_VERSION`, and
// `PROTOCOL_VERSION` itself is compared with the literal in the Rust source of truth, read at
// test time, so the restated constant cannot drift from `capsule_core`.

import { afterEach, beforeEach, describe, expect, test } from 'bun:test';
import { readFileSync } from 'node:fs';
import { join } from 'node:path';

import {
    ApiError,
    authFetch,
    beginOidcLogin,
    completeOidcLogin,
    login,
    needsSecondFactor,
    oidcAvailable,
    PROTOCOL_VERSION,
    profileLabel,
    profileSubtitle,
    refreshAccessToken,
    register,
    verifyTotpLogin,
} from './api';
import { clearTokens, getDeviceToken, saveTokens } from './auth';

/** One request the mock saw. */
interface Call {
    url: string;
    protocol: string | null;
    body: string | null;
}

/** A minimal `localStorage`, for a runtime without one. Only the four methods `auth.ts` uses. */
class MemoryStorage {
    private readonly items = new Map<string, string>();
    getItem(key: string): string | null {
        return this.items.get(key) ?? null;
    }
    setItem(key: string, value: string): void {
        this.items.set(key, value);
    }
    removeItem(key: string): void {
        this.items.delete(key);
    }
    clear(): void {
        this.items.clear();
    }
}

const realFetch = globalThis.fetch;
const realStorage = (globalThis as { localStorage?: unknown }).localStorage;
const calls: Call[] = [];

/** Every request succeeds with a token pair, so no builder takes its failure branch. */
function recordingFetch(): typeof fetch {
    return (async (input: RequestInfo | URL, init?: RequestInit) => {
        const url =
            typeof input === 'string'
                ? input
                : input instanceof URL
                  ? input.toString()
                  : input.url;
        const headers = new Headers(
            init?.headers ??
                (input instanceof Request ? input.headers : undefined),
        );
        calls.push({
            url,
            protocol: headers.get('X-Capsule-Protocol'),
            body: typeof init?.body === 'string' ? init.body : null,
        });
        return new Response(
            JSON.stringify({
                access_token: 'access',
                refresh_token: 'refresh',
                token_type: 'Bearer',
                expires_by: Math.floor(Date.now() / 1000) + 3600,
            }),
            { status: 200, headers: { 'Content-Type': 'application/json' } },
        );
    }) as typeof fetch;
}

beforeEach(() => {
    calls.length = 0;
    globalThis.fetch = recordingFetch();
    (globalThis as { localStorage: unknown }).localStorage =
        new MemoryStorage();
    // A live session, so `authFetch` neither refreshes nor redirects.
    localStorage.setItem('capsule_access_token', 'access');
    localStorage.setItem('capsule_refresh_token', 'refresh');
    localStorage.setItem(
        'capsule_token_expiry',
        String(Math.floor(Date.now() / 1000) + 3600),
    );
});

afterEach(() => {
    globalThis.fetch = realFetch;
    (globalThis as { localStorage?: unknown }).localStorage = realStorage;
});

/** The one request the mock saw, and its handshake. */
function theRequest(): Call {
    expect(calls).toHaveLength(1);
    return calls[0];
}

describe('the device token', () => {
    const credentials = {
        email: 'a@example.test',
        password: 'correct horse battery staple',
    };

    test('is presented by the next sign-in, a sign-out later', async () => {
        await login(credentials);
        expect(JSON.parse(calls[0].body ?? '')).toEqual(credentials);

        saveTokens({
            access_token: 'a',
            refresh_token: 'r',
            token_type: 'Bearer',
            expires_by: 0,
            device_token: 'device-1',
        });
        clearTokens();
        await login(credentials);
        expect(JSON.parse(calls[1].body ?? '')).toEqual({
            ...credentials,
            device_token: 'device-1',
        });
    });

    test('is not replaced by an answer that carries none', () => {
        const pair = {
            access_token: 'a',
            refresh_token: 'r',
            token_type: 'Bearer',
            expires_by: 0,
        };
        saveTokens({ ...pair, device_token: 'device-1' });
        saveTokens(pair);
        expect(getDeviceToken()).toBe('device-1');
    });
});

describe('a refresh the server puts off', () => {
    const answering = (status: number) =>
        (async () => new Response('{}', { status })) as unknown as typeof fetch;

    test('keeps the session', async () => {
        for (const status of [429, 503]) {
            globalThis.fetch = answering(status);
            expect(await refreshAccessToken()).toBe(false);
            expect(localStorage.getItem('capsule_refresh_token')).toBe(
                'refresh',
            );
            localStorage.setItem('capsule_token_expiry', '0');
            await expect(authFetch('/sessions')).rejects.toMatchObject({
                status: 503,
            });
        }
    });

    test('and a refused one ends it', async () => {
        globalThis.fetch = answering(401);
        expect(await refreshAccessToken()).toBe(false);
        expect(localStorage.getItem('capsule_refresh_token')).toBeNull();
    });
});

describe('the protocol handshake', () => {
    test('is the version capsule-core speaks', () => {
        // `import.meta.dir` is `capsule-web/src/lib`; three levels up is the repository root.
        const primitives = readFileSync(
            join(
                import.meta.dir,
                '..',
                '..',
                '..',
                'capsule-core',
                'src',
                'crypto',
                'primitives.rs',
            ),
            'utf8',
        );
        const declared = primitives.match(
            /pub const PROTOCOL_VERSION: &str = "(\d{4}-\d{2}-\d{2})";/,
        );
        expect(declared).not.toBeNull();
        expect(declared?.[1]).toBe(PROTOCOL_VERSION);
    });

    test('rides refreshAccessToken', async () => {
        expect(await refreshAccessToken()).toBe(true);
        const call = theRequest();
        expect(call.url).toEndWith('/v1/auth/refresh');
        expect(call.protocol).toBe(PROTOCOL_VERSION);
    });

    test('rides authFetch', async () => {
        const res = await authFetch('/profile');
        expect(res.status).toBe(200);
        const call = theRequest();
        expect(call.url).toEndWith('/v1/auth/profile');
        expect(call.protocol).toBe(PROTOCOL_VERSION);
    });

    test('rides login', async () => {
        await login({
            email: 'a@example.test',
            password: 'correct horse battery staple',
        });
        const call = theRequest();
        expect(call.url).toEndWith('/v1/auth/login');
        expect(call.protocol).toBe(PROTOCOL_VERSION);
    });

    test('rides register', async () => {
        await register({
            email: 'a@example.test',
            password: 'correct horse battery staple',
        });
        const call = theRequest();
        expect(call.url).toEndWith('/v1/auth/register');
        expect(call.protocol).toBe(PROTOCOL_VERSION);
    });

    test('rides verifyTotpLogin', async () => {
        await verifyTotpLogin('mfa-token', '123456');
        const call = theRequest();
        expect(call.url).toEndWith('/v1/auth/login/verify-totp');
        expect(call.protocol).toBe(PROTOCOL_VERSION);
    });

    test('rides beginOidcLogin', async () => {
        await beginOidcLogin({
            redirect_uri: 'https://photos.example/login/oidc-callback',
            binding_challenge: 'E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM',
        });
        const call = theRequest();
        expect(call.url).toEndWith('/v1/auth/oidc/authorize');
        expect(call.protocol).toBe(PROTOCOL_VERSION);
    });

    test('rides completeOidcLogin', async () => {
        await completeOidcLogin({
            state: 's',
            code: 'c',
            binding_verifier: 'v',
        });
        const call = theRequest();
        expect(call.url).toEndWith('/v1/auth/oidc/callback');
        expect(call.protocol).toBe(PROTOCOL_VERSION);
    });

    test('rides oidcAvailable', async () => {
        await oidcAvailable();
        const call = theRequest();
        expect(call.url).toEndWith('/.well-known/capsule/server-info');
        expect(call.protocol).toBe(PROTOCOL_VERSION);
    });
});

/** Answer every request with `body` at `status`, recording what was sent. */
function answering(status: number, body: unknown): RequestInit[] {
    const sent: RequestInit[] = [];
    globalThis.fetch = (async (
        _input: RequestInfo | URL,
        init?: RequestInit,
    ) => {
        sent.push(init ?? {});
        return new Response(JSON.stringify(body), {
            status,
            headers: { 'Content-Type': 'application/json' },
        });
    }) as typeof fetch;
    return sent;
}

describe('the OIDC sign-in', () => {
    test('sends the authorize body as the contract names it', async () => {
        const sent = answering(200, {
            authorization_url: 'https://idp.example/authorize?state=s',
            state: 's',
            expires_by: 1000,
        });
        const ceremony = await beginOidcLogin({
            redirect_uri: 'https://photos.example/login/oidc-callback',
            binding_challenge: 'challenge',
        });
        expect(ceremony.state).toBe('s');
        expect(JSON.parse(String(sent[0].body))).toEqual({
            redirect_uri: 'https://photos.example/login/oidc-callback',
            binding_challenge: 'challenge',
        });
    });

    test('sends only the fields the strict callback body admits', async () => {
        const sent = answering(200, {
            access_token: 'a',
            refresh_token: 'r',
            token_type: 'Bearer',
            expires_by: 1000,
        });
        const result = await completeOidcLogin({
            state: 's',
            code: 'c',
            binding_verifier: 'v',
        });
        expect(needsSecondFactor(result)).toBe(false);
        expect(Object.keys(JSON.parse(String(sent[0].body))).sort()).toEqual([
            'binding_verifier',
            'code',
            'state',
        ]);
    });

    test('a callback answering 202 needs the second factor', async () => {
        answering(202, { mfa_token: 'mfa', expires_by: 1000 });
        const result = await completeOidcLogin({
            state: 's',
            code: 'c',
            binding_verifier: 'v',
        });
        expect(needsSecondFactor(result)).toBe(true);
        if (needsSecondFactor(result)) expect(result.mfa_token).toBe('mfa');
    });

    test('a refused callback carries its stable code', async () => {
        answering(401, {
            detail: 'state invalid',
            code: 'error.auth.oidc_state_invalid',
        });
        const err = await completeOidcLogin({
            state: 's',
            code: 'c',
            binding_verifier: 'v',
        }).catch((e) => e);
        expect(err).toBeInstanceOf(ApiError);
        expect(err.status).toBe(401);
        expect(err.code).toBe('error.auth.oidc_state_invalid');
    });

    test('is offered when server-info publishes an identity provider', async () => {
        answering(200, {
            auth: {
                oidc: {
                    authorize: '/v1/auth/oidc/authorize',
                    callback: '/v1/auth/oidc/callback',
                },
            },
        });
        expect(await oidcAvailable()).toBe(true);
    });

    test('is not offered when server-info publishes none', async () => {
        answering(200, { auth: { oidc: null } });
        expect(await oidcAvailable()).toBe(false);
    });
});

// A federated account may have no address (`ProfileResponse.email` is optional), so the label
// falls back from the display name to the address to the account id, which is always present.
describe('profileLabel', () => {
    const base = { user_id: 'acct-1', created_at: '2026-01-01T00:00:00Z' };

    test('prefers the address', () => {
        expect(
            profileLabel({ ...base, display_name: 'Ada', email: 'a@x.test' }),
        ).toBe('a@x.test');
        expect(profileLabel({ ...base, email: 'a@x.test' })).toBe('a@x.test');
    });

    test('falls back to the display name without an address', () => {
        expect(profileLabel({ ...base, display_name: 'Ada' })).toBe('Ada');
        expect(
            profileLabel({ ...base, display_name: 'Ada', email: null }),
        ).toBe('Ada');
        expect(profileLabel({ ...base, display_name: 'Ada', email: '' })).toBe(
            'Ada',
        );
    });

    test('falls back to the account id without an address or name', () => {
        expect(profileLabel(base)).toBe('acct-1');
        expect(profileLabel({ ...base, display_name: null, email: null })).toBe(
            'acct-1',
        );
        expect(profileLabel({ ...base, display_name: '', email: '' })).toBe(
            'acct-1',
        );
    });
});

describe('profileSubtitle', () => {
    const base = { user_id: 'acct-1', created_at: '2026-01-01T00:00:00Z' };

    test('shows the display name under an address label', () => {
        expect(
            profileSubtitle({
                ...base,
                display_name: 'Ada',
                email: 'a@x.test',
            }),
        ).toBe('Ada');
    });

    test('is absent when the display name is the label', () => {
        expect(profileSubtitle({ ...base, display_name: 'Ada' })).toBeNull();
        expect(
            profileSubtitle({
                ...base,
                display_name: 'a@x.test',
                email: 'a@x.test',
            }),
        ).toBeNull();
    });

    test('is absent without a display name', () => {
        expect(profileSubtitle({ ...base, email: 'a@x.test' })).toBeNull();
        expect(
            profileSubtitle({ ...base, display_name: '', email: 'a@x.test' }),
        ).toBeNull();
        expect(profileSubtitle(base)).toBeNull();
    });
});
