/**
 * Typed client for the Capsule auth REST API.
 *
 * Every function here corresponds to an operation in `capsule-server/openapi.json`, and the file
 * is hand-written rather than generated because the browser holds no Rust and `capsule-sdk`'s
 * generated client is not reachable from it. That makes it the one place the web app can drift
 * from the served contract silently — which is exactly what it did when the Salvo tree retired,
 * so the shapes below are pinned against the document and the drift is what `api.test.ts` looks
 * for.
 */

import {
    clearTokens,
    getAccessToken,
    getDeviceToken,
    getRefreshToken,
    isAccessTokenValid,
    saveTokens,
    type TokenPair,
} from './auth';

const API_BASE = import.meta.env.PUBLIC_API_URL ?? 'http://localhost:3000';
const AUTH_BASE = `${API_BASE}/v1/auth`;

/**
 * The `YYYY-MM-DD` protocol version this client is written against, sent as `X-Capsule-Protocol`
 * on every request. Every gated route refuses a request without it (`400`), and a write outside
 * the server's `[X-Capsule-Protocol-Min, -Max]` window is `426`.
 *
 * Source of truth: `capsule_core::crypto::primitives::PROTOCOL_VERSION`. The browser holds no
 * Rust and the wasm surface does not export the constant, so it is restated here and must move
 * with it.
 */
export const PROTOCOL_VERSION = '2026-05-31';

export class ApiError extends Error {
    constructor(
        public readonly status: number,
        message: string,
        /** The stable `error.*` code, when the server sent an RFC 9457 problem. */
        public readonly code?: string,
    ) {
        super(message);
        this.name = 'ApiError';
    }
}

async function parseError(res: Response): Promise<ApiError> {
    try {
        const body = await res.json();
        // RFC 9457: `detail` is the human-readable half and `code` is the stable catalog key a
        // client switches on. `error`/`message` were the Salvo envelope's and are kept as a
        // fallback only so a proxy's own body does not read as an empty message.
        return new ApiError(
            res.status,
            body.detail ?? body.error ?? body.message ?? res.statusText,
            typeof body.code === 'string' ? body.code : undefined,
        );
    } catch {
        return new ApiError(res.status, res.statusText);
    }
}

/**
 * Attempt to refresh the access token using the stored refresh token.
 *
 * Only a 401 ends the session. A 429 or an outage says "not now", so the
 * tokens are kept and a later call tries again.
 */
export async function refreshAccessToken(): Promise<boolean> {
    const refreshToken = getRefreshToken();
    if (!refreshToken) return false;

    try {
        const res = await fetch(`${AUTH_BASE}/refresh`, {
            method: 'POST',
            headers: {
                'Content-Type': 'application/json',
                'X-Capsule-Protocol': PROTOCOL_VERSION,
            },
            body: JSON.stringify({ refresh_token: refreshToken }),
        });
        if (!res.ok) {
            if (res.status === 401) clearTokens();
            return false;
        }
        const tokens: TokenPair = await res.json();
        saveTokens(tokens);
        return true;
    } catch {
        return false;
    }
}

/**
 * Authenticated fetch wrapper. Injects Bearer token, auto-refreshes
 * if needed, and redirects to /login on 401.
 */
export async function authFetch(
    path: string,
    init: RequestInit = {},
): Promise<Response> {
    // Ensure we have a valid access token
    if (!isAccessTokenValid()) {
        const refreshed = await refreshAccessToken();
        if (!refreshed) {
            if (getRefreshToken()) {
                throw new ApiError(
                    503,
                    'The session could not be refreshed',
                    'error.auth.unavailable',
                );
            }
            window.location.href = '/login';
            throw new ApiError(401, 'Session expired');
        }
    }

    const token = getAccessToken();
    if (!token) throw new ApiError(401, 'Session expired');
    const headers = new Headers(init.headers);
    headers.set('Authorization', `Bearer ${token}`);
    headers.set('X-Capsule-Protocol', PROTOCOL_VERSION);
    headers.set(
        'Content-Type',
        headers.get('Content-Type') ?? 'application/json',
    );

    const res = await fetch(`${AUTH_BASE}${path}`, { ...init, headers });

    if (res.status === 401) {
        clearTokens();
        window.location.href = '/login';
        throw new ApiError(401, 'Unauthorized');
    }

    return res;
}

