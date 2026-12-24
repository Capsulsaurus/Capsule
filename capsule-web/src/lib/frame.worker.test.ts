import { expect, mock, test } from 'bun:test';

// The worker's own script, run here with a module that does not load.
test('a decoder that does not load answers every still', async () => {
    mock.module('@/generated/wasm-decode/capsule_wasm', () => ({
        default: () => Promise.reject(new Error('no module')),
        decodeFrame: () => {
            throw new Error('never reached');
        },
    }));
    const answers: unknown[] = [];
    let hear: ((event: { data: unknown }) => Promise<void>) | undefined;
    const real = {
        addEventListener: globalThis.addEventListener,
        postMessage: globalThis.postMessage,
    };
    Object.assign(globalThis, {
        addEventListener: (_: string, listener: typeof hear) => {
            hear = listener;
        },
        postMessage: (message: unknown) => answers.push(message),
    });
    try {
        await import('./frame.worker');
        for (let still = 0; still < 2; still += 1) {
            await hear?.({
                data: { bytes: new ArrayBuffer(1), extension: '' },
            });
        }
    } finally {
        Object.assign(globalThis, real);
        mock.restore();
    }
    expect(answers).toEqual([{ error: 'crashed' }, { error: 'crashed' }]);
});
