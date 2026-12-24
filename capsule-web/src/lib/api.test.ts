// The account calls, through the generated client against a mocked `fetch`: the session each one
// carries, what a refusal does to that session, and what of a sign-in reaches the page.

import {
    afterEach,
    beforeAll,
    beforeEach,
    describe,
    expect,
    test,
} from 'bun:test';
import { readdirSync, readFileSync } from 'node:fs';
import { join } from 'node:path';

import { protocolVersion } from '@/generated/wasm/capsule_wasm';
import {
    ApiError,
    beginOidcLogin,
    changePassword,
    completeOidcLogin,
    getProfile,
    login,
    logout,
    needsSecondFactor,
    oidcAvailable,
    profileLabel,
    profileSubtitle,
    refreshAccessToken,
    register,
    updateProfile,
    verifyTotpLogin,
} from './api';
import { clearTokens, getDeviceToken, saveTokens } from './auth';
import {
    loadWasm,
    restoreFetch,
    type Served,
    sentJson,
    serve,
} from './test-server';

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

const real = globalThis as { localStorage?: unknown; window?: unknown };
const { localStorage: realStorage, window: realWindow } = real;
const location = { href: '' };

const inAnHour = () => Math.floor(Date.now() / 1000) + 3600;
const tokens = (access = 'access') => ({
    access_token: access,
    refresh_token: 'refresh',
    token_type: 'Bearer',
    expires_by: inAnHour(),
});
const profile = { user_id: 'acct-1', created_at: '2026-01-01T00:00:00Z' };
const refusal = (status: number, code: string, detail = 'no') =>
    Response.json({ code, detail }, { status });

beforeAll(loadWasm);

beforeEach(() => {
    real.localStorage = new MemoryStorage();
    location.href = '';
    real.window = { location };
    // A live session, so a call neither refreshes nor redirects.
    saveTokens(tokens());
});

afterEach(() => {
    restoreFetch();
    real.localStorage = realStorage;
    real.window = realWindow;
});

describe('one HTTP stack', () => {
    test('no shipped source makes a request of its own', () => {
        const src = join(import.meta.dir, '..');
        const found = readdirSync(src, { recursive: true, encoding: 'utf8' })
            .filter(
                (path) =>
                    /\.tsx?$/.test(path) &&
                    !/\.test\.tsx?$/.test(path) &&
                    !/^generated[\\/]/.test(path) &&
                    !path.endsWith('test-server.ts'),
            )
            .filter((path) =>
                /\bfetch\b\s*[(,;)]|XMLHttpRequest|sendBeacon|EventSource|WebSocket/.test(
                    readFileSync(join(src, path), 'utf8').replace(
                        /\/\*[\s\S]*?\*\/|\/\/.*$/gm,
                        '',
                    ),
                ),
            );
        expect(found).toEqual([]);
    });

    test('every call names the protocol date this build speaks', async () => {
        const sent = serve(() => Response.json(tokens()));
        const credentials = { email: 'a@example.test', password: 'pw' };
        await refreshAccessToken();
        await login(credentials);
        await register(credentials);
        await verifyTotpLogin('mfa-token', '123456');
        await completeOidcLogin({
            state: 's',
            code: 'c',
            binding_verifier: 'v',
        });
        expect(sent.map(({ method, url }) => `${method} ${url}`)).toEqual([
            'POST /v1/auth/refresh',
            'POST /v1/auth/login',
            'POST /v1/auth/register',
            'POST /v1/auth/login/verify-totp',
            'POST /v1/auth/oidc/callback',
        ]);
        expect(protocolVersion()).toMatch(/^\d{4}-\d{2}-\d{2}$/);
        for (const request of sent) {
            expect(request.headers.get('X-Capsule-Protocol')).toBe(
                protocolVersion(),
            );
            expect(request.headers.get('Authorization')).toBeNull();
        }
    });
});

