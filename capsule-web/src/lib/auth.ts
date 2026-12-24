/**
 * Auth token storage and management utilities.
 * Tokens are stored in localStorage. The access token is refreshed
 * automatically before expiry via the auth context.
 */

import type { TokenResponse } from '@/generated/wasm/capsule_wasm';

const ACCESS_TOKEN_KEY = 'capsule_access_token';
const REFRESH_TOKEN_KEY = 'capsule_refresh_token';
const TOKEN_EXPIRY_KEY = 'capsule_token_expiry';

/** Kept across sign-outs, so it is not one of the tokens {@link clearTokens} removes. */
const DEVICE_TOKEN_KEY = 'capsule_device_token';

/** What opening or refreshing a session answers. Only a password sign-in or a registration
 *  returns a `device_token`. */
export type TokenPair = TokenResponse;

export function saveTokens(tokens: TokenPair): void {
    localStorage.setItem(ACCESS_TOKEN_KEY, tokens.access_token);
    localStorage.setItem(REFRESH_TOKEN_KEY, tokens.refresh_token);
    // A length, counted from its arrival on this browser's own clock.
    const expiry = Math.floor(Date.now() / 1000) + tokens.expires_in;
    localStorage.setItem(TOKEN_EXPIRY_KEY, String(expiry));
    if (tokens.device_token) {
        localStorage.setItem(DEVICE_TOKEN_KEY, tokens.device_token);
    }
}

/**
 * The device token the last password sign-in returned. Presented with the next one, it keeps
 * this browser from waiting while strangers guess at its address; it opens nothing by itself.
 */
export function getDeviceToken(): string | null {
    return localStorage.getItem(DEVICE_TOKEN_KEY);
}

export function clearTokens(): void {
    localStorage.removeItem(ACCESS_TOKEN_KEY);
    localStorage.removeItem(REFRESH_TOKEN_KEY);
    localStorage.removeItem(TOKEN_EXPIRY_KEY);
}

export function getAccessToken(): string | null {
    return localStorage.getItem(ACCESS_TOKEN_KEY);
}

/**
 * The account this browser is signed in to: the subject of the access token, or `null` when there is
 * no token to read one from. This page ships with the server that writes the token, so the two agree
 * on its shape. Nothing is verified here: it says whose cached state to use, not what is allowed.
 */
export function getAccountId(): string | null {
    const payload = getAccessToken()?.split('.')[1];
    if (!payload) return null;
    try {
        const json = atob(payload.replace(/-/g, '+').replace(/_/g, '/'));
        const subject: unknown = JSON.parse(json).sub;
        return typeof subject === 'string' && subject !== '' ? subject : null;
    } catch {
        return null;
    }
}

export function getRefreshToken(): string | null {
    return localStorage.getItem(REFRESH_TOKEN_KEY);
}

export function getTokenExpiry(): number | null {
    const v = localStorage.getItem(TOKEN_EXPIRY_KEY);
    return v ? Number(v) : null;
}

/** Returns true if the access token is present and not expiring within the next 30 seconds. */
export function isAccessTokenValid(): boolean {
    const token = getAccessToken();
    if (!token) return false;
    const expiry = getTokenExpiry();
    if (!expiry) return false;
    const nowSecs = Date.now() / 1000;
    return expiry - nowSecs > 30;
}

/** Returns true if any auth tokens exist (user is potentially logged in). */
export function hasTokens(): boolean {
    return !!getAccessToken() && !!getRefreshToken();
}
