/**
 * What every rule said when it was last accepted (capsule-docs/rule-lock.tsv).
 * Pages and code cite a rule by its label, so a label must keep its meaning:
 * the lock holds a digest of each rule's text, and a rule whose text moved
 * under another label, or changed without anyone looking at who cites it,
 * no longer matches. Pure; node built-ins only.
 */

import { createHash } from 'node:crypto';
import { stripFences, stripFrontmatter } from './markdown.mjs';
import { ruleTexts } from './rules.mjs';

export const LOCK = 'capsule-docs/rule-lock.tsv';

const HEADER =
    '# page\tlabel\tdigest of its text, or "retired"\twhy it was retired\n';

const digest = (/** @type {string} */ text) =>
    createHash('sha256').update(text).digest('hex').slice(0, 16);

/**
 * The numbered invariants code cites as `invariant N`: a numbered list or
 * table under a heading that names them. A table row counts without its status,
 * its last cell.
 *
 * @param {string} source
 * @returns {Map<string, string>} Keyed `invariant-N`.
 */
export function invariantTexts(source) {
    const texts = new Map();
    let depth = 0;
    for (const line of stripFences(stripFrontmatter(source)).split('\n')) {
        const heading = /^(#+) (.*)$/.exec(line);
        if (heading && (depth === 0 || heading[1].length <= depth))
            depth = /\binvariants\b/i.test(heading[2]) ? heading[1].length : 0;
        if (depth === 0) continue;
        const item = /^(\d+)\. (.*)$/.exec(line);
        const row = /^\| *(\d+) *\|(.*)\|[^|]*\| *$/.exec(line);
        const match = item ?? row;
        if (match && !texts.has(`invariant-${match[1]}`))
            texts.set(
                `invariant-${match[1]}`,
                match[2].replace(/\s+/g, ' ').trim(),
            );
    }
    return texts;
}

/**
 * Every citable statement of a page, by label, digested.
 *
 * @param {string} source
 * @returns {Map<string, string>}
 */
export const statementDigests = (source) =>
    new Map(
        [...ruleTexts(source), ...invariantTexts(source)].map(
            ([label, text]) => [label, digest(text)],
        ),
    );

/**
 * @typedef {{ digest: string } | { retired: string }} Entry
 * @typedef {Map<string, Map<string, Entry>>} Lock Page slug to label to entry.
 */

/** @param {string} text @returns {Lock} */
export function parseLock(text) {
    const lock = new Map();
    for (const line of text.split('\n')) {
        if (!line || line.startsWith('#')) continue;
        const [page, label, value, why] = line.split('\t');
        if (!lock.has(page)) lock.set(page, new Map());
        lock.get(page).set(
            label,
            value === 'retired' ? { retired: why ?? '' } : { digest: value },
        );
    }
    return lock;
}

const byLabel = new Intl.Collator('en', { numeric: true }).compare;

/** @param {Lock} lock */
export const formatLock = (lock) =>
    HEADER +
    [...lock]
        .sort(([a], [b]) => (a < b ? -1 : 1))
        .flatMap(([page, entries]) =>
            [...entries]
                .sort(([a], [b]) => byLabel(a, b))
                .map(([label, entry]) =>
                    'retired' in entry
                        ? `${page}\t${label}\tretired\t${entry.retired}\n`
                        : `${page}\t${label}\t${entry.digest}\n`,
                ),
        )
        .join('');

/**
 * @typedef {{ page: string, label: string, kind: 'new' | 'changed' | 'gone' }
 *   | { page: string, label: string, kind: 'moved', to: string }
 *   | { page: string, label: string, kind: 'reused' | 'gap' }} Drift
 */

/** `K` and `[1, 2]` of `K1.2`; undefined for an invariant. */
const split = (/** @type {string} */ label) => {
    const match = /^([A-Z]+)([\d.]+)$/.exec(label);
    return match && { prefix: match[1], path: match[2].split('.') };
};

/** Labels a page skips: neither on it nor retired, below one that exists. */
function gaps(/** @type {Set<string>} */ known) {
    const missing = new Set();
    for (const label of known) {
        const parts = split(label);
        if (!parts) continue;
        const { prefix, path } = parts;
        if (path.length > 1 && !known.has(prefix + path.slice(0, -1).join('.')))
            missing.add(prefix + path.slice(0, -1).join('.'));
        const last = Number(path.at(-1));
        // Transfer's invariants start at 0.
        const before = [...path.slice(0, -1), String(last - 1)].join('.');
        if (last > 1 && !known.has(prefix + before))
            missing.add(prefix + before);
    }
    return missing;
}

/**
 * How a page's statements differ from the lock.
 *
 * @param {string} page
 * @param {Map<string, string>} now {@link statementDigests} of the page.
 * @param {Map<string, Entry>} [then] The page's lock entries.
 * @returns {Drift[]}
 */
export function pageDrift(page, now, then = new Map()) {
    const drift = [];
    const labelNow = new Map([...now].map(([label, sum]) => [sum, label]));
    for (const [label, entry] of then) {
        if ('retired' in entry) {
            if (now.has(label)) drift.push({ page, label, kind: 'reused' });
            continue;
        }
        if (now.get(label) === entry.digest) continue;
        const to = labelNow.get(entry.digest);
        if (to !== undefined) drift.push({ page, label, kind: 'moved', to });
        else
            drift.push({
                page,
                label,
                kind: now.has(label) ? 'changed' : 'gone',
            });
    }
    for (const label of now.keys())
        if (!then.has(label)) drift.push({ page, label, kind: 'new' });
    for (const label of gaps(new Set([...now.keys(), ...then.keys()])))
        drift.push({ page, label, kind: 'gap' });
    return /** @type {Drift[]} */ (drift);
}
