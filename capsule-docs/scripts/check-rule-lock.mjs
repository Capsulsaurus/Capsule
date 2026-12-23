/**
 * Rule lock: a label keeps its meaning (lib/rule-lock.mjs). A rule that
 * changed is reported with everything that cites it, so whoever changed it
 * looks at each before recording the change with `mise run rules-accept`.
 */

import { existsSync, readFileSync } from 'node:fs';
import { join } from 'node:path';
import { pageSources } from './lib/pages.mjs';
import { parseRuleRef, refsOf } from './lib/refs.mjs';
import {
    LOCK,
    pageDrift,
    parseLock,
    statementDigests,
} from './lib/rule-lock.mjs';
import { walkFiles } from './lib/walk.mjs';

const SOURCES = /\.(?:rs|swift|kts?|tsx?)$/;
/** `design/x.md#k1` in a source comment. */
const IN_CODE =
    /(?<![\w-])((?:design|development)\/[\w/-]+)\.mdx?#([a-z]{1,3}\d+(?:\.\d+)*)\b/g;

/**
 * Who cites each rule, keyed `page#LABEL`.
 *
 * @param {string} root
 * @param {Map<string, string>} pages
 * @returns {Map<string, string[]>}
 */
export function citations(root, pages) {
    const cited = new Map();
    const add = (key, at) => cited.set(key, [...(cited.get(key) ?? []), at]);
    for (const [slug, source] of pages)
        for (const { kind, value, line } of refsOf(source)) {
            const ref = kind === 'rule' && parseRuleRef(value, slug);
            if (ref) add(`${ref.page}#${ref.label}`, `${slug}:${line}`);
        }
    for (const file of walkFiles(root, (rel) => SOURCES.test(rel)))
        readFileSync(join(root, file), 'utf8')
            .split('\n')
            .forEach((text, index) => {
                for (const [, page, anchor] of text.matchAll(IN_CODE))
                    add(
                        `${page.replace(/\/index$/, '')}#${anchor.toUpperCase()}`,
                        `${file}:${index + 1}`,
                    );
            });
    return cited;
}

/** @param {import('./lib/rule-lock.mjs').Drift} drift @param {string[]} who */
export function describeDrift(drift, who) {
    const name = `${drift.page}#${drift.label}`;
    const cite = who.length
        ? ` It is cited by ${who.join(', ')}.`
        : ' Nothing cites it.';
    const accept = `mise run rules-accept -- ${name}`;
    switch (drift.kind) {
        case 'moved':
            return `${name} is now ${drift.to}. A label is never renumbered: put it back, and give a new rule the next free number.${cite}`;
        case 'reused':
            return `${name} was retired, and its label is used again. Give the new rule the next free number.${cite}`;
        case 'gap':
            return `${name} is missing below a later label. Number a new rule with the next free number.`;
        case 'gone':
            return `${name} is gone.${cite} Update them, then: ${accept} --retired "<where it went>"`;
        case 'changed':
            return `${name} changed.${cite} Check each still holds, then: ${accept}`;
        case 'new':
            return `${name} is new: ${accept}`;
    }
}

export const ruleLockCheck = {
    name: 'rule-lock',
    run(root) {
        const pages = pageSources(root);
        const path = join(root, LOCK);
        const lock = parseLock(
            existsSync(path) ? readFileSync(path, 'utf8') : '',
        );
        const drift = [...new Set([...pages.keys(), ...lock.keys()])].flatMap(
            (page) =>
                pageDrift(
                    page,
                    statementDigests(pages.get(page) ?? ''),
                    lock.get(page),
                ),
        );
        const cited = drift.length ? citations(root, pages) : new Map();
        return {
            findings: drift.map((entry) =>
                describeDrift(
                    entry,
                    cited.get(`${entry.page}#${entry.label}`) ?? [],
                ),
            ),
            checked: [...lock.values()].reduce((n, { size }) => n + size, 0),
        };
    },
    report: ({ findings, checked }) =>
        findings.length === 0
            ? `rule-lock: ${checked} rule(s), each as it was accepted.`
            : [
                  `rule-lock: ${findings.length} finding(s).`,
                  ...findings.map((finding) => `  ${finding}`),
              ].join('\n'),
};
