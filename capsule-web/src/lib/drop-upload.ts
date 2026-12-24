// Guest-drop chunked uploader.
//
// It opens a drop session
// (`POST /d/{opaque-id}`) and streams the sealed ciphertext in chunks
// (`PATCH /d/{opaque-id}/{upload-id}`) using the upload protocol's chunk rules verbatim:
// `application/octet-stream`, an `X-Capsule-Offset`, and a per-chunk `X-Capsule-Checksum`
// (SHA-256 hex of the chunk body). It is deliberately minimal — sequential, fixed-size,
// 4 KiB-aligned chunks with no resumable/adaptive sophistication beyond what a guest upload
// needs. Contribute-only: the one thing it reads back is its own session's status
// (`GET /d/{opaque-id}/{upload-id}`), because the completing chunk is answered
// `waiting_for_processing` before the server's deposit has filed or refused the drop.
//
// Each request is a call of the generated client; what is here is the loop over three of them, and
// what a refusal means to the guest.

import type {
    ApiFailure,
    CapsuleApi,
    ChunkReceipt,
    DropStatusResponse,
} from '@/generated/wasm/capsule_wasm';
import type { PassphraseProver, SealedDropWire } from './drop-seal';
import { apiFailure } from './wasm';

/**
 * The client-facing failure classes a drop upload can surface. Each maps 1:1 to a `drop.error.*`
 * i18n catalog key in the route. A not-found / revoked / expired link is the deliberately
 * indistinguishable `unavailable` (a bare `404`, no body) — never distinguished from a probe.
 */
export type DropFailureCode =
    | 'unavailable'
    | 'rate_limited'
    | 'too_large'
    | 'quota'
    | 'cap'
    | 'passphrase'
    | 'unsupported_type'
    | 'generic';

/** A drop upload failure carrying the stable class the route localizes. */
export class DropUploadError extends Error {
    readonly code: DropFailureCode;
    constructor(code: DropFailureCode) {
        super(code);
        this.name = 'DropUploadError';
        this.code = code;
    }
}

/**
 * Chunk size for drop uploads: 1 MiB, a multiple of 4096 so every non-final chunk satisfies the
 * upload protocol's 4 KiB alignment rule (invariant 10). Comfortably under the server's 16 MiB
 * per-chunk ceiling.
 */
const CHUNK_SIZE = 1 << 20;

/** Lowercase-hex SHA-256 of `bytes` — the `X-Capsule-Checksum` wire format (matches the server's
 *  `hash_bytes`). Uses Web Crypto, available in browsers and the bun test runner alike. */
export async function sha256Hex(bytes: Uint8Array): Promise<string> {
    const digest = await crypto.subtle.digest('SHA-256', bytes as BufferSource);
    return Array.from(new Uint8Array(digest))
        .map((b) => b.toString(16).padStart(2, '0'))
        .join('');
}

/** Map a rejection (HTTP status + optional stable `error.*` code) to a client failure class. */
function classifyFailure(status: number, code: string | null): DropFailureCode {
    // The code is checked first and the status is the fallback. Two of the codes below share a
    // status with each other — a refused passphrase and an exhausted quota are both `403` — so
    // switching on the status alone would collapse "retype your passphrase" into "this link's
    // owner is out of space".
    switch (code) {
        case 'error.drop.cap_exhausted':
            return 'cap';
        case 'error.drop.passphrase_required':
            return 'passphrase';
        case 'error.drop.rate_limited':
            return 'rate_limited';
        case 'error.quota.exceeded':
        case 'error.quota.grace_locked':
        case 'error.quota.suspended':
            return 'quota';
        case 'error.drop.file_too_large':
        case 'error.upload.file_too_large':
            return 'too_large';
        case 'error.upload.unsupported_content_type':
            return 'unsupported_type';
        default:
            break;
    }
    if (status === 404) return 'unavailable';
    if (status === 429) return 'rate_limited';
    if (status === 413) return 'too_large';
    return 'generic';
}

