/**
 * The account calls, over the client generated from `capsule-server/openapi.json`.
 *
 * Every request is a call of `CapsuleApi` (`capsule-wasm`), so its path, headers and body are the
 * contract's, and every type below is one the contract yields. What is here is the session: which
 * token a call carries, when it is refreshed, and what a refusal does to it.
 */

import type {
    CapsuleApi,
    DevicesResponse,
    EnrollmentResponse,
    LoginRequest,
    OidcAuthorizationResponse,
    OidcAuthorizeRequest,
    OidcCallbackRequest,
    ProfileResponse,
    RegisterRequest,
    SecondFactorChallenge,
    SessionView,
    SignIn,
    UpdateProfileRequest,
} from '@/generated/wasm/capsule_wasm';
import {
    clearTokens,
    getAccessToken,
    getDeviceToken,
    getRefreshToken,
    isAccessTokenValid,
    saveTokens,
    type TokenPair,
} from './auth';
import { apiFailure, openApi } from './wasm';

const API_BASE = import.meta.env.PUBLIC_API_URL ?? 'http://localhost:3000';

/** The code of the one `401` that is about the access token rather than what the call carried. */
const TOKEN_REFUSED = 'error.request.unauthenticated';

export class ApiError extends Error {
    constructor(
        /** The status answered, or `0` when nothing was. */
        public readonly status: number,
        message: string,
        /** The stable `error.*` code, when the server sent an RFC 9457 problem. */
        public readonly code?: string,
    ) {
        super(message);
        this.name = 'ApiError';
    }
}

/**
 * Make one call. A refusal is an {@link ApiError}; a server that did not answer is thrown as it
 * is, because the pages word that themselves.
 */
async function send<T>(
    call: (api: CapsuleApi) => Promise<T>,
    token?: string,
): Promise<T> {
    const api = await openApi(API_BASE, token);
    try {
        return await call(api);
    } catch (error) {
        const failure = apiFailure(error);
        throw failure !== null && failure.status !== 0
            ? new ApiError(failure.status, failure.message, failure.code)
            : error;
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
        saveTokens(
            await send((api) => api.refresh({ refresh_token: refreshToken })),
        );
        return true;
    } catch (error) {
        if (error instanceof ApiError && error.status === 401) clearTokens();
        return false;
    }
}

