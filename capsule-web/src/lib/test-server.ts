/**
 * For the tests: the built `capsule-wasm` module, and a server its calls reach through the global
 * `fetch`, which is the one door they have.
 */

import { readFileSync } from 'node:fs';

import type { CapsuleApi } from '@/generated/wasm/capsule_wasm';
import { initWasm, openApi } from './wasm';

/** Initialize the module from the file `mise run build-wasm` writes. */
export function loadWasm(): Promise<unknown> {
    return initWasm({
        module_or_path: readFileSync(
            new URL('../generated/wasm/capsule_wasm_bg.wasm', import.meta.url),
        ),
    });
}

/** One request as it left the page. */
export interface Served {
    /** The path and query. */
    url: string;
    method: string;
    headers: Headers;
    body: Uint8Array;
}

/** The origin the calls are made to. */
export const ORIGIN = 'https://capsule.test';

/** Answer every request with `handler`, and record it. Call {@link restoreFetch} when done. */
export function serve(
    handler: (request: Served) => Response | Promise<Response>,
): Served[] {
    const requests: Served[] = [];
    globalThis.fetch = (async (input: Request) => {
        const url = new URL(input.url);
        const served: Served = {
            url: url.pathname + url.search,
            method: input.method,
            headers: input.headers,
            body: new Uint8Array(await input.arrayBuffer()),
        };
        requests.push(served);
        // A constructed `Response` has no URL, which every answer to a real request has.
        const response = await handler(served);
        return Object.defineProperty(response, 'url', { value: input.url });
    }) as typeof fetch;
    return requests;
}

const realFetch = globalThis.fetch;

export function restoreFetch(): void {
    globalThis.fetch = realFetch;
}

/** The generated client for {@link ORIGIN}. */
export function testApi(token?: string): Promise<CapsuleApi> {
    return openApi(ORIGIN, token);
}

/** The JSON a request carried. */
export function sentJson(request: Served): unknown {
    return JSON.parse(new TextDecoder().decode(request.body));
}