/** What to throw for a call that failed: the class of the refusal, or the error itself. */
function toUploadError(error: unknown): unknown {
    const failure = refusalOf(error);
    return failure === null
        ? error
        : new DropUploadError(
              classifyFailure(failure.status, failure.code ?? null),
          );
}

/** The refusal behind `error`, or `null` when no server answered or its answer was no refusal. */
function refusalOf(error: unknown): ApiFailure | null {
    const failure = apiFailure(error);
    return failure !== null && failure.status >= 400 ? failure : null;
}

/**
 * The chunk refusals that are waits rather than failures: `503` (a store could not answer) and
 * `507` (the server's disk is full). Nothing of the refused chunk was kept, so the same chunk at
 * the same offset lands once the wait is over — or is answered as the replay it is.
 */
const WAIT_STATUSES = new Set([503, 507]);

/**
 * How many times one chunk is resent after a wait before the upload gives up. Bounded so a
 * server whose disk never frees cannot hold a guest's tab open forever: at the server's own
 * five-minute full-disk wait this is twenty-five minutes.
 */
export const MAX_CHUNK_WAITS = 5;

/** The wait used when a refusal names none: the server's own outage wait. */
const DEFAULT_WAIT_MS = 30_000;

/** The longest single wait honoured, so a hostile or broken `Retry-After` cannot park a tab. */
export const MAX_WAIT_MS = 10 * 60_000;

/**
 * How long to wait before resending a refused chunk, in milliseconds.
 *
 * `Retry-After` first (delta-seconds, or an HTTP date), then the body's `retry_after`
 * (the same seconds), then {@link DEFAULT_WAIT_MS}; clamped to `[1 s, MAX_WAIT_MS]`.
 */
export function retryDelayMs(
    header: string | null,
    retryAfter: number | null,
    nowMs: number,
): number {
    let ms: number | null = null;
    if (header !== null && header.trim() !== '') {
        const trimmed = header.trim();
        if (/^\d+$/.test(trimmed)) {
            ms = Number(trimmed) * 1000;
        } else {
            const at = Date.parse(trimmed);
            if (Number.isFinite(at)) ms = at - nowMs;
        }
    }
    if (ms === null && retryAfter !== null) ms = retryAfter * 1000;
    if (ms === null || !Number.isFinite(ms)) ms = DEFAULT_WAIT_MS;
    return Math.min(Math.max(ms, 1000), MAX_WAIT_MS);
}

const realSleep = (ms: number) =>
    new Promise<void>((resolve) => setTimeout(resolve, ms));

/**
 * The chunk answers that leave whether the chunk landed unknown: a gateway (`502`) or a proxy
 * timeout (`504`) answered in the server's place. The session's status says where it stands, so
 * the uploader asks it rather than failing a drop the server may already be filing.
 */
const GATEWAY_STATUSES = new Set([502, 504]);

/** The first wait between status polls; each later one doubles, up to {@link STATUS_POLL_MAX_MS}. */
export const STATUS_POLL_INITIAL_MS = 1000;

/** The longest wait between two status polls. */
export const STATUS_POLL_MAX_MS = 30_000;

/**
 * How many status polls a deposit is given before the uploader stops asking: about eighteen
 * minutes in all, which a re-hash of the largest drop a browser seals comfortably fits.
 */
export const MAX_STATUS_POLLS = 40;

/** The wait before status poll `attempt` (zero-based): exponential, capped. */
export function statusPollDelayMs(attempt: number): number {
    return Math.min(
        STATUS_POLL_INITIAL_MS * 2 ** Math.min(attempt, 30),
        STATUS_POLL_MAX_MS,
    );
}

/** What one status probe said: the session's state, a link that is gone, or nothing usable. */
type Probe =
    | { kind: 'status'; status: DropStatusResponse }
    | { kind: 'gone' }
    | { kind: 'unknown' };

/** Ask the session's status once. Never throws: whatever is not an answer is `unknown`. */
async function probeStatus(
    api: CapsuleApi,
    opaqueId: string,
    uploadId: string,
): Promise<Probe> {
    try {
        return {
            kind: 'status',
            status: await api.dropStatus(opaqueId, uploadId),
        };
    } catch (error) {
        return apiFailure(error)?.status === 404
            ? { kind: 'gone' }
            : { kind: 'unknown' };
    }
}

