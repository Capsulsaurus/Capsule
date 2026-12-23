/**
 * How a page cites a rule or a decision record, read from its source:
 *
 *     :rule[K1]                      a rule of this page
 *     :rule[design/versioning#K1]    a rule of another page
 *     :adr[0033]                     adr/0033-….md
 *
 * The site renders each as a link that names its target and shows its text
 * (src/lib/remark-references.mjs). Written this way a citation can be found
 * again, so a rule that changes can list who relies on it
 * (scripts/check-rule-lock.mjs). Node built-ins only.
 */

import { stripFences, stripFrontmatter } from './markdown.mjs';
import { RULE, rulesOf } from './rules.mjs';

/** A rule label, alone. */
export const LABEL = /^[A-Z]{1,3}\d+(?:\.\d+)*$/;
const REF = /:(rule|adr)\[([^\]\n]*)\]/g;

/** @param {string} text Blanked, so columns and lines stay where they are. */
const space = (text) => ' '.repeat(text.length);

/** A page's prose: no frontmatter, fences, code spans or generated tables. */
const prose = (/** @type {string} */ source) =>
    stripFences(stripFrontmatter(source))
        .replace(/<!-- schema:start [\s\S]*?<!-- schema:end -->/g, (block) =>
            block.replace(/[^\n]/g, ' '),
        )
        .replace(/`[^`\n]*`/g, space);

/**
 * What a `:rule` names, or undefined when it is not written as one.
 *
 * @param {string} value `K1` or `design/x#K1`.
 * @param {string} here The slug of the page it is on.
 * @returns {{ page: string, label: string } | undefined}
 */
export function parseRuleRef(value, here) {
    const hash = value.lastIndexOf('#');
    const label = value.slice(hash + 1);
    const page = hash === -1 ? here : value.slice(0, hash);
    if (!LABEL.test(label) || !/^[a-z0-9-]+(?:\/[a-z0-9-]+)*$/.test(page))
        return undefined;
    return { page, label };
}

/**
 * Every citation on a page.
 *
 * @param {string} source
 * @returns {{ kind: 'rule' | 'adr', value: string, line: number }[]}
 */
export const refsOf = (source) =>
    prose(source)
        .split('\n')
        .flatMap((line, index) =>
            [...line.matchAll(REF)].map((match) => ({
                kind: /** @type {'rule' | 'adr'} */ (match[1]),
                value: match[2],
                line: index + 1,
            })),
        );

/**
 * Citations written so that nothing can follow them: a rule's label or an
 * ADR's number as plain text, or a hand-written link to either.
 *
 * @param {string} source
 * @returns {{ line: number, message: string }[]}
 */
export function looseRefs(source) {
    const labels = new Set(rulesOf(source).map(({ label }) => label));
    return prose(source)
        .split('\n')
        .flatMap((text, index) => {
            const line = index + 1;
            const found = [];
            const rest = text.replace(REF, space).replace(RULE, space);
            for (const [, page, anchor] of rest.matchAll(
                /\]\(\/?([^)#]*?)\/?#([a-z]{1,3}\d+(?:\.\d+)*)\)/g,
            )) {
                const label = anchor.toUpperCase();
                found.push(`write :rule[${page ? `${page}#` : ''}${label}]`);
            }
            const words = rest.replace(/\]\([^)]*\)/g, space);
            for (const [, label] of words.matchAll(
                /(?<![\w#/.-])([A-Z]{1,3}\d+(?:\.\d+)*)(?![\w-])/g,
            ))
                if (labels.has(label)) found.push(`write :rule[${label}]`);
            for (const [, number] of words.matchAll(/\bADR-(\d{4})\b/g))
                found.push(`write :adr[${number}]`);
            return found.map((message) => ({ line, message }));
        });
}
