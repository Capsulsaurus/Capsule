/**
 * The frame an inspection tool measures, decoded from an opened original in a worker. The same
 * Rust as every other client's, so the samples are the same (Inspection Tools).
 */

/** An upright, opaque still: `width * height * 3` samples of display-referred sRGB. */
export interface Frame {
    width: number;
    height: number;
    rgb: Uint16Array<ArrayBuffer>;
    /** Bits a channel in the file, where its header says. */
    sourceDepth?: number;
    /** The samples are only taken to be sRGB: no colour profile was applied. */
    srgbAssumed: boolean;
    /** A rendering of a RAW file, and not its sensor data. */
    rendered: boolean;
}

/** What the worker is sent. */
export interface Job {
    bytes: ArrayBuffer;
    extension: string;
}

/** What it answers. */
export type Answer = { frame: Frame } | { error: string };

/**
 * Why a still has no frame: `not_an_image`, `unsupported`, `too_large`, `undecodable`, or
 * `crashed` when the decoder did not survive it. `closed` when it was ended first.
 */
export class FrameError extends Error {
    override name = 'FrameError';
}

/** Decodes stills in one worker, one at a time. A worker that crashed is never used again. */
export class FrameDecoder {
    #worker: Worker | null = null;
    #last: Promise<unknown> = Promise.resolve();
    #fail: ((code: string) => void) | null = null;

    /** Decode a still. `extension` is its file's, for the RAW families a header does not name. */
    decode(bytes: Uint8Array, extension: string): Promise<Frame> {
        const next = this.#last.then(() => this.#run(bytes, extension));
        this.#last = next.catch(() => {});
        return next;
    }

    /** End the worker, and the still it is on. A later {@link decode} starts another. */
    close(): void {
        this.#worker?.terminate();
        this.#worker = null;
        this.#fail?.('closed');
    }

    #run(bytes: Uint8Array, extension: string): Promise<Frame> {
        this.#worker ??= new Worker(
            new URL('./frame.worker.ts', import.meta.url),
            { type: 'module' },
        );
        const worker = this.#worker;
        return new Promise((resolve, reject) => {
            const fail = (code: string) => {
                reject(new FrameError(code));
                if (code === 'crashed') this.close();
            };
            this.#fail = fail;
            worker.onmessage = ({ data }: MessageEvent<Answer>) =>
                'frame' in data ? resolve(data.frame) : fail(data.error);
            worker.onerror = (event) => {
                event.preventDefault();
                fail('crashed');
            };
            // A copy: the page may still draw the bytes it holds.
            const job: Job = { bytes: new Uint8Array(bytes).buffer, extension };
            worker.postMessage(job, [job.bytes]);
        });
    }
}