/** Whether the session's deposit has started, so no chunk is left to send. */
function depositStarted(status: string): boolean {
    return (
        status === 'waiting_for_processing' ||
        status === 'completed' ||
        status === 'failed_processing'
    );
}

/**
 * Poll the session's status with backoff until its deposit ends. Resolves once the drop is
 * filed (`completed`); rejects with the deposit's failure class once it is refused
 * (`failed_processing`, classified by its `error.*` code), with `unavailable` when the link stops
 * answering for the session, and with `generic` once {@link MAX_STATUS_POLLS} polls pass without
 * an outcome.
 */
async function awaitDeposit(
    api: CapsuleApi,
    opaqueId: string,
    uploadId: string,
    sleep: (ms: number) => Promise<void>,
): Promise<void> {
    for (let attempt = 0; attempt < MAX_STATUS_POLLS; attempt++) {
        await sleep(statusPollDelayMs(attempt));
        const probe = await probeStatus(api, opaqueId, uploadId);
        if (probe.kind === 'gone') throw new DropUploadError('unavailable');
        if (probe.kind === 'unknown') continue;
        if (probe.status.status === 'completed') return;
        if (probe.status.status === 'failed_processing') {
            throw new DropUploadError(
                classifyFailure(0, probe.status.error_code ?? null),
            );
        }
    }
    throw new DropUploadError('generic');
}

/**
 * Open a drop session and return its id. A proof refused because this browser's clock is far from
 * the server's is made again, once, by the server's clock: the guest typed the right passphrase,
 * and telling them otherwise would hold for as long as their clock is wrong.
 */
async function openSession(
    api: CapsuleApi,
    opaqueId: string,
    sealed: SealedDropWire,
    prover: PassphraseProver | null,
): Promise<string> {
    const open = () =>
        api.createDrop(opaqueId, {
            ...sealed.descriptor,
            size: sealed.size,
            // Absent rather than null when there is no passphrase: the body is strict, and a
            // present-null is a value the server would have to decide what to do with.
            ...(prover ? { passphrase_proof: prover.prove() } : {}),
        });
    try {
        return (await open()).upload_id;
    } catch (error) {
        const refusal = refusalOf(error);
        const serverTime = refusal?.body?.server_time;
        const resynced =
            refusal?.code === 'error.drop.passphrase_required' &&
            typeof serverTime === 'number' &&
            prover?.resync(serverTime);
        if (!resynced) throw toUploadError(error);
    }
    try {
        return (await open()).upload_id;
    } catch (error) {
        throw toUploadError(error);
    }
}

/** Options for {@link uploadDrop}. */
export interface UploadDropOptions {
    /** The client for the server that issued the link. */
    api: CapsuleApi;
    /** The link's `{opaque-id}` URL path component. */
    opaqueId: string;
    /** The sealed drop (from `drop-seal`'s `sealAsset`). */
    sealed: SealedDropWire;
    /** Makes the proof a passphrase-gated link asks for, else null/undefined. */
    prover?: PassphraseProver | null;
    /** Progress callback, `fraction` in `[0, 1]`, invoked after each acknowledged chunk. */
    onProgress?: (fraction: number) => void;
    /** Waits out a `503`/`507` before a chunk is resent (defaults to a timer); injectable. */
    sleep?: (ms: number) => Promise<void>;
    /** The wall clock in milliseconds, for an HTTP-date `Retry-After`; injectable for tests. */
    now?: () => number;
}

/**
 * Open a drop session and upload the sealed ciphertext in aligned chunks. Resolves when the drop
 * has been filed into the owner's inbox; rejects with a {@link DropUploadError} carrying the
 * failure class on any rejection (a mid-upload failure surfaces the class of the chunk that
 * failed). A chunk refused with `503` or `507` is a wait, not a failure: the uploader waits out
 * `Retry-After` and resends the same chunk at the same offset, up to {@link MAX_CHUNK_WAITS}
 * times, and only then fails with that chunk's class. A chunk answered `502` or `504` may have
 * landed: the uploader waits, asks the session's status, and continues from what it says.
 *
 * The completing chunk is answered `waiting_for_processing` while the server re-hashes and files
 * the drop, so the uploader then polls the session's status with backoff and reports the
 * deposit's outcome: filed, or refused with the deposit's failure class.
 */