// ── Auth endpoints ──────────────────────────────────────────────────────────

export interface LoginRequest {
    email: string;
    password: string;
}

/**
 * The half-finished sign-in the server answers with `202` when the account has a confirmed
 * second factor.
 *
 * `mfaRequired` is set **here**, from the status, and is not a field the server sends: the
 * server distinguishes the two outcomes by status because that is what a status is for, and
 * inventing a discriminator in the body would be a second place for the two to disagree.
 */
export interface LoginMfaRequiredResponse {
    mfaRequired: true;
    mfa_token: string;
    expires_by: number;
}

/** Whether a login answer still needs a code. */
export function needsSecondFactor(
    result: TokenPair | LoginMfaRequiredResponse,
): result is LoginMfaRequiredResponse {
    return 'mfaRequired' in result;
}

export async function login(
    body: LoginRequest,
): Promise<TokenPair | LoginMfaRequiredResponse> {
    const deviceToken = getDeviceToken();
    const res = await fetch(`${AUTH_BASE}/login`, {
        method: 'POST',
        headers: {
            'Content-Type': 'application/json',
            Accept: 'application/json',
            'X-Capsule-Protocol': PROTOCOL_VERSION,
        },
        body: JSON.stringify(
            deviceToken ? { ...body, device_token: deviceToken } : body,
        ),
    });
    return readLoginReply(res);
}

/**
 * What every door that opens a session answers — the password `login` and the OIDC callback
 * alike: `200` with a token pair, or `202` with a second-factor challenge.
 */
async function readLoginReply(
    res: Response,
): Promise<TokenPair | LoginMfaRequiredResponse> {
    if (!res.ok) throw await parseError(res);
    // 202 Accepted: the credentials were accepted and the request is not complete.
    if (res.status === 202) {
        const challenge = await res.json();
        return { ...challenge, mfaRequired: true as const };
    }
    return res.json();
}

/**
 * An address and a password, and nothing else.
 *
 * The `username` and `name` this used to carry are gone: each was a fact the server stored about
 * a person, and a display name belongs to the profile surface. Sending them now is a `422` — the
 * body is strict.
 */
export interface RegisterRequest {
    email: string;
    password: string;
}

export async function register(body: RegisterRequest): Promise<TokenPair> {
    const res = await fetch(`${AUTH_BASE}/register`, {
        method: 'POST',
        headers: {
            'Content-Type': 'application/json',
            'X-Capsule-Protocol': PROTOCOL_VERSION,
        },
        body: JSON.stringify(body),
    });
    if (!res.ok) throw await parseError(res);
    return res.json();
}

export async function logout(): Promise<void> {
    try {
        await authFetch('/logout', { method: 'POST' });
    } finally {
        clearTokens();
    }
}

// ── TOTP endpoints ──────────────────────────────────────────────────────────

/**
 * Complete a sign-in with a code.
 *
 * This is the request that opens the session, which is why the advisory `cohort_hash` would ride
 * here rather than on `login` — the browser sends neither today, so a web session shows in the
 * devices view without a cohort, which is honest.
 */
export async function verifyTotpLogin(
    mfaToken: string,
    totpCode: string,
): Promise<TokenPair> {
    const res = await fetch(`${AUTH_BASE}/login/verify-totp`, {
        method: 'POST',
        headers: {
            'Content-Type': 'application/json',
            Accept: 'application/json',
            'X-Capsule-Protocol': PROTOCOL_VERSION,
        },
        body: JSON.stringify({ mfa_token: mfaToken, totp_code: totpCode }),
    });
    if (!res.ok) throw await parseError(res);
    return res.json();
}

export interface TotpEnrollResponse {
    provisioning_uri: string;
}

