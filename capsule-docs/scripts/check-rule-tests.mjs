/**
 * Rule tests: every built rule has a named test in its page's Validation
 * section, or an entry there that says why it has none (lib/rule-tests.mjs).
 * The rules that have neither are listed in capsule-docs/rule-tests.tsv, by
 * page and label, and the list only gets shorter. It proves that a test is named, not that it proves the
 * rule.
 */

import { existsSync, readFileSync } from 'node:fs';
import { join } from 'node:path';
import { pageSources } from './lib/pages.mjs';
import {
    parseRatchet,
    RATCHET,
    ratchetDrift,
    ruleCoverage,
} from './lib/rule-tests.mjs';

/** @param {{ page: string, added: string[], gone: string[] }} drift */
export const describeRatchet = ({ page, added, gone }) =>
    added.length > 0
        ? `${page} has built rule(s) that no Validation entry covers and that are not on the list: ${added.join(', ')}. Name a test of each, or say why it has none.`
        : `${page} lists ${gone.join(', ')} as without a test, which is no longer so. Record it: mise run rule-tests-accept`;

/**
 * @param {ReadonlyMap<string, string>} pages Source by slug.
 * @param {ReadonlyMap<string, string[]>} recorded
 */
export function ruleTestFindings(pages, recorded) {
    const coverage = [...pages].map(([slug, source]) => ({
        slug,
        ...ruleCoverage(slug, source),
    }));
    const uncovered = new Map(
        coverage.map(({ slug, uncovered }) => [slug, uncovered]),
    );
    return {
        findings: [
            ...coverage.flatMap(({ slug, findings }) =>
                findings.map(
                    ({ line, message }) => `${slug}:${line}  ${message}`,
                ),
            ),
            ...ratchetDrift(recorded, uncovered).map(describeRatchet),
        ],
        built: coverage.reduce((sum, { built }) => sum + built, 0),
        uncovered: [...uncovered.values()].flat().length,
    };
}

export const ruleTestsCheck = {
    name: 'rule-tests',
    run(root) {
        const path = join(root, RATCHET);
        return ruleTestFindings(
            pageSources(root),
            parseRatchet(existsSync(path) ? readFileSync(path, 'utf8') : ''),
        );
    },
    report: ({ findings, built, uncovered }) =>
        findings.length === 0
            ? `rule-tests: ${built} built rule(s), ${uncovered} with no named test, as recorded.`
            : [
                  `rule-tests: ${findings.length} finding(s).`,
                  ...findings.map((finding) => `  ${finding}`),
              ].join('\n'),
};
