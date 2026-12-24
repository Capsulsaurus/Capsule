import { afterEach, beforeEach, describe, expect, test } from 'bun:test';

import { clearTokens, getAccountId, saveTokens } from './auth';

const real = globalThis.localStorage;

beforeEach(() => {
    const held = new Map<string, string>();
    globalThis.localStorage = {
        getItem: (key: string) => held.get(key) ?? null,
        setItem: (key: string, value: string) => held.set(key, value),
        removeItem: (key: string) => held.delete(key),
    } as unknown as Storage;
});

afterEach(() => {
    globalThis.localStorage = real;
});

const signIn = (access_token: string) =>
    saveTokens({
        access_token,
        refresh_token: 'refresh',
        token_type: 'Bearer',
        expires_in: 900,
    } as Parameters<typeof saveTokens>[0]);

describe('getAccountId', () => {
    test('is the subject of the access token, until it is cleared', () => {
        expect(getAccountId()).toBeNull();
        const claims = { sub: 'acct-1', name: '\u00ff\u00fe?>' };
        const payload = Buffer.from(JSON.stringify(claims)).toString(
            'base64url',
        );
        signIn(`header.${payload}.signature`);
        expect(getAccountId()).toBe('acct-1');
        clearTokens();
        expect(getAccountId()).toBeNull();
    });

    test('is nobody for a token that names no one', () => {
        for (const token of ['opaque', 'a.%%%.c', 'a.e30.c', 'a.bnVsbA.c']) {
            signIn(token);
            expect(getAccountId()).toBeNull();
        }
    });
});
