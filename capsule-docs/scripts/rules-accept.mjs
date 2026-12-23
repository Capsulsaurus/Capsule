#!/usr/bin/env bun

/**
 * Record what a rule says now, after looking at what cites it
 * (check-rule-lock.mjs prints that). A renumbered or reused label cannot be
 * accepted: the page has to change.
 *
 *     mise run rules-accept -- design/oidc#O4
 *     mise run rules-accept -- design/oidc                  every rule of a page
 *     mise run rules-accept -- design/oidc#O4 --retired "merged into O3"
 */

import { existsSync, readFileSync, writeFileSync } from 'node:fs';
import { dirname, join, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';
import { pageSources } from './lib/pages.mjs';
import {
    formatLock,
    LOCK,
    pageDrift,
    parseLock,
    statementDigests,
} from './lib/rule-lock.mjs';

/**
 * `lock` with the named statements accepted, or an error that says why not.
 *
 * @param {import('./lib/rule-lock.mjs').Lock} lock
 * @param {ReadonlyMap<string, string>} pages Source by slug.
 * @param {string[]} targets `page` or `page#LABEL`.
 * @param {string} [retired]
 * @returns {string[]} What was recorded.
 */
export function accept(lock, pages, targets, retired) {
    const recorded = [];
    for (const target of targets) {
        const [page, label] = target.split('#');
        const source = pages.get(page);
        if (source === undefined && retired === undefined)
            throw new Error(`no page ${page}`);
        const now = statementDigests(source ?? '');
        const entries = new Map(lock.get(page));
        const drift = pageDrift(page, now, entries).filter(
            (entry) => label === undefined || entry.label === label,
        );
        const stuck = drift.find(({ kind }) =>
            ['moved', 'reused', 'gap'].includes(kind),
        );
        if (stuck)
            throw new Error(
                `${page}#${stuck.label}: ${stuck.kind}, which cannot be accepted; run check-docs-truth`,
            );
        if (label !== undefined && drift.length === 0)
            throw new Error(`${target}: nothing to accept`);
        for (const entry of drift) {
            if (entry.kind === 'gone') {
                if (!retired)
                    throw new Error(
                        `${page}#${entry.label} is gone: say where it went with --retired`,
                    );
                entries.set(entry.label, { retired });
            } else
                entries.set(entry.label, {
                    digest: /** @type {string} */ (now.get(entry.label)),
                });
            recorded.push(`${page}#${entry.label} ${entry.kind}`);
        }
        lock.set(page, entries);
    }
    return recorded;
}

if (
    process.argv[1] &&
    resolve(process.argv[1]) === fileURLToPath(import.meta.url)
) {
    const root = resolve(dirname(fileURLToPath(import.meta.url)), '..', '..');
    const args = process.argv.slice(2);
    const at = args.indexOf('--retired');
    const retired = at === -1 ? undefined : args.splice(at, 2)[1]?.trim();
    try {
        if (args.length === 0 || (at !== -1 && !retired))
            throw new Error(
                'usage: rules-accept <page>[#LABEL]... [--retired "<where it went>"]',
            );
        const path = join(root, LOCK);
        const lock = parseLock(
            existsSync(path) ? readFileSync(path, 'utf8') : '',
        );
        const recorded = accept(lock, pageSources(root), args, retired);
        writeFileSync(path, formatLock(lock));
        process.stdout.write(`${recorded.join('\n')}\n`);
    } catch (error) {
        process.stderr.write(
            `${error instanceof Error ? error.message : error}\n`,
        );
        process.exit(1);
    }
}
