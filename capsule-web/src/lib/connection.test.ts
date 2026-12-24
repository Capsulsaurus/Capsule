import { describe, expect, test } from 'bun:test';
import { dataCost, readableSize } from './connection';

describe('the cost of the connection', () => {
    test('is what the browser reports, the data saver first', () => {
        expect(dataCost({ connection: { type: 'cellular' } })).toBe('metered');
        expect(
            dataCost({ connection: { type: 'cellular', saveData: true } }),
        ).toBe('data-saver');
        expect(dataCost({ connection: { type: 'wifi' } })).toBeNull();
    });

    test('is not guessed where the browser reports nothing', () => {
        expect(dataCost({})).toBeNull();
        expect(dataCost(undefined)).toBeNull();
    });
});

test('a size is rounded to what a person reads', () => {
    expect(readableSize(10)).toEqual({ value: 1, unit: 'kilobyte' });
    expect(readableSize(41_600_000)).toEqual({ value: 42, unit: 'megabyte' });
    expect(readableSize(1_250_000_000)).toEqual({
        value: 1.3,
        unit: 'gigabyte',
    });
});