describe('a call in the session', () => {
    const bearer = (request: Served) => request.headers.get('Authorization');

    test('carries the stored token', async () => {
        const sent = serve(() => Response.json(profile));
        expect(await getProfile()).toEqual(profile);
        expect(sent).toHaveLength(1);
        expect(sent[0].url).toBe('/v1/auth/profile');
        expect(bearer(sent[0])).toBe('Bearer access');
    });

    test('is refreshed and replayed once when the token is refused', async () => {
        const sent = serve((request) => {
            if (request.url.endsWith('/refresh')) {
                return Response.json(tokens('second'));
            }
            return bearer(request) === 'Bearer second'
                ? Response.json(profile)
                : refusal(401, 'error.request.unauthenticated');
        });
        expect(await getProfile()).toEqual(profile);
        expect(sent.map(({ url }) => url)).toEqual([
            '/v1/auth/profile',
            '/v1/auth/refresh',
            '/v1/auth/profile',
        ]);
    });

    test('a refused password is the caller\u2019s to see, and ends nothing', async () => {
        const sent = serve(() =>
            refusal(401, 'error.auth.invalid_credentials', 'wrong password'),
        );
        await expect(changePassword('old', 'new')).rejects.toMatchObject({
            name: 'ApiError',
            status: 401,
            code: 'error.auth.invalid_credentials',
            message: 'wrong password',
        });
        expect(sent).toHaveLength(1);
        expect(localStorage.getItem('capsule_refresh_token')).toBe('refresh');
        expect(location.href).toBe('');
    });

    test('a refresh the server puts off keeps the session', async () => {
        for (const status of [429, 503]) {
            serve(() => new Response('{}', { status }));
            expect(await refreshAccessToken()).toBe(false);
            localStorage.setItem('capsule_token_expiry', '0');
            await expect(getProfile()).rejects.toMatchObject({ status: 503 });
            expect(localStorage.getItem('capsule_refresh_token')).toBe(
                'refresh',
            );
        }
    });

    test('a refused refresh ends the session and asks for a sign-in', async () => {
        serve(() => new Response('{}', { status: 401 }));
        localStorage.setItem('capsule_token_expiry', '0');
        await expect(getProfile()).rejects.toMatchObject({ status: 401 });
        expect(localStorage.getItem('capsule_refresh_token')).toBeNull();
        expect(location.href).toBe('/login');
    });

    test('a sign-out forgets the tokens whatever the server says', async () => {
        const sent = serve(() => new Response(null, { status: 204 }));
        await logout();
        expect(sent[0].url).toBe('/v1/auth/logout');
        expect(bearer(sent[0])).toBe('Bearer access');
        expect(localStorage.getItem('capsule_refresh_token')).toBeNull();
    });

    test('an edit tells an absent name from a cleared one', async () => {
        const sent = serve(() => Response.json(profile));
        await updateProfile({});
        await updateProfile({ display_name: null });
        expect(sent.map(sentJson)).toEqual([{}, { display_name: null }]);
    });
});

describe('the device token', () => {
    const credentials = {
        email: 'a@example.test',
        password: 'correct horse battery staple',
    };

    test('is presented by the next sign-in, a sign-out later', async () => {
        const sent = serve(() => Response.json(tokens()));
        await login(credentials);
        expect(sentJson(sent[0])).toEqual(credentials);

        saveTokens({ ...tokens(), device_token: 'device-1' });
        clearTokens();
        await login(credentials);
        expect(sentJson(sent[1])).toEqual({
            ...credentials,
            device_token: 'device-1',
        });
    });

    test('is not replaced by an answer that carries none', () => {
        saveTokens({ ...tokens(), device_token: 'device-1' });
        saveTokens(tokens());
        expect(getDeviceToken()).toBe('device-1');
    });
});

describe('the OIDC sign-in', () => {
    const callback = { state: 's', code: 'c', binding_verifier: 'v' };

    test('sends the authorize body as the contract names it', async () => {
        const sent = serve(() =>
            Response.json({
                authorization_url: 'https://idp.example/authorize?state=s',
                state: 's',
                expires_by: 1000,
            }),
        );
        const body = {
            redirect_uri: 'https://photos.example/login/oidc-callback',
            binding_challenge: 'challenge',
        };
        expect((await beginOidcLogin(body)).state).toBe('s');
        expect(sentJson(sent[0])).toEqual(body);
    });

    test('sends only the fields the strict callback body admits', async () => {
        const sent = serve(() => Response.json(tokens()));
        expect(needsSecondFactor(await completeOidcLogin(callback))).toBe(
            false,
        );
        expect(sentJson(sent[0])).toEqual(callback);
    });

    test('a callback answering 202 needs the second factor', async () => {
        serve(() =>
            Response.json(
                { mfa_token: 'mfa', expires_by: 1000 },
                { status: 202 },
            ),
        );
        const result = await completeOidcLogin(callback);
        expect(needsSecondFactor(result)).toBe(true);
        if (needsSecondFactor(result)) expect(result.mfa_token).toBe('mfa');
    });

    test('a refused callback carries its stable code', async () => {
        serve(() => refusal(401, 'error.auth.oidc_state_invalid'));
        const err = await completeOidcLogin(callback).catch((e) => e);
        expect(err).toBeInstanceOf(ApiError);
        expect(err.status).toBe(401);
        expect(err.code).toBe('error.auth.oidc_state_invalid');
    });

    test('is offered when server-info publishes an identity provider', async () => {
        const info = (oidc: unknown) => ({
            server_id: 'capsule.test',
            api_base_url: 'https://capsule.test',
            auth: {
                login: '/v1/auth/login',
                refresh: '/v1/auth/refresh',
                logout: '/v1/auth/logout',
                oidc,
                password_disabled: false,
            },
            protocol_version: { min: '2026-01-01', max: '2026-12-31' },
            signing_key: 'key',
            signing_algorithm: 'hybrid-ed25519-mldsa65',
            deprecations: [],
        });
        serve(() =>
            Response.json(
                info({
                    authorize: '/v1/auth/oidc/authorize',
                    callback: '/v1/auth/oidc/callback',
                }),
            ),
        );
        expect(await oidcAvailable()).toBe(true);
        serve(() => Response.json(info(null)));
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
