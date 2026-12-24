/**
 * The transport seam for the sync feed. `SyncStore` and `ServerGateway` depend only on this
 * interface, so the store logic is unit-tested against a mock transport with no live server.
 *
 * The real implementation was `GrpcWebSyncTransport`, which framed a hand-rolled Protobuf
 * message into gRPC-web and reconciled a status that could arrive in headers *or* in a trailer
 * block. The feed now rides REST and the gRPC surface is gone entirely, so what
 * is left is [`RestSyncTransport`]: one call of the generated client.
 */

import { apiFailure, openApi } from '@/lib/wasm';
import {
    readPage,
    SyncDecodeError,
    type SyncRequest,
    type SyncResponse,
} from './wire';

/** A single page fetch. The cursor + page-size hint go in, one page comes back. */
export interface SyncTransport {
    sync(request: SyncRequest): Promise<SyncResponse>;
}

/**
 * A transport failure with the cross-transport `error.*` discriminator when the server supplied
 * one, plus the HTTP status.
 *
 * A client switches on `errorCode`, never on the status alone (api-surfaces Rejection Mapping):
 * the server answers RFC 9457 problem documents whose `code` extension is the stable catalog
 * key, and that key is what a client can act on. The status says how, the code says what.
 */
export class SyncTransportError extends Error {
    constructor(
        /** The HTTP status the server answered with, or `0` when nothing answered. */
        public readonly httpStatus: number,
        /** The stable `error.*` code, when the server sent one. */
        public readonly errorCode: string | undefined,
        message: string,
    ) {
        super(message);
        this.name = 'SyncTransportError';
    }
}

/** Everything the REST transport needs, injected so it stays free of app globals. */
export interface RestTransportConfig {
    /** The API origin, up to but not including `/v1`. */
    baseUrl: string;
    /** Returns the current bearer access token, or `null` when unauthenticated. */
    accessToken: () => string | null;
}

/**
 * REST transport for the sync feed. One `GET` per page; the opaque cursor carries resumption.
 */
export class RestSyncTransport implements SyncTransport {
    constructor(private readonly config: RestTransportConfig) {}

    async sync(request: SyncRequest): Promise<SyncResponse> {
        const api = await openApi(
            this.config.baseUrl,
            this.config.accessToken() ?? undefined,
        );
        try {
            return readPage(
                await api.syncFeed(request.cursor, request.pageSize),
            );
        } catch (error) {
            throw syncError(error);
        }
    }
}

/**
 * A failed call as this seam reports it: a refusal or a server that did not answer is a
 * {@link SyncTransportError}, and a success that is not the page the contract describes is a
 * {@link SyncDecodeError}.
 */
export function syncError(error: unknown): unknown {
    const failure = apiFailure(error);
    if (failure === null) return error;
    return failure.status >= 200 && failure.status < 300
        ? new SyncDecodeError(failure.message)
        : new SyncTransportError(failure.status, failure.code, failure.message);
}
