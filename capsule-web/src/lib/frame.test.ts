import { afterEach, expect, test } from 'bun:test';
import { deflateSync } from 'node:zlib';

import { FrameDecoder } from './frame';

const decoder = new FrameDecoder();
afterEach(() => decoder.close());

function chunk(kind: string, payload: Uint8Array): Buffer {
    const body = Buffer.concat([Buffer.from(kind, 'latin1'), payload]);
    const framed = Buffer.alloc(body.length + 8);
    framed.writeUInt32BE(payload.length, 0);
    body.copy(framed, 4);
    framed.writeUInt32BE(Bun.hash.crc32(body), body.length + 4);
    return framed;
}

/** A PNG of one row of 16-bit RGB samples, claiming to be `width` by `height`. */
function png(samples: number[], width: number, height: number): Uint8Array {
    const row = Buffer.alloc(samples.length * 2 + 1);
    samples.forEach((sample, i) => {
        row.writeUInt16BE(sample, i * 2 + 1);
    });
    const header = Buffer.alloc(13);
    header.writeUInt32BE(width, 0);
    header.writeUInt32BE(height, 4);
    header.set([16, 2, 0, 0, 0], 8);
    return Buffer.concat([
        Buffer.from('89504e470d0a1a0a', 'hex'),
        chunk('IHDR', header),
        chunk('IDAT', deflateSync(row)),
        chunk('IEND', new Uint8Array()),
    ]);
}

// The samples of `capsule-core`'s `a_frame_keeps_the_depth_the_file_holds`.
const samples = [0x1234, 0x1235, 0xffff, 0, 1, 0x8001];

test('a frame has the samples the core decodes, at the depth of the file', async () => {
    const file = png(samples, 2, 1);
    const frame = await decoder.decode(file, 'png');
    expect(frame).toEqual({
        width: 2,
        height: 1,
        rgb: new Uint16Array(samples),
        sourceDepth: 16,
        srgbAssumed: true,
        rendered: false,
    });
    expect(file.length).toBeGreaterThan(0); // the caller's bytes are still its own
});

test('ending the decoder answers the still it was on, and another can follow', async () => {
    const ended = decoder.decode(png(samples, 2, 1), 'png');
    await Promise.resolve();
    decoder.close();
    expect((await Promise.allSettled([ended]))[0]).toMatchObject({
        status: 'rejected',
        reason: { message: 'closed' },
    });
    expect((await decoder.decode(png(samples, 2, 1), 'png')).width).toBe(2);
});

test('a refused file is named, and the next one still decodes', async () => {
    const refused = [
        decoder.decode(new TextEncoder().encode('no picture'), 'txt'),
        decoder.decode(png(samples, 30_000, 30_000), 'png'),
        decoder.decode(png(samples, 2, 2), 'png'),
        decoder.decode(Buffer.from('....ftypheic', 'latin1'), 'heic'),
    ];
    const after = decoder.decode(png(samples, 2, 1), 'png');
    const codes = await Promise.allSettled(refused);
    expect(
        codes.map((it) => it.status === 'rejected' && it.reason.message),
    ).toEqual(['not_an_image', 'too_large', 'undecodable', 'unsupported']);
    expect((await after).width).toBe(2);
});