export async function uploadDrop(opts: UploadDropOptions): Promise<void> {
    const {
        api,
        opaqueId,
        sealed,
        prover,
        onProgress,
        sleep = realSleep,
        now = Date.now,
    } = opts;

    // 1. Open the drop session. The descriptor + declared size are validated server-side here.
    const uploadId = await openSession(api, opaqueId, sealed, prover ?? null);

    // 2. Stream the ciphertext in sequential, aligned chunks until the server has all of it.
    const ciphertext = sealed.ciphertext;
    const total = ciphertext.length;
    let offset = 0;
    let waits = 0;
    // The session's state after the last chunk. `null` when the server named none, which only a
    // server predating the status probe does: its completing chunk answered once the drop was
    // filed, so there is nothing to poll.
    let uploadStatus: string | null = null;
    while (offset < total) {
        const end = Math.min(offset + CHUNK_SIZE, total);
        const chunk = ciphertext.subarray(offset, end);
        const checksum = await sha256Hex(chunk);

        let receipt: ChunkReceipt;
        try {
            receipt = await api.appendDropChunk(
                opaqueId,
                uploadId,
                offset,
                checksum,
                chunk,
            );
        } catch (error) {
            const refusal = refusalOf(error);
            if (refusal === null) throw error;
            if (
                GATEWAY_STATUSES.has(refusal.status) &&
                waits < MAX_CHUNK_WAITS
            ) {
                // The chunk may have landed, and may have completed the drop: wait, then ask the
                // session rather than spend a guest's file on a drop the server is filing.
                waits += 1;
                await sleep(
                    retryDelayMs(refusal.retryAfter ?? null, null, now()),
                );
                const probe = await probeStatus(api, opaqueId, uploadId);
                if (probe.kind === 'gone') {
                    throw new DropUploadError('unavailable');
                }
                if (probe.kind === 'status') {
                    const { status } = probe.status;
                    if (status === 'failed_processing') {
                        throw new DropUploadError(
                            classifyFailure(0, probe.status.error_code ?? null),
                        );
                    }
                    if (depositStarted(status)) {
                        onProgress?.(1);
                        if (status === 'completed') return;
                        uploadStatus = status;
                        break;
                    }
                    const resumed = probe.status.received_bytes;
                    if (resumed > offset) {
                        offset = Math.min(resumed, total);
                        // The session may hold every byte yet still be `uploading`: the deposit
                        // outcome is then read after the loop, never assumed filed.
                        uploadStatus = status;
                        onProgress?.(
                            total === 0 ? 1 : Math.min(offset / total, 1),
                        );
                    }
                }
                // Otherwise resend from where the session stands; a chunk that did land is
                // answered as the replay it is.
                continue;
            }
            if (WAIT_STATUSES.has(refusal.status) && waits < MAX_CHUNK_WAITS) {
                // Nothing of this chunk was kept: wait, then resend it at the same offset.
                waits += 1;
                const wait = refusal.body?.retry_after;
                await sleep(
                    retryDelayMs(
                        refusal.retryAfter ?? null,
                        typeof wait === 'number' ? wait : null,
                        now(),
                    ),
                );
                continue;
            }
            throw toUploadError(refusal);
        }
        waits = 0;

        // The server echoes the authoritative new offset; fall back to our own bookkeeping.
        const next = receipt.offset ?? end;
        offset = next > offset ? next : end;
        uploadStatus = receipt.status ?? null;
        onProgress?.(total === 0 ? 1 : Math.min(offset / total, 1));
    }

    // 3. Every byte is with the server. Its deposit re-hashes and files the drop after the
    //    completing chunk was answered, so the outcome is read from the session's status.
    if (uploadStatus === null || uploadStatus === 'completed') return;
    await awaitDeposit(api, opaqueId, uploadId, sleep);
}
