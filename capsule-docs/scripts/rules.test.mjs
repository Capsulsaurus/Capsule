import { describe, expect, test } from 'vitest';
import {
    governsFindings,
    pagesGoverning,
    parseGoverns,
} from './lib/governs.mjs';
import { ruleBlocks, ruleFindings, ruleStatus, rulesOf } from './lib/rules.mjs';
import { embedsOf, rustItem } from './lib/rust-items.mjs';

const block = (body, attributes = '{complete}') =>
    `---\ntitle: X\n---\n\n:::rules[Keys]${attributes}\n\n${body}\n\n:::\n`;
const messages = (source) => ruleFindings(source).map(({ message }) => message);

describe('rule blocks', () => {
    test('reads labels, nesting and status', () => {
        const source = block(
            'K1. One.\n\nK1.1. Under one.\n\nK2 (planned #12, #13). Two.',
        );
        expect(
            rulesOf(source).map(({ label, issues }) => [label, issues]),
        ).toEqual([
            ['K1', null],
            ['K1.1', null],
            ['K2', '#12, #13'],
        ]);
        expect(ruleStatus(source)).toEqual({ built: 2, total: 3 });
        expect(ruleFindings(source)).toEqual([]);
    });

    test('a planned block marks its rules', () => {
        const source = block('K1. One.', '{open="why" planned="#9"}');
        expect(ruleStatus(source)).toEqual({ built: 0, total: 1 });
        expect(ruleBlocks(source)[0].open).toBe('why');
        expect(ruleFindings(source)).toEqual([]);
    });

    test('a page with no rules has no status', () => {
        expect(ruleStatus('text')).toBeUndefined();
    });

    test('a label in prose or a fence is not a rule', () => {
        expect(rulesOf('K1. Not in a block.')).toEqual([]);
        expect(rulesOf(block('```\nK1. Fenced.\n```'))).toEqual([]);
    });

    test.each([
        ['a repeat', block('K1. One.\n\nK1. One.'), /also on line/],
        ['no scope', block('K1. One.', ''), /say whether the block is whole/],
        [
            'both scopes',
            block('K1. One.', '{complete open="x"}'),
            /say whether the block is whole/,
        ],
        ['an empty scope', block('K1. One.', '{open=""}'), /says nothing/],
        [
            'planned for nothing',
            block('K1. One.', '{complete planned="soon"}'),
            /names no issue/,
        ],
        ['an empty block', block('Prose.'), /has no rules/],
        ['a crowded rule', block('K1. One.\nK2. Two.'), /leave a blank line/],
        ['the bullet form', 'a\n\n- **K1.** One.\n', /write a rule block/],
        [
            'an open block',
            ':::rules[Keys]{complete}\n\nK1. One.\n',
            /never closed/,
        ],
    ])('reports %s', (_name, source, message) => {
        expect(messages(source).join('\n')).toMatch(message);
    });
});

describe('governs', () => {
    const page = (value) => `---\ntitle: X\ngoverns:${value}\n---\n`;
    test('reads a list and a reasoned none', () => {
        expect(parseGoverns(page('\n  - a/**\n  - "b.rs"'))).toEqual({
            state: 'globs',
            globs: ['a/**', 'b.rs'],
        });
        expect(parseGoverns(page(' none # an index'))).toEqual({
            state: 'none',
            why: 'an index',
        });
    });

    test.each([
        ['no field', '---\ntitle: X\n---\n', /has no governs/],
        ['an unreasoned none', page(' none'), /say why/],
        ['a dead path', page('\n  - gone/**'), /matches no tracked file/],
    ])('reports %s', (_name, source, message) => {
        const findings = governsFindings(new Map([['design/x', source]]), [
            'a/b.rs',
        ]);
        expect(findings.join('\n')).toMatch(message);
    });

    test('finds the pages of a path', () => {
        const pages = new Map([
            ['design/x', page('\n  - a/src/**')],
            ['design/y', page('\n  - a/src/z.rs')],
        ]);
        expect(pagesGoverning(pages, ['a/src/b/c.rs'])).toEqual(['design/x']);
        expect(pagesGoverning(pages, ['a/src/z.rs'])).toEqual([
            'design/x',
            'design/y',
        ]);
    });
});

describe('source embeds', () => {
    const source = [
        '/// Doc.',
        'pub struct Core {',
        '    /// `}` in a comment',
        "    a: [u8; 4], // '}'",
        '}',
        'pub const LABEL: &str = "a;b}";',
        'impl Core {',
        '    pub fn seal(&self) -> bool {',
        "        self.a[0] == b'}'",
        '    }',
        '}',
    ].join('\n');

    test('cuts whole items and function signatures', () => {
        expect(rustItem(source, 'Core')).toEqual({
            line: 2,
            text: source.split('\n').slice(1, 5).join('\n'),
        });
        expect(rustItem(source, 'LABEL')?.text).toBe(
            'pub const LABEL: &str = "a;b}";',
        );
        expect(rustItem(source, 'seal')?.text).toBe(
            'pub fn seal(&self) -> bool;',
        );
    });

    test('names a missing item', () => {
        expect(rustItem(source, 'Gone')).toBeNull();
        expect(rustItem(source, 'Core {')).toBeNull();
    });

    test('reads embeds off a page', () => {
        expect(embedsOf('a\n::source{file="x.rs" symbol="Y"}\n')).toEqual([
            { file: 'x.rs', symbol: 'Y', line: 2 },
        ]);
    });
});
