import { describe, expect, test } from 'vitest';
import { ruleTestFindings } from './check-rule-tests.mjs';
import {
    formatRatchet,
    parseRatchet,
    ruleCoverage,
} from './lib/rule-tests.mjs';
import { lowered } from './rule-tests-accept.mjs';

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
    const against = (count) =>
        ruleTestFindings(pages, new Map(count ? [[PAGE, count]] : [])).findings;

    test('holds at the recorded count', () => {
        expect(against(1)).toEqual([]);
    });

    test('fails a count that rose, naming the rules', () => {
        expect(against(0)).toEqual([
            expect.stringMatching(/1 built rule.* 0 are recorded: K2\./),
        ]);
    });

    test('fails a count that fell without being recorded', () => {
        expect(against(2)).toEqual([
            expect.stringMatching(/2 are recorded\..*rule-tests-accept/),
        ]);
    });

    test('fails a row whose page is gone', () => {
        const recorded = new Map([
            [PAGE, 1],
            ['design/gone', 3],
        ]);
        expect(ruleTestFindings(pages, recorded).findings).toEqual([
            expect.stringMatching(/^design\/gone has 0/),
        ]);
    });

    test('is lowered, never raised', () => {
        expect(lowered(new Map([[PAGE, 2]]), pages)).toEqual(
            new Map([[PAGE, 1]]),
        );
        expect(() => lowered(new Map(), pages)).toThrow(/never raised/);
    });

    test('is written sorted, without the pages at zero', () => {
        const text = formatRatchet(
            new Map([
                ['design/b', 2],
                ['design/a', 11],
                ['design/c', 0],
            ]),
        );
        expect(text.split('\n').slice(1)).toEqual([
            'design/a\t11',
            'design/b\t2',
            '',
        ]);
        expect(parseRatchet(text)).toEqual(
            new Map([
                ['design/a', 11],
                ['design/b', 2],
            ]),
        );
    });
});
