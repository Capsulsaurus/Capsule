/**
 * The `capsule-wasm` module: the crypto a guest runs in the tab, and the client every call to the
 * server goes through.
 */

import init, {
    type ApiFailure,
    CapsuleApi,
} from '@/generated/wasm/capsule_wasm';

let initialized: Promise<unknown> | null = null;

/**
 * Initialize the module once. In the browser call with no argument: the generated glue fetches
 * its sibling `.wasm`. Tests, and any other host, pass the bytes. A load that failed is tried
 * again by the next call.
 */
export function initWasm(input?: Parameters<typeof init>[0]): Promise<unknown> {
    if (!initialized) {
        initialized = init(input).catch((error) => {
            initialized = null;
            throw error;
        });
    }
    return initialized;
}

/**
 * The generated client for the server at `base`, in the session `token` opens when there is one.
 * An empty `base` is the origin this page came from.
 */
export async function openApi(
    base: string,
    token?: string,
): Promise<CapsuleApi> {
    await initWasm();
    return new CapsuleApi(base || window.location.origin, token);
}

/** The failure a call of {@link CapsuleApi} threw, or `null` for any other error. */
export function apiFailure(error: unknown): ApiFailure | null {
    return error instanceof Error && error.name === 'ApiFailure'
        ? (error as ApiFailure)
        : null;
}
