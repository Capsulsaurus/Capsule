/**
 * What the browser says the connection costs. It is asked before an upload the visitor started, so
 * a phone on mobile data does not send a gigabyte unasked (design/networking-admission,
 * Admission and Priority).
 */

/** A connection that costs the visitor something. */
export type DataCost = 'metered' | 'data-saver';

/** The part of the Network Information API this reads. Only some browsers have it. */
interface NetworkInformation {
    readonly saveData?: boolean;
    readonly type?: string;
}

/**
 * The cost of the current connection, or `null` when the browser reports none.
 *
 * Browsers without the API report nothing at all, on a desk as on a phone. Asking every one of
 * their visitors would teach people to dismiss the question, and nothing is sent here that the
 * visitor did not choose, so an unknown connection is not asked about.
 */
export function dataCost(
    source: unknown = globalThis.navigator,
): DataCost | null {
    const connection = (source as { connection?: NetworkInformation } | null)
        ?.connection;
    if (connection?.saveData) return 'data-saver';
    if (connection?.type === 'cellular') return 'metered';
    return null;
}

/** What is about to be sent, and what the connection costs. */
export interface SpendRequest {
    cost: DataCost;
    count: number;
    bytes: number;
}

/** What to ask before sending files of these `sizes`, or `null` when nothing is to be asked. */
export function spendRequest(
    sizes: number[],
    source: unknown = globalThis.navigator,
): SpendRequest | null {
    const cost = dataCost(source);
    return (
        cost && {
            cost,
            count: sizes.length,
            bytes: sizes.reduce((sum, size) => sum + size, 0),
        }
    );
}

/** `bytes` as a size a person reads: the unit and rounding, for `Intl.NumberFormat`. */
export function readableSize(bytes: number): {
    value: number;
    unit: 'kilobyte' | 'megabyte' | 'gigabyte';
} {
    if (bytes >= 1e9) {
        return { value: Math.round(bytes / 1e8) / 10, unit: 'gigabyte' };
    }
    if (bytes >= 1e6) {
        return { value: Math.round(bytes / 1e6), unit: 'megabyte' };
    }
    return { value: Math.max(1, Math.round(bytes / 1e3)), unit: 'kilobyte' };
}