export async function totpEnroll(): Promise<TotpEnrollResponse> {
    const res = await authFetch('/totp/enroll', { method: 'POST' });
    if (!res.ok) throw await parseError(res);
    return res.json();
}

export async function totpVerifyEnrollment(totpCode: string): Promise<void> {
    const res = await authFetch('/totp/verify-enrollment', {
        method: 'POST',
        body: JSON.stringify({ totp_code: totpCode }),
    });
    if (!res.ok) throw await parseError(res);
}

export async function totpDisable(totpCode: string): Promise<void> {
    const res = await authFetch('/totp/disable', {
        method: 'POST',
        body: JSON.stringify({ totp_code: totpCode }),
    });
    if (!res.ok) throw await parseError(res);
}

// ── Server info ─────────────────────────────────────────────────────────────

/**
 * The part of `GET /.well-known/capsule/server-info` the login reads: whether this deployment
 * signs in through an identity provider. `auth.oidc` is always present, `null` when there is
 * none, so the login decides whether to offer the option from one field rather than by probing
 * the authorize.
 */
export interface ServerInfoAuth {
    auth: {
        oidc?: { authorize: string; callback: string } | null;
    };
}

/** Whether this deployment offers single sign-on through an identity provider. */
export async function oidcAvailable(): Promise<boolean> {
    const res = await fetch(`${API_BASE}/.well-known/capsule/server-info`, {
        headers: {
            Accept: 'application/json',
            'X-Capsule-Protocol': PROTOCOL_VERSION,
        },
    });
    if (!res.ok) throw await parseError(res);
    const info: ServerInfoAuth = await res.json();
    return info.auth?.oidc != null;
}

// ── OIDC endpoints ──────────────────────────────────────────────────────────

/** The `POST /v1/auth/oidc/authorize` body. */
export interface OidcAuthorizeRequest {
    /** This client's callback; the deployment admits only its configured redirect exactly. */
    redirect_uri: string;
    /** The S256 hash of the binding secret this tab keeps until the callback. */
    binding_challenge: string;
}

/** A begun ceremony: where to send the person, and the `state` the provider will echo. */
export interface OidcAuthorizationResponse {
    authorization_url: string;
    state: string;
    /** Absolute Unix seconds. */
    expires_by: number;
}

/** Begin a sign-in through the identity provider. Unauthenticated. */
export async function beginOidcLogin(
    body: OidcAuthorizeRequest,
): Promise<OidcAuthorizationResponse> {
    const res = await fetch(`${AUTH_BASE}/oidc/authorize`, {
        method: 'POST',
        headers: {
            'Content-Type': 'application/json',
            Accept: 'application/json',
            'X-Capsule-Protocol': PROTOCOL_VERSION,
        },
        body: JSON.stringify(body),
    });
    if (!res.ok) throw await parseError(res);
    return res.json();
}

/**
 * The `POST /v1/auth/oidc/callback` body. Strict on the server: the provider's other redirect
 * parameters (`error`, `iss`, …) are not forwarded, or the request is a `422`.
 */
export interface OidcCallbackRequest {
    state: string;
    code: string;
    /** The secret whose S256 hash the authorize carried. */
    binding_verifier: string;
}

/**
 * Finish a sign-in with what the provider's redirect carried. Answers exactly what `login` does:
 * a token pair, or the same second-factor challenge, finished by {@link verifyTotpLogin}.
 */
export async function completeOidcLogin(
    body: OidcCallbackRequest,
): Promise<TokenPair | LoginMfaRequiredResponse> {
    const res = await fetch(`${AUTH_BASE}/oidc/callback`, {
        method: 'POST',
        headers: {
            'Content-Type': 'application/json',
            Accept: 'application/json',
            'X-Capsule-Protocol': PROTOCOL_VERSION,
        },
        body: JSON.stringify(body),
    });
    return readLoginReply(res);
}

// ── Profile endpoints ───────────────────────────────────────────────────────

