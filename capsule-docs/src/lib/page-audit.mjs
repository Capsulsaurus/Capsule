// A docs page's audit pin and the status computed from it (see
// src/content.config.ts and Core Principles — Audit Status).
//
// A page's frontmatter carries `audit: none` (never read), a stamp:
//
//     audit:
//       commit: <40-hex sha>      the commit whose copy of the page was read
//       date: YYYY-MM-DD          when, in UTC
//       digest: sha256:<64-hex>   of the page with this block removed
//       basis: sha256:<64-hex>    optional, of what it rests on (page-basis.mjs)
//       review: "what is open"    optional: read, and approval withheld
//
// or, on a new page cut out of an audited one, where its text was audited:
//
//     audit:
//       split-from: design/x      the audited page it was cut from
//       commit: <40-hex sha>      a commit at which that page was audited
//
// The status is never written down: it is computed by comparing the stamped
// digest with the page as it is now, so an edit after an audit shows at once
// and no git history is needed to tell. The schema, the page test, the
// stamping script and the site all read a page through this one module.

import { createHash } from 'node:crypto';

/**
 * `audited`: approved and unchanged. `outdated` (shown as "Requires
 * re-audit"): approved once, and the text is not that text. `review`: read,
 * and not approved yet. `unaudited`: never read.
 *
 * @typedef {'audited' | 'outdated' | 'review' | 'unaudited'} AuditStatus
 */
/**
 * @typedef {{ state: 'absent' }
 *   | { state: 'none' }
 *   | { state: 'stamp', commit: string, date: string, digest: string, basis?: string, review?: string }
 *   | { state: 'split', from: string, commit: string }
 *   | { state: 'malformed', reason: string }} ParsedAudit
 */
/**
 * @typedef {{ status: 'unaudited' }
 *   | { status: 'audited' | 'outdated', commit: string, date: string }
 *   | { status: 'review', commit: string, date: string, review: string }
 *   | { status: 'outdated', commit: string, splitFrom: string }} PageAudit
 */

/** Every computed status, in display order. @type {readonly AuditStatus[]} */
export const AUDIT_STATUSES = Object.freeze([
    'audited',
    'outdated',
    'review',
    'unaudited',
]);

export const COMMIT_PATTERN = /^[0-9a-f]{40}$/;
export const DATE_PATTERN = /^\d{4}-\d{2}-\d{2}$/;
export const DIGEST_PATTERN = /^sha256:[0-9a-f]{64}$/;

const FIELDS = /** @type {const} */ ({
    commit: COMMIT_PATTERN,
    date: DATE_PATTERN,
    digest: DIGEST_PATTERN,
});
const OPTIONAL_FIELDS = /** @type {const} */ ({ basis: DIGEST_PATTERN });
/** A page's slug, as `split-from` names it. */
export const SLUG_PATTERN = /^[a-z0-9-]+(?:\/[a-z0-9-]+)*$/;
// Fences may carry trailing blanks, as Astro's own frontmatter reader allows.
const FRONTMATTER = /^---[ \t]*\n([\s\S]*?)\n---[ \t]*(?=\n|$)/;
const AUDIT_KEY = /^audit:(.*)$/;
const INDENTED = /^[ \t]+\S/;

/** LF line endings and no byte-order mark. @param {string} source */
export const normalize = (source) =>
    source.replace(/^﻿/, '').replace(/\r\n/g, '\n');

/**
 * Whether `date` is a real YYYY-MM-DD calendar day (not 2026-02-30).
 *
 * @param {string} date
 */
export function isCalendarDate(date) {
    if (!DATE_PATTERN.test(date)) return false;
    const parsed = new Date(`${date}T00:00:00Z`);
    return (
        !Number.isNaN(parsed.getTime()) &&
        parsed.toISOString().slice(0, 10) === date
    );
}

