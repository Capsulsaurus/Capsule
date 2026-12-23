import { describe, expect, test } from 'vitest';
import { describeDrift } from './check-rule-lock.mjs';
import {
    formatLock,
    invariantTexts,
    pageDrift,
    parseLock,
    statementDigests,
} from './lib/rule-lock.mjs';
import { accept } from './rules-accept.mjs';

const page = (...rules) =>
    `---\ntitle: X\n---\n\n:::rules[Keys]{complete}\n\n${rules.join('\n\n')}\n\n:::\n`;
const PAGE = 'design/x';
/** A lock that accepted `source`. */
const lockOf = (source) => {
    const lock = new Map();
    accept(lock, new Map([[PAGE, source]]), [PAGE]);
    return lock;
};
const drift = (before, after) =>
    pageDrift(PAGE, statementDigests(after), lockOf(before).get(PAGE)).map(
        ({ label, kind, to }) => [label, kind, ...(to ? [to] : [])],
    );
const BASE = page('K1. One.', 'K2. Two.');

describe('rule lock', () => {
    test('says nothing of a rule that was wrapped, built or moved on the page', () => {
        expect(
            drift(
                page('K1. One rule\nwrapped.', 'K2 (planned #1). Two.'),
                page('K2. Two.', 'K1. One\nrule wrapped.'),
            ),
        ).toEqual([]);
    });

    test.each([
        ['a changed rule', page('K1. One.', 'K2. Too.'), [['K2', 'changed']]],
        ['a removed rule', page('K1. One.'), [['K2', 'gone']]],
        [
            'a renumbered rule',
            page('K1. New.', 'K2. One.', 'K3. Two.'),
            [
                ['K1', 'moved', 'K2'],
                ['K2', 'moved', 'K3'],
                ['K3', 'new'],
            ],
        ],
        [
            'a skipped number',
            page('K1. One.', 'K2. Two.', 'K4. Four.'),
            [
                ['K4', 'new'],
                ['K3', 'gap'],
            ],
        ],
    ])('reports %s', (_name, after, expected) => {
        expect(drift(BASE, after)).toEqual(expected);
    });

    test('covers a continuation paragraph of a rule', () => {
        const long = (word) => page(`K1. One.\n\nAnd ${word}.`);
        expect(drift(long('this'), long('that'))).toEqual([['K1', 'changed']]);
    });

    test('accepts a change, and refuses a renumbering', () => {
        const lock = lockOf(BASE);
        const changed = page('K1. One.', 'K2. Too.');
        accept(lock, new Map([[PAGE, changed]]), [`${PAGE}#K2`]);
        expect(
            pageDrift(PAGE, statementDigests(changed), lock.get(PAGE)),
        ).toEqual([]);
        const swapped = page('K1. Too.', 'K2. One.');
        expect(() => accept(lock, new Map([[PAGE, swapped]]), [PAGE])).toThrow(
            /cannot be accepted/,
        );
    });

    test('retires a label for good, with its reason', () => {
        const lock = lockOf(BASE);
        const without = new Map([[PAGE, page('K1. One.')]]);
        expect(() => accept(lock, without, [`${PAGE}#K2`])).toThrow(
            /--retired/,
        );
        accept(lock, without, [`${PAGE}#K2`], 'merged into K1');
        const read = parseLock(formatLock(lock));
        expect(read).toEqual(lock);
        const driftOf = (source) =>
            pageDrift(PAGE, statementDigests(source), read.get(PAGE)).map(
                ({ label, kind }) => [label, kind],
            );
        expect(driftOf(page('K1. One.'))).toEqual([]);
        expect(driftOf(page('K1. One.', 'K3. Three.'))).toEqual([
            ['K3', 'new'],
        ]);
        expect(driftOf(BASE)).toEqual([['K2', 'reused']]);
    });

    test('says who cites a changed rule', () => {
        expect(
            describeDrift({ page: PAGE, label: 'K2', kind: 'changed' }, [
                'design/y:4',
                'a/b.rs:9',
            ]),
        ).toMatch(/K2 changed\. It is cited by design\/y:4, a\/b\.rs:9\./);
    });

    test('reads numbered invariants from a list or a table, status aside', () => {
        const list =
            '## System invariants\n\n1. **A.** x\n2. B\n\n## Steps\n\n1. C\n';
        expect([...invariantTexts(list).keys()]).toEqual([
            'invariant-1',
            'invariant-2',
        ]);
        const row = (status) =>
            statementDigests(
                `## Invariants\n\n### By number\n\n| 7 | text | 403 | ${status} |\n`,
            );
        expect(row('Built')).toEqual(row('Planned'));
        expect(row('Built').size).toBe(1);
    });
});
