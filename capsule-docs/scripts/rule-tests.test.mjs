import { describe, expect, test } from 'vitest';
import { ruleTestFindings } from './check-rule-tests.mjs';
import {
    formatRatchet,
    parseRatchet,
    ruleCoverage,
} from './lib/rule-tests.mjs';
import { shortened } from './rule-tests-accept.mjs';

const PAGE = 'design/x';
const TEST = '`a/tests.rs::it_holds`';
/** A page of K1, K2, the planned K3 and a planned block, with `validation`. */
const page = (validation) =>
    `---
title: X
---

:::rules[Keys]{complete}

K1. One.

K2. Two.

K3 (planned #1). Three.

:::

:::rules[Later]{complete planned="#2"}

L1. Four.

:::

## Validation

${validation}

## Gaps

- :rule[K1]: ${TEST}
`;
const read = (validation) => ruleCoverage(PAGE, page(validation));

describe('rule tests', () => {
    test.each([
        ['an item', `- :rule[K1]: holds. ${TEST}.`, ['K2']],
        ['an item of two rules', `- :rule[K1], :rule[K2]: hold. ${TEST}`, []],
        ['a wrapped item', `- :rule[K1]: holds.\n  ${TEST}\n`, ['K2']],
        ['a later paragraph', `- :rule[K1]: holds.\n\n  ${TEST}\n`, ['K2']],
        ['a table row', `| :rule[K2] | holds | ${TEST} |`, ['K1']],
        ['a page-qualified rule', `- :rule[${PAGE}#K1] ${TEST}`, ['K2']],
        ['a reason', '- Not tested: :rule[K1], because it is intent.', ['K2']],
        [
            'several rules with one reason',
            '- Not tested: :rule[K1] and :rule[K2], because both are intent.',
            [],
        ],
        ['a subsection', `### Server\n\n- :rule[K1]: ${TEST}`, ['K2']],
    ])('takes %s', (_name, validation, uncovered) => {
        expect(read(validation)).toEqual({ built: 2, uncovered, findings: [] });
    });

    test.each([
        ['a rule with no test', '- :rule[K1]: holds.'],
        ['a test with no rule', `- Keys: ${TEST}`],
        ['a rule in plain text', `- K1 to K2: ${TEST}`],
        ['a sentence outside a list', `:rule[K1] is held by ${TEST}.`],
        ['a neighbouring item', `- :rule[K1]: holds.\n- ${TEST}`],
        ['a nested item', `- :rule[K1]: holds.\n  - ${TEST}`],
        ['a neighbouring row', `| :rule[K1] | |\n| | ${TEST} |`],
        ['a paragraph after the list', `- ${TEST}\n\n:rule[K1] holds.`],
        ['the same label of another page', `- :rule[design/y#K1]: ${TEST}`],
        ['a fenced example', `\`\`\`md\n- :rule[K1]: ${TEST}\n\`\`\``],
        ['a gap that names no rule', '- Not tested: a power cut.'],
    ])('does not take %s', (_name, validation) => {
        expect(read(validation)).toEqual({
            built: 2,
            uncovered: ['K1', 'K2'],
            findings: [],
        });
    });

    test.each([
        ['no reason', '- Not tested: :rule[K1].', /say why/],
        ['an empty reason', '- Not tested: :rule[K1], because.', /say why/],
        [
            'a rule that is not on the page',
            '- Not tested: :rule[K9], because it is intent.',
            /K9\] is not a rule of this page/,
        ],
        [
            'a rule of another page',
            '- Not tested: :rule[design/y#K1], because it is intent.',
            /not a rule of this page/,
        ],
        [
            'a rule that has a test',
            `- Not tested: :rule[K1], because it is intent.\n- :rule[K1]: ${TEST}`,
            /K1\] is declared not tested/,
        ],
    ])('refuses a declaration with %s', (_name, validation, message) => {
        const { findings } = read(validation);
        expect(findings).toEqual([
            { line: 23, message: expect.stringMatching(message) },
        ]);
    });

    test('does not account for a rule declared without a reason', () => {
        expect(read('- Not tested: :rule[K1].').uncovered).toContain('K1');
    });

    test('lets a reason mention a rule that is tested', () => {
        const { uncovered, findings } = read(
            `- :rule[K1]: ${TEST}\n- Not tested: :rule[K2], because :rule[K1] hides it.`,
        );
        expect({ uncovered, findings }).toEqual({
            uncovered: [],
            findings: [],
        });
    });

    test('counts every built rule of a page without a Validation section', () => {
        const source = page('').replace('## Validation', '## Notes');
        expect(ruleCoverage(PAGE, source).uncovered).toEqual(['K1', 'K2']);
    });
});

describe('rule test ratchet', () => {
    const pages = new Map([[PAGE, page(`- :rule[K1]: ${TEST}`)]]);
    const against = (...labels) =>
        ruleTestFindings(pages, new Map([[PAGE, labels]])).findings;

    test('holds at the recorded rules', () => {
        expect(against('K2')).toEqual([]);
    });

    test('fails a rule that is not recorded, naming it', () => {
        expect(against()).toEqual([
            expect.stringMatching(/not on the list: K2\./),
        ]);
    });

    test('fails a new rule that takes the place of a covered one', () => {
        expect(against('K1')).toEqual([
            expect.stringMatching(/not on the list: K2\./),
        ]);
    });

    test('fails a rule that got its test without being recorded', () => {
        expect(against('K1', 'K2')).toEqual([
            expect.stringMatching(/lists K1 as.*rule-tests-accept/),
        ]);
    });

    test('fails a row whose page is gone', () => {
        const recorded = new Map([
            [PAGE, ['K2']],
            ['design/gone', ['A1', 'A2']],
        ]);
        expect(ruleTestFindings(pages, recorded).findings).toEqual([
            expect.stringMatching(/^design\/gone lists A1, A2/),
        ]);
    });

    test('is shortened, never added to', () => {
        expect(shortened(new Map([[PAGE, ['K1', 'K2']]]), pages)).toEqual(
            new Map([[PAGE, ['K2']]]),
        );
        for (const recorded of [[], ['K1']])
            expect(() => shortened(new Map([[PAGE, recorded]]), pages)).toThrow(
                /never added/,
            );
    });

    test('is written sorted, without the pages that have none', () => {
        const text = formatRatchet(
            new Map([
                ['design/b', ['K2']],
                ['design/a', ['K1', 'K1.1']],
                ['design/c', []],
            ]),
        );
        expect(text.split('\n').slice(1)).toEqual([
            'design/a\tK1 K1.1',
            'design/b\tK2',
            '',
        ]);
        expect(parseRatchet(text)).toEqual(
            new Map([
                ['design/a', ['K1', 'K1.1']],
                ['design/b', ['K2']],
            ]),
        );
    });
});
