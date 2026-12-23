/**
 * Rule blocks, read from a page's source. One parser for the remark plugin,
 * the link labels, the page status and the docs-truth check, so none of them
 * can disagree about what a rule is. Node built-ins only.
 *
 *     :::rules[Album keys]{complete}
 *
 *     K1. Every album has its own key.
 *
 *     K2 (planned #1357). Every blob carries a header.
 *
 *     :::
 *
 * A block states whether it is the whole of its subject: `complete`, or
 * `open="what is missing"`. `planned="#12"` on the block marks every rule in
 * it that has no status of its own. A rule's number may be nested (`K1.2`).
 */

import { createHash } from 'node:crypto';
import { stripFences, stripFrontmatter } from './markdown.mjs';

const OPEN = /^:::rules\[([^\]]*)\]\s*(?:\{([^}]*)\})?\s*$/;
const CLOSE = /^:::\s*$/;
const ISSUES = /#\d+(?:, #\d+)*/;

/** A rule's label, its optional status, and the rest of its first line. */
export const RULE =
    /^([A-Z]{1,3})(\d+(?:\.\d+)*)(?: \((planned) (#\d+(?:, #\d+)*)\))?\.(?:\s+|$)/;

/** The retired form: a bold label opening a list item. */
export const RETIRED = /^\s*(?:[-*+]|\d+\.)\s+\*\*[A-Z]{1,3}\d+(?:\.\d+)*\b/;

/** The issues in `planned="#1, #2"`, or undefined. @param {string} text */
const planned = (text) => {
    const match = /(?:^|\s)planned="([^"]*)"/.exec(text);
    return match ? (ISSUES.exec(match[1])?.[0] ?? '') : undefined;
};

/** The anchor of a rule label. @param {string} label */
export const ruleAnchor = (label) => label.toLowerCase();

/**
 * @typedef {object} Rule
 * @property {string} label
 * @property {number} line 1-based.
 * @property {string | null} issues Set when the rule is planned.
 * @property {string} text The rest of its first line.
 */
/**
 * @typedef {object} RuleBlock
 * @property {string} title
 * @property {number} line
 * @property {boolean} complete
 * @property {string | undefined} open
 * @property {string | undefined} planned
 * @property {Rule[]} rules
 * @property {boolean} closed Whether the block's `:::` was found.
 */

/**
 * @param {string} source
 * @returns {RuleBlock[]}
 */
export function ruleBlocks(source) {
    const lines = stripFences(stripFrontmatter(source)).split('\n');
    /** @type {RuleBlock[]} */
    const blocks = [];
    /** @type {RuleBlock | null} */
    let block = null;
    for (const [index, line] of lines.entries()) {
        const open = OPEN.exec(line);
        if (open && !block) {
            const attributes = open[2] ?? '';
            block = {
                title: open[1].trim(),
                line: index + 1,
                complete: /(?:^|\s)complete(?:\s|$)/.test(
                    attributes.replace(/"[^"]*"/g, '""'),
                ),
                open: /(?:^|\s)open="([^"]*)"/.exec(attributes)?.[1],
                planned: planned(attributes),
                rules: [],
                closed: false,
            };
            blocks.push(block);
            continue;
        }
        if (!block) continue;
        if (CLOSE.test(line)) {
            block.closed = true;
            block = null;
            continue;
        }
        const rule = RULE.exec(line);
        if (!rule) continue;
        block.rules.push({
            label: rule[1] + rule[2],
            line: index + 1,
            issues: rule[4] ?? block.planned ?? null,
            text: line.slice(rule[0].length),
        });
    }
    return blocks;
}

/**
 * A digest of every rule on a page: its label, status and whole text, with the
 * line wrapping ignored.
 *
 * @param {string} source
 */
export function rulesDigest(source) {
    const rules = [...ruleTexts(source)];
    return `sha256:${createHash('sha256').update(JSON.stringify(rules)).digest('hex')}`;
}

/**
 * Each rule's whole text by label, status included and line wrapping ignored.
 * A rule runs to the next one or to the end of its block.
 *
 * @param {string} source
 * @returns {Map<string, string>}
 */
