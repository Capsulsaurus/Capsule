#!/usr/bin/env bun

/**
 * Record how many built rules of each page have no named test
 * (check-rule-tests.mjs). It refuses to raise a count: cover the rule instead.
 *
 *     mise run rule-tests-accept
 */

import { readFileSync, writeFileSync } from 'node:fs';
import { dirname, join, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';
import { describeRatchet } from './check-rule-tests.mjs';
import { pageSources } from './lib/pages.mjs';
import {
    formatRatchet,
    parseRatchet,
    RATCHET,
    ratchetDrift,
    ruleCoverage,
} from './lib/rule-tests.mjs';

/**
 * The counts as they are now, or an error that names every page whose count
 * would rise.
 *
 * @param {ReadonlyMap<string, number>} recorded
 * @param {ReadonlyMap<string, string>} pages Source by slug.
 * @returns {Map<string, number>}
 */
export function lowered(recorded, pages) {
    const uncovered = new Map(
        [...pages].map(([slug, source]) => [
            slug,
            ruleCoverage(slug, source).uncovered,
        ]),
    );
    const raised = ratchetDrift(recorded, uncovered).filter(
        ({ was, labels }) => labels.length > was,
    );
    if (raised.length > 0)
        throw new Error(
            [
                ...raised.map(describeRatchet),
                `A count is never raised. A renamed page keeps its count: rename its row in ${RATCHET}.`,
            ].join('\n'),
        );
    return new Map([...uncovered].map(([page, { length }]) => [page, length]));
}

if (
    process.argv[1] &&
    resolve(process.argv[1]) === fileURLToPath(import.meta.url)
) {
    const root = resolve(dirname(fileURLToPath(import.meta.url)), '..', '..');
    const path = join(root, RATCHET);
    try {
        const recorded = parseRatchet(readFileSync(path, 'utf8'));
        const counts = lowered(recorded, pageSources(root));
        writeFileSync(path, formatRatchet(counts));
        const total = [...counts.values()].reduce((sum, n) => sum + n, 0);
        process.stdout.write(`${total} rule(s) with no named test\n`);
    } catch (error) {
        process.stderr.write(
            `${error instanceof Error ? error.message : error}\n`,
        );
        process.exit(1);
    }
}
