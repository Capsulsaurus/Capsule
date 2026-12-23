import { describe, expect, test } from 'bun:test';
import { sourceUrl } from './source';

const UPSTREAM = 'https://github.com/Capsulsaurus/Capsule';

describe('sourceUrl', () => {
    test('is upstream unless the builder names a tree', () => {
        expect(sourceUrl(undefined)).toBe(UPSTREAM);
        expect(sourceUrl('  ')).toBe(UPSTREAM);
        expect(sourceUrl(' https://git.example/fork ')).toBe(
            'https://git.example/fork',
        );
    });

    test('never becomes a link that runs or loads something else', () => {
        for (const bad of ['javascript:alert(1)', '//evil.example', 'fork']) {
            expect(sourceUrl(bad)).toBe(UPSTREAM);
        }
    });
});
