import { describe, expect, test } from 'bun:test';
import { dataCost, readableSize, spendRequest } from './connection';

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

test('what is asked names the files that would be sent, one of them on a retry', () => {
    const cellular = { connection: { type: 'cellular' } };
    expect(spendRequest([1_000, 2_000], cellular)).toEqual({
        cost: 'metered',
        count: 2,
        bytes: 3_000,
    });
    expect(spendRequest([1_000], cellular)?.count).toBe(1);
    expect(spendRequest([1_000], {})).toBeNull();
});