/** Refresh, or say why the call cannot be made: put off, or signed out and sent to `/login`. */
async function refreshOrLeave(): Promise<void> {
    if (await refreshAccessToken()) return;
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

/**
 * Make a call in the stored session, refreshing the access token when it is about to expire and
 * once more when the server refuses it. Any other `401` is about what the call itself carried, a
 * wrong password or code, and is thrown like every refusal.
 */
export async function inSession<T>(
    call: (api: CapsuleApi) => Promise<T>,
): Promise<T> {
    if (!isAccessTokenValid()) await refreshOrLeave();
    const attempt = () => send(call, getAccessToken() ?? undefined);
    try {
        return await attempt();
    } catch (error) {
        if (!(error instanceof ApiError) || error.code !== TOKEN_REFUSED) {
            throw error;
        }
    }
    await refreshOrLeave();
    return attempt();
}

// ── Signing in ──────────────────────────────────────────────────────────────

/**
 * The half-finished sign-in of an account with a confirmed second factor. `mfaRequired` is set
 * here, from which of the two the server answered.
 */
export interface LoginMfaRequiredResponse extends SecondFactorChallenge {
    mfaRequired: true;
}

/** Whether a login answer still needs a code. */
export function needsSecondFactor(
    result: TokenPair | LoginMfaRequiredResponse,
): result is LoginMfaRequiredResponse {
    return 'mfaRequired' in result;
}

/** What every door that opens a session answers, the password and the provider alike. */
function readSignIn(answer: SignIn): TokenPair | LoginMfaRequiredResponse {
    if (answer.second_factor) {
        return { ...answer.second_factor, mfaRequired: true };
    }
    if (answer.tokens) return answer.tokens;
    throw new Error('the sign-in answered neither a session nor a challenge');
}

export async function login(body: {
    email: string;
    password: string;
}): Promise<TokenPair | LoginMfaRequiredResponse> {
    const deviceToken = getDeviceToken();
    const request: LoginRequest = deviceToken
        ? { ...body, device_token: deviceToken }
        : body;
    return readSignIn(await send((api) => api.login(request)));
}

export function register(body: RegisterRequest): Promise<TokenPair> {
    return send((api) => api.register(body));
}

export async function logout(): Promise<void> {
    try {
        await inSession((api) => api.logout());
    } finally {
        clearTokens();
    }
}

/**
 * Complete a sign-in with a code.
 *
 * This is the request that opens the session, which is why the advisory `cohort_hash` would ride
 * here rather than on `login` — the browser sends neither today, so a web session shows in the
 * devices view without a cohort, which is honest.
 */
export function verifyTotpLogin(
    mfaToken: string,
    totpCode: string,
): Promise<TokenPair> {
    return send((api) =>
        api.verifyTotpLogin({ mfa_token: mfaToken, totp_code: totpCode }),
    );
}

/**
 * Whether this deployment offers single sign-on through an identity provider: `auth.oidc` is
 * `null` when there is none, so the login reads one field rather than probing the authorize.
 */
export async function oidcAvailable(): Promise<boolean> {
    const info = await send((api) => api.serverInfo());
    return info.auth.oidc != null;
}

/** Begin a sign-in through the identity provider. Unauthenticated. */
export function beginOidcLogin(
    body: OidcAuthorizeRequest,
): Promise<OidcAuthorizationResponse> {
    return send((api) => api.beginOidcLogin(body));
}

/**
 * Finish a sign-in with what the provider's redirect carried. Answers exactly what `login` does:
 * a token pair, or the same second-factor challenge, finished by {@link verifyTotpLogin}. The body
 * is strict: the redirect's other parameters (`error`, `iss`, …) are not forwarded.
 */
export async function completeOidcLogin(
    body: OidcCallbackRequest,
): Promise<TokenPair | LoginMfaRequiredResponse> {
    return readSignIn(await send((api) => api.completeOidcLogin(body)));
}

// ── The second factor ───────────────────────────────────────────────────────

export function totpEnroll(): Promise<EnrollmentResponse> {
    return inSession((api) => api.totpEnroll());
}

export function totpVerifyEnrollment(totpCode: string): Promise<void> {
    return inSession((api) =>
        api.totpVerifyEnrollment({ totp_code: totpCode }),
    );
}

export function totpDisable(totpCode: string): Promise<void> {
    return inSession((api) => api.totpDisable({ totp_code: totpCode }));
}

// ── The profile ─────────────────────────────────────────────────────────────

/** The whole of what the server stores about a person. */
export type UserProfile = ProfileResponse;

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

export function getProfile(): Promise<UserProfile> {
    return inSession((api) => api.getProfile());
}

/**
 * A partial edit. An absent `display_name` leaves it alone; an explicit `null` clears it.
 *
 * There is no `email` field, and its absence is a decision rather than an oversight: changing a
 * login address needs proof the caller controls the new one, and this deployment has no way to
 * obtain it. See the Profile Surface in the authentication design doc.
 */
export function updateProfile(
    body: UpdateProfileRequest,
): Promise<UserProfile> {
    return inSession((api) => api.updateProfile(body));
}

/**
 * Replace the password, authenticated by the one it replaces.
 *
 * Every **other** session of the account ends; this one is re-opened under its own id, so the
 * caller's tokens keep working and nobody else's do.
 */
export function changePassword(
    currentPassword: string,
    newPassword: string,
): Promise<void> {
    return inSession((api) =>
        api.changePassword({
            current_password: currentPassword,
            new_password: newPassword,
        }),
    );
}

// ── Devices ─────────────────────────────────────────────────────────────────

/** One live session of the account. */
export type Device = SessionView;

export function getDevices(): Promise<DevicesResponse> {
    return inSession((api) => api.listDevices());
}

// ── Recovery ────────────────────────────────────────────────────────────────
//
// There is no password reset, and there will not be one. On an end-to-end-encrypted
// account a server-issued reset is not a recovery: the server cannot re-wrap a master key it has
// never seen, so a "reset" would return an account whose library is unreadable. The recovery
// story is the escrow blob at `GET`/`PUT /v1/auth/escrow`, unwrapped client-side with the user's
// own recovery secret — see the backup-and-recovery design doc. What the surface *does* offer is
// a password **change**, above, authenticated by the password it replaces.
