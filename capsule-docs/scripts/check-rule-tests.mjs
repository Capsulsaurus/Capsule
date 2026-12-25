/**
 * Rule tests: every built rule has a named test in its page's Validation
 * section, or an entry there that says why it has none (lib/rule-tests.mjs).
 * The pages that fall short are counted in capsule-docs/rule-tests.tsv, and a
 * count may only fall. It proves that a test is named, not that it proves the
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

/** @param {{ page: string, was: number, labels: string[] }} drift */
export const describeRatchet = ({ page, was, labels }) =>
    labels.length > was
        ? `${page} has ${labels.length} built rule(s) that no Validation entry covers, and ${was} are recorded: ${labels.join(', ')}. Name a test of the new one, or say why it has none.`
        : `${page} has ${labels.length} uncovered rule(s), and ${was} are recorded. Record it: mise run rule-tests-accept`;

/**
 * @param {ReadonlyMap<string, string>} pages Source by slug.
 * @param {ReadonlyMap<string, number>} recorded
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