/**
 * The whole of what the server stores about a person.
 *
 * `username`, `name`, `profile_image_url`, `needs_onboarding` and `is_admin` are gone — the
 * server never had the last two, and the first three were fields it stored about a person for no
 * one's benefit.
 */
export interface UserProfile {
    user_id: string;
    /**
     * The address the account signs in with, if it has one. Absent for a federated account whose
     * provider asserted no verified address, so nothing may assume it is there.
     */
    email?: string | null;
    display_name?: string | null;
    created_at: string;
}

/**
 * What to call the person a profile belongs to: the address they sign in with, else the name they
 * chose to be shown as, else the account id, which every profile carries.
 *
 * An empty string counts as absent at each step, so a blank value never renders as a blank label.
 */
export function profileLabel(profile: UserProfile): string {
    return profile.email || profile.display_name || profile.user_id;
}

/**
 * The line shown under {@link profileLabel}: the chosen display name when the label is something
 * else (the address), so a person who set a name still sees it. `null` when it would repeat the
 * label or there is no name.
 */
export function profileSubtitle(profile: UserProfile): string | null {
    const name = profile.display_name || null;
    return name && name !== profileLabel(profile) ? name : null;
}

export async function getProfile(): Promise<UserProfile> {
    const res = await authFetch('/profile');
    if (!res.ok) throw await parseError(res);
    return res.json();
}

/**
 * A partial edit. An absent `display_name` leaves it alone; an explicit `null` clears it.
 *
 * There is no `email` field, and its absence is a decision rather than an oversight: changing a
 * login address needs proof the caller controls the new one, and this deployment has no way to
 * obtain it. See the Profile Surface in the authentication design doc.
 */
export interface UpdateProfileRequest {
    display_name?: string | null;
}

export async function updateProfile(
    body: UpdateProfileRequest,
): Promise<UserProfile> {
    const res = await authFetch('/profile', {
        method: 'PATCH',
        body: JSON.stringify(body),
    });
    if (!res.ok) throw await parseError(res);
    return res.json();
}

/**
 * Replace the password, authenticated by the one it replaces.
 *
 * Every **other** session of the account ends; this one is re-opened under its own id, so the
 * caller's tokens keep working and nobody else's do. Answers `204`.
 */
export async function changePassword(
    currentPassword: string,
    newPassword: string,
): Promise<void> {
    const res = await authFetch('/password', {
        method: 'POST',
        body: JSON.stringify({
            current_password: currentPassword,
            new_password: newPassword,
        }),
    });
    if (!res.ok) throw await parseError(res);
}

// ── Devices endpoints ───────────────────────────────────────────────────────

/** One live session of the account. */
export interface Device {
    session_id: string;
    created_at: string;
    authenticated_at?: string;
    last_active_at: string;
    user_agent?: string;
    ip_address?: string;
    cohort_hash?: string;
    device_id?: string;
    current: boolean;
}

/** One physical device, grouping its re-enrollments. */
export interface Cohort {
    cohort_hash: string;
    first_seen: string;
    last_seen: string;
}

export interface DevicesResponse {
    sessions: Device[];
    cohorts: Cohort[];
}

export async function getDevices(): Promise<DevicesResponse> {
    const res = await authFetch('/devices');
    if (!res.ok) throw await parseError(res);
    return res.json();
}

/** End one session of this account by id. */
export async function revokeDevice(sessionId: string): Promise<void> {
    const res = await authFetch(`/devices/${sessionId}`, { method: 'DELETE' });
    if (!res.ok) throw await parseError(res);
}
// ── Recovery ────────────────────────────────────────────────────────────────
//
// There is no password reset, and there will not be one. On an end-to-end-encrypted
// account a server-issued reset is not a recovery: the server cannot re-wrap a master key it has
// never seen, so a "reset" would return an account whose library is unreadable. The recovery
// story is the escrow blob at `GET`/`PUT /v1/auth/escrow`, unwrapped client-side with the user's
// own recovery secret — see the backup-and-recovery design doc. What the surface *does* offer is
// a password **change**, above, authenticated by the password it replaces.
