#!/usr/bin/env bun

/**
 * Record which built rules of each page have no named test
 * (check-rule-tests.mjs). It refuses to add one: cover the rule instead.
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
 * The lists as they are now, or an error that names every rule that would be
 * added.
 *
 * @param {ReadonlyMap<string, string[]>} recorded
 * @param {ReadonlyMap<string, string>} pages Source by slug.
 * @returns {Map<string, string[]>}
 */
export function shortened(recorded, pages) {
    const uncovered = new Map(
        [...pages].map(([slug, source]) => [
            slug,
            ruleCoverage(slug, source).uncovered,
        ]),
    );
    const longer = ratchetDrift(recorded, uncovered).filter(
        ({ added }) => added.length > 0,
    );
    if (longer.length > 0)
        throw new Error(
            [
                ...longer.map(describeRatchet),
                `A rule is never added to the list. A renamed page keeps its own: rename its row in ${RATCHET}.`,
            ].join('\n'),
        );
    return uncovered;
}

if (
    process.argv[1] &&
    resolve(process.argv[1]) === fileURLToPath(import.meta.url)
) {
    const root = resolve(dirname(fileURLToPath(import.meta.url)), '..', '..');
    const path = join(root, RATCHET);
    try {
        const recorded = parseRatchet(readFileSync(path, 'utf8'));
        const lists = shortened(recorded, pageSources(root));
        writeFileSync(path, formatRatchet(lists));
        const total = [...lists.values()].flat().length;
        process.stdout.write(`${total} rule(s) with no named test\n`);
    } catch (error) {
        process.stderr.write(
            `${error instanceof Error ? error.message : error}\n`,
        );
        process.exit(1);
    }
}
