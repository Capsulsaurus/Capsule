/**
 * Decodes one still at a time, away from the page that holds the keys. {@link FrameDecoder} starts
 * it and ends it.
 */

import init, { decodeFrame } from '@/generated/wasm-decode/capsule_wasm';
import type { Answer, Job } from './frame';

const ready = init();
// A failure is told to each still that waits on it, below.
ready.catch(() => {});

const answer = (message: Answer, transfer: Transferable[] = []) =>
    postMessage(message, { transfer });

addEventListener('message', async ({ data }: MessageEvent<Job>) => {
    try {
        await ready;
    } catch {
        // The module did not load: this worker is of no use, and the next one tries again.
        answer({ error: 'crashed' });
        return;
    }
    try {
        const decoded = decodeFrame(new Uint8Array(data.bytes), data.extension);
        const { width, height, sourceDepth, srgbAssumed, rendered } = decoded;
        // A plain buffer: the module's memory is not shared.
        const rgb = decoded.takeRgb() as Uint16Array<ArrayBuffer>;
        const frame = { width, height, sourceDepth, srgbAssumed, rendered };
        answer({ frame: { ...frame, rgb } }, [rgb.buffer]);
    } catch (error) {
        // A trap leaves the module unusable. Only the errors it names are answers.
        const named = error instanceof Error && error.name === 'Error';
        answer({ error: named ? error.message : 'crashed' });
    }
});