/** A YAML scalar with its quotes and trailing comment removed. */
const scalar = (/** @type {string} */ raw) =>
    raw
        .replace(/\s+#.*$/, '')
        .trim()
        .replace(/^(['"])(.*)\1$/, '$2');

/**
 * Split a normalized page into its frontmatter lines and the text around them.
 *
 * @param {string} text
 */
export function splitFrontmatter(text) {
    const match = FRONTMATTER.exec(text);
    if (!match) return undefined;
    return {
        lines: match[1].split('\n'),
        rest: text.slice(match[0].length),
    };
}

/**
 * The index range [start, end) of the audit field in frontmatter lines: the
 * `audit:` line and every indented line under it.
 *
 * @param {string[]} lines
 */
function auditRange(lines) {
    const start = lines.findIndex((line) => AUDIT_KEY.test(line));
    if (start === -1) return undefined;
    let end = start + 1;
    while (end < lines.length && INDENTED.test(lines[end])) end++;
    return { start, end };
}

/** @param {string[]} lines @param {string} rest */
const join = (lines, rest) => `---\n${lines.join('\n')}\n---${rest}`;

/**
 * The page with line endings normalized to LF and its frontmatter `audit`
 * field removed: exactly what an audit digest covers.
 *
 * @param {string} source
 * @returns {string}
 */
export function stripAuditBlock(source) {
    const text = normalize(source);
    const parts = splitFrontmatter(text);
    const range = parts && auditRange(parts.lines);
    if (!parts || !range) return text;
    const lines = parts.lines.toSpliced(range.start, range.end - range.start);
    return join(lines, parts.rest);
}

/**
 * The digest an audit stamp pins: sha256 of {@link stripAuditBlock}.
 *
 * @param {string} source
 * @returns {string}
 */
export function auditDigest(source) {
    const hash = createHash('sha256').update(stripAuditBlock(source));
    return `sha256:${hash.digest('hex')}`;
}

/**
 * A `review` value: one line of text in JSON quotes, which YAML reads alike.
 *
 * @param {string} raw
 * @returns {string | undefined}
 */
function reviewText(raw) {
    try {
        const text = JSON.parse(raw.trim());
        return isReviewText(text) ? text : undefined;
    } catch {
        return undefined;
    }
}
const isReviewText = (/** @type {unknown} */ text) =>
    typeof text === 'string' && /^\S.*$/.test(text);

/** @param {string} reason @returns {ParsedAudit} */
const malformed = (reason) => ({ state: 'malformed', reason });

/**
 * A page split from an audited one, from its fields.
 *
 * @param {string[]} lines
 * @returns {ParsedAudit}
 */
function parseSplit(lines) {
    const match =
        /^\s+split-from: (\S+)\n\s+commit: ([0-9a-f]{40})$/.exec(
            lines.map((line) => line.trimEnd()).join('\n'),
        ) ?? undefined;
    return match && SLUG_PATTERN.test(match[1])
        ? { state: 'split', from: match[1], commit: match[2] }
        : malformed(
              'split-from takes a page slug, then the commit, and no more',
          );
}

/**
 * Read a page's audit field. Only the documented shapes are accepted;
 * anything else is `malformed` with the reason, never guessed at.
 *
 * @param {string} source
 * @returns {ParsedAudit}
 */
export function parseAudit(source) {
    const parts = splitFrontmatter(normalize(source));
    const range = parts && auditRange(parts.lines);
    if (!parts || !range) return { state: 'absent' };
    const lines = parts.lines.slice(range.start, range.end);
    const head = scalar(
        /** @type {RegExpExecArray} */ (AUDIT_KEY.exec(lines[0]))[1],
    );
    if (head === 'none' && lines.length === 1) return { state: 'none' };
    if (head !== '') {
        return {
            state: 'malformed',
            reason: `audit is "${head}", not none or a stamp`,
        };
    }
    if (lines.some((line) => /^\s+split-from:/.test(line)))
        return parseSplit(lines.slice(1));
    /** @type {Record<string, string>} */
    const stamp = {};
    /** @type {string | undefined} */
    let review;
    for (const line of lines.slice(1)) {
        const field = /^\s+([\w-]+):(.*)$/.exec(line);
        if (!field)
            return {
                state: 'malformed',
                reason: `unreadable line "${line.trim()}"`,
            };
        const [, key, raw] = field;
        if (key === 'review' && review === undefined) {
            review = reviewText(raw);
            if (review === undefined)
                return malformed('audit.review is not one line in quotes');
            continue;
        }
        if (
            !Object.hasOwn(FIELDS, key) &&
            !Object.hasOwn(OPTIONAL_FIELDS, key)
        ) {
            return { state: 'malformed', reason: `unknown field audit.${key}` };
        }
        if (Object.hasOwn(stamp, key)) {
            return {
                state: 'malformed',
                reason: `repeated field audit.${key}`,
            };
        }
        stamp[key] = scalar(raw);
    }
    for (const [key, pattern] of Object.entries(FIELDS)) {
        if (!Object.hasOwn(stamp, key)) {
            return { state: 'malformed', reason: `missing field audit.${key}` };
        }
        if (!pattern.test(stamp[key])) {
            return {
                state: 'malformed',
                reason: `audit.${key} "${stamp[key]}" does not match ${pattern}`,
            };
        }
    }
    for (const [key, pattern] of Object.entries(OPTIONAL_FIELDS)) {
        if (Object.hasOwn(stamp, key) && !pattern.test(stamp[key])) {
            return {
                state: 'malformed',
                reason: `audit.${key} "${stamp[key]}" does not match ${pattern}`,
            };
        }
    }
    if (!isCalendarDate(stamp.date)) {
        return {
            state: 'malformed',
            reason: `audit.date "${stamp.date}" is not a calendar day`,
        };
    }
    return {
        state: 'stamp',
        commit: stamp.commit,
        date: stamp.date,
        digest: stamp.digest,
        ...(stamp.basis ? { basis: stamp.basis } : {}),
        ...(review ? { review } : {}),
    };
}

/**
 * What a page's audit says about it now, or undefined when it has no audit
 * field (a generated or plugin page). Throws on a malformed field, naming the
 * page, so a broken stamp fails the build rather than showing a wrong badge.
 *
 * @param {string} source
 * @param {string} [page] Named in the error.
 * @param {() => string | undefined} [basis] What the page rests on now, read
 *   only for a stamp that pins one.
 * @returns {PageAudit | undefined}
 */
export function pageAudit(source, page = 'page', basis = undefined) {
    const audit = parseAudit(source);
    switch (audit.state) {
        case 'absent':
            return undefined;
        case 'none':
            return { status: 'unaudited' };
        case 'malformed':
            throw new Error(`${page}: malformed audit: ${audit.reason}`);
        case 'split':
            return {
                status: 'outdated',
                commit: audit.commit,
                splitFrom: audit.from,
            };
        case 'stamp':
            if (audit.review)
                return {
                    status: 'review',
                    commit: audit.commit,
                    date: audit.date,
                    review: audit.review,
                };
            return {
                status:
                    audit.digest === auditDigest(source) &&
                    (!audit.basis || !basis || audit.basis === basis())
                        ? 'audited'
                        : 'outdated',
                commit: audit.commit,
                date: audit.date,
            };
    }
}

/**
 * Just the computed status of {@link pageAudit}.
 *
 * @param {string} source
 * @returns {AuditStatus | undefined}
 */
export function auditStatus(source) {
    return pageAudit(source)?.status;
}

/**
 * The page with an audit stamp for its current content, replacing any audit
 * field in place or appending one to the frontmatter. The result is always
 * LF-terminated and computes to `audited`, or to `review` when `review` says
 * why approval is withheld.
 *
 * @param {string} source
 * @param {{ commit: string, date: string, basis?: string, review?: string }} at
 * @returns {string}
 */
export function stampAudit(source, { commit, date, basis, review }) {
    if (!COMMIT_PATTERN.test(commit)) {
        throw new Error(`audit commit "${commit}" is not a full 40-hex sha`);
    }
    if (!isCalendarDate(date)) {
        throw new Error(
            `audit date "${date}" is not a YYYY-MM-DD calendar day`,
        );
    }
    if (review !== undefined && !isReviewText(review)) {
        throw new Error('review is one line saying what is still open');
    }
    const parts = splitFrontmatter(normalize(source));
    if (!parts) throw new Error('page has no YAML frontmatter to stamp');
    const block = [
        'audit:',
        `  commit: ${commit}`,
        `  date: ${date}`,
        `  digest: ${auditDigest(source)}`,
        ...(basis ? [`  basis: ${basis}`] : []),
        ...(review ? [`  review: ${JSON.stringify(review)}`] : []),
    ];
    const range = auditRange(parts.lines) ?? {
        start: parts.lines.length,
        end: parts.lines.length,
    };
    const lines = parts.lines.toSpliced(
        range.start,
        range.end - range.start,
        ...block,
    );
    return join(lines, parts.rest);
}
