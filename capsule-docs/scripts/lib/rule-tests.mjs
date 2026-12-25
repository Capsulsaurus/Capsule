/**
 * Which built rules of a page its Validation section accounts for, and the
 * committed list of those it does not (capsule-docs/rule-tests.tsv), which
 * only gets shorter. It names each rule, since a count would let a new rule
 * without a test take the place of one that got its test. Pure; node
 * built-ins only.
 *
 * The section is read entry by entry. An entry is a list item with its
 * continuation lines, or a table row.
 *
 *     - :rule[S1]: what is proven. `capsule-server/tests/upload.rs::name`.
 *     - Not tested: :rule[S4], because no test can cut the power.
 *
 * The first covers S1: it cites the rule and names a test. That the test
 * exists is check-page-sources.mjs's to prove.
 */

import { stripFences, stripFrontmatter } from './markdown.mjs';
import { parseRuleRef, refsOf } from './refs.mjs';
import { rulesOf } from './rules.mjs';
import { testNamesOf } from './test-names.mjs';

export const RATCHET = 'capsule-docs/rule-tests.tsv';

const HEADER = '# page\tbuilt rules its Validation section does not cover\n';

const ITEM = /^\s*(?:[-*+]|\d+[.)])\s+(.*)$/;
const ROW = /^\s*\|\s*(.*)$/;
const NOT_TESTED = /^Not tested\b/;

/**
 * The entries of a page's `## Validation`.
 *
 * @param {string} source
 * @returns {{ line: number, text: string }[]} `text` without its list marker
 *   or leading pipe.
 */
export function validationEntries(source) {
    const entries = [];
    let inside = false;
    /** @type {{ line: number, text: string } | null} */
    let item = null;
    let blank = false;
    for (const [index, line] of stripFences(stripFrontmatter(source))
        .split('\n')
        .entries()) {
        const heading = /^(#{1,6}) (.*)$/.exec(line);
        if (heading) {
            if (heading[1].length <= 2)
                inside = heading[2].trim() === 'Validation';
            item = null;
            continue;
        }
        if (!inside) continue;
        const row = ROW.exec(line);
        const text = (row ?? ITEM.exec(line))?.[1];
        if (text !== undefined) {
            const entry = { line: index + 1, text };
            entries.push(entry);
            item = row ? null : entry;
        } else if (blank && /^\S/.test(line)) item = null;
        else if (item) item.text += `\n${line}`;
        blank = line.trim() === '';
    }
    return entries;
}

/**
 * @param {string} slug
 * @param {string} source
 * @returns {{ built: number, uncovered: string[],
 *   findings: { line: number, message: string }[] }}
 */
export function ruleCoverage(slug, source) {
    const rules = rulesOf(source);
    const labels = new Set(rules.map(({ label }) => label));
    const cited = (/** @type {string} */ text) =>
        refsOf(text)
            .filter(({ kind }) => kind === 'rule')
            .map(({ value }) => ({ value, ref: parseRuleRef(value, slug) }));
    const covered = new Set();
    const untested = [];
    const findings = [];
    for (const { line, text } of validationEntries(source)) {
        if (!NOT_TESTED.test(text)) {
            if (testNamesOf(text).length === 0) continue;
            for (const { ref } of cited(text))
                if (ref?.page === slug) covered.add(ref.label);
            continue;
        }
        // A rule the reason mentions is not one the entry declares.
        const [declared, ...reason] = text.split(/\bbecause\b/);
        const names = cited(declared);
        if (names.length > 0 && !/\w/.test(reason.join(''))) {
            findings.push({
                line,
                message:
                    'say why no test can reach it: Not tested: :rule[X1], because …',
            });
            continue;
        }
        for (const { value, ref } of names)
            if (ref?.page === slug && labels.has(ref.label))
                untested.push({ line, label: ref.label });
            else
                findings.push({
                    line,
                    message: `:rule[${value}] is not a rule of this page`,
                });
    }
    for (const { line, label } of untested)
        if (covered.has(label))
            findings.push({
                line,
                message: `:rule[${label}] is declared not tested, and another entry names a test of it`,
            });
    const accounted = new Set([
        ...covered,
        ...untested.map(({ label }) => label),
    ]);
    const built = rules.filter(({ issues }) => issues === null);
    return {
        built: built.length,
        uncovered: built
            .map(({ label }) => label)
            .filter((label) => !accounted.has(label)),
        findings,
    };
}

/** @param {string} text @returns {Map<string, string[]>} Labels by page slug. */
export const parseRatchet = (text) =>
    new Map(
        text
            .split('\n')
            .filter((line) => line && !line.startsWith('#'))
            .map((line) => {
                const [page, labels = ''] = line.split('\t');
                return [page, labels.split(' ').filter(Boolean)];
            }),
    );

/** @param {ReadonlyMap<string, readonly string[]>} labels By page slug. */
export const formatRatchet = (labels) =>
    HEADER +
    [...labels]
        .filter(([, list]) => list.length > 0)
        .sort(([a], [b]) => (a < b ? -1 : 1))
        .map(([page, list]) => `${page}\t${list.join(' ')}\n`)
        .join('');

/**
 * The pages whose uncovered rules are not the recorded ones.
 *
 * @param {ReadonlyMap<string, readonly string[]>} recorded
 * @param {ReadonlyMap<string, readonly string[]>} uncovered
 * @returns {{ page: string, added: string[], gone: string[] }[]} `added` are
 *   uncovered and not recorded. `gone` are recorded and covered by now, or no
 *   rule of the page any more.
 */
export function ratchetDrift(recorded, uncovered) {
    return [...new Set([...recorded.keys(), ...uncovered.keys()])]
        .sort()
        .map((page) => {
            const was = recorded.get(page) ?? [];
            const now = uncovered.get(page) ?? [];
            return {
                page,
                added: now.filter((label) => !was.includes(label)),
                gone: was.filter((label) => !now.includes(label)),
            };
        })
        .filter(({ added, gone }) => added.length + gone.length > 0);
}