export function ruleTexts(source) {
    const lines = stripFrontmatter(source).split('\n');
    const texts = new Map();
    for (const block of ruleBlocks(source)) {
        const end = lines.findIndex(
            (line, index) => index >= block.line && CLOSE.test(line),
        );
        for (const [index, { label, line, issues }] of block.rules.entries()) {
            const until =
                block.rules[index + 1]?.line ??
                (end === -1 ? lines.length : end) + 1;
            const body = lines.slice(line - 1, until - 1).join('\n');
            const text = body.replace(RULE, '').replace(/\s+/g, ' ').trim();
            texts.set(label, issues ? `(planned ${issues}) ${text}` : text);
        }
    }
    return texts;
}

/** A page's rules in order. @param {string} source */
export const rulesOf = (source) =>
    ruleBlocks(source).flatMap(({ rules }) => rules);

/**
 * How many of a page's rules are built, or undefined when it has none.
 *
 * @param {string} source
 * @returns {{ built: number, total: number } | undefined}
 */
export function ruleStatus(source) {
    const rules = rulesOf(source);
    if (rules.length === 0) return undefined;
    return {
        built: rules.filter(({ issues }) => issues === null).length,
        total: rules.length,
    };
}

const parts = (/** @type {string} */ label) => {
    const [, prefix, number] =
        /^([A-Z]+)([\d.]+)$/.exec(label) ?? /** @type {any} */ ([]);
    return { prefix, number: String(number).split('.').map(Number) };
};

/** Whether `label` may follow `previous` (same prefix, no gap). */
function follows(previous, label) {
    const { number } = parts(label);
    // Transfer's invariants are numbered from 0, and code cites them.
    if (!previous) return number.length === 1 && number[0] <= 1;
    const before = parts(previous).number;
    if (number.length > before.length)
        return (
            number.length === before.length + 1 &&
            number.at(-1) === 1 &&
            before.every((n, i) => n === number[i])
        );
    const depth = number.length - 1;
    return (
        number[depth] === before[depth] + 1 &&
        number.slice(0, depth).every((n, i) => n === before[i])
    );
}

/**
 * Every way a page's rule blocks break the syntax.
 *
 * @param {string} source
 * @returns {{ line: number, message: string }[]}
 */
export function ruleFindings(source) {
    const findings = [];
    const say = (line, message) => findings.push({ line, message });
    const body = stripFences(stripFrontmatter(source)).split('\n');
    const blocks = ruleBlocks(source);
    for (const [index, line] of body.entries()) {
        if (RETIRED.test(line))
            say(index + 1, 'a bold label on a list item: write a rule block');
        if (/^:::rules\b/.test(line) && !OPEN.test(line))
            say(index + 1, 'write :::rules[Title]{complete}');
        if (RULE.test(line) && index > 0 && body[index - 1].trim() !== '') {
            const inBlock = blocks.some(({ rules }) =>
                rules.some((rule) => rule.line === index + 1),
            );
            if (inBlock) say(index + 1, 'leave a blank line before a rule');
        }
    }
    const seen = new Map();
    const last = new Map();
    for (const block of blocks) {
        if (!block.closed) say(block.line, 'the rule block is never closed');
        if (block.title === '') say(block.line, 'the rule block has no title');
        if (block.complete === (block.open !== undefined))
            say(
                block.line,
                'say whether the block is whole: {complete} or {open="what is missing"}',
            );
        if (block.open !== undefined && block.open.trim() === '')
            say(block.line, 'open="" says nothing: name what is missing');
        if (block.planned === '')
            say(block.line, 'planned names no issue: planned="#123"');
        if (block.rules.length === 0)
            say(block.line, 'the rule block has no rules');
        for (const { label, line } of block.rules) {
            if (seen.has(label))
                say(line, `${label} is also on line ${seen.get(label)}`);
            seen.set(label, line);
            const { prefix } = parts(label);
            if (!follows(last.get(prefix), label))
                say(
                    line,
                    `${label} does not follow ${last.get(prefix) ?? 'the start'}`,
                );
            last.set(prefix, label);
        }
    }
    return findings;
}
